//! `fractal_explorer`: the explorer's window, and a picture without one
//! (`--render`) for posters and checks.

// A window, not a console program: Windows opens no console beside it. The
// headless modes borrow the console they were started from (`console`).
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use fractal_explorer::fractal::{Block, Fractal};
use fractal_explorer::palette::Palette;

const HELP: &str = "\
fractal_explorer - look around the Mandelbrot set and its Julia sets

USAGE:
  fractal_explorer [PLACE]
  fractal_explorer --render PNG [--size WxH] [--steps N] [PLACE]

Without --render it opens the window:
  drag, arrow keys         move
  scroll, + and -          zoom (scrolling zooms where the pointer is)
  click the picture        open the Julia set of that point
  click the small picture  change between the Mandelbrot set and the Julia set
  Escape                   return from a Julia set; leave full screen
  Home                     show the whole set
  C                        next colours
  [ and ]                  halve or double the step limit
  F                        full screen
  S                        save this place: it joins the tour, and the next
                           tour starts there
  Delete                   take the saved place on screen out of the tour
  T                        the tour: one long zoom after another, full screen

On the tour:
  Right, Left              the next place, the one before
  Space                    pause
  S                        save where it is now
  Delete                   take this saved place out, and go on to the next
  click, scroll, Enter     stop there and explore
  Escape                   leave the tour

PLACE, where to look or start looking:
  --at RE,IM       optional. The middle of the picture. Default -0.65,0, or 0,0
                   with --julia.
  --across SPAN    optional. The distance from its left to its right edge.
                   Default: the whole set.
  --julia RE,IM    optional. Draw the Julia set of this constant instead of the
                   Mandelbrot set.
  --palette NAME   optional. Dawn, Ember, Lagoon or Silver. Default Dawn.

OPTIONS:
  --tour WHERE     optional. Open on the tour, in full screen (screen) or in
                   the window (window).
  --render PNG     optional. Write one picture to this file and open no window.
  --size WxH       optional, with --render. Pixels, up to 16384 a side.
                   Default 1920x1080.
  --steps N        optional, with --render. The step limit, up to 10000000.
                   Default 1000. The window picks its own.
  -h, --help       optional. Print this.

EXAMPLES:
  fractal_explorer --julia -0.8,0.156 --palette ember
  fractal_explorer --render spiral.png --at -0.7436439,0.1318259 --across 0.00001 --steps 4000
";

/// Whether the window opens on the tour, and how large.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tour {
    FullScreen,
    Window,
}

/// Where to look.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Place {
    tour: Option<Tour>,
    at: Option<(f64, f64)>,
    across: Option<f64>,
    fractal: Fractal,
    palette: Palette,
}

#[derive(Debug, Clone, PartialEq)]
struct Picture {
    out: PathBuf,
    size: (u32, u32),
    steps: u32,
    place: Place,
}

#[derive(Debug, Clone, PartialEq)]
enum Mode {
    Window(Place),
    Help,
    Render(Picture),
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse(&args) {
        Ok(Mode::Window(place)) => {
            window::open(place);
            ExitCode::SUCCESS
        }
        Ok(Mode::Help) => {
            say(HELP, false);
            ExitCode::SUCCESS
        }
        Ok(Mode::Render(picture)) => match render(&picture) {
            Ok(said) => {
                say(&said, false);
                ExitCode::SUCCESS
            }
            Err(error) => {
                say(&format!("fractal_explorer: {error}\n"), true);
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            say(&format!("fractal_explorer: {error}; see --help\n"), true);
            ExitCode::from(2)
        }
    }
}

fn parse(args: &[String]) -> Result<Mode, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(Mode::Help);
    }
    let mut place = Place {
        tour: None,
        at: None,
        across: None,
        fractal: Fractal::Mandelbrot,
        palette: Palette::Dawn,
    };
    let (mut out, mut pixels, mut steps) = (None, None, None);
    let mut rest = args.iter();
    while let Some(option) = rest.next() {
        let value = rest.next();
        let wrong = || match value {
            Some(value) => format!("{option} cannot be {value}"),
            None => format!("{option} needs a value"),
        };
        let given = value.map_or("", String::as_str);
        match option.as_str() {
            "--render" => out = Some(PathBuf::from(value.ok_or_else(wrong)?)),
            "--size" => pixels = Some(size(given).ok_or_else(wrong)?),
            "--steps" => {
                let limit = given.parse().ok().filter(|n| (1..=10_000_000).contains(n));
                steps = Some(limit.ok_or_else(wrong)?);
            }
            "--tour" => {
                place.tour = Some(match given {
                    "screen" => Tour::FullScreen,
                    "window" => Tour::Window,
                    _ => return Err(wrong()),
                });
            }
            "--at" => place.at = Some(point(given).ok_or_else(wrong)?),
            "--across" => {
                let span = given.parse().ok();
                let span = span.filter(|span| (1e-12..=100.0).contains(span));
                place.across = Some(span.ok_or_else(wrong)?);
            }
            "--julia" => {
                let (re, im) = point(given).ok_or_else(wrong)?;
                place.fractal = Fractal::Julia { re, im };
            }
            "--palette" => place.palette = Palette::named(given).ok_or_else(wrong)?,
            _ => return Err(format!("unknown argument {option}")),
        }
    }
    match out {
        Some(_) if place.tour.is_some() => Err("--tour does not go with --render".to_string()),
        Some(out) => Ok(Mode::Render(Picture {
            out,
            size: pixels.unwrap_or((1920, 1080)),
            steps: steps.unwrap_or(1000),
            place,
        })),
        None if pixels.is_some() || steps.is_some() => {
            Err("--size and --steps go with --render".to_string())
        }
        None => Ok(Mode::Window(place)),
    }
}

