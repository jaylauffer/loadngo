//! The arithmetic: `z = z^2 + c`, repeated until `z` runs away or the step
//! limit is reached.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::palette::{Palette, INSIDE};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fractal {
    /// `c` is the point, `z` starts at zero.
    Mandelbrot,
    /// `c` is fixed, `z` starts at the point.
    Julia { re: f64, im: f64 },
}

/// Far beyond 2, where escape is already certain, so that the smoothed count
/// has no visible steps.
const ESCAPE_SQUARED: f64 = 65_536.0;

/// Points computed side by side, and the steps taken between looks at them.
/// One point at a time leaves most of a processor's arithmetic idle, waiting
/// for the step before.
const LANES: usize = 8;
const STRIDE: u32 = 8;

/// The start of a point's sequence: `z` and `c`. `None` where a formula says
/// it never escapes.
fn start(fractal: Fractal, re: f64, im: f64) -> Option<[f64; 4]> {
    match fractal {
        Fractal::Mandelbrot => (!in_largest_parts(re, im)).then_some([0.0, 0.0, re, im]),
        Fractal::Julia { re: a, im: b } => Some([re, im, a, b]),
    }
}

/// Follows one point from step `from` to `to`: the smoothed step at which it
/// escapes, or `None`.
fn follow([mut x, mut y, a, b]: [f64; 4], from: u32, to: u32) -> Option<f32> {
    for step in from..to {
        let (xx, yy) = (x * x, y * y);
        let size = xx + yy;
        if size > ESCAPE_SQUARED {
            let excess = (size.ln() / ESCAPE_SQUARED.ln()).log2();
            return Some((f64::from(step) - excess) as f32);
        }
        y = 2.0 * x * y + b;
        x = xx - yy + a;
    }
    None
}

/// For each point, how many steps it takes to escape, smoothed to a
/// fraction, or `None` if it does not within `steps`. `counts` is filled in
/// the points' order.
pub fn escapes(
    fractal: Fractal,
    points: impl IntoIterator<Item = (f64, f64)>,
    steps: u32,
    counts: &mut Vec<Option<f32>>,
) {
    #[derive(Clone, Copy, Default)]
    struct Lane {
        /// The point's place in `counts`; `None` once there are no more.
        place: Option<usize>,
        done: u32,
        seen: (f64, f64),
        look_again: u32,
    }

    counts.clear();
    let mut points = points.into_iter();
    let (mut x, mut y) = ([0.0f64; LANES], [0.0f64; LANES]);
    let (mut a, mut b) = ([0.0f64; LANES], [0.0f64; LANES]);
    let mut lanes = [Lane::default(); LANES];
    let mut fresh = [true; LANES];
    loop {
        for lane in 0..LANES {
            if !fresh[lane] {
                continue;
            }
            fresh[lane] = false;
            lanes[lane] = Lane::default();
            // An idle lane stays at zero.
            [x[lane], y[lane], a[lane], b[lane]] = [0.0; 4];
            for (re, im) in points.by_ref() {
                counts.push(None);
                if let Some(begin) = start(fractal, re, im) {
                    [x[lane], y[lane], a[lane], b[lane]] = begin;
                    lanes[lane] = Lane {
                        place: Some(counts.len() - 1),
                        done: 0,
                        seen: (begin[0], begin[1]),
                        look_again: 2 * STRIDE,
                    };
                    break;
                }
            }
        }
        if lanes.iter().all(|lane| lane.place.is_none()) {
            return;
        }

        let (before_x, before_y) = (x, y);
        for _ in 0..STRIDE {
            for lane in 0..LANES {
                let (xx, yy) = (x[lane] * x[lane], y[lane] * y[lane]);
                y[lane] = 2.0 * x[lane] * y[lane] + b[lane];
                x[lane] = xx - yy + a[lane];
            }
        }

        for (at, lane) in lanes.iter_mut().enumerate() {
            let Some(place) = lane.place else {
                continue;
            };
            let end = (lane.done + STRIDE).min(steps);
            // Once past the escape size a point only grows, to infinity and
            // then to no number at all.
            let held = x[at] * x[at] + y[at] * y[at] <= ESCAPE_SQUARED;
            if !held || end == steps {
                let begin = [before_x[at], before_y[at], a[at], b[at]];
                counts[place] = follow(begin, lane.done, end);
                if counts[place].is_some() || end == steps {
                    fresh[at] = true;
                    continue;
                }
            }
            lane.done = end;
            // A point inside the set settles into a cycle. Seeing exactly the
            // same value twice proves it never leaves, long before the limit.
            if (x[at], y[at]) == lane.seen {
                fresh[at] = true;
            } else if lane.done >= lane.look_again {
                lane.seen = (x[at], y[at]);
                lane.look_again *= 2;
            }
        }
    }
}

