//! The explorer without its window: what is looked at, which pieces of the
//! picture still need computing, and how the pieces at hand are painted.
//!
//! The picture is tiles over a coarse preview. A finished tile stays valid
//! while the view moves sideways; a zoom starts a new layer of tiles, and
//! the layer before it stays underneath, stretched, until the new one covers
//! the view. Jobs leave through [`Explorer::take_jobs`] and come back through
//! [`Explorer::apply`]; nothing here waits, draws or starts a thread.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use loadngo_host_core::{DecodedImage, HostKey, InputSnapshot};
use ui_core::{
    Color, HorizontalAlign, PaintOp, Point, PointerButton, Rect, TextLayoutMode, TextOverflow,
    TextStyle, TextVerticalMetricMode, VerticalAlign,
};

use crate::fractal::{Block, Fractal};
use crate::palette::Palette;

/// A tile's side, in points.
const TILE: f64 = 128.0;
/// Samples per point in a tile's first and final picture. Two per point is
/// exact on a high-density display and smooths edges on an ordinary one.
const DENSITIES: [u32; 2] = [1, 2];
/// Points per sample in the preview, and how far it reaches past the view.
const PREVIEW_STEP: f64 = 8.0;
const PREVIEW_REACH: f64 = 1.5;
/// Where neighbouring samples come too close for double precision.
pub const DEEPEST: f64 = 4e-15;
const WIDEST: f64 = 0.02;

const BAR: f32 = 44.0;
const INSET: (f32, f32) = (240.0, 180.0);
const INSET_MARGIN: f32 = 16.0;
/// A press that moves less than this is a click, not a drag.
const CLICK_SLOP: f32 = 4.0;
const DETAIL: std::ops::RangeInclusive<i32> = -2..=4;

const PREVIEW_KEY: &str = "fractal-preview";
const INSET_KEY: &str = "fractal-inset";

const PANEL: Color = Color::rgba(0x1f, 0x22, 0x27, 0xff);
const EDGE: Color = Color::rgba(0x4a, 0x50, 0x5b, 0xff);
const BUTTON: Color = Color::rgba(0x33, 0x38, 0x41, 0xff);
const BUTTON_HOT: Color = Color::rgba(0x46, 0x4d, 0x59, 0xff);
const TEXT: Color = Color::rgba(0xec, 0xed, 0xee, 0xff);
const DIM_TEXT: Color = Color::rgba(0x9a, 0xa0, 0xaa, 0xff);
const MARK: Color = Color::rgba(0xff, 0xff, 0xff, 0xff);
const MARK_EDGE: Color = Color::rgba(0x00, 0x00, 0x00, 0xff);

/// The point at the middle of the picture, and the distance one point of the
/// window spans.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    pub re: f64,
    pub im: f64,
    pub scale: f64,
}

/// What is drawn, apart from where.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Subject {
    fractal: Fractal,
    steps: u32,
    palette: Palette,
}

/// How much work the machine should be given now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Tiles being computed at once.
    pub tiles: usize,
    /// Whether tiles get their final, finer picture.
    pub fine: bool,
}

impl Budget {
    /// Both offload workers busy and one tile waiting, so neither runs dry
    /// while a finished tile is being shown.
    pub const FULL: Self = Self {
        tiles: 3,
        fine: true,
    };
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Piece {
    Preview {
        view: View,
        subject: Subject,
    },
    Inset {
        subject: Subject,
        density: u32,
    },
    Tile {
        layer: u64,
        at: (i64, i64),
        density: u32,
    },
}

/// One piece of the picture to compute, on any thread.
#[derive(Debug)]
pub struct Job {
    piece: Piece,
    block: Block,
    cancelled: Arc<AtomicBool>,
    rgba: Vec<u8>,
}

#[derive(Debug)]
pub struct Done {
    piece: Piece,
    image: DecodedImage,
    finished: bool,
}

impl Job {
    pub fn perform(mut self) -> Done {
        let finished = self.block.draw(&self.cancelled, &mut self.rgba);
        Done {
            piece: self.piece,
            image: DecodedImage::new(self.block.width, self.block.height, self.rgba),
            finished,
        }
    }
}

struct Tile {
    slot: usize,
    density: u32,
}

/// Tiles computed at one scale, on a grid that starts at `re`, `im`.
struct Layer {
    id: u64,
    re: f64,
    im: f64,
    scale: f64,
    subject: Subject,
    cancelled: Arc<AtomicBool>,
    tiles: HashMap<(i64, i64), Tile>,
    covers_view: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Home,
    Palette,
    LessDetail,
    MoreDetail,
}

struct Press {
    at: Point,
    last: Point,
    dragging: bool,
}

pub struct Explorer {
    size: (f32, f32),
    fractal: Fractal,
    view: View,
    palette: Palette,
    detail: i32,
    /// Whether the view is still the whole set, and so follows the window.
    at_home: bool,
    /// The Mandelbrot view to return to from a Julia set.
    left_at: Option<(View, bool)>,
    /// The constant whose Julia set the inset shows.
    constant: (f64, f64),
    pointer: Point,
    press: Option<Press>,