fn size(text: &str) -> Option<(u32, u32)> {
    let (width, height) = text.split_once('x')?;
    let side = |text: &str| text.parse().ok().filter(|n| (1..=16_384).contains(n));
    Some((side(width)?, side(height)?))
}

fn point(text: &str) -> Option<(f64, f64)> {
    let (re, im) = text.split_once(',')?;
    let part = |text: &str| text.trim().parse().ok().filter(|n: &f64| n.abs() <= 10.0);
    Some((part(re)?, part(im)?))
}

/// Draws the picture from four samples a pixel and writes it.
fn render(picture: &Picture) -> Result<String, String> {
    let started = std::time::Instant::now();
    let (width, height) = picture.size;
    let (middle, whole) = match picture.place.fractal {
        Fractal::Mandelbrot => ((-0.65, 0.0), (3.1, 2.6)),
        Fractal::Julia { .. } => ((0.0, 0.0), (3.5, 2.7)),
    };
    let (re, im) = picture.place.at.unwrap_or(middle);
    let (wide, high) = (f64::from(width), f64::from(height));
    let pixel = match picture.place.across {
        Some(across) => across / wide,
        None => f64::max(whole.0 / wide, whole.1 / high),
    };
    let go = AtomicBool::new(false);
    let mut fine = Vec::new();
    let mut image = image::RgbImage::new(width, height);
    for row in 0..height {
        let strip = Block {
            fractal: picture.place.fractal,
            steps: picture.steps,
            palette: picture.place.palette,
            left: re - wide * 0.5 * pixel,
            top: im + (high * 0.5 - f64::from(row)) * pixel,
            spacing: pixel * 0.5,
            width: width * 2,
            height: 2,
        };
        strip.draw(&go, &mut fine);
        let line = width as usize * 2 * 4;
        for column in 0..width {
            let at = column as usize * 8;
            let mean = |channel: usize| {
                let sum: u32 = [at, at + 4, line + at, line + at + 4]
                    .iter()
                    .map(|sample| u32::from(fine[sample + channel]))
                    .sum();
                ((sum + 2) / 4) as u8
            };
            image.put_pixel(column, row, image::Rgb([mean(0), mean(1), mean(2)]));
        }
    }
    image
        .save_with_format(&picture.out, image::ImageFormat::Png)
        .map_err(|error| format!("cannot write {}: {error}", picture.out.display()))?;
    Ok(format!(
        "{} {width}x{height} in {:.2} s\n",
        picture.out.display(),
        started.elapsed().as_secs_f64()
    ))
}