/// Whether the point is in the Mandelbrot set's heart or the disc to its
/// left, which have exact formulas and hold most of its area.
fn in_largest_parts(re: f64, im: f64) -> bool {
    let shifted = re - 0.25;
    let q = shifted * shifted + im * im;
    q * (q + shifted) <= 0.25 * im * im || (re + 1.0) * (re + 1.0) + im * im <= 0.0625
}

/// A rectangle of samples to compute, row by row from the top left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Block {
    pub fractal: Fractal,
    pub steps: u32,
    pub palette: Palette,
    /// The top left corner of the block (not the middle of its first sample).
    pub left: f64,
    pub top: f64,
    /// The distance between samples.
    pub spacing: f64,
    pub width: u32,
    pub height: u32,
}

impl Block {
    fn point(&self, column: u32, row: u32) -> (f64, f64) {
        (
            self.left + (f64::from(column) + 0.5) * self.spacing,
            self.top - (f64::from(row) + 0.5) * self.spacing,
        )
    }

    /// Neither set has holes, so a block whose whole edge is inside is
    /// inside throughout. Looks at one side at a time, and no further than
    /// the first with a point outside.
    fn edge_is_inside(&self, counts: &mut Vec<Option<f32>>) -> bool {
        let (right, bottom) = (self.width - 1, self.height - 1);
        let mut inside = |from: (u32, u32), to: (u32, u32)| {
            let side = (from.1..=to.1)
                .flat_map(|row| (from.0..=to.0).map(move |column| self.point(column, row)));
            escapes(self.fractal, side, self.steps, counts);
            counts.iter().all(Option::is_none)
        };
        inside((0, 0), (0, 0))
            && inside((right, bottom), (right, bottom))
            && inside((0, 0), (right, 0))
            && inside((0, bottom), (right, bottom))
            && inside((0, 0), (0, bottom))
            && inside((right, 0), (right, bottom))
    }

