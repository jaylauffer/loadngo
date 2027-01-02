# Fractal Explorer

`fractal-explorer` is a window for looking around the Mandelbrot set and its
Julia sets (Jay, 2027-01-02: "build the CPU Mandelbrot/Julia explorer"). The
picture is computed on the CPU, in pieces, by the host's offload workers; the
host proactor delivers each piece. One binary, `fractal_explorer`, on
`loadngo-host-desktop`: macOS, Linux and Windows.

```
cargo run -p fractal-explorer --release
fractal_explorer --julia -0.8,0.156 --palette ember
fractal_explorer --render spiral.png --at -0.7436439,0.1318259 --across 0.00001 --steps 4000
```

`fractal_explorer --help` lists every option and key. On the Mac mini it is
in the Launcher, under loadngo.

## The window

- Drag or the arrow keys move; scrolling zooms at the pointer; `+` and `-`
  zoom at the middle.
- The small picture shows the Julia set of the point under the pointer. A
  click on the big picture opens that point's Julia set. There the small
  picture is the Mandelbrot set with the point marked, and a click on it, or
  Escape, returns to the view that was left.
- The bar has the whole set, the colours, the step limit, the tour and full
  screen (`F`), and says where the view is.

## The tour

`T`, the Tour button, or `--tour screen` (Jay, 2027-01-02: "like a full screen
mode where it cycles through the various Mandlebrots"). It fills the screen and
makes one long zoom after another, seven into the Mandelbrot set and two into
Julia sets, stays five seconds at the end of each, and starts over after the
last. The bar and the pointer go away after two and a half seconds without a
movement.

- Right and Left: the next place, the one before. Space: pause.
- A click, the wheel or Enter: stop right there and explore, with the same
  picture under the pointer.
- Escape: leave, back to the view and the window there were before.

**`S` saves a place** (Jay, 2027-01-02): what is on screen, in the explorer or
on the way in the tour, joins the tour as "Place 1", "Place 2" and so on. The
next tour starts there, and after a restart with the first saved place; the
built-in ones follow. They are kept in `places.txt` in the app's own folder
(on macOS `~/Library/Application Support/loadngo-fractal-explorer`, on Linux
`~/.local/share/loadngo-fractal-explorer`), a line each in the words of the
command line. A worker writes the file, and the bar says so if it could not.

**Delete, or Backspace, takes a saved place out** (Jay, 2027-01-02): on the
tour the one on screen, and the tour goes on to the next; in the explorer the
one it is at. The built-in places stay. The file keeps the line with a `#`
before it; without the `#` the place is back at the next start. The places
after it move up a number.

The built-in places are the list in `src/explorer/tour.rs`. A test draws where each one
ends and fails if it is mostly black or has nothing in it. Look at the way
there as well before adding one, with `--render` at a few values of `--across`:
many zooms pass through long stretches of black.

## How it works

`src/explorer.rs` decides what to compute and paints what there is. It knows
nothing of windows or threads, so its tests run it with synthetic input.
`src/main.rs` gives it input and passes its jobs to `offload`.

1. **A preview first.** One sample per 8 points, reaching past the window's
   edges, in one job.
2. **Then tiles** of 128 points, outward from the pointer: one sample per
   point everywhere, then four. No more than three tiles are in flight, and at
   most one preview and one small picture beside them: `offload` queues
   without limit, so the bound is the explorer's.
3. **A finished job brings a frame**, which shows it and hands out the next.
   When nothing is left the demand is `FrameDemand::Idle`.

Moving keeps finished tiles and computes only what comes into view. A zoom
starts a new layer of tiles and cancels the old layer's, which stop within
eight rows; the old layer stays underneath, stretched, until the new one
covers the window. Previews and the small picture are never cancelled, only
asked for again afterwards, so a long zoom keeps showing something new.

**The tour computes no frames.** Each doubling of the zoom is one layer of
tiles around the destination, at four samples per point. The camera shows a
layer from there until it is stretched to twice its size, one sample per
point, and over the second half the next layer fades in on top. Two layers are
computed ahead, and during a stay the first two of the next zoom. The camera
slows down before a layer that is not finished and waits there, so a slow or
warm machine gives a slower tour and never a hole. Frames are asked for only
while something moves (`FrameDemand::After`); during a stay, a pause, or
while the window does not have the keyboard, nothing is asked for and the tour
waits.

**Places dissolve into each other** over 1.8 seconds and the picture never
goes dark (Jay, 2027-01-02: "is no the purpose to illuminate the world?").
The one on screen stays until the next has its first two layers, which are
computed first once it is asked for. At most two zooms of two layers each are
kept then, so a change needs little more storage than a zoom.

**The display stays on** while the tour plays (`keep_display_on` in
`loadngo-host-desktop`), and may go dark again when it is paused, left, or
behind another window. macOS and Windows; on Linux the desktop's own idle
setting still holds.

**Full screen** is the host's: `set_fullscreen`, `is_fullscreen` and
`hide_pointer_until_moved` in `loadngo-host-desktop`, for any app. On macOS it
is the system's own full screen; on Linux and Windows a borderless window over
the screen. The system makes the change in its own time and a person can undo
it with the window's own button, so the explorer compares what it wants with
what the window is every frame (`Screen` in `src/main.rs`).

**Storage is reused.** Job buffers come from a pool of five. Tiles are drawn
by a set of texture keys that are recycled, because no host can unregister a
key: the set grows to what two layers of the window need and no further.

**Heat.** While there is work, `loadngo-thermal` is read at most every 5
seconds. Fair pressure means one tile at a time, Serious leaves out the
finer pass, Critical leaves only the preview; the bar says so, and the window
looks again every 5 seconds. Only the Critical case has a test; none has been
seen on hardware.

## The arithmetic

`src/fractal.rs`. `f64`, eight points side by side, so that the compiler can
use the processor's vector units. Every 8 steps the eight are looked at; one
that got away is followed again alone from the last look, to count its steps
exactly. A test holds the result equal to one point at a time, and rendered
pictures were byte-identical before and after. Points inside are recognised
early: by formula in the Mandelbrot set's two largest parts, by an exactly
repeated value elsewhere, and a tile whose whole edge is inside is filled.

The step limit grows with the zoom (384, and 96 more for each doubling). The
zoom stops at 4e-15 per point, where neighbouring samples come too close for
`f64`, about a trillion times in.

## Measured (Mac mini M4 Pro, 2027-01-02, release build, 1180x800 window)

| | Start to finished picture | CPU time |
|---|---|---|
| Whole Mandelbrot set | 1.1 s | 0.3 s |
| Julia set of -0.8 + 0.156i | 0.8 s | 0.4 s |
| 1e-9 across, in the seahorse valley | 1.4 s | 2.4 s |

These include starting the app and its window, and are read from `ps` every
30 ms. Idle for 10 s afterwards: no CPU time at `ps`'s resolution of 10 ms.
About 126 MB resident. Eight points side by side against one, on one thread:
the third view at 1180x756, 8.3 s to 1.6 s.

The tour in full screen at 1920x1080: 28% of one core over the first zoom,
about 55% around a change of place, no CPU time in 5 s of pause, 360 MB
resident. Frame times were not measured.

On dolores (Pi 5, 2027-01-02) in a hidden 1920x1080 desktop, scripted keys
over X11: full screen, two zooms, a dissolve, a pause without CPU time, and
Escape back to a 1180x800 window. 95% of frame intervals were under 17 ms, the
tour used about 80% of one core and at most 606 MB resident, 57.6 C at most, never
throttled. Over Wayland: full screen and the first zoom. The first runs there
found two faults of the Linux host, both fixed the same day: replaced images
drawn with the old one's bytes, and keys lost while the app was waking.

On agnes (Pi 4, 2027-01-02) over Wayland at 1360x768: the first 35 seconds of
the tour with one dissolve, 95% of frame intervals under 17 ms, about one core,
318 MB resident, 72.5 C, never throttled. Left running there it stood still
after about 50 minutes: the Linux host woke the app for a finished tile before
the tile was delivered, and the tour, waiting for nothing else, slept on. Fixed
in the Linux and Windows hosts (`31a62315`). A trial app that lives on its
workers' results alone stopped after one result or none on dolores before, and
took 2,457 in 40 seconds after. The tour itself has not been left running for
an hour since.

## Not done

- Full screen on Windows has been built and linted, not seen. On the Mac,
  Jay left the tour with Escape on 2027-01-02 and the window came back at its
  own size (1180x832), using no CPU.
- Not tried by hand: dragging, scrolling and clicking are covered by tests
  with synthetic input, not by a person. Windows has only CI's
  build and tests; nobody has looked at the window there.
- No touch: no pinch or finger drag, so no phone build.
- A higher step limit starts the picture again; it could continue from each
  point's last value.
- The GPU for live zooming, and zooms past `f64` (one high-precision orbit
  and each point's difference from it).