/// Prints to standard output, or standard error when `error`.
fn say(text: &str, error: bool) {
    use std::io::Write;
    let mut out = console(error);
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

#[cfg(not(windows))]
fn console(error: bool) -> Box<dyn std::io::Write> {
    if error {
        Box::new(std::io::stderr())
    } else {
        Box::new(std::io::stdout())
    }
}

/// A Windows GUI program starts with no console. Output redirected to a file
/// or pipe arrives as standard handles; otherwise this borrows the console
/// the program was started from, if any (as the Task app does).
#[cfg(windows)]
fn console(error: bool) -> Box<dyn std::io::Write> {
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;

    let inherited = if error {
        std::io::stderr().as_raw_handle()
    } else {
        std::io::stdout().as_raw_handle()
    };
    if !inherited.is_null() {
        return if error {
            Box::new(std::io::stderr())
        } else {
            Box::new(std::io::stdout())
        };
    }
    // SAFETY: AttachConsole takes a process id and touches no memory of
    // ours; failure (no parent console) leaves nothing to write to.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0 {
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
            return Box::new(file);
        }
    }
    Box::new(std::io::sink())
}

/// The window on `loadngo-host-desktop`. Pieces of the picture are computed
/// on the host's offload workers; each finished one comes back as a
/// completion on the host's proactor, which brings the frame that shows it
/// and hands out the next. With nothing left to compute, no frame is asked
/// for.
mod window {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use super::{Place, Tour};
    use fractal_explorer::explorer::{Budget, Done, Explorer, View};
    use fractal_explorer::fractal::Fractal;
    use fractal_explorer::places;
    use loadngo_host_core::{FrameDemand, WindowDescriptor};
    use loadngo_host_desktop::Offloaded;
    use loadngo_thermal::{
        platform_provider, GovernorConfig, ThermalGovernor, ThermalProvider, ThermalRecommendation,
    };

    const WIDTH: i32 = 1180;
    const HEIGHT: i32 = 800;

    /// The machine's heat, looked at now and then while there is work.
    struct Heat {
        provider: Box<dyn ThermalProvider>,
        governor: ThermalGovernor,
        looked: Option<Instant>,
    }

    impl Heat {
        const EVERY: Duration = Duration::from_secs(5);

        fn new() -> Self {
            Self {
                provider: platform_provider(),
                governor: ThermalGovernor::new(GovernorConfig::default()),
                looked: None,
            }
        }

        fn budget(&mut self) -> Budget {
            let now = Instant::now();
            if self
                .looked
                .is_none_or(|looked| now.duration_since(looked) >= Self::EVERY)
            {
                self.looked = Some(now);
                let seen = self.provider.observe();
                self.governor.observe(&seen, now);
            }
            match self.governor.snapshot().recommendation {
                ThermalRecommendation::Baseline => Budget::FULL,
                ThermalRecommendation::ReduceOptional => Budget {
                    tiles: 1,
                    fine: true,
                },
                ThermalRecommendation::MinimizeOptional => Budget {
                    tiles: 1,
                    fine: false,
                },
                ThermalRecommendation::PauseOptional => Budget {
                    tiles: 0,
                    fine: false,
                },
            }
        }
    }

    /// Brings the window's full screen and the explorer's wish for it
    /// together. The system takes a moment over the change, and a person can
    /// make it by other means, such as the window's own green button.
    #[derive(Default)]
    pub struct Screen {
        wish: bool,
        asked: Option<Instant>,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum Step {
        None,
        /// Ask the system for this.
        Ask(bool),
        /// Go by what the window is.
        Accept(bool),
    }

    impl Screen {
        /// Longer than any system's animation.
        pub const PATIENCE: Duration = Duration::from_secs(3);

        pub fn follow(&mut self, wanted: bool, is: bool, now: Instant) -> Step {
            let new_wish = wanted != self.wish;
            self.wish = wanted;
            if wanted == is {
                self.asked = None;
                return Step::None;
            }
            if new_wish {
                self.asked = Some(now);
                return Step::Ask(wanted);
            }
            if self
                .asked
                .is_some_and(|asked| now.duration_since(asked) < Self::PATIENCE)
            {
                return Step::None;
            }
            self.asked = None;
            self.wish = is;
            Step::Accept(is)
        }

        fn is_changing(&self) -> bool {
            self.asked.is_some()
        }
    }

    pub fn open(place: Place) {
        loadngo_host_desktop::launch(
            WindowDescriptor {
                title: "Fractal Explorer".to_string(),
                width: Some(WIDTH),
                height: Some(HEIGHT),
                high_dpi: true,
                linux_wm_class: Some("loadngo-fractal-explorer"),
            },
            None,
            run(place),
        );
    }

    /// Where saved places are kept, in the app's own folder.
    fn saved_places() -> Option<PathBuf> {
        loadngo_host_desktop::app_data_dir("loadngo-fractal-explorer")
            .inspect_err(|error| loadngo_host_desktop::log_error(format_args!("{error}")))
            .ok()
            .map(|folder| PathBuf::from(folder).join("places.txt"))
    }

