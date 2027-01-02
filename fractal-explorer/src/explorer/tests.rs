use super::*;
use loadngo_host_core::HostKeyEvent;
use loadngo_renderer::software::{RgbaCanvas, RgbaImage};
use loadngo_renderer::{Renderer, RendererConfig};
use ui_core::Modifiers;

const SIZE: (f32, f32) = (900.0, 640.0);
const PAUSED: Budget = Budget {
    tiles: 0,
    fine: false,
};

/// The explorer with a host that computes at once and keeps the pictures.
struct Bench {
    explorer: Explorer,
    pictures: HashMap<String, DecodedImage>,
    input: InputSnapshot,
}

impl Bench {
    fn new() -> Self {
        let mut bench = Self {
            explorer: Explorer::new(SIZE),
            pictures: HashMap::new(),
            input: InputSnapshot {
                mouse_x: -1.0,
                mouse_y: -1.0,
                ..InputSnapshot::default()
            },
        };
        bench.frame();
        bench
    }

    /// One frame with `input`, then the next one's input is quiet.
    fn frame(&mut self) {
        self.explorer.frame(&self.input, SIZE);
        self.explorer.advance(1.0 / 60.0, true);
        self.input = InputSnapshot {
            mouse_x: self.input.mouse_x,
            mouse_y: self.input.mouse_y,
            mouse_down: self.input.mouse_down,
            ..InputSnapshot::default()
        };
    }

    fn finish(&mut self, done: Done) {
        self.explorer.apply(done);
        for (key, image) in self.explorer.take_uploads() {
            image.validate_rgba8().unwrap();
            self.pictures.insert(key, image);
        }
    }

    fn settle(&mut self) {
        loop {
            let jobs = self.explorer.take_jobs(Budget::FULL);
            if jobs.is_empty() {
                break;
            }
            for job in jobs {
                self.finish(job.perform());
            }
            self.frame();
        }
        assert!(self.explorer.settled(Budget::FULL));
    }

    fn point_at(&mut self, x: f32, y: f32) {
        (self.input.mouse_x, self.input.mouse_y) = (x, y);
    }

    fn click(&mut self, x: f32, y: f32) {
        self.point_at(x, y);
        self.input.mouse_pressed = true;
        self.input.mouse_down = true;
        self.frame();
        self.input.mouse_released = true;
        self.input.mouse_down = false;
        self.frame();
    }

    fn press(&mut self, key: HostKey) {
        self.input.key_events.push(HostKeyEvent {
            key,
            modifiers: Modifiers::default(),
        });
        self.frame();
    }

    /// Lets `seconds` of a tour pass, a frame at a time, on a machine that
    /// finishes `jobs` jobs a frame.
    fn tour_for(&mut self, seconds: f64, jobs: usize) {
        for _ in 0..(seconds * 60.0) as usize {
            self.frame();
            let budget = Budget {
                tiles: jobs,
                fine: true,
            };
            for job in self.explorer.take_jobs(budget) {
                let done = job.perform();
                self.finish(done);
            }
        }
    }

    fn type_text(&mut self, text: &str) {
        self.input.typed_text = text.to_string();
        self.frame();
    }

    fn screen(&self) -> Vec<u8> {
        let mut picture = Vec::new();
        self.explorer.paint_picture(&mut picture);
        let mut scene = Vec::new();
        self.explorer.paint(false, &mut scene);
        let (width, height) = (SIZE.0 as usize, SIZE.1 as usize);
        let mut pixels = vec![0u8; width * height * 4];
        let mut canvas = RgbaCanvas::new(&mut pixels, width, height);
        let renderer = Renderer::new(RendererConfig::default());
        let mut commands = renderer.encode_render_ops(&picture);
        commands.extend(renderer.encode_paint_ops(&scene));
        for command in commands {
            canvas.draw_command(
                &command,
                |key| self.pictures.get(key).map(RgbaImage::from),
                |_, _| {},
            );
        }
        pixels
    }
}

fn is_inside(screen: &[u8], x: f32, y: f32) -> bool {
    let at = (y as usize * SIZE.0 as usize + x as usize) * 4;
    screen[at..at + 3] == crate::palette::INSIDE
}

