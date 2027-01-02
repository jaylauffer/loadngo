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
/// Seconds to stay at a destination, to dissolve into the next picture, and
/// to show the bar after the pointer moves.
const STAY: f64 = 5.0;
const DISSOLVE: f64 = 1.8;
const BAR_STAYS: f64 = 2.5;
/// The longest step of motion for one frame, so that a late frame is not a
/// jump.
const LONGEST_STEP: f64 = 0.1;

#[derive(Debug, Clone)]
pub(super) struct Stop {
    pub name: String,
    pub fractal: Fractal,
    pub re: f64,
    pub im: f64,
    /// The distance across the window at the end of the zoom.
    pub across: f64,
    pub palette: Palette,
    /// Doublings of the usual step limit.
    pub detail: i32,
}

/// Where the tour goes by itself, in order. Saved places come after these.
pub(super) fn route() -> Vec<Stop> {
    let place = |name: &str, re, im, across, palette| Stop {
        name: name.to_string(),
        fractal: Fractal::Mandelbrot,
        re,
        im,
        across,
        palette,
        detail: 0,
    };
    let julia = |name: &str, c: (f64, f64), across, palette| {
        let (re, im) = spiral_centre(c);
        Stop {
            name: name.to_string(),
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
    there: Stop,
    /// Whether the stop has been taken out of the route since.
    removed: bool,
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
    let last = depth((stop.across / f64::from(size.0.max(1.0))).max(DEEPEST));
    (first, last.max(first))
}

impl Journey {
    /// Takes a new window size; tiles at hand stay good.
    fn fit_to(&mut self, size: (f32, f32), opened: bool) {
        if size != self.size {
            self.size = size;
            (self.first, self.last) = ends(&self.there, size);
            self.depth = if opened {
                self.depth.clamp(self.first, self.last)
            } else {
                self.first
            };
        }
    }

    fn new(stop: usize, there: &Stop, size: (f32, f32)) -> Self {
        let (first, last) = ends(there, size);
        Self {
            there: there.clone(),
            removed: false,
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

    /// Whether it has the two layers its camera needs to start.
    fn is_ready(&self) -> bool {
        self.covered(self.level()) && self.covered(self.level() + 1)
    }

    /// The layers to show, how strongly, and from where, for a picture that
    /// is there by `strength`.
    fn shown(&self, strength: f64) -> (View, Vec<(&Layer, f32)>) {
        let level = self.level();
        let mut shown = Vec::new();
        if let Some(layer) = self.layers.get(&level) {
            shown.push((layer, strength as f32));
        }
        if let Some(layer) = self.layers.get(&(level + 1)) {
            let t = ((self.depth - f64::from(level) - 0.5) / 0.5).clamp(0.0, 1.0);
            let next = t * t * (3.0 - 2.0 * t) * strength;
            if layer.covers_view && next > 0.0 {
                shown.push((layer, next as f32));
            }
        }
        (self.view(), shown)
    }

    /// Whether the camera has somewhere to go or has not come to rest.
    fn is_moving(&self) -> bool {
        !self.arrived() && (self.speed > 1e-3 || self.limit() - self.depth > 0.01)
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
    route: Vec<Stop>,
    /// What the current picture is dissolving in over, until it has.
    previous: Option<Journey>,
    current: Journey,
    /// The next zoom, while its first layers are computed.
    coming: Option<Journey>,
    /// Where to go after the current zoom.
    next: usize,
    /// How much of the current picture is there: 1 is all of it.
    mix: f64,
    /// At the start the explorer's own picture is what lies beneath.
    entering: bool,
    /// Whether the current zoom has its first layers, and so has started.
    opened: bool,
    leaving: bool,
    stayed: f64,
    pub paused: bool,
    watched: bool,
    bar: Moment,
    /// Whether the tour put the window in full screen, and so takes it out.
    pub took_screen: bool,
}

impl Tour {
    /// Sets out from the stop at `stop` along `route`, which has at least one.
    pub fn new(route: Vec<Stop>, stop: usize, size: (f32, f32), took_screen: bool) -> Self {
        let stop = stop % route.len();
        Self {
            previous: None,
            current: Journey::new(stop, &route[stop], size),
            route,
            coming: None,
            next: stop,
            mix: 0.0,
            entering: true,
            opened: false,
            leaving: false,
            stayed: 0.0,
            paused: false,
            watched: true,
            bar: Moment::of(BAR_STAYS),
            took_screen,
        }
    }

    /// The stop a later tour should start from.
    pub fn stop_after(&self) -> usize {
        (self.current.stop + usize::from(self.opened)) % self.route.len()
    }

    pub fn shows_bar(&self) -> bool {
        self.paused || self.bar.is_on()
    }

    pub fn show_bar(&mut self) {
        self.bar = Moment::of(BAR_STAYS);
    }

    /// Whether there is a picture of the tour's own to look at.
    pub fn shows_picture(&self) -> bool {
        self.opened && !self.entering
    }

    pub fn is_entering(&self) -> bool {
        self.entering
    }

    /// On to the stop `steps` further along the route, once it has something
    /// to show.
    pub fn go(&mut self, steps: isize) {
        let from = if self.leaving {
            self.next
        } else {
            self.current.stop
        };
        self.next = (from as isize + steps).rem_euclid(self.route.len() as isize) as usize;
        self.leaving = true;
        self.paused = false;
    }

    /// Which stop this is, and how far in; or which one is on its way.
    pub fn place(&self) -> String {
        if self.leaving {
            return self.route[self.next].name.clone();
        }
        let times = (self.current.depth - self.current.first).exp2();
        let name = &self.route[self.current.stop].name;
        format!("{name}   {}", magnification(times))
    }

    /// Whether the next picture could start to dissolve in.
    fn can_change(&self) -> bool {
        self.leaving
            && self.mix == 1.0
            && self
                .coming
                .as_ref()
                .is_some_and(|coming| coming.stop == self.next && coming.is_ready())
    }

    /// Moves everything on by `seconds`. Returns whether the picture from
    /// before the tour has just gone, and whether the bar has.
    pub fn advance(&mut self, seconds: f64, watched: bool) -> (bool, bool) {
        let bar_gone = self.bar.pass(seconds) && !self.paused;
        let was_watched = std::mem::replace(&mut self.watched, watched);
        if self.paused || !watched || !was_watched {
            return (false, bar_gone);
        }
        let step = seconds.min(LONGEST_STEP);
        if self.can_change() {
            if let Some(coming) = self.coming.take() {
                self.previous = Some(std::mem::replace(&mut self.current, coming));
                self.mix = 0.0;
                self.leaving = false;
                self.stayed = 0.0;
            }
        }
        self.opened |= self.current.is_ready();
        if !self.opened {
            return (false, bar_gone);
        }
        self.mix = (self.mix + step / DISSOLVE).min(1.0);
        let gone = self.entering && self.mix == 1.0;
        self.entering &= !gone;
        if let Some(previous) = &mut self.previous {
            previous.advance(step);
        }
        self.current.advance(step);
        if self.current.arrived() && self.mix == 1.0 {
            self.stayed += seconds;
            if !self.leaving {
                self.next = (self.current.stop + 1) % self.route.len();
                self.leaving = self.stayed >= STAY;
            }
        }
        (gone, bar_gone)
    }

    /// Keeps each zoom's layers, and starts on the next zoom's when it is
    /// time to. Returns the layers no longer needed.
    pub fn keep_layers(&mut self, size: (f32, f32), made: &mut u64) -> Vec<Layer> {
        let mut passed = Vec::new();
        let mut drop_journey = |journey: Option<Journey>| {
            passed.extend(journey.into_iter().flat_map(|old| old.layers.into_values()));
        };
        if !self.opened && self.leaving {
            // Nothing of the first place has been seen: go to the other.
            let next = Journey::new(self.next, &self.route[self.next], size);
            drop_journey(Some(std::mem::replace(&mut self.current, next)));
            self.leaving = false;
        }
        if self.mix == 1.0 {
            drop_journey(self.previous.take());
            let wanted = self.leaving || self.current.arrived();
            if self
                .coming
                .as_ref()
                .is_some_and(|coming| coming.stop != self.next)
            {
                drop_journey(self.coming.take());
            }
            if wanted && self.coming.is_none() {
                self.coming = Some(Journey::new(self.next, &self.route[self.next], size));
            }
        }
        // No more than two zooms are kept at a time, two layers each.
        let alone = self.previous.is_none() && self.coming.is_none();
        self.current.fit_to(size, self.opened);
        let ahead = if alone { 2 } else { 1 };
        passed.extend(self.current.keep_layers(ahead, size, made));
        if let Some(previous) = &mut self.previous {
            passed.extend(previous.keep_layers(1, size, made));
        }
        if let Some(coming) = &mut self.coming {
            coming.fit_to(size, false);
            passed.extend(coming.keep_layers(1, size, made));
        }
        passed
    }

    pub fn next_tile(&self, size: (f32, f32), running: &[Piece]) -> Option<(Piece, Block)> {
        // What is asked for comes first; what is on its way out, last.
        let (first, second) = if self.leaving {
            (self.coming.as_ref(), Some(&self.current))
        } else {
            (Some(&self.current), self.coming.as_ref())
        };
        [first, second, self.previous.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|journey| journey.next_tile(size, running))
    }

    pub fn layer_mut(&mut self, id: u64) -> Option<&mut Layer> {
        let others = self.previous.iter_mut().chain(&mut self.coming);
        std::iter::once(&mut self.current)
            .chain(others)
            .flat_map(|journey| journey.layers.values_mut())
            .find(|layer| layer.id == id)
    }

    /// The pictures to show, one over the other.
    pub fn pictures(&self) -> Vec<(View, Vec<(&Layer, f32)>)> {
        let mut pictures = Vec::new();
        if let Some(previous) = &self.previous {
            pictures.push(previous.shown(1.0));
        }
        if self.opened {
            let t = self.mix;
            pictures.push(self.current.shown(t * t * (3.0 - 2.0 * t)));
        }
        pictures
    }

    /// Adds a stop at the end of the route.
    pub fn add(&mut self, stop: Stop) {
        self.route.push(stop);
    }

    /// The stop on screen, unless it has just been taken out.
    pub fn stop(&self) -> Option<usize> {
        (self.shows_picture() && !self.current.removed).then_some(self.current.stop)
    }

    /// Whether the camera has come to rest at the stop.
    pub fn has_arrived(&self) -> bool {
        self.current.arrived()
    }

    /// Takes the stop on screen out, and goes on to the one after it.
    /// `route` is the route without it, and its first stop never goes.
    pub fn remove_current(&mut self, route: Vec<Stop>) {
        let at = self.current.stop;
        let after = |stop: usize| if stop > at { stop - 1 } else { stop };
        self.next = if self.leaving { after(self.next) } else { at } % route.len();
        if let Some(coming) = &mut self.coming {
            coming.stop = after(coming.stop);
        }
        self.current.stop = at.saturating_sub(1);
        self.current.removed = true;
        self.route = route;
        self.leaving = true;
        self.paused = false;
    }

    /// Where the camera is now.
    pub fn here(&self, width: f32) -> Place {
        let view = self.current.view();
        Place {
            fractal: self.current.subject.fractal,
            re: view.re,
            im: view.im,
            across: view.scale * f64::from(width),
            palette: self.current.subject.palette,
            detail: self.current.detail,
        }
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
        let more = self.previous.into_iter().chain(self.coming);
        let others = others.chain(more.flat_map(|journey| journey.layers.into_values()));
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
        let starting = self.can_change() || (!self.opened && self.current.is_ready());
        let dissolving = self.opened && self.mix < 1.0;
        if starting || dissolving || (self.opened && self.current.is_moving()) {
            return FrameDemand::after(Duration::from_millis(16));
        }
        // Waiting for tiles, each of which brings a frame, or for a time.
        let mut until = f64::INFINITY;
        if self.opened && self.current.arrived() && !self.leaving {
            until = STAY - self.stayed;
        }
        if self.bar.is_on() {
            until = until.min(self.bar.left());
        }
        if until.is_finite() {
            FrameDemand::idle_until(Duration::from_secs_f64(until.max(0.016)))
        } else {
            FrameDemand::idle()
        }
    }
}