    /// Fills `rgba` with the block's picture, reusing its storage. Stops and
    /// returns `false` within a few rows once `cancelled` is set.
    pub fn draw(&self, cancelled: &AtomicBool, rgba: &mut Vec<u8>) -> bool {
        const ROWS: u32 = 8;
        rgba.clear();
        if self.width == 0 || self.height == 0 {
            return true;
        }
        if cancelled.load(Ordering::Relaxed) {
            return false;
        }
        let length = self.width as usize * self.height as usize * 4;
        rgba.reserve(length);
        let mut counts = Vec::with_capacity((self.width * ROWS.min(self.height)) as usize);
        let [r, g, b] = INSIDE;
        if self.edge_is_inside(&mut counts) {
            rgba.extend([r, g, b, 0xff].iter().copied().cycle().take(length));
            return true;
        }
        let table = self.palette.table();
        for first in (0..self.height).step_by(ROWS as usize) {
            if cancelled.load(Ordering::Relaxed) {
                return false;
            }
            let rows = first..(first + ROWS).min(self.height);
            let points =
                rows.flat_map(|row| (0..self.width).map(move |column| self.point(column, row)));
            escapes(self.fractal, points, self.steps, &mut counts);
            for count in &counts {
                let [r, g, b] = count.map_or(INSIDE, |count| table.colour(count));
                rgba.extend_from_slice(&[r, g, b, 0xff]);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{escapes, Block, Fractal};
    use crate::palette::{Palette, INSIDE};
    use std::sync::atomic::AtomicBool;

    const MANDELBROT: Fractal = Fractal::Mandelbrot;

    fn escape(fractal: Fractal, re: f64, im: f64, steps: u32) -> Option<f32> {
        let mut counts = Vec::new();
        escapes(fractal, [(re, im)], steps, &mut counts);
        counts[0]
    }

    #[test]
    fn known_points_are_inside_or_outside() {
        for (re, im) in [
            (0.0, 0.0),
            (-1.0, 0.0),
            (-2.0, 0.0),
            (0.0, 1.0),
            (0.25, 0.0),
        ] {
            assert_eq!(escape(MANDELBROT, re, im, 2_000), None, "{re} {im}");
        }
        for (re, im) in [(0.3, 0.0), (1.0, 0.0), (-2.01, 0.0), (0.0, 1.1)] {
            assert!(escape(MANDELBROT, re, im, 2_000).is_some(), "{re} {im}");
        }
        // With c = 0 the Julia set is the unit circle.
        let circle = Fractal::Julia { re: 0.0, im: 0.0 };
        assert_eq!(escape(circle, 0.7, 0.7, 2_000), None);
        assert!(escape(circle, 0.72, 0.72, 2_000).is_some());
    }

    #[test]
    fn side_by_side_gives_exactly_what_one_at_a_time_gives() {
        let (re, im) = (-0.8, 0.156);
        // Each window crosses the edge of the sets; the second is deep enough
        // for long counts, and the odd limits end in the middle of a stride.
        for (left, top, spacing, steps) in [
            (-2.2, -1.2, 0.02, 500),
            (-0.7453, 0.1127, 4e-5, 1_203),
            (-1.5, -0.4, 0.007, 5),
        ] {
            let points: Vec<(f64, f64)> = (0..19_200)
                .map(|at| {
                    (
                        left + f64::from(at % 160) * spacing,
                        top + f64::from(at / 160) * spacing,
                    )
                })
                .collect();
            for fractal in [MANDELBROT, Fractal::Julia { re, im }] {
                let mut counts = Vec::new();
                escapes(fractal, points.iter().copied(), steps, &mut counts);
                assert_eq!(counts.len(), points.len());
                assert!(counts.iter().any(Option::is_some) || steps == 5);
                for (at, count) in points.iter().zip(&counts) {
                    let plain = match fractal {
                        Fractal::Mandelbrot => [0.0, 0.0, at.0, at.1],
                        Fractal::Julia { .. } => [at.0, at.1, re, im],
                    };
                    assert_eq!(*count, super::follow(plain, 0, steps), "{fractal:?} {at:?}");
                }
            }
        }
    }

    #[test]
    fn the_count_is_smooth_across_a_step() {
        let counts: Vec<f32> = (0..2_000)
            .map(|i| escape(MANDELBROT, 0.5 + f64::from(i) * 1e-4, 0.3, 500).unwrap())
            .collect();
        for pair in counts.windows(2) {
            assert!((pair[0] - pair[1]).abs() < 0.05, "{pair:?}");
        }
    }

    fn block() -> Block {
        Block {
            fractal: MANDELBROT,
            steps: 300,
            palette: Palette::Dawn,
            left: -0.1,
            top: 0.1,
            spacing: 0.2 / 32.0,
            width: 32,
            height: 32,
        }
    }

    #[test]
    fn a_block_inside_is_filled_and_a_block_across_the_edge_is_not() {
        let go = AtomicBool::new(false);
        let mut rgba = Vec::new();
        assert!(block().draw(&go, &mut rgba));
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert!(rgba.chunks(4).all(|pixel| pixel[..3] == INSIDE));

        let across = Block {
            left: 0.2,
            ..block()
        };
        assert!(across.draw(&go, &mut rgba));
        assert_eq!(rgba.len(), 32 * 32 * 4);
        let inside = rgba.chunks(4).filter(|pixel| pixel[..3] == INSIDE).count();
        assert!(inside > 0 && inside < 32 * 32, "{inside}");
    }

    #[test]
    fn a_cancelled_block_stops() {
        let mut rgba = Vec::new();
        assert!(!block().draw(&AtomicBool::new(true), &mut rgba));
    }
}
