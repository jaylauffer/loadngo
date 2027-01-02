//! Places a person has saved for the tour, one to a line in a text file, in
//! the words of the command line:
//!
//! ```text
//! --at -0.7436439,0.1318259 --across 0.00001 --palette dawn --detail 1
//! --julia -0.8,0.156 --at 0,0 --across 2.5 --palette ember --detail 0
//! ```
//!
//! Saving adds a line and removing puts a `#` before one, so that nothing is
//! lost of a file edited by hand, and a place removed by mistake can be
//! brought back. A line that does not read is passed over.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use crate::fractal::Fractal;
use crate::palette::Palette;

/// Somewhere to look, whatever the window's size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    pub fractal: Fractal,
    pub re: f64,
    pub im: f64,
    /// The distance across the window.
    pub across: f64,
    pub palette: Palette,
    /// Doublings of the usual step limit.
    pub detail: i32,
}

impl Place {
    fn to_line(self) -> String {
        let julia = match self.fractal {
            Fractal::Mandelbrot => String::new(),
            Fractal::Julia { re, im } => format!("--julia {re},{im} "),
        };
        format!(
            "{julia}--at {},{} --across {:e} --palette {} --detail {}",
            self.re,
            self.im,
            self.across,
            self.palette.name().to_ascii_lowercase(),
            self.detail
        )
    }

    fn from_line(line: &str) -> Option<Self> {
        let number = |text: &str| text.parse::<f64>().ok().filter(|n| n.is_finite());
        let pair = |text: &str| {
            let (re, im) = text.split_once(',')?;
            Some((number(re)?, number(im)?))
        };
        let (mut fractal, mut at, mut across) = (Fractal::Mandelbrot, None, None);
        let (mut palette, mut detail) = (Palette::Dawn, 0);
        let mut words = line.split_whitespace();
        while let Some(word) = words.next() {
            let given = words.next()?;
            match word {
                "--julia" => {
                    let (re, im) = pair(given)?;
                    fractal = Fractal::Julia { re, im };
                }
                "--at" => at = Some(pair(given)?),
                "--across" => across = Some(number(given).filter(|across| *across > 0.0)?),
                "--palette" => palette = Palette::named(given)?,
                "--detail" => detail = given.parse().ok().filter(|n| (-2..=4).contains(n))?,
                _ => return None,
            }
        }
        let (re, im) = at?;
        Some(Self {
            fractal,
            re,
            im,
            across: across?,
            palette,
            detail,
        })
    }
}

/// The places in the file; none if there is no file yet.
pub fn read(path: &Path) -> io::Result<Vec<Place>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text.lines().filter_map(Place::from_line).collect()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// What a person did to the list.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Change {
    Add(Place),
    Remove(Place),
}

/// Writes a change down.
pub fn write(path: &Path, change: Change) -> io::Result<()> {
    match change {
        Change::Add(place) => add(path, place),
        Change::Remove(place) => remove(path, place),
    }
}

/// Puts a `#` before the place's line.
fn remove(path: &Path, place: Place) -> io::Result<()> {
    let text = fs::read_to_string(path)?;
    let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
    let Some(at) = lines
        .iter()
        .position(|line| Place::from_line(line) == Some(place))
    else {
        // Gone already, by hand or from another window.
        return Ok(());
    };
    lines.insert(at, "# ");
    loadngo_persistence::replace_atomically(path, lines.concat().as_bytes())
}

/// Adds a place at the end of the file.
fn add(path: &Path, place: Place) -> io::Result<()> {
    let unfinished = match fs::read(path) {
        Ok(bytes) => bytes.last().is_some_and(|last| *last != b'\n'),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    let start = if unfinished { "\n" } else { "" };
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(format!("{start}{}\n", place.to_line()).as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_come_back_exactly_and_nothing_else_in_the_file_is_lost() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("places.txt");
        assert_eq!(read(&path).unwrap(), []);
        let spiral = Place {
            fractal: Fractal::Mandelbrot,
            re: -0.743_643_887_037_151,
            im: 0.1 + 0.2,
            across: 1.234_567_890_123e-13,
            palette: Palette::Lagoon,
            detail: 3,
        };
        let dragon = Place {
            fractal: Fractal::Julia {
                re: -0.8,
                im: 0.156,
            },
            re: 0.0,
            im: -1e-300,
            across: 2.5,
            palette: Palette::Silver,
            detail: -2,
        };
        add(&path, spiral).unwrap();
        // Edited by hand: a remark, and no newline at the end.
        let by_hand = "# mine\n--at 1,2 --across 0\n--at 0.5,0.5 --across 0.25";
        let text = fs::read_to_string(&path).unwrap() + by_hand;
        fs::write(&path, &text).unwrap();
        add(&path, dragon).unwrap();
        let places = read(&path).unwrap();
        assert_eq!(places.len(), 3, "{places:?}");
        assert_eq!((places[0], places[2]), (spiral, dragon));
        assert_eq!((places[1].re, places[1].across), (0.5, 0.25));
        assert!(fs::read_to_string(&path).unwrap().starts_with(&text));

        // Removed: out of the list, still in the file, the rest untouched.
        let before = fs::read_to_string(&path).unwrap();
        write(&path, Change::Remove(spiral)).unwrap();
        write(&path, Change::Remove(spiral)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("# {before}"));
        assert_eq!(read(&path).unwrap(), places[1..]);
    }
}