    layer: Layer,
    beneath: Option<Layer>,
    layers_made: u64,
    preview: Option<(View, Subject, (u32, u32))>,
    inset: Option<(Subject, u32)>,
    /// After a switch of fractal, the view the old picture keeps until the
    /// new one has something to show.
    held: Option<View>,

    running: Vec<Piece>,
    /// Texture keys are reused, never abandoned: a host keeps every key it
    /// has been given.
    slots: Vec<String>,
    free_slots: Vec<usize>,
    spare: Vec<Vec<u8>>,
    uploads: Vec<(String, DecodedImage)>,
}

impl Explorer {
    pub fn new(size: (f32, f32)) -> Self {
        let fractal = Fractal::Mandelbrot;
        let view = home(fractal, size);
        let palette = Palette::Dawn;
        let subject = Subject {
            fractal,
            steps: steps_for(view.scale, 0),
            palette,
        };
        Self {
            size,
            fractal,
            view,
            palette,
            detail: 0,
            at_home: true,
            left_at: None,
            constant: (-0.8, 0.156),
            pointer: Point { x: -1.0, y: -1.0 },
            press: None,
            layer: new_layer(0, view, subject),
            beneath: None,
            layers_made: 1,
            preview: None,
            inset: None,
            held: None,
            running: Vec::new(),
            slots: Vec::new(),
            free_slots: Vec::new(),
            spare: Vec::new(),
            uploads: Vec::new(),
        }
    }

    pub fn view(&self) -> View {
        self.view
    }

    pub fn fractal(&self) -> Fractal {
        self.fractal
    }

    pub fn steps(&self) -> u32 {
        steps_for(self.view.scale, self.detail)
    }

    fn subject(&self) -> Subject {
        Subject {
            fractal: self.fractal,
            steps: self.steps(),
            palette: self.palette,
        }
    }

    // ---- input ----

    /// Takes one frame's input and window size.
    pub fn frame(&mut self, input: &InputSnapshot, size: (f32, f32)) {
        if size != self.size {
            self.size = size;
            if self.at_home {
                self.view = home(self.fractal, size);
            }
        }
        let pointer = Point {
            x: input.mouse_x,
            y: input.mouse_y,
        };
        let moved = pointer != self.pointer;
        self.pointer = pointer;
        let over_picture = self.picture().contains(pointer) && !self.over_inset(pointer);

        if input.mouse_pressed && input.mouse_button == PointerButton::Primary {
            if let Some(action) = self.button_at(pointer) {
                self.act(action);
            } else if self.picture().contains(pointer) {
                self.press = Some(Press {
                    at: pointer,
                    last: pointer,
                    dragging: false,
                });
            }
        }
        if let Some(press) = &mut self.press {
            let (x, y) = (pointer.x - press.at.x, pointer.y - press.at.y);
            press.dragging |= x.hypot(y) > CLICK_SLOP;
            if press.dragging {
                let (x, y) = (pointer.x - press.last.x, pointer.y - press.last.y);
                press.last = pointer;
                self.pan(-x, -y);
            }
        }
        // A button let go outside the window is never reported.
        if input.mouse_released || !input.mouse_down {
            if let Some(press) = self.press.take() {
                if input.mouse_released && !press.dragging {
                    self.click(press.at);
                }
            }
        }

        if input.mouse_wheel_y != 0.0 && over_picture && self.press.is_none() {
            let doublings = if input.mouse_wheel_precise {
                input.mouse_wheel_y / 120.0
            } else {
                input.mouse_wheel_y.clamp(-4.0, 4.0) / 3.0
            };
            self.zoom(f64::from(doublings), pointer);
        }
        self.keys(input);

        if moved && over_picture && self.press.is_none() && self.fractal == Fractal::Mandelbrot {
            self.constant = self.point_under(pointer);
        }
        self.update_layers();
    }

