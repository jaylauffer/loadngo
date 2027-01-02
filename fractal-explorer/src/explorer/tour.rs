//! The tour: one long zoom after another, over places worth seeing.
//!
//! A zoom is not computed frame by frame. Each doubling is one layer of
//! tiles around the destination, and the camera glides from one to the next:
//! a layer is shown from half its samples to all of them, while the next one
//! fades in over it. Two layers are computed ahead. Where the machine cannot
//! keep up the camera slows down, so it never shows a layer that is not
//! there.

use super::*;
use std::collections::BTreeMap;

/// The scale of layer 0; layer `n` is `n` doublings further in.
const TOP: f64 = 1.0 / 256.0;
/// Doublings a second when nothing holds the camera back.
const PACE: f64 = 0.4;
/// The camera starts and stops within about this many doublings.
const EASE: f64 = 0.5;
/// Seconds to stay at a destination, to fade to or from black, and to show
/// the bar after the pointer moves.
const STAY: f64 = 5.0;
const FADE: f64 = 0.9;
const BAR_STAYS: f64 = 2.5;
/// The longest step of motion for one frame, so that a late frame is not a
/// jump.
const LONGEST_STEP: f64 = 0.1;

pub(super) struct Stop {
    pub name: &'static str,
    pub fractal: Fractal,
    pub re: f64,
    pub im: f64,
    /// The distance across the window at the end of the zoom.
    pub across: f64,
    pub palette: Palette,
    /// Doublings of the usual step limit.
    pub detail: i32,
}

/// Where the tour goes, in order.
pub(super) fn route() -> Vec<Stop> {
    let place = |name, re, im, across, palette| Stop {
        name,
        fractal: Fractal::Mandelbrot,
        re,
        im,
        across,
        palette,
        detail: 0,
    };
    let julia = |name, c: (f64, f64), across, palette| {
        let (re, im) = spiral_centre(c);
        Stop {
            name,
            fractal: Fractal::Julia { re: c.0, im: c.1 },
            re,
            im,
            across,
            palette,
            detail: 0,
        }
    };
    use Palette::{Dawn, Ember, Lagoon};
    vec![
        place("A smaller self", -1.754_877_666_2, 0.0, 0.06, Dawn),
        julia("Julia's dragon", (-0.8, 0.156), 2e-4, Ember),
        place("Star of spirals", -0.160_701_35, 1.037_566_5, 1e-5, Dawn),
        julia("Julia's pinwheel", (-0.4, 0.6), 2e-4, Lagoon),
        place(
            "The endless spiral",
            -0.775_683_77,
            0.136_467_37,
            1e-6,
            Ember,
        ),
        place("Lightning", -0.235_125, 0.827_215, 4e-5, Dawn),
        place("The eye", -1.25066, 0.02012, 1.7e-4, Lagoon),
        place(
            "Twin whirlpools",
            -0.045_240_741_1,
            0.986_816_220_435_225_8,
            2.7e-7,
            Ember,
        ),
        Stop {
            // It passes close by a small copy of the set, where the usual
            // limit would show black.
            detail: 1,
            ..place(
                "Seahorse galaxies",
                -0.743_643_887_037_151,
                0.131_825_904_205_33,
                1e-8,
                Dawn,
            )
        },
    ]
}

/// The point of a Julia set its arms turn around: where `z^2 + c` is `z`
/// again. Zooming in there never runs out of spiral.
fn spiral_centre((re, im): (f64, f64)) -> (f64, f64) {
    let (x, y) = (1.0 - 4.0 * re, -4.0 * im);
    let size = x.hypot(y);
    let root = ((size + x) / 2.0).sqrt();
    let other = ((size - x) / 2.0).sqrt().copysign(y);
    ((1.0 - root) / 2.0, -other / 2.0)
}

/// One zoom, from the whole set to a destination.
struct Journey {
    stop: usize,
    /// The window its ends were worked out for.
    size: (f32, f32),
    re: f64,
    im: f64,
    subject: Subject,
    detail: i32,
    /// Doublings in from [`TOP`]: at the start, now, and at the end.
    first: f64,
    depth: f64,
    last: f64,
    speed: f64,
    layers: BTreeMap<i32, Layer>,
}

