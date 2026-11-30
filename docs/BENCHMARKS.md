# Benchmarks

All numbers were measured on one machine, live on Binance BTCUSDT perpetual during a normal session (not a quiet weekend):

- Apple M4 (10 cores), 16 GB RAM, macOS 15.8.1.
- Release build, eframe 0.37 with the default wgpu renderer.
- Default window (1200×828 points) with the default layout: heatmap, ladder, tape, Flow, impact.

There is no GPU-specific code. Everything is regular egui meshes and one texture, so these numbers come from the CPU side of the frame.

## 1. Heatmap renderer (microbenchmark)

The scene is 720 history columns × 2000 price levels, drawn into an 800×600 view. Each figure is the median of n runs.

```
cargo test --release heatmap_ring::bench -- --ignored --nocapture
```

The old renderer rebuilt one full CPU image every time a column arrived and on every zoom or pan frame. It is frozen in the bench as `legacy::build_heatmap_image` so the comparison stays honest.

| Operation | Old | New | Notes |
|---|---:|---:|---|
| New 100 ms depth column | 6.91 ms | **0.010 ms** (p99 0.061) | The new renderer buckets one column and uploads a 1-pixel strip |
| One frame while zooming or panning | 6.91 ms | **0.021 ms** (p99 0.037) | Only the UVs and quad positions change: **~330× faster** |
| Regrid (zoom past 2–3× or pan out of the grid) | n/a | 1.16 ms | Parallel across cores; rare |
| Full recolour (colour scale moved >15%) | n/a | 1.47 ms | At most once every 16 columns, usually far less |
| Empty egui frame (baseline) | 0.001 ms | 0.001 ms | |

Readability pass (pixel-sized buckets, linear filtering, one navy-to-white ramp, visible-window colour scale, on-chart legend), measured back to back with the previous commit on the same machine (medians, `--test-threads=1`, run twice; the machine was busy, so absolute numbers drift by about 10% between runs):

| Operation | Before | After |
|---|---:|---:|
| New depth column | 0.011 ms | 0.011 ms |
| Zoom/pan frame | 0.008 ms | 0.007-0.009 ms |
| Regrid | 1.27-1.37 ms | 1.27-1.42 ms |
| Full recolour | 1.66-1.69 ms | 1.58-1.61 ms |
| Whole UI frame (`frame_bench`, mean) | 0.456-0.479 ms | 0.456-0.499 ms |
| Heatmap pane vertices | 27,700 | 27,150 |

The colour scale now samples only the visible window (fewer cells than the whole grid) and moves through a smoothed average, so a recolour is rarer than before.

The old renderer spent ~7 ms per update, so it could not zoom at 60 fps on a busy book. The new one spends about 0.2% of a 16.7 ms frame on the heatmap during a zoom.

## 2. Whole app, live

The app ran for 200 s after a 15 s warm-up, with RSS and %CPU sampled every 2 s. Frame times come from the built-in probe:

```
OPENBOOK_FRAME_STATS=1 cargo run --release
# prints one line every 10 s:
# frame-stats fps=60.0 ui_ms p50=… p95=… p99=… max=… egui_cpu_ms p50=… … interval_ms p50=… p99=… max=… frames=… stalls=…
```

`ui_ms` is OpenBook's own frame code (every pane's layout and painting), timed by the app. `egui_cpu_ms` is eframe's measure of each frame: that plus tessellation and the paint call. On macOS the paint call blocks for the next swapchain image, so `egui_cpu_ms` includes waiting for vsync and overstates the work. `interval_ms` is the time between frames; `stalls` counts frames that took over 1.5× the typical interval (a missed vsync).

Measured with the corrected probe (Apple M4, 1600×1000 window, after 40 s):

| | `ui_ms` p50 | p95 | p99 | `egui_cpu_ms` p50 | stalls |
|---|---:|---:|---:|---:|---:|
| Binance BTCUSDT | **1.0 ms** | 1.4 ms | 1.8 ms | 2.3 ms | 0 |
| Binance BTCUSDT, busier minute (idle machine) | **1.3 ms** | 2.2 ms | 2.6 ms | 2.7 ms | 0 |
| Combined BTC (3 venues) | **1.3 ms** | 1.9 ms | 2.9 ms | 2.6 ms | 0 |

The figures below were taken with the older probe, whose `cpu_ms` is today's `egui_cpu_ms`.

### Frame time, once the 3-minute history window is full

| | p50 | p95 | p99 | max |
|---|---:|---:|---:|---:|
| CPU per frame | **4.2 ms** | 4.9 ms | 5.3 ms | 23 ms (rare) |
| Frame interval | 16.68 ms | — | 17.7 ms | 33 ms (one in 200 s) |

- The app holds **60.0 fps** continuously while live. In 200 s there was one 33 ms interval, i.e. one dropped frame out of about 12,000.
- CPU per frame starts near 3.1 ms on an empty history and levels off at about 4.2 ms once the 3-minute window is full.
- At 60 Hz the frame budget is 16.7 ms, so p99 uses about a third of it.
- **These vsync figures overstate the work.** Under vsync, `cpu_ms` also counts time spent waiting for the next drawable, and the chip throttles down between frames. Uncapped (section 3), the same build does about 1.2 ms of real work per frame.

### Memory and process CPU, old vs new

Both builds ran side by side on the same feed. The "old" build is the `main` branch before this revamp.

| | Old build | New build |
|---|---:|---:|
| RSS, average | ~700 MB, still growing at 6 min | **198 MB**, flat |
| RSS, peak | 1,020 MB | **234 MB** |
| Process CPU (all threads) | 18–30% | 33% |
| Frames rendered | ~15 fps idle, 60 while interacting | **60 fps continuously** |