    fn keys(&mut self, input: &InputSnapshot) {
        let middle = self.middle();
        let (across, down) = (self.size.0 * 0.15, self.picture().height * 0.15);
        for event in &input.key_events {
            match event.key {
                HostKey::Left => self.pan(-across, 0.0),
                HostKey::Right => self.pan(across, 0.0),
                HostKey::Up => self.pan(0.0, -down),
                HostKey::Down => self.pan(0.0, down),
                HostKey::Home => self.act(Action::Home),
                HostKey::Escape if self.fractal != Fractal::Mandelbrot => self.leave_julia(),
                _ => {}
            }
        }
        for typed in input.typed_text.chars() {
            match typed {
                '+' | '=' => self.zoom(1.0, middle),
                '-' | '_' => self.zoom(-1.0, middle),
                '[' => self.act(Action::LessDetail),
                ']' => self.act(Action::MoreDetail),
                'c' | 'C' => self.act(Action::Palette),
                _ => {}
            }
        }
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Home => {
                self.view = home(self.fractal, self.size);
                self.at_home = true;
            }
            Action::Palette => self.palette = self.palette.next(),
            Action::LessDetail => self.detail = (self.detail - 1).max(*DETAIL.start()),
            Action::MoreDetail => self.detail = (self.detail + 1).min(*DETAIL.end()),
        }
    }

    fn click(&mut self, at: Point) {
        match (self.fractal, self.over_inset(at)) {
            (Fractal::Mandelbrot, true) => self.enter_julia(self.constant),
            (Fractal::Mandelbrot, false) => self.enter_julia(self.point_under(at)),
            (Fractal::Julia { .. }, true) => self.leave_julia(),
            (Fractal::Julia { .. }, false) => {}
        }
    }

    /// Opens the Julia set of the constant `c`.
    pub fn enter_julia(&mut self, c: (f64, f64)) {
        self.constant = c;
        self.left_at = Some((self.view, self.at_home));
        let fractal = Fractal::Julia { re: c.0, im: c.1 };
        self.show(fractal, home(fractal, self.size), true);
    }

    fn leave_julia(&mut self) {
        let (view, at_home) = match self.left_at.take() {
            Some((view, false)) => (view, false),
            _ => (home(Fractal::Mandelbrot, self.size), true),
        };
        self.show(Fractal::Mandelbrot, view, at_home);
    }

    fn show(&mut self, fractal: Fractal, view: View, at_home: bool) {
        self.held = self.held.or(Some(self.view));
        self.fractal = fractal;
        self.view = view;
        self.at_home = at_home;
        self.release_hold();
    }

    /// Looks somewhere else.
    pub fn look_at(&mut self, view: View) {
        self.view = View {
            scale: view.scale.clamp(DEEPEST, WIDEST),
            ..view
        };
        self.at_home = false;
    }

    pub fn set_palette(&mut self, palette: Palette) {
        self.palette = palette;
    }

    fn pan(&mut self, x: f32, y: f32) {
        self.look_at(View {
            re: (self.view.re + f64::from(x) * self.view.scale).clamp(-4.0, 4.0),
            im: (self.view.im - f64::from(y) * self.view.scale).clamp(-4.0, 4.0),
            ..self.view
        });
    }

    /// Zooms in by `doublings`, keeping what is at `around` in place.
    fn zoom(&mut self, doublings: f64, around: Point) {
        let (re, im) = self.point_under(around);
        let scale = (self.view.scale * (-doublings).exp2()).clamp(DEEPEST, WIDEST);
        if scale == self.view.scale {
            return;
        }
        let kept = scale / self.view.scale;
        self.look_at(View {
            re: re + (self.view.re - re) * kept,
            im: im + (self.view.im - im) * kept,
            scale,
        });
    }