/// How deep a zoom starts and ends in a window of `size`.
fn ends(stop: &Stop, size: (f32, f32)) -> (f64, f64) {
    let depth = |scale: f64| (TOP / scale).log2();
    let first = depth(fit(stop.fractal, size).scale * 1.15);
    let last = depth(stop.across / f64::from(size.0.max(1.0)));
    (first, last.max(first))
}

impl Journey {
    /// Takes a new window size; tiles at hand stay good.
    fn fit_to(&mut self, size: (f32, f32), opened: bool) {
        if size != self.size {
            self.size = size;
            (self.first, self.last) = ends(&route()[self.stop], size);
            self.depth = if opened {
                self.depth.clamp(self.first, self.last)
            } else {
                self.first
            };
        }
    }

    fn new(stop: usize, size: (f32, f32)) -> Self {
        let there = &route()[stop];
        let (first, last) = ends(there, size);
        Self {
            size,
            stop,
            re: there.re,
            im: there.im,
            subject: Subject {
                fractal: there.fractal,
                steps: 0,
                palette: there.palette,
            },
            detail: there.detail,
            first,
            depth: first,
            last,
            speed: 0.0,
            layers: BTreeMap::new(),
        }
    }

    fn level(&self) -> i32 {
        self.depth.floor() as i32
    }

    fn view(&self) -> View {
        View {
            re: self.re,
            im: self.im,
            scale: TOP * (-self.depth).exp2(),
        }
    }

    fn covered(&self, level: i32) -> bool {
        self.layers
            .get(&level)
            .is_some_and(|layer| layer.covers_view)
    }

    fn arrived(&self) -> bool {
        self.last - self.depth < 0.02
    }

    /// How deep the camera may go on the layers that are finished.
    fn limit(&self) -> f64 {
        let mut level = self.level();
        if !self.covered(level) {
            return self.depth;
        }
        while self.covered(level + 1) {
            level += 1;
        }
        // The next layer starts to fade in half way.
        (f64::from(level) + 0.5).max(self.depth).min(self.last)
    }

    fn advance(&mut self, seconds: f64) {
        let limit = self.limit();
        let mut pace = PACE * ((limit - self.depth) / EASE).clamp(0.0, 1.0);
        if limit == self.last && !self.arrived() {
            // Easing alone would take for ever to arrive.
            pace = pace.max(PACE * 0.1);
        }
        self.speed += (pace - self.speed) * (1.0 - (-3.0 * seconds).exp());
        self.depth = (self.depth + self.speed * seconds).min(limit);
    }

    /// Keeps `ahead` layers beyond the one shown, and returns those passed.
    fn keep_layers(&mut self, ahead: i32, size: (f32, f32), made: &mut u64) -> Vec<Layer> {
        let end = self.last.floor() as i32 + 1;
        let wanted = self.level()..=(self.level() + ahead).min(end);
        let passed: Vec<i32> = self
            .layers
            .keys()
            .copied()
            .filter(|level| !wanted.contains(level))
            .collect();
        let passed = passed
            .into_iter()
            .filter_map(|level| self.layers.remove(&level))
            .collect();
        for level in wanted {
            let layer = self.layers.entry(level).or_insert_with(|| {
                let view = View {
                    re: self.re,
                    im: self.im,
                    scale: TOP * (-f64::from(level)).exp2(),
                };
                let subject = Subject {
                    steps: steps_for(view.scale, self.detail),
                    ..self.subject
                };
                *made += 1;
                new_layer(*made - 1, view, subject)
            });
            layer.covers_view = tiles_around(size).all(|at| layer.tiles.contains_key(&at));
        }
        passed
    }

    /// The tile to compute next, nearest to the middle of the first layer
    /// that is not finished.
    fn next_tile(&self, size: (f32, f32), running: &[Piece]) -> Option<(Piece, Block)> {
        for layer in self.layers.values() {
            let away = |(column, row): (i64, i64)| (column as f64 + 0.5).hypot(row as f64 + 0.5);
            let next = tiles_around(size)
                .filter(|at| !layer.tiles.contains_key(at) && !layer.is_computing(*at, running))
                .min_by(|a, b| away(*a).total_cmp(&away(*b)));
            if let Some(at) = next {
                return Some(layer.tile(at, DENSITIES[1]));
            }
        }
        None
    }
}