The new build draws four times as many frames at about the same CPU, with live scrolling, easing and animated bubbles. Most of that CPU is the steady 60 fps repaint. On a laptop you can trade some smoothness for battery by pausing with Space or scrolling back in time: the view then stops following live data and repaint falls back to the 15 fps idle cadence, plus short animations.

### Where the frame goes

Measured with macOS `sample` over 10 s, about 600 frames:

| Part | Share of CPU per frame |
|---|---:|
| egui layout plus all panes | ~45% |
| Tessellation (shapes to triangles) | ~20% |
| wgpu paint, vertex and texture upload | ~35% |

Within the panes, these four costs are all small and similar to each other:

- the ladder, after the fix below;
- the heatmap view (ring sync, mesh, bubbles, liquidations, profile);
- the stats strip;
- the tape.

A fix that came out of profiling: the ladder used to aggregate the **entire** book (thousands of levels, in a BTreeMap) on every frame. It now makes one linear pass over the best-first snapshot and stops after the visible rows. That cut per-frame CPU from 3.56 ms to 3.09 ms at the same history length.

## 3. How fast can it go? Uncapped frame rate

Vsync hides the real ceiling, so there are two more measurements.

### Headless whole-UI benchmark (repeatable, no window)

```
cargo test --release frame_bench -- --ignored --nocapture
```

- It drives a synthetic busy market through the real ingest code: 1,000 levels per side, ~60 prints/s with sweeps, and 180 s of history.
- It renders every pane at 1200×800 points, 2× pixel density, with new data every 6 frames.
- It times UI code and tessellation separately.

| | Before (circle bubbles) | After (sprite bubbles) |
|---|---:|---:|
| UI code (all panes) | 0.26 ms | 0.21 ms |
| Tessellation | 2.36 ms | **0.14 ms** |
| Frame total, mean | 2.64 ms | **0.36 ms** (7.3×) |
| Frame total, p99 | 3.32 ms | 0.67 ms |
| Vertices per frame | 314,000 | **45,000** |
| CPU-only ceiling, mean | ~380 fps | **~2,750 fps** |

The vertex breakdown made the problem obvious: the heatmap produced 297k of the 314k vertices, and almost all of those came from trade bubbles. Each circle and its outline was tessellated from scratch every frame, at retina resolution, for up to 5,000 bubbles.

Bubbles are now sprites. A 640×128 atlas holds one anti-aliased disc and four rings of different thickness, and it is built once. Each bubble is one or two textured quads (4–8 vertices). The ring cell is picked so the outline stays about 1 pt wide at any radius. The result looks the same.

### Live, uncapped

```
OPENBOOK_NO_VSYNC=1 OPENBOOK_FRAME_STATS=1 ./target/release/cli_ob
```

This is the real window on live BTCUSDT for 200 s, including wgpu paint and upload.

| | Before | After |
|---|---:|---:|
| Average fps | ~350 | **~440** |
| CPU per frame, p50 | 1.35 ms | 1.2 ms |
| Frame interval p99 | 16–19 ms | **4–6 ms** |
| Frames over 10 ms, per 10 s | 140–230 | **10–30** |

The median frame interval stays at a flat 2.11 ms (~470 fps) even though the CPU work is about 1.2 ms. That floor appears to be the macOS presentation path, not this app.

What this means for displays: 120 Hz and 144 Hz have plenty of headroom, and 240 Hz fits too. At 60 Hz, process CPU stays about the same (~34%), because it is mostly fixed egui, wgpu, Metal and compositor overhead per frame, not our drawing.

Uncapped numbers are noisy if other windows cover the app: macOS stops rendering hidden windows. The headless benchmark is the repeatable one.

## 4. Network and API weight

- **WebSocket**
  - `/public/stream` carries depth.
  - `/market/stream` carries aggTrade, forceOrder, markPrice@1s and miniTicker.
  - One select-loop task per connection, with no polling.
- **REST**
  - Open interest every 10 s (weight 1).
  - Server time every 60 s (weight 1).
  - Depth snapshot (weight 20) only on connect and on a sequence gap; at most 4 resyncs a minute before falling back to a reconnect.
  - `exchangeInfo` once per process.
  - Steady state is about 7 weight per minute, against Binance's 2,400 per minute limit.
- **Repaint wake-up:** the network thread wakes the UI at most once every 8 ms, so the UI never polls the network.

## 5. Extra markets

Two builds ran side by side on live data: one on BTCUSDT alone, and one with `OPENBOOK_MARKETS=btcusdt,ethusdt,solusdt`. The second showed BTCUSDT and kept the other two feeds running in the background.

| | 1 market | 3 markets |
|---|---:|---:|
| Established TCP connections | 4 | 8 |
| RSS after 40 s | 173 MB | 163 MB |

RSS is mostly the window, GPU buffers and fonts, and it moves by ±10 MB depending on what is drawn. Against that noise, a market that isn't on screen costs too little to see. Each one holds a 1,000–3,000-level book, 3 minutes of trades and the compact heatmap columns. A market only builds a UI snapshot while a pane shows it.

## Reproducing

```bash
# heatmap microbenchmark
cargo test --release heatmap_ring::bench -- --ignored --nocapture

# whole-UI frame benchmark (headless)
cargo test --release frame_bench -- --ignored --nocapture

# uncapped live frame rate
OPENBOOK_NO_VSYNC=1 OPENBOOK_FRAME_STATS=1 ./target/release/cli_ob

# live frame stats
OPENBOOK_FRAME_STATS=1 ./target/release/cli_ob

# RSS / CPU (macOS or Linux)
ps -o rss=,%cpu= -p "$(pgrep -f target/release/cli_ob)"
```