    // ---- places on the window ----

    fn picture(&self) -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            width: self.size.0,
            height: (self.size.1 - BAR).max(0.0),
        }
    }

    fn middle(&self) -> Point {
        let picture = self.picture();
        Point {
            x: picture.width * 0.5,
            y: picture.height * 0.5,
        }
    }

    fn point_under(&self, at: Point) -> (f64, f64) {
        let middle = self.middle();
        (
            self.view.re + f64::from(at.x - middle.x) * self.view.scale,
            self.view.im - f64::from(at.y - middle.y) * self.view.scale,
        )
    }

    fn inset_rect(&self) -> Option<Rect> {
        let picture = self.picture();
        (picture.width >= INSET.0 * 2.5 && picture.height >= INSET.1 * 2.0).then(|| Rect {
            x: (picture.width - INSET.0 - INSET_MARGIN).floor(),
            y: (picture.height - INSET.1 - INSET_MARGIN).floor(),
            width: INSET.0,
            height: INSET.1,
        })
    }

    fn over_inset(&self, at: Point) -> bool {
        self.inset_rect().is_some_and(|rect| rect.contains(at))
    }

    /// The bar's buttons, and where the step count goes between the last two.
    fn buttons(&self) -> ([(Action, Rect); 4], Rect) {
        let y = self.size.1 - BAR + 8.0;
        let mut x = 10.0;
        let mut next = |width: f32, gap: f32| {
            let rect = Rect {
                x,
                y,
                width,
                height: BAR - 16.0,
            };
            x += width + gap;
            rect
        };
        let home = (Action::Home, next(96.0, 8.0));
        let palette = (Action::Palette, next(84.0, 8.0));
        let less = (Action::LessDetail, next(28.0, 0.0));
        let steps = next(104.0, 0.0);
        let more = (Action::MoreDetail, next(28.0, 16.0));
        ([home, palette, less, more], steps)
    }

    fn button_at(&self, at: Point) -> Option<Action> {
        let (buttons, _) = self.buttons();
        buttons
            .into_iter()
            .find(|(_, rect)| rect.contains(at))
            .map(|(action, _)| action)
    }

    // ---- layers ----

    /// Where a layer's grid starts on the window when looking from `view`,
    /// and how long its tiles' sides are there.
    fn grid(&self, layer: &Layer, view: View) -> ((f64, f64), f64) {
        let middle = self.middle();
        let mut x = (layer.re - view.re) / view.scale;
        let mut y = (view.im - layer.im) / view.scale;
        x += f64::from(middle.x);
        y += f64::from(middle.y);
        if layer.scale == view.scale {
            // On whole samples, so that moving the picture does not blur it.
            x = (x * 2.0).round() / 2.0;
            y = (y * 2.0).round() / 2.0;
        }
        ((x, y), TILE * layer.scale / view.scale)
    }

    /// The current layer's tiles the view shows.
    fn tiles_in_view(&self) -> (std::ops::Range<i64>, std::ops::Range<i64>) {
        let ((x, y), side) = self.grid(&self.layer, self.view);
        let picture = self.picture();
        let range = |start: f64, length: f32| {
            let first = (-start / side).floor() as i64;
            let end = ((f64::from(length) - start) / side).ceil() as i64;
            first..end
        };
        (range(x, picture.width), range(y, picture.height))
    }

    fn update_layers(&mut self) {
        let subject = self.subject();
        if self.layer.scale != self.view.scale || self.layer.subject != subject {
            let layer = new_layer(self.layers_made, self.view, subject);
            self.layers_made += 1;
            let old = std::mem::replace(&mut self.layer, layer);
            old.cancelled.store(true, Ordering::Relaxed);
            // A half-finished layer is no better than what it was covering.
            let retired = if old.covers_view || self.beneath.is_none() {
                self.beneath.replace(old)
            } else {
                Some(old)
            };
            self.retire(retired);
        }

        let (columns, rows) = self.tiles_in_view();
        let free = &mut self.free_slots;
        self.layer.tiles.retain(|(column, row), tile| {
            let near = (columns.start - 1..columns.end + 1).contains(column)
                && (rows.start - 1..rows.end + 1).contains(row);
            if !near {
                free.push(tile.slot);
            }
            near
        });
        self.layer.covers_view = rows.clone().all(|row| {
            columns
                .clone()
                .all(|at| self.layer.tiles.contains_key(&(at, row)))
        });
        if self.layer.covers_view {
            let covered = self.beneath.take();
            self.retire(covered);
        }
    }

    fn retire(&mut self, layer: Option<Layer>) {
        if let Some(layer) = layer {
            self.free_slots
                .extend(layer.tiles.into_values().map(|tile| tile.slot));
        }
    }

    /// Lets the old picture go once the fractal looked at has one of its own.
    fn release_hold(&mut self) {
        let shown = self.preview.map(|(_, subject, _)| subject.fractal);
        if shown == Some(self.fractal) {
            self.held = None;
            let fractal = self.fractal;
            if let Some(other) = self.beneath.take_if(|old| old.subject.fractal != fractal) {
                self.retire(Some(other));
            }
        }
    }

    // ---- work ----

    /// The next pieces to compute, most useful first, such that no more than
    /// the budget are being computed at once.
    pub fn take_jobs(&mut self, budget: Budget) -> Vec<Job> {
        let mut jobs = Vec::new();
        while let Some((piece, block)) = self.next_piece(budget) {
            self.running.push(piece);
            jobs.push(Job {
                piece,
                block,
                cancelled: match piece {
                    Piece::Tile { .. } => Arc::clone(&self.layer.cancelled),
                    // These always finish, so a long zoom keeps showing news.
                    _ => Arc::new(AtomicBool::new(false)),
                },
                rgba: self.spare.pop().unwrap_or_default(),
            });
        }
        jobs
    }

    /// Whether the picture is complete for now, as far as `budget` allows.
    pub fn settled(&self, budget: Budget) -> bool {
        self.running.is_empty() && self.next_piece(budget).is_none()
    }

    fn next_piece(&self, budget: Budget) -> Option<(Piece, Block)> {
        let mut inset = false;
        let mut preview = false;
        let mut tiles = 0;
        for piece in &self.running {
            match piece {
                Piece::Inset { .. } => inset = true,
                Piece::Preview { .. } => preview = true,
                Piece::Tile { .. } => tiles += 1,
            }
        }
        if !preview && !self.preview_serves() {
            return Some(self.preview_piece());
        }
        if !inset {
            if let Some(piece) = self.inset_piece(budget) {
                return Some(piece);
            }
        }
        if tiles < budget.tiles && self.preview_serves() {
            return self.tile_piece(budget);
        }
        None
    }

    fn preview_serves(&self) -> bool {
        let Some((view, subject, samples)) = self.preview else {
            return false;
        };
        let picture = self.picture();
        let reaches = |shift: f64, samples: u32, length: f32| {
            (shift / view.scale).abs() + f64::from(length) * 0.5
                <= f64::from(samples) * PREVIEW_STEP * 0.5
        };
        view.scale == self.view.scale
            && subject == self.subject()
            && reaches(view.re - self.view.re, samples.0, picture.width)
            && reaches(view.im - self.view.im, samples.1, picture.height)
    }

    fn preview_piece(&self) -> (Piece, Block) {
        let (view, subject) = (self.view, self.subject());
        let picture = self.picture();
        let samples =
            |length: f32| (f64::from(length) * PREVIEW_REACH / PREVIEW_STEP).ceil() as u32 + 1;
        let (width, height) = (samples(picture.width), samples(picture.height));
        let spacing = PREVIEW_STEP * view.scale;
        let block = Block {
            fractal: subject.fractal,
            steps: subject.steps,
            palette: subject.palette,
            left: view.re - f64::from(width) * spacing * 0.5,
            top: view.im + f64::from(height) * spacing * 0.5,
            spacing,
            width,
            height,
        };
        (Piece::Preview { view, subject }, block)
    }

    /// The other set: the pointer's Julia set beside the Mandelbrot set, and
    /// the Mandelbrot set beside a Julia set.
    fn inset_subject(&self) -> Subject {
        let fractal = match self.fractal {
            Fractal::Mandelbrot => Fractal::Julia {
                re: self.constant.0,
                im: self.constant.1,
            },
            Fractal::Julia { .. } => Fractal::Mandelbrot,
        };
        Subject {
            fractal,
            steps: 300,
            palette: self.palette,
        }
    }

    fn inset_piece(&self, budget: Budget) -> Option<(Piece, Block)> {
        self.inset_rect()?;
        let subject = self.inset_subject();
        let density = match self.inset {
            Some((shown, density)) if shown == subject => {
                if density >= DENSITIES[1] || !budget.fine {
                    return None;
                }
                DENSITIES[1]
            }
            _ => DENSITIES[0],
        };
        let view = fit(subject.fractal, INSET);
        let spacing = view.scale / f64::from(density);
        let block = Block {
            fractal: subject.fractal,
            steps: subject.steps,
            palette: subject.palette,
            left: view.re - f64::from(INSET.0) * view.scale * 0.5,
            top: view.im + f64::from(INSET.1) * view.scale * 0.5,
            spacing,
            width: INSET.0 as u32 * density,
            height: INSET.1 as u32 * density,
        };
        Some((Piece::Inset { subject, density }, block))
    }

    /// The tile to compute next: a first picture everywhere before a fine one
    /// anywhere, and outward from the pointer.
    fn tile_piece(&self, budget: Budget) -> Option<(Piece, Block)> {
        let layer = &self.layer;
        let ((x, y), side) = self.grid(layer, self.view);
        let focus = if self.picture().contains(self.pointer) {
            self.pointer
        } else {
            self.middle()
        };
        let (columns, rows) = self.tiles_in_view();
        let mut best: Option<((u32, f64), (i64, i64))> = None;
        for row in rows {
            for column in columns.clone() {
                let at = (column, row);
                let density = match layer.tiles.get(&at) {
                    None => DENSITIES[0],
                    Some(tile) if budget.fine && tile.density < DENSITIES[1] => DENSITIES[1],
                    Some(_) => continue,
                };
                let running = self.running.iter().any(|piece| {
                    matches!(piece, Piece::Tile { layer: id, at: there, .. }
                        if *id == layer.id && *there == at)
                });
                if running {
                    continue;
                }
                let off_x = x + (column as f64 + 0.5) * side - f64::from(focus.x);
                let off_y = y + (row as f64 + 0.5) * side - f64::from(focus.y);
                let rank = (density, off_x.hypot(off_y));
                if best.is_none_or(|(least, _)| rank < least) {
                    best = Some((rank, at));
                }
            }
        }
        let ((density, _), at) = best?;
        let samples = TILE as u32 * density;
        let block = Block {
            fractal: layer.subject.fractal,
            steps: layer.subject.steps,
            palette: layer.subject.palette,
            left: layer.re + at.0 as f64 * TILE * layer.scale,
            top: layer.im - at.1 as f64 * TILE * layer.scale,
            spacing: layer.scale / f64::from(density),
            width: samples,
            height: samples,
        };
        let piece = Piece::Tile {
            layer: layer.id,
            at,
            density,
        };
        Some((piece, block))
    }

    /// Takes a finished job back.
    pub fn apply(&mut self, done: Done) {
        if let Some(at) = self.running.iter().position(|piece| *piece == done.piece) {
            self.running.swap_remove(at);
        }
        if !done.finished {
            self.recycle(done.image);
            return;
        }
        let key = match done.piece {
            Piece::Preview { view, subject } if subject.fractal == self.fractal => {
                self.preview = Some((view, subject, (done.image.width, done.image.height)));
                self.release_hold();
                PREVIEW_KEY.to_string()
            }
            Piece::Inset { subject, density } => {
                self.inset = Some((subject, density));
                INSET_KEY.to_string()
            }
            Piece::Tile { layer, at, density } if layer == self.layer.id => {
                let slot = match self.layer.tiles.get(&at) {
                    Some(tile) => tile.slot,
                    None => self.free_slots.pop().unwrap_or_else(|| {
                        self.slots
                            .push(format!("fractal-tile-{}", self.slots.len()));
                        self.slots.len() - 1
                    }),
                };
                self.layer.tiles.insert(at, Tile { slot, density });
                self.slots[slot].clone()
            }
            Piece::Preview { .. } | Piece::Tile { .. } => {
                self.recycle(done.image);
                return;
            }
        };
        self.uploads.push((key, done.image));
    }

    /// Forgets the jobs under way, after one was lost; they are asked for
    /// again.
    pub fn restart_jobs(&mut self) {
        self.running.clear();
    }

    /// Pictures the host has yet to be given, each under the key it is
    /// painted by.
    pub fn take_uploads(&mut self) -> Vec<(String, DecodedImage)> {
        std::mem::take(&mut self.uploads)
    }

    /// Takes a picture's storage back for a later job.
    pub fn recycle(&mut self, image: DecodedImage) {
        if self.spare.len() < Budget::FULL.tiles + 2 {
            self.spare.push(image.rgba8);
        }
    }

    // ---- paint ----

    pub fn paint(&self, cooling: bool, scene: &mut Vec<PaintOp>) {
        let view = self.held.unwrap_or(self.view);
        if let Some((from, _, samples)) = self.preview {
            let middle = self.middle();
            let side = |samples: u32| f64::from(samples) * PREVIEW_STEP * from.scale / view.scale;
            let (width, height) = (side(samples.0), side(samples.1));
            let x = f64::from(middle.x) + (from.re - view.re) / view.scale - width * 0.5;
            let y = f64::from(middle.y) + (view.im - from.im) / view.scale - height * 0.5;
            scene.push(PaintOp::BlitImage {
                rect: rect(x, y, width, height),
                image_key: PREVIEW_KEY.to_string(),
            });
        }
        for layer in self.beneath.iter().chain([&self.layer]) {
            self.paint_layer(layer, view, scene);
        }
        self.paint_inset(scene);
        self.paint_bar(cooling, scene);
    }

    fn paint_layer(&self, layer: &Layer, view: View, scene: &mut Vec<PaintOp>) {
        let ((x, y), side) = self.grid(layer, view);
        let (width, height) = (f64::from(self.size.0), f64::from(self.size.1));
        for ((column, row), tile) in &layer.tiles {
            let (left, top) = (x + *column as f64 * side, y + *row as f64 * side);
            if left < width && top < height && left + side > 0.0 && top + side > 0.0 {
                scene.push(PaintOp::BlitImage {
                    rect: rect(left, top, side, side),
                    image_key: self.slots[tile.slot].clone(),
                });
            }
        }
    }

    fn paint_inset(&self, scene: &mut Vec<PaintOp>) {
        let (Some(bounds), Some((subject, _))) = (self.inset_rect(), self.inset) else {
            return;
        };
        scene.push(PaintOp::BlitImage {
            rect: bounds,
            image_key: INSET_KEY.to_string(),
        });
        if let (Fractal::Mandelbrot, Fractal::Julia { re, im }) = (subject.fractal, self.fractal) {
            // Where on the Mandelbrot set this Julia set comes from.
            let view = fit(Fractal::Mandelbrot, INSET);
            let center = Point {
                x: bounds.x + INSET.0 * 0.5 + ((re - view.re) / view.scale) as f32,
                y: bounds.y + INSET.1 * 0.5 - ((im - view.im) / view.scale) as f32,
            };
            if bounds.contains(center) {
                for (radius, color) in [(5.0, MARK_EDGE), (3.5, MARK)] {
                    scene.push(PaintOp::FillCircle {
                        center,
                        radius,
                        color,
                    });
                }
            }
        }
        let hot = self.press.is_none() && bounds.contains(self.pointer);
        scene.push(PaintOp::StrokeRect {
            rect: bounds,
            color: if hot { TEXT } else { EDGE },
        });
    }

    fn paint_bar(&self, cooling: bool, scene: &mut Vec<PaintOp>) {
        let bar = Rect {
            x: 0.0,
            y: self.size.1 - BAR,
            width: self.size.0,
            height: BAR,
        };
        scene.push(PaintOp::FillRect {
            rect: bar,
            color: PANEL,
        });
        let (buttons, steps) = self.buttons();
        for (action, rect) in buttons {
            let hot = rect.contains(self.pointer);
            scene.push(PaintOp::FillRect {
                rect,
                color: if hot { BUTTON_HOT } else { BUTTON },
            });
            let label = match action {
                Action::Home => "Whole set",
                Action::Palette => self.palette.name(),
                Action::LessDetail => "\u{2212}",
                Action::MoreDetail => "+",
            };
            text(scene, rect, label, TEXT, HorizontalAlign::Center);
        }
        let count = format!("{} steps", grouped(self.steps()));
        text(scene, steps, &count, TEXT, HorizontalAlign::Center);

        let left = buttons[3].1.right() + 16.0;
        let place = Rect {
            x: left,
            width: bar.width - left - 14.0,
            ..bar
        };
        let mut words = self.place();
        if cooling {
            words = format!("Slowed to let the machine cool   {words}");
        }
        text(scene, place, &words, DIM_TEXT, HorizontalAlign::Right);
    }

    /// Which set this is, where in it, and how far in.
    fn place(&self) -> String {
        let set = match self.fractal {
            Fractal::Mandelbrot => "Mandelbrot".to_string(),
            Fractal::Julia { re, im } => format!("Julia {}", complex(re, im, 5)),
        };
        let digits = (1.0 - self.view.scale.log10()).ceil().clamp(3.0, 17.0) as usize;
        let at = complex(self.view.re, self.view.im, digits);
        let times = home(self.fractal, self.size).scale / self.view.scale;
        let limit = if self.view.scale <= DEEPEST {
            " (deepest)"
        } else {
            ""
        };
        format!("{set}   {at}   {}{limit}", magnification(times))
    }
}