#[test]
fn a_settled_window_shows_the_set_where_the_set_is() {
    let mut bench = Bench::new();
    bench.settle();
    let screen = bench.screen();
    let mut compared = 0;
    for y in (4..590).step_by(7) {
        for x in (4..896).step_by(7) {
            let at = Point {
                x: x as f32,
                y: y as f32,
            };
            if bench.explorer.over_inset(at) {
                continue;
            }
            // Only where the answer is the same all around the pixel.
            let around = [-3.0, 0.0, 4.0].map(|off| {
                [-3.0, 0.0, 4.0].map(|down| {
                    let (re, im) = bench.explorer.point_under(Point {
                        x: at.x + off,
                        y: at.y + down,
                    });
                    let mut counts = Vec::new();
                    crate::fractal::escapes(Fractal::Mandelbrot, [(re, im)], 384, &mut counts);
                    counts[0].is_none()
                })
            });
            let inside = around[1][1];
            if around.iter().flatten().all(|other| *other == inside) {
                assert_eq!(is_inside(&screen, at.x, at.y), inside, "{at:?}");
                compared += 1;
            }
        }
    }
    assert!(compared > 5_000, "{compared}");
}

#[test]
fn no_more_is_in_flight_than_the_budget_and_coarse_comes_before_fine() {
    let mut bench = Bench::new();
    let first = bench.explorer.take_jobs(Budget::FULL);
    assert!(
        matches!(first[0].piece, Piece::Preview { .. }),
        "the preview leads"
    );
    assert!(first
        .iter()
        .all(|job| !matches!(job.piece, Piece::Tile { .. })));
    for job in first {
        bench.finish(job.perform());
    }
    let mut seen_fine = false;
    let mut waiting: Vec<Job> = Vec::new();
    loop {
        waiting.extend(bench.explorer.take_jobs(Budget::FULL));
        if waiting.is_empty() {
            break;
        }
        assert!(waiting.len() <= Budget::FULL.tiles + 2);
        let job = waiting.remove(0);
        if let Piece::Tile { density, .. } = job.piece {
            assert!(density == 2 || !seen_fine, "a coarse tile after a fine one");
            seen_fine |= density == 2;
        }
        bench.finish(job.perform());
        bench.frame();
    }
    assert!(seen_fine);
}

#[test]
fn moving_sideways_keeps_finished_tiles_and_computes_only_the_new_edge() {
    let mut bench = Bench::new();
    bench.settle();
    let all = bench.explorer.layer.tiles.len();
    bench.input.key_events.push(HostKeyEvent {
        key: HostKey::Right,
        modifiers: Modifiers::default(),
    });
    bench.frame();
    let mut tiles = std::collections::HashSet::new();
    loop {
        let jobs = bench.explorer.take_jobs(Budget::FULL);
        if jobs.is_empty() {
            break;
        }
        for job in jobs {
            if let Piece::Tile { at, .. } = job.piece {
                tiles.insert(at);
            }
            bench.finish(job.perform());
        }
    }
    assert!(!tiles.is_empty() && tiles.len() * 3 < all, "{tiles:?}");
}

#[test]
fn a_zoom_keeps_what_is_under_the_pointer_and_cancels_the_old_tiles() {
    let mut bench = Bench::new();
    for job in bench.explorer.take_jobs(Budget::FULL) {
        bench.finish(job.perform());
    }
    let (old, others): (Vec<Job>, Vec<Job>) = bench
        .explorer
        .take_jobs(Budget::FULL)
        .into_iter()
        .partition(|job| matches!(job.piece, Piece::Tile { .. }));
    assert_eq!(old.len(), Budget::FULL.tiles);
    for job in others {
        bench.finish(job.perform());
    }

    bench.point_at(300.0, 200.0);
    let under = bench.explorer.point_under(Point { x: 300.0, y: 200.0 });
    let scale = bench.explorer.view().scale;
    bench.input.mouse_wheel_y = 120.0;
    bench.input.mouse_wheel_precise = true;
    bench.frame();
    assert!((bench.explorer.view().scale * 2.0 / scale - 1.0).abs() < 1e-9);
    let now = bench.explorer.point_under(Point { x: 300.0, y: 200.0 });
    assert!((now.0 - under.0).abs() < 1e-9 && (now.1 - under.1).abs() < 1e-9);

    for job in old {
        let done = job.perform();
        assert!(!done.finished);
        bench.finish(done);
    }
    assert!(bench.explorer.layer.tiles.is_empty());
    bench.settle();
}