    async fn run(place: Place) {
        let mut explorer = Explorer::new((WIDTH as f32, HEIGHT as f32));
        explorer.set_palette(place.palette);
        if let Fractal::Julia { re, im } = place.fractal {
            explorer.enter_julia((re, im));
        }
        if place.at.is_some() || place.across.is_some() {
            let whole = explorer.view();
            let (re, im) = place.at.unwrap_or((whole.re, whole.im));
            explorer.look_at(View {
                re,
                im,
                scale: place
                    .across
                    .map_or(whole.scale, |across| across / f64::from(WIDTH)),
            });
        }
        let saved = saved_places();
        if let Some(path) = &saved {
            match places::read(path) {
                Ok(places) => explorer.set_saved(places),
                Err(error) => loadngo_host_desktop::log_error(format_args!(
                    "cannot read {}: {error}",
                    path.display()
                )),
            }
        }
        if let Some(tour) = place.tour {
            explorer.start_tour(tour == Tour::FullScreen);
        }
        let mut heat = Heat::new();
        let mut running: Vec<Offloaded<Done>> = Vec::new();
        let mut writing: Option<Offloaded<std::io::Result<()>>> = None;
        let mut picture = Vec::new();
        let mut scene = Vec::new();
        let mut screen = Screen::default();
        let mut display_on = false;
        let mut before = Instant::now();

        loop {
            let frame = loadngo_host_desktop::capture_frame();
            let mut lost = false;
            running.retain_mut(|job| match job.try_take() {
                Some(Ok(done)) => {
                    explorer.apply(done);
                    false
                }
                Some(Err(failure)) => {
                    loadngo_host_desktop::log_error(format_args!("a piece failed: {failure}"));
                    lost = true;
                    false
                }
                None => true,
            });
            if lost {
                running.clear();
                explorer.restart_jobs();
            }

            if let Some(written) = writing.as_mut().and_then(Offloaded::try_take) {
                writing = None;
                let failure = match written {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(error.to_string()),
                    Err(failure) => Some(failure.to_string()),
                };
                if let Some(failure) = failure {
                    loadngo_host_desktop::log_error(format_args!(
                        "cannot write the saved places: {failure}"
                    ));
                    explorer.tell("The change could not be saved".to_string());
                }
            }

            explorer.frame(&frame.input, (frame.surface.width, frame.surface.height));
            let now = Instant::now();
            explorer.advance(now.duration_since(before).as_secs_f64(), frame.focused);
            before = now;
            let full = loadngo_host_desktop::is_fullscreen();
            match screen.follow(explorer.wants_full_screen(), full, now) {
                Step::None => {}
                Step::Ask(on) => loadngo_host_desktop::set_fullscreen(on),
                Step::Accept(on) => explorer.full_screen_changed(on),
            }
            if explorer.wants_display_on() != display_on {
                display_on = !display_on;
                loadngo_host_desktop::keep_display_on(display_on);
            }
            if explorer.take_hide_pointer() {
                loadngo_host_desktop::hide_pointer_until_moved();
            }

            // One job at a time, so that places are written in order.
            if writing.is_none() {
                let unwritten = explorer.take_unwritten();
                if !unwritten.is_empty() {
                    let path = saved.clone();
                    writing = Some(loadngo_host_desktop::offload(move || {
                        let path =
                            path.ok_or_else(|| std::io::Error::other("no folder to save in"))?;
                        unwritten
                            .into_iter()
                            .try_for_each(|change| places::write(&path, change))
                    }));
                }
            }

            let unfinished = !explorer.settled(Budget::FULL);
            let budget = if unfinished {
                heat.budget()
            } else {
                Budget::FULL
            };
            for job in explorer.take_jobs(budget) {
                running.push(loadngo_host_desktop::offload(move || job.perform()));
            }
            for (key, image) in explorer.take_uploads() {
                if let Err(error) =
                    loadngo_host_desktop::upload_texture_with_image_key(Some(&key), &image)
                {
                    loadngo_host_desktop::log_error(format_args!("cannot show a piece: {error}"));
                }
                explorer.recycle(image);
            }

            picture.clear();
            explorer.paint_picture(&mut picture);
            scene.clear();
            explorer.paint(budget != Budget::FULL, &mut scene);
            loadngo_host_desktop::clear(ui_core::Color::rgba(0x06, 0x07, 0x0c, 0xff));
            loadngo_host_desktop::render_ops(&picture, None);
            loadngo_host_desktop::render_widget_paint_ops(&scene);

            // Input and finished pieces bring the next frame. Only a moving
            // tour asks for frames; work held back for heat, and a window on
            // its way in or out of full screen, need a deadline to look again.
            let demand = match explorer.demand() {
                FrameDemand::Idle if screen.is_changing() => {
                    FrameDemand::idle_until(Duration::from_millis(100))
                }
                FrameDemand::Idle if unfinished && running.is_empty() => {
                    FrameDemand::idle_until(Heat::EVERY)
                }
                demand => demand,
            };
            loadngo_host_desktop::next_frame(demand).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse, render, Mode, Place};
    use fractal_explorer::fractal::Fractal;
    use fractal_explorer::palette::Palette;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn the_command_line_opens_the_window_or_draws_and_refuses_the_rest() {
        let whole = Place {
            tour: None,
            at: None,
            across: None,
            fractal: Fractal::Mandelbrot,
            palette: Palette::Dawn,
        };
        assert_eq!(parse(&[]), Ok(Mode::Window(whole)));
        let there = Place {
            at: Some((-0.7, 0.1)),
            ..whole
        };
        assert_eq!(parse(&args("--at -0.7,0.1")), Ok(Mode::Window(there)));
        assert_eq!(parse(&args("--render a.png --help")), Ok(Mode::Help));
        let line = "--size 30x20 --render a.png --at -0.7,0.1 --across 1e-5 \
                    --julia -0.8,0.156 --steps 50 --palette ember";
        let touring = Place {
            tour: Some(super::Tour::Window),
            ..whole
        };
        assert_eq!(parse(&args("--tour window")), Ok(Mode::Window(touring)));
        let Ok(Mode::Render(picture)) = parse(&args(line)) else {
            panic!("refused");
        };
        assert_eq!(picture.size, (30, 20));
        assert_eq!(picture.place.at, Some((-0.7, 0.1)));
        assert_eq!(picture.place.across, Some(1e-5));
        assert_eq!(
            picture.place.fractal,
            Fractal::Julia {
                re: -0.8,
                im: 0.156
            }
        );
        assert_eq!((picture.steps, picture.place.palette), (50, Palette::Ember));
        for bad in [
            "--render",
            "--size 30x20",
            "--render a.png --size 0x20",
            "--render a.png --at 1",
            "--render a.png --at nan,0",
            "--render a.png --across -1",
            "--render a.png --steps 0",
            "--render a.png --palette mud",
            "--tour",
            "--tour moon",
            "--tour screen --render a.png",
            "a.png",
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_window_follows_the_wish_and_the_wish_follows_the_person() {
        use super::window::{Screen, Step};
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let after = |seconds: f32| start + Duration::from_secs_f32(seconds);
        let mut screen = Screen::default();
        assert_eq!(screen.follow(false, false, start), Step::None);
        // Asked for once, then left to the system's animation.
        assert_eq!(screen.follow(true, false, start), Step::Ask(true));
        assert_eq!(screen.follow(true, false, after(0.5)), Step::None);
        assert_eq!(screen.follow(true, true, after(0.8)), Step::None);
        // The person leaves with the window's own button, long after.
        assert_eq!(screen.follow(true, false, after(0.9)), Step::Accept(false));
        assert_eq!(screen.follow(false, false, after(1.0)), Step::None);
        // A system that refuses is believed after a while.
        assert_eq!(screen.follow(true, false, after(2.0)), Step::Ask(true));
        let late = after(2.0) + Screen::PATIENCE;
        assert_eq!(screen.follow(true, false, late), Step::Accept(false));
    }

    #[test]
    fn a_rendered_picture_is_the_size_asked_for_and_symmetric() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("set.png");
        let mut line = args("--size 60x40 --steps 200 --render");
        line.push(file.display().to_string());
        let Ok(Mode::Render(picture)) = parse(&line) else {
            panic!("refused");
        };
        render(&picture).unwrap();
        let image = image::open(&file).unwrap().to_rgb8();
        assert_eq!(image.dimensions(), (60, 40));
        for (x, y, pixel) in image.enumerate_pixels() {
            let mirrored = image.get_pixel(x, 39 - y);
            for channel in 0..3 {
                assert!(pixel[channel].abs_diff(mirrored[channel]) <= 1, "{x} {y}");
            }
        }
    }
}