fn new_layer(id: u64, view: View, subject: Subject) -> Layer {
    Layer {
        id,
        re: view.re,
        im: view.im,
        scale: view.scale,
        subject,
        cancelled: Arc::new(AtomicBool::new(false)),
        tiles: HashMap::new(),
        covers_view: false,
    }
}

/// The view that shows the whole set in the window's picture area.
fn home(fractal: Fractal, size: (f32, f32)) -> View {
    fit(fractal, (size.0, size.1 - BAR))
}

fn fit(fractal: Fractal, size: (f32, f32)) -> View {
    let (re, width, height) = match fractal {
        Fractal::Mandelbrot => (-0.65, 3.1, 2.6),
        Fractal::Julia { .. } => (0.0, 3.5, 2.7),
    };
    let (across, down) = (f64::from(size.0.max(1.0)), f64::from(size.1.max(1.0)));
    View {
        re,
        im: 0.0,
        scale: f64::max(width / across, height / down).clamp(DEEPEST, WIDEST),
    }
}

/// The step limit for a scale: deeper views need more, by about the same
/// amount for each doubling.
fn steps_for(scale: f64, detail: i32) -> u32 {
    let doublings = (0.004 / scale).log2().max(0.0);
    let steps = (384.0 + 96.0 * doublings) * f64::from(detail).exp2();
    (steps / 16.0).round() as u32 * 16
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
    Rect {
        x: x as f32,
        y: y as f32,
        width: width as f32,
        height: height as f32,
    }
}