#[test]
fn the_old_picture_stays_until_the_new_one_covers_it() {
    let mut bench = Bench::new();
    bench.settle();
    bench.type_text("+");
    assert!(bench.explorer.beneath.is_some());
    bench.type_text("+");
    let beneath = bench.explorer.beneath.as_ref().unwrap();
    assert_eq!(
        beneath.id, 0,
        "an unfinished layer does not replace a finished one"
    );
    assert!(!beneath.tiles.is_empty());
    bench.settle();
    assert!(bench.explorer.beneath.is_none());
}

#[test]
fn a_click_opens_that_points_julia_set_and_the_inset_leads_back() {
    let mut bench = Bench::new();
    bench.type_text("+");
    bench.settle();
    let before = (bench.screen(), bench.explorer.view());

    let c = bench.explorer.point_under(Point { x: 200.0, y: 150.0 });
    bench.click(200.0, 150.0);
    let julia = Fractal::Julia { re: c.0, im: c.1 };
    assert_eq!(bench.explorer.fractal(), julia);
    assert_eq!(bench.explorer.view().re, 0.0);
    // Nothing of the Julia set is ready: the old picture has not moved.
    let held = bench.screen();
    let bar = (SIZE.1 - BAR) as usize * SIZE.0 as usize * 4;
    let changed = (0..bar / 4)
        .filter(|at| {
            let point = Point {
                x: (at % SIZE.0 as usize) as f32,
                y: (at / SIZE.0 as usize) as f32,
            };
            !bench.explorer.over_inset(point)
                && held[at * 4..at * 4 + 4] != before.0[at * 4..at * 4 + 4]
        })
        .count();
    assert_eq!(changed, 0);

    bench.settle();
    assert!(bench.explorer.held.is_none() && bench.explorer.beneath.is_none());
    let inset = bench.explorer.inset_rect().unwrap();
    bench.click(inset.x + 20.0, inset.y + 20.0);
    assert_eq!(bench.explorer.fractal(), Fractal::Mandelbrot);
    assert_eq!(bench.explorer.view(), before.1);
    bench.settle();
}

#[test]
fn a_drag_moves_the_picture_and_is_not_a_click() {
    let mut bench = Bench::new();
    bench.point_at(400.0, 300.0);
    let under = bench.explorer.point_under(Point { x: 400.0, y: 300.0 });
    bench.input.mouse_pressed = true;
    bench.input.mouse_down = true;
    bench.frame();
    for step in 1..=10 {
        bench.point_at(400.0 - step as f32 * 9.0, 300.0 + step as f32 * 5.0);
        bench.frame();
    }
    bench.input.mouse_released = true;
    bench.input.mouse_down = false;
    bench.frame();
    assert_eq!(bench.explorer.fractal(), Fractal::Mandelbrot);
    let now = bench.explorer.point_under(Point { x: 310.0, y: 350.0 });
    assert!((now.0 - under.0).abs() < 1e-9 && (now.1 - under.1).abs() < 1e-9);
}

#[test]
fn a_press_and_release_in_one_frame_is_a_click() {
    let mut bench = Bench::new();
    bench.point_at(200.0, 150.0);
    bench.input.mouse_pressed = true;
    bench.input.mouse_released = true;
    bench.frame();
    assert_ne!(bench.explorer.fractal(), Fractal::Mandelbrot);
}

#[test]
fn pictures_are_kept_under_a_bounded_set_of_keys() {
    let mut bench = Bench::new();
    bench.settle();
    for _ in 0..6 {
        bench.type_text("+");
        bench.settle();
        bench.input.key_events.push(HostKeyEvent {
            key: HostKey::Down,
            modifiers: Modifiers::default(),
        });
        bench.frame();
        bench.settle();
    }
    // Two layers of an 8 by 5 view, and the ring kept around each.
    assert!(bench.pictures.len() < 180, "{}", bench.pictures.len());
    assert!(bench.explorer.spare.len() <= Budget::FULL.tiles + 2);
}

