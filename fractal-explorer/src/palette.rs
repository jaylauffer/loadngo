//! Colours for escape counts: a few cyclic gradients, looked up in a table.

use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Palette {
    Dawn,
    Ember,
    Lagoon,
    Silver,
}

type Stop = (f32, [u8; 3]);

/// The colour of points that never escape.
pub const INSIDE: [u8; 3] = [6, 7, 12];

const SIZE: usize = 2048;

const DAWN: &[Stop] = &[
    (0.0, [5, 10, 70]),
    (0.16, [32, 107, 203]),
    (0.42, [237, 250, 255]),
    (0.64, [255, 170, 20]),
    (0.86, [70, 16, 38]),
];
const EMBER: &[Stop] = &[
    (0.0, [18, 6, 20]),
    (0.25, [134, 22, 44]),
    (0.5, [244, 112, 30]),
    (0.68, [255, 232, 160]),
    (0.85, [110, 50, 70]),
];
const LAGOON: &[Stop] = &[
    (0.0, [4, 22, 40]),
    (0.28, [10, 110, 130]),
    (0.5, [140, 226, 190]),
    (0.66, [250, 246, 214]),
    (0.84, [60, 84, 150]),
];
const SILVER: &[Stop] = &[(0.0, [16, 18, 24]), (0.5, [240, 242, 246])];

impl Palette {
    pub const ALL: [Self; 4] = [Self::Dawn, Self::Ember, Self::Lagoon, Self::Silver];

    pub fn name(self) -> &'static str {
        match self {
            Self::Dawn => "Dawn",
            Self::Ember => "Ember",
            Self::Lagoon => "Lagoon",
            Self::Silver => "Silver",
        }
    }

    pub fn named(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|palette| palette.name().eq_ignore_ascii_case(name))
    }

    pub fn next(self) -> Self {
        let at = Self::ALL.iter().position(|other| *other == self);
        Self::ALL[(at.unwrap_or(0) + 1) % Self::ALL.len()]
    }

    /// The colours to look escape counts up in.
    pub fn table(self) -> &'static Table {
        static TABLES: OnceLock<[Table; 4]> = OnceLock::new();
        let tables = TABLES.get_or_init(|| {
            [
                Table::new(DAWN),
                Table::new(EMBER),
                Table::new(LAGOON),
                Table::new(SILVER),
            ]
        });
        &tables[self as usize]
    }
}

pub struct Table(Vec<[u8; 3]>);

impl Table {
    fn new(stops: &[Stop]) -> Self {
        let colour = |at: f32| {
            let after = stops.iter().position(|stop| stop.0 > at);
            let (from, to, end) = match after {
                Some(index) => (stops[index - 1], stops[index], stops[index].0),
                // Past the last stop the gradient returns to the first.
                None => (stops[stops.len() - 1], stops[0], 1.0),
            };
            let t = (at - from.0) / (end - from.0);
            let t = t * t * (3.0 - 2.0 * t);
            std::array::from_fn(|channel| {
                let (a, b) = (f32::from(from.1[channel]), f32::from(to.1[channel]));
                (a + (b - a) * t).round() as u8
            })
        };
        Self((0..SIZE).map(|i| colour(i as f32 / SIZE as f32)).collect())
    }

    /// The colour for a smooth escape count: the gradient's start far from
    /// the set. The square root keeps bands from crowding together where
    /// counts run high, near it.
    pub fn colour(&self, count: f32) -> [u8; 3] {
        let turn = ((count.max(0.0) + 1.0).sqrt() - 1.0) * 0.11;
        self.0[(turn.fract() * SIZE as f32) as usize % SIZE]
    }
}

#[cfg(test)]
mod tests {
    use super::Palette;

    #[test]
    fn every_gradient_closes_on_itself_without_a_jump() {
        for palette in Palette::ALL {
            let table = &palette.table().0;
            for at in 0..table.len() {
                let (here, next) = (table[at], table[(at + 1) % table.len()]);
                for channel in 0..3 {
                    assert!(
                        here[channel].abs_diff(next[channel]) <= 4,
                        "{} at {at}",
                        palette.name()
                    );
                }
            }
        }
    }

    #[test]
    fn a_palette_is_found_by_its_name_and_the_cycle_visits_all() {
        let mut palette = Palette::Dawn;
        for _ in 0..Palette::ALL.len() {
            assert_eq!(
                Palette::named(&palette.name().to_lowercase()),
                Some(palette)
            );
            palette = palette.next();
        }
        assert_eq!(palette, Palette::Dawn);
    }
}
