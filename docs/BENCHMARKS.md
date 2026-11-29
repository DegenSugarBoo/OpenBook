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

The old renderer spent ~7 ms per update, so it could not zoom at 60 fps on a busy book. The new one spends about 0.2% of a 16.7 ms frame on the heatmap during a zoom.

## 2. Whole app, live

The app ran for 200 s after a 15 s warm-up, with RSS and %CPU sampled every 2 s. Frame times come from the built-in probe:

```
OPENBOOK_FRAME_STATS=1 cargo run --release
# prints one line every 10 s:
# frame-stats fps=60.0 cpu_ms p50=… p95=… p99=… max=… interval_ms p50=… p99=… max=… frames=…
```

`cpu_ms` is eframe's own measure of each frame: UI code, layout, tessellation and the paint call. It does not include time the GPU spends drawing. `interval_ms` is the time between frames, so a dropped frame shows up as an interval of about 33 ms.

### Frame time, once the 3-minute history window is full

| | p50 | p95 | p99 | max |
|---|---:|---:|---:|---:|
| CPU per frame | **4.2 ms** | 4.9 ms | 5.3 ms | 23 ms (rare) |
| Frame interval | 16.68 ms | — | 17.7 ms | 33 ms (one in 200 s) |

- The app holds **60.0 fps** continuously while live. In 200 s there was one 33 ms interval, i.e. one dropped frame out of about 12,000.
- CPU per frame starts near 3.1 ms on an empty history and levels off at about 4.2 ms once the 3-minute window is full.
- At 60 Hz the frame budget is 16.7 ms, so p99 uses about a third of it.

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

## 3. Network and API weight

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

## Reproducing

```bash
# heatmap microbenchmark
cargo test --release heatmap_ring::bench -- --ignored --nocapture

# live frame stats
OPENBOOK_FRAME_STATS=1 ./target/release/cli_ob

# RSS / CPU (macOS or Linux)
ps -o rss=,%cpu= -p "$(pgrep -f target/release/cli_ob)"
```