#[test]
fn zooming_stops_where_double_precision_runs_out_and_still_settles() {
    let mut bench = Bench::new();
    bench.explorer.look_at(View {
        re: -0.743_643_887_037_151,
        im: 0.131_825_904_205_33,
        scale: 1e-13,
    });
    bench.type_text("++++++++");
    assert_eq!(bench.explorer.view().scale, DEEPEST);
    assert!(bench.explorer.place().ends_with("trillion\u{d7} (deepest)"));
    bench.type_text("[[");
    bench.settle();
}

#[test]
fn a_hot_machine_gets_the_preview_and_no_tiles() {
    let mut bench = Bench::new();
    loop {
        let jobs = bench.explorer.take_jobs(PAUSED);
        if jobs.is_empty() {
            break;
        }
        for job in jobs {
            assert!(!matches!(job.piece, Piece::Tile { .. }));
            bench.finish(job.perform());
        }
    }
    assert!(bench.explorer.settled(PAUSED));
    assert!(!bench.explorer.settled(Budget::FULL));
    assert!(bench.explorer.preview.is_some());
}

#[test]
fn the_buttons_do_what_they_say() {
    let mut bench = Bench::new();
    let (buttons, _) = bench.explorer.buttons();
    let middle = |rect: Rect| (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
    let steps = bench.explorer.steps();
    let whole = bench.explorer.view();
    bench.type_text("+");
    for (action, rect) in buttons {
        let (x, y) = middle(rect);
        bench.click(x, y);
        match action {
            Action::Home => assert_eq!(bench.explorer.view(), whole),
            Action::Palette => assert_eq!(bench.explorer.palette, Palette::Ember),
            Action::LessDetail => assert_eq!(bench.explorer.steps() * 2, steps),
            Action::MoreDetail => assert_eq!(bench.explorer.steps(), steps),
            Action::Tour => {
                assert!(bench.explorer.is_touring() && bench.explorer.wants_full_screen());
                bench.press(HostKey::Escape);
                assert!(!bench.explorer.is_touring() && !bench.explorer.wants_full_screen());
            }
            Action::FullScreen => assert!(bench.explorer.wants_full_screen()),
            other => panic!("{other:?} is for the tour"),
        }
    }
    assert_eq!(bench.explorer.fractal(), Fractal::Mandelbrot);
}

#[test]
fn numbers_read_as_people_write_them() {
    assert_eq!(grouped(384), "384");
    assert_eq!(grouped(12_288), "12,288");
    assert_eq!(magnification(1.0), "1.0\u{d7}");
    assert_eq!(magnification(4_096.0), "4,096\u{d7}");
    assert_eq!(magnification(2.5e6), "2.5 million\u{d7}");
    assert_eq!(complex(-0.75, -0.1, 2), "\u{2212}0.75 \u{2212} 0.10i");
}

/// Where the tour's camera is, and the layers it shows.
fn on_tour(bench: &Bench) -> (View, Vec<(&Layer, f32)>) {
    let mut pictures = bench.explorer.tour.as_ref().unwrap().pictures();
    pictures.pop().expect("a picture on the tour")
}

#[test]
fn a_tour_opens_zooms_without_a_jump_and_explores_from_where_it_is() {
    let mut bench = Bench::new();
    bench.settle();
    let before = bench.explorer.view();
    bench.type_text("t");
    assert!(bench.explorer.is_touring() && bench.explorer.wants_full_screen());
    bench.tour_for(4.0, 8);

    // The camera only goes deeper, and never by more than its pace allows.
    let mut depth = on_tour(&bench).0.scale;
    let start = depth;
    for _ in 0..240 {
        bench.tour_for(1.0 / 60.0, 8);
        let (view, layers) = on_tour(&bench);
        assert!(!layers.is_empty() && layers[0].0.covers_view);
        let doublings = (depth / view.scale).log2();
        assert!((0.0..0.4 / 60.0 + 1e-6).contains(&doublings), "{doublings}");
        depth = view.scale;
    }
    assert!(start / depth > 2.0, "{}", start / depth);

    // A press takes over there: the same picture, in the explorer's hands.
    bench.point_at(300.0, 200.0);
    bench.frame();
    let touring = bench.screen();
    bench.input.mouse_pressed = true;
    bench.input.mouse_down = true;
    bench.frame();
    assert!(!bench.explorer.is_touring());
    assert!(bench.explorer.wants_full_screen(), "the screen stays full");
    assert_eq!(bench.explorer.fractal(), Fractal::Mandelbrot);
    assert_ne!(bench.explorer.view(), before);
    let exploring = bench.screen();
    let (mut same, mut all) = (0, 0);
    for y in (10..380).step_by(3) {
        for x in (10..890).step_by(3) {
            let at = (y * SIZE.0 as usize + x) * 4;
            let near = (0..3).all(|c| touring[at + c].abs_diff(exploring[at + c]) < 60);
            same += usize::from(near);
            all += 1;
        }
    }
    assert!(same * 10 > all * 9, "{same} of {all}");
    bench.input.mouse_released = true;
    bench.input.mouse_down = false;
    bench.frame();
    assert_eq!(
        bench.explorer.fractal(),
        Fractal::Mandelbrot,
        "taking hold is not a click"
    );
}

#[test]
fn a_slow_machine_slows_the_camera_and_never_shows_a_hole() {
    let mut bench = Bench::new();
    bench.explorer.start_tour(false);
    assert!(!bench.explorer.wants_full_screen());
    bench.tour_for(3.0, 0);
    assert!(!bench.explorer.tour.as_ref().unwrap().shows_picture());
    // Nothing moves while it waits, so nothing asks for frames but the bar.
    assert_ne!(
        bench.explorer.demand(),
        FrameDemand::after(Duration::from_millis(16))
    );
    bench.tour_for(4.0, 4);
    assert!(bench.explorer.tour.as_ref().unwrap().shows_picture());
    bench.tour_for(12.0, 0);
    let (view, layers) = on_tour(&bench);
    assert!(layers[0].0.covers_view);
    let stuck = view.scale;
    bench.tour_for(1.0, 0);
    let (view, _) = on_tour(&bench);
    assert!((stuck / view.scale).log2() < 0.01);
}

#[test]
fn a_tour_moves_on_pauses_and_gives_the_old_view_back() {
    let mut bench = Bench::new();
    bench.type_text("+");
    bench.settle();
    let (before, picture) = (bench.explorer.view(), bench.screen());
    bench.explorer.start_tour(false);
    bench.tour_for(3.0, 8);
    let name = |bench: &Bench| bench.explorer.tour.as_ref().unwrap().place();
    assert!(name(&bench).starts_with("A smaller self"));
    bench.press(HostKey::Right);
    bench.tour_for(3.0, 8);
    assert!(
        name(&bench).starts_with("Julia's dragon"),
        "{}",
        name(&bench)
    );
    bench.press(HostKey::Left);
    bench.press(HostKey::Left);
    bench.tour_for(3.0, 8);
    assert!(
        name(&bench).starts_with("Seahorse galaxies"),
        "{}",
        name(&bench)
    );

    bench.press(HostKey::Space);
    let (at, _) = on_tour(&bench);
    bench.tour_for(1.0, 8);
    assert_eq!(on_tour(&bench).0, at);
    assert_eq!(bench.explorer.demand(), FrameDemand::idle());

    bench.press(HostKey::Escape);
    assert!(!bench.explorer.is_touring());
    assert_eq!(bench.explorer.view(), before);
    bench.settle();
    assert!(bench.screen() == picture, "the same picture as before");
}

#[test]
fn a_tour_goes_on_by_itself_and_hides_the_pointer() {
    let mut bench = Bench::new();
    bench.explorer.start_tour(false);
    let mut hidden = false;
    let mut names = std::collections::HashSet::new();
    for _ in 0..60 {
        bench.tour_for(1.0, 8);
        hidden |= bench.explorer.take_hide_pointer();
        let place = bench.explorer.tour.as_ref().unwrap().place();
        names.insert(place.split("   ").next().unwrap().to_string());
        if names.len() > 1 {
            break;
        }
    }
    assert!(hidden);
    assert!(names.contains("A smaller self") && names.contains("Julia's dragon"));
    // Storage passes from zoom to zoom.
    assert!(
        bench.pictures.len() < 5 * 8 * 6 + 2,
        "{}",
        bench.pictures.len()
    );
}

#[test]
fn every_stop_of_the_tour_ends_on_something_to_see() {
    for stop in tour::route() {
        let (width, height) = (160, 90);
        let scale = stop.across / f64::from(SIZE.0);
        let spacing = stop.across / f64::from(width);
        assert!(scale > DEEPEST, "{}", stop.name);
        let block = Block {
            fractal: stop.fractal,
            steps: steps_for(scale, stop.detail),
            palette: stop.palette,
            left: stop.re - spacing * f64::from(width) / 2.0,
            top: stop.im + spacing * f64::from(height) / 2.0,
            spacing,
            width,
            height,
        };
        let mut pixels = Vec::new();
        assert!(block.draw(&AtomicBool::new(false), &mut pixels));
        let inside = crate::palette::INSIDE;
        let (pixels, _) = pixels.as_chunks::<4>();
        let black = pixels.iter().filter(|p| p[..3] == inside[..3]).count();
        let colours: std::collections::HashSet<_> = pixels.iter().collect();
        assert!(black * 3 < pixels.len(), "{} is mostly black", stop.name);
        assert!(colours.len() > 100, "{} has nothing in it", stop.name);
    }
}

#[test]
fn the_display_stays_on_only_while_a_tour_plays() {
    let mut bench = Bench::new();
    bench.settle();
    assert!(!bench.explorer.wants_display_on());
    bench.explorer.start_tour(false);
    // Through the zoom, the stay at its end and the change of place.
    for _ in 0..30 {
        bench.tour_for(1.0, 8);
        assert!(bench.explorer.wants_display_on());
    }
    bench.press(HostKey::Space);
    assert!(!bench.explorer.wants_display_on(), "paused");
    bench.press(HostKey::Space);
    assert!(bench.explorer.wants_display_on());
    bench.explorer.advance(0.1, false);
    assert!(!bench.explorer.wants_display_on(), "behind another window");
    bench.frame();
    assert!(bench.explorer.wants_display_on());
    bench.press(HostKey::Escape);
    assert!(!bench.explorer.wants_display_on());
}

#[test]
fn places_dissolve_into_each_other_and_never_go_dark() {
    let mut bench = Bench::new();
    bench.settle();
    let light = |bench: &Bench| {
        let screen = bench.screen();
        let (pixels, _) = screen.as_chunks::<4>();
        let sum: u64 = pixels.iter().step_by(7).map(|p| u64::from(p[1])).sum();
        sum as f64
    };
    // Into the tour from the explorer's picture, then from place to place.
    for stop in 0..3 {
        let before = light(&bench);
        let mut seen = Vec::new();
        if stop == 0 {
            bench.explorer.start_tour(false);
        } else {
            bench.press(HostKey::Right);
        }
        for _ in 0..25 {
            bench.tour_for(0.1, 8);
            seen.push(light(&bench));
        }
        let after = *seen.last().unwrap();
        let least = seen.iter().copied().fold(f64::INFINITY, f64::min);
        assert!(least > before.min(after) * 0.85, "{before} {seen:?}");
        assert!(bench.explorer.tour.as_ref().unwrap().shows_picture());
    }
}

#[test]
fn a_place_asked_for_waits_for_its_picture() {
    let mut bench = Bench::new();
    bench.explorer.start_tour(false);
    bench.tour_for(3.0, 8);
    bench.press(HostKey::Right);
    // Nothing gets computed: the picture there is stays.
    bench.tour_for(3.0, 0);
    let pictures = bench.explorer.tour.as_ref().unwrap().pictures();
    assert_eq!(pictures.len(), 1);
    assert!(pictures[0].1[0].0.covers_view && pictures[0].1[0].1 == 1.0);
    bench.tour_for(1.0, 8);
    let pictures = bench.explorer.tour.as_ref().unwrap().pictures();
    assert_eq!(pictures.len(), 2, "one dissolving into the other");
}

/// The places added since the last look; nothing may have been removed.
fn added(bench: &mut Bench) -> Vec<Place> {
    let changes = bench.explorer.take_unwritten().into_iter();
    changes
        .map(|change| match change {
            Change::Add(place) => place,
            Change::Remove(place) => panic!("{place:?} removed"),
        })
        .collect()
}

/// Every word painted now.
fn words(bench: &Bench) -> Vec<String> {
    let mut scene = Vec::new();
    bench.explorer.paint(false, &mut scene);
    scene
        .into_iter()
        .filter_map(|op| match op {
            PaintOp::Text { text, .. } => Some(text.to_string()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_saved_place_joins_the_tour_and_the_next_tour_starts_there() {
    let mut bench = Bench::new();
    bench.type_text("cc++++");
    bench.settle();
    let here = bench.explorer.view();
    bench.type_text("s");
    let written = added(&mut bench);
    assert_eq!(written.len(), 1);
    assert_eq!((written[0].re, written[0].im), (here.re, here.im));
    assert_eq!(written[0].palette, Palette::Lagoon);

    // The bar says so, asks for the frame that takes it away, and it goes.
    let said = "Added to the tour as Place 1".to_string();
    assert!(words(&bench).contains(&said));
    assert!(matches!(bench.explorer.demand(), FrameDemand::IdleUntil(_)));
    bench.explorer.advance(NOTICE_STAYS, true);
    assert!(!words(&bench).contains(&said));
    assert_eq!(bench.explorer.demand(), FrameDemand::idle());

    // The same place again is not a second one.
    bench.type_text("s");
    assert!(bench.explorer.take_unwritten().is_empty());
    assert!(words(&bench).contains(&"Already in the tour as Place 1".to_string()));

    // The tour goes there first, and to exactly there.
    bench.type_text("t");
    bench.tour_for(3.0, 8);
    while !bench.explorer.tour.as_ref().unwrap().has_arrived() {
        bench.tour_for(0.5, 8);
    }
    let (view, _) = on_tour(&bench);
    assert_eq!((view.re, view.im), (here.re, here.im));
    assert!((view.scale / here.scale - 1.0).abs() < 0.02, "{view:?}");
    bench.press(HostKey::Right);
    bench.tour_for(3.0, 8);
    let place = bench.explorer.tour.as_ref().unwrap().place();
    assert!(place.starts_with("A smaller self"), "{place}");
}

#[test]
fn a_place_on_the_way_can_be_saved_from_the_tour() {
    let mut bench = Bench::new();
    bench.explorer.start_tour(false);
    bench.type_text("s");
    assert!(
        bench.explorer.take_unwritten().is_empty(),
        "nothing to see yet"
    );
    bench.tour_for(8.0, 8);
    bench.press(HostKey::Right);
    bench.tour_for(8.0, 8);
    let (view, _) = on_tour(&bench);
    bench.type_text("s");
    let written = added(&mut bench);
    assert!(matches!(written[0].fractal, Fractal::Julia { .. }));
    assert!((written[0].across / f64::from(SIZE.0) / view.scale - 1.0).abs() < 0.02);
    assert!(words(&bench).contains(&"Added to the tour as Place 1".to_string()));
    assert!(bench.explorer.is_touring(), "the tour goes on");

    // It is the last stop of this tour: the one before the first.
    bench.press(HostKey::Left);
    bench.tour_for(3.0, 8);
    bench.press(HostKey::Left);
    bench.tour_for(3.0, 8);
    let place = bench.explorer.tour.as_ref().unwrap().place();
    assert!(place.starts_with("Place 1"), "{place}");
}

#[test]
fn places_saved_before_come_first() {
    let mut bench = Bench::new();
    let place = Place {
        fractal: Fractal::Mandelbrot,
        re: -0.75,
        im: 0.1,
        // Deeper than a window this size can show.
        across: 1e-14,
        palette: Palette::Silver,
        detail: 0,
    };
    bench
        .explorer
        .set_saved(vec![place, Place { re: -0.5, ..place }]);
    bench.explorer.start_tour(false);
    bench.tour_for(3.0, 8);
    let on = |bench: &Bench| bench.explorer.tour.as_ref().unwrap().place();
    assert!(on(&bench).starts_with("Place 1"));
    bench.press(HostKey::Right);
    bench.press(HostKey::Right);
    bench.tour_for(3.0, 8);
    assert!(on(&bench).starts_with("A smaller self"), "{}", on(&bench));
}

/// Three places that differ in where they are.
fn three_places() -> [Place; 3] {
    [-0.75, -0.5, -0.25].map(|re| Place {
        fractal: Fractal::Mandelbrot,
        re,
        im: 0.1,
        across: 1.5,
        palette: Palette::Silver,
        detail: 0,
    })
}

#[test]
fn a_saved_place_is_taken_out_on_the_tour_and_the_tour_goes_on() {
    let on = |bench: &Bench| bench.explorer.tour.as_ref().unwrap().place();
    let mut bench = Bench::new();
    let [first, second, third] = three_places();
    bench.explorer.set_saved(vec![first, second, third]);
    bench.explorer.start_tour(false);
    bench.press(HostKey::Delete);
    assert!(
        bench.explorer.take_unwritten().is_empty(),
        "nothing on screen"
    );
    bench.tour_for(3.0, 8);
    bench.press(HostKey::Right);
    bench.tour_for(3.0, 8);
    assert!(on(&bench).starts_with("Place 2"));
    assert_eq!(on_tour(&bench).0.re, second.re);

    // Twice in a row takes one out, not its neighbour too.
    bench.press(HostKey::Delete);
    bench.press(HostKey::Backspace);
    assert_eq!(bench.explorer.take_unwritten(), [Change::Remove(second)]);
    assert!(words(&bench).contains(&"Place 2 removed from the tour".to_string()));
    bench.tour_for(3.5, 8);
    assert_eq!(on_tour(&bench).0.re, third.re);
    assert!(on(&bench).starts_with("Place 2"), "{}", on(&bench));
    bench.press(HostKey::Left);
    bench.tour_for(3.0, 8);
    assert_eq!(on_tour(&bench).0.re, first.re);

    // On the way from one to another, it is the one on screen that goes,
    // and the tour still gets where it was going.
    bench.press(HostKey::Right);
    bench.press(HostKey::Delete);
    assert_eq!(bench.explorer.take_unwritten(), [Change::Remove(first)]);
    bench.tour_for(3.5, 8);
    assert_eq!(on_tour(&bench).0.re, third.re);

    // The last one: on to the start of the route, where nothing can go.
    bench.press(HostKey::Delete);
    assert_eq!(bench.explorer.take_unwritten(), [Change::Remove(third)]);
    bench.tour_for(3.5, 8);
    assert!(on(&bench).starts_with("A smaller self"));
    bench.press(HostKey::Delete);
    assert!(bench.explorer.take_unwritten().is_empty());
    assert!(words(&bench).contains(&"This place is built in".to_string()));
}

#[test]
fn a_saved_place_is_taken_out_from_the_explorer() {
    let mut bench = Bench::new();
    bench.type_text("+++");
    bench.press(HostKey::Delete);
    assert!(words(&bench).contains(&"This place is not saved".to_string()));
    bench.type_text("s");
    let place = added(&mut bench)[0];
    bench.press(HostKey::Backspace);
    assert_eq!(bench.explorer.take_unwritten(), [Change::Remove(place)]);

    // Saved again, and reached by the tour: at rest it is known, and a press
    // that stops to explore there is still at the place.
    bench.type_text("s");
    bench.explorer.take_unwritten();
    bench.explorer.start_tour(false);
    bench.tour_for(3.0, 8);
    while !bench.explorer.tour.as_ref().unwrap().has_arrived() {
        bench.tour_for(0.5, 8);
    }
    bench.type_text("s");
    assert!(bench.explorer.take_unwritten().is_empty(), "known already");
    bench.press(HostKey::Enter);
    assert!(!bench.explorer.is_touring());
    bench.press(HostKey::Delete);
    assert_eq!(bench.explorer.take_unwritten(), [Change::Remove(place)]);
}
