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
- The bar has the whole set, the colours and the step limit, and says where
  the view is.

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

## Not done

- Not tried by hand: dragging, scrolling and clicking are covered by tests
  with synthetic input, not by a person. Linux and Windows have only CI's
  build and tests; nobody has looked at the window there.
- No touch: no pinch or finger drag, so no phone build.
- A higher step limit starts the picture again; it could continue from each
  point's last value.
- The GPU for live zooming, and zooms past `f64` (one high-precision orbit
  and each point's difference from it).