/// The tiles of a layer that cover a window of `size` around its middle.
fn tiles_around(size: (f32, f32)) -> impl Iterator<Item = (i64, i64)> {
    let reach = |length: f32| (f64::from(length) * 0.5 / TILE).ceil() as i64;
    let (columns, rows) = (reach(size.0), reach(size.1));
    (-rows..rows).flat_map(move |row| (-columns..columns).map(move |column| (column, row)))
}

pub(super) struct Tour {
    current: Journey,
    /// The next zoom, whose first layers are computed during the stay.
    coming: Option<Journey>,
    /// Where to go once the picture has gone dark.
    next: usize,
    /// How dark the picture is: 1 is black.
    shade: f64,
    /// Before the first zoom, while the explorer's own picture goes dark.
    entering: bool,
    opened: bool,
    leaving: bool,
    stayed: f64,
    pub paused: bool,
    watched: bool,
    bar: f64,
    /// Whether the tour put the window in full screen, and so takes it out.
    pub took_screen: bool,
}

impl Tour {
    pub fn new(stop: usize, size: (f32, f32), took_screen: bool) -> Self {
        let stop = stop % route().len();
        Self {
            current: Journey::new(stop, size),
            coming: None,
            next: stop,
            shade: 0.0,
            entering: true,
            opened: false,
            leaving: false,
            stayed: 0.0,
            paused: false,
            watched: true,
            bar: BAR_STAYS,
            took_screen,
        }
    }

    /// The stop a later tour should start from.
    pub fn stop_after(&self) -> usize {
        (self.current.stop + usize::from(self.opened)) % route().len()
    }

    pub fn shows_bar(&self) -> bool {
        self.paused || self.bar > 0.0
    }

    pub fn show_bar(&mut self) {
        self.bar = BAR_STAYS;
    }

    /// Whether there is a picture of the tour's own to look at.
    pub fn shows_picture(&self) -> bool {
        self.opened && !self.entering
    }

    pub fn is_entering(&self) -> bool {
        self.entering
    }

    pub fn shade(&self) -> f64 {
        self.shade
    }

    /// Goes dark, then on to the stop `steps` further along the route.
    pub fn go(&mut self, steps: isize) {
        let from = if self.leaving {
            self.next
        } else {
            self.current.stop
        };
        self.next = (from as isize + steps).rem_euclid(route().len() as isize) as usize;
        self.leaving = !self.entering;
        self.paused = false;
    }

    /// Which stop this is, and how far in.
    pub fn place(&self) -> String {
        let times = (self.current.depth - self.current.first).exp2();
        let name = route()[self.current.stop].name;
        format!("{name}   {}", magnification(times))
    }

    /// Moves everything on by `seconds`. Returns whether the picture before
    /// the tour has just gone dark, and whether the bar has.
    pub fn advance(&mut self, seconds: f64, watched: bool, size: (f32, f32)) -> (bool, bool) {
        let bar_was = self.bar;
        self.bar = (self.bar - seconds).max(0.0);
        let bar_gone = bar_was > 0.0 && self.bar == 0.0 && !self.paused;
        let was_watched = std::mem::replace(&mut self.watched, watched);
        if self.paused || !watched || !was_watched {
            return (false, bar_gone);
        }
        let step = seconds.min(LONGEST_STEP);
        let mut dark = false;
        if self.entering {
            self.shade = (self.shade + step / FADE).min(1.0);
            if self.shade == 1.0 {
                self.entering = false;
                dark = true;
                if self.next != self.current.stop {
                    self.leaving = true;
                }
            }
        } else if self.leaving {
            self.shade = (self.shade + step / FADE).min(1.0);
        } else if self.opened {
            self.shade = (self.shade - step / FADE).max(0.0);
        } else {
            let level = self.current.level();
            self.opened = self.current.covered(level) && self.current.covered(level + 1);
        }
        if self.shows_picture() {
            if self.current.arrived() {
                self.stayed += seconds;
                if self.coming.is_none() && !self.leaving {
                    self.next = (self.current.stop + 1) % route().len();
                    self.coming = Some(Journey::new(self.next, size));
                }
                self.leaving |= self.stayed >= STAY;
            } else {
                self.current.advance(step);
            }
        }
        (dark, bar_gone)
    }