fn text(scene: &mut Vec<PaintOp>, rect: Rect, text: &str, color: Color, align: HorizontalAlign) {
    if rect.width <= 0.0 {
        return;
    }
    scene.push(PaintOp::Text {
        rect,
        clip_rect: None,
        text: text.to_string(),
        style: TextStyle {
            color,
            font_size: 13,
            horizontal_align: align,
            vertical_align: VerticalAlign::Middle,
            vertical_metric_mode: TextVerticalMetricMode::LogicalLineBox,
            layout_mode: TextLayoutMode::SingleLine,
            overflow: TextOverflow::EllipsisEnd,
        },
    });
}

fn complex(re: f64, im: f64, digits: usize) -> String {
    let sign = if im < 0.0 { '\u{2212}' } else { '+' };
    let minus = if re < 0.0 { "\u{2212}" } else { "" };
    format!("{minus}{:.digits$} {sign} {:.digits$}i", re.abs(), im.abs())
}

fn grouped(number: u32) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn magnification(times: f64) -> String {
    const UNITS: [(f64, &str); 3] = [(1e12, "trillion"), (1e9, "billion"), (1e6, "million")];
    match UNITS.into_iter().find(|(unit, _)| times >= *unit) {
        Some((unit, name)) => format!("{:.1} {name}\u{d7}", times / unit),
        None if times >= 100.0 => format!("{}\u{d7}", grouped(times.round() as u32)),
        None => format!("{times:.1}\u{d7}"),
    }
}

#[cfg(test)]
mod tests;