    /// Starts the next zoom once the last has gone dark, and keeps each
    /// zoom's layers. Returns the layers no longer needed.
    pub fn keep_layers(&mut self, size: (f32, f32), made: &mut u64) -> Vec<Layer> {
        let mut passed = Vec::new();
        if self.leaving && self.shade == 1.0 {
            let coming = self.coming.take();
            let (ready, other) = match coming {
                Some(journey) if journey.stop == self.next => (Some(journey), None),
                other => (None, other),
            };
            let next = ready.unwrap_or_else(|| Journey::new(self.next, size));
            let old = std::mem::replace(&mut self.current, next);
            passed.extend(old.layers.into_values());
            passed.extend(other.into_iter().flat_map(|old| old.layers.into_values()));
            self.leaving = false;
            self.opened = false;
            self.stayed = 0.0;
        }
        self.current.fit_to(size, self.opened);
        passed.extend(self.current.keep_layers(2, size, made));
        if let Some(coming) = &mut self.coming {
            coming.fit_to(size, false);
            passed.extend(coming.keep_layers(1, size, made));
        }
        passed
    }

    pub fn next_tile(&self, size: (f32, f32), running: &[Piece]) -> Option<(Piece, Block)> {
        [Some(&self.current), self.coming.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|journey| journey.next_tile(size, running))
    }

    pub fn layer_mut(&mut self, id: u64) -> Option<&mut Layer> {
        let coming = self.coming.iter_mut();
        std::iter::once(&mut self.current)
            .chain(coming)
            .flat_map(|journey| journey.layers.values_mut())
            .find(|layer| layer.id == id)
    }

    /// The layers to show, how strongly, and from where.
    pub fn shown(&self) -> (View, Vec<(&Layer, f32)>) {
        let level = self.current.level();
        let mut shown = Vec::new();
        if let Some(layer) = self.current.layers.get(&level) {
            shown.push((layer, 1.0));
        }
        if let Some(layer) = self.current.layers.get(&(level + 1)) {
            let t = ((self.current.depth - f64::from(level) - 0.5) / 0.5).clamp(0.0, 1.0);
            let strength = t * t * (3.0 - 2.0 * t);
            if layer.covers_view && strength > 0.0 {
                shown.push((layer, strength as f32));
            }
        }
        (self.current.view(), shown)
    }

    pub fn detail(&self) -> i32 {
        self.current.detail
    }

    /// Ends the tour: what it was looking at, the layer that shows it, and
    /// the others.
    pub fn end(mut self) -> (View, Subject, Option<Layer>, Vec<Layer>) {
        let (view, level) = (self.current.view(), self.current.level());
        let shown = self.current.layers.remove(&level);
        let others = self.current.layers.into_values();
        let coming = self.coming.into_iter();
        let others = others.chain(coming.flat_map(|journey| journey.layers.into_values()));
        (view, self.current.subject, shown, others.collect())
    }

    /// Whether it is playing to someone, rather than paused or behind
    /// another window.
    pub fn is_playing(&self) -> bool {
        self.watched && !self.paused
    }

    pub fn demand(&self) -> FrameDemand {
        if !self.is_playing() {
            return FrameDemand::idle();
        }
        let staying = self.opened && self.shade == 0.0 && self.current.arrived();
        let fading = self.entering || self.leaving || (self.opened && self.shade > 0.0);
        if fading || (self.opened && !staying && self.current.speed > 1e-3) {
            return FrameDemand::after(Duration::from_millis(16));
        }
        // Waiting for tiles, each of which brings a frame, or for a time.
        let mut until = f64::INFINITY;
        if staying {
            until = STAY - self.stayed;
        }
        if self.bar > 0.0 {
            until = until.min(self.bar);
        }
        if until.is_finite() {
            FrameDemand::idle_until(Duration::from_secs_f64(until.max(0.016)))
        } else {
            FrameDemand::idle()
        }
    }
}
