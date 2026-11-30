//! Heatmap render benchmarks: the old full-rebuild path vs the ring renderer.
//!
//! Run with:
//!   cargo test --release heatmap_bench -- --ignored --nocapture
//!
//! Scenario: 180 s of history at 250 ms columns (720 columns), each with
//! 1000 bid + 1000 ask levels on a 0.1 tick around a random-walk mid near
//! 95 000, viewed through an 800×600 heatmap spanning $300.
use super::{HeatRing, RING_COLS, RING_ROWS};
use crate::models::DepthSlice;
use eframe::egui;
use std::sync::Arc;
use std::time::{Duration, Instant};

const COLS: usize = 720;
const LEVELS: usize = 1000;
const TICK: f64 = 0.1;
const IMG_W: usize = 800;
const IMG_H: usize = 600;
const VIEW_RANGE: f64 = 300.0;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn synthetic_history() -> Vec<Arc<DepthSlice>> {
    let mut rng = Lcg(42);
    let mut mid = 95_000.0_f64;
    let mut out = Vec::with_capacity(COLS);
    for c in 0..COLS {
        mid += (rng.next() - 0.5) * 2.0;
        let best_bid = (mid / TICK).floor() * TICK;
        let mut levels = Vec::with_capacity(LEVELS * 2);
        for i in (0..LEVELS).rev() {
            let wall = if i % 97 == 0 { 40.0 } else { 1.0 };
            levels.push((
                best_bid - i as f64 * TICK,
                (rng.next() * 3.0).powi(2) * wall,
            ));
        }
        for i in 0..LEVELS {
            let wall = if i % 89 == 0 { 40.0 } else { 1.0 };
            levels.push((
                best_bid + (i + 1) as f64 * TICK,
                (rng.next() * 3.0).powi(2) * wall,
            ));
        }
        out.push(Arc::new(DepthSlice::from_levels(
            1_000_000 + c as u64 * 250,
            &levels,
            LEVELS,
        )));
    }
    out
}

struct Stats(Vec<Duration>);
impl Stats {
    fn report(mut self, name: &str) -> f64 {
        self.0.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let n = self.0.len();
        let median = ms(self.0[n / 2]);
        println!(
            "{name:<44} n={n:<5} median={median:>9.3} ms  p99={:>9.3} ms  max={:>9.3} ms",
            ms(self.0[(n * 99 / 100).min(n - 1)]),
            ms(self.0[n - 1]),
        );
        median
    }
}

fn time<F: FnMut()>(n: usize, mut f: F) -> Stats {
    f(); // warm up
    Stats(
        (0..n)
            .map(|_| {
                let t = Instant::now();
                f();
                t.elapsed()
            })
            .collect(),
    )
}

fn view_bounds(slices: &[Arc<DepthSlice>]) -> (f64, f64, f64, f64) {
    let mid = slices.last().unwrap().iter_levels().nth(LEVELS).unwrap().0;
    (
        slices.first().unwrap().timestamp_ms as f64,
        slices.last().unwrap().timestamp_ms as f64,
        mid - VIEW_RANGE / 2.0,
        mid + VIEW_RANGE / 2.0,
    )
}

#[test]
#[ignore]
fn heatmap_bench() {
    let slices = synthetic_history();
    let (t0, t1, pmin, pmax) = view_bounds(&slices);
    println!(
        "\n== heatmap render: {COLS} columns × {} levels, {IMG_W}×{IMG_H} view ==",
        LEVELS * 2
    );

    // Old path: what ran on every new column (4/s) and every zoom/pan frame.
    let old = time(30, || {
        let img = legacy::build_heatmap_image(&slices, IMG_W, IMG_H, t0, t1, pmin, pmax, 0.0);
        std::hint::black_box(img);
    })
    .report("old: full rebuild (per column + per zoom frame)");

    // New path.
    let ctx = egui::Context::default();
    let mut ring = HeatRing::new(RING_COLS, RING_ROWS);
    let regrid = time(30, || {
        let mut r = HeatRing::new(RING_COLS, RING_ROWS);
        r.set_view_height(IMG_H as f32);
        r.sync(&slices, pmin, pmax, TICK, 0.0);
        std::hint::black_box(&r);
    })
    .report("new: regrid (zoom >2-3x / pan out of grid)");
    ring.set_view_height(IMG_H as f32);
    ring.sync(&slices, pmin, pmax, TICK, 0.0);

    let full_upload = time(30, || {
        let _ = ctx.run_pass(Default::default(), |ctx| {
            ring.force_full_upload();
            ring.upload(ctx);
        });
    })
    .report("new: full texture rebuild (color rescale)");

    // Steady state: one new column arrives, gets bucketed and uploaded.
    let mut live = slices.clone();
    let mut next_ts = t1 as u64;
    let template = slices.last().unwrap().clone();
    let per_column = time(500, || {
        next_ts += 250;
        let levels: Vec<(f64, f64)> = template.iter_levels().map(|(p, q, _)| (p, q)).collect();
        let s = Arc::new(DepthSlice::from_levels(next_ts, &levels, LEVELS));
        live.remove(0);
        live.push(s);
        let _ = ctx.run_pass(Default::default(), |ctx| {
            ring.sync(&live, pmin, pmax, TICK, 0.0);
            ring.upload(ctx);
        });
    })
    .report("new: per new column (bucket + 1px strip upload)");

    // Every frame, live or zooming: rebuild the column mesh.
    let mut zoom = 1.0;
    let per_frame = time(2000, || {
        zoom = if zoom > 1.5 { 1.0 } else { zoom * 1.01 };
        let half = VIEW_RANGE / 2.0 * zoom;
        let mid = (pmin + pmax) / 2.0;
        let _ = ctx.run_pass(Default::default(), |ctx| {
            ring.sync(&live, mid - half, mid + half, TICK, 0.0);
            let painter = ctx.layer_painter(egui::LayerId::background());
            let rect =
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(IMG_W as f32, IMG_H as f32));
            ring.paint(
                &painter,
                rect,
                t0,
                next_ts as f64,
                next_ts as f64 + 120.0,
                mid - half,
                mid + half,
            );
        });
    })
    .report("new: per frame while zooming (sync + mesh)");

    let empty_frame = time(2000, || {
        let _ = ctx.run_pass(Default::default(), |_| {});
    })
    .report("baseline: empty egui frame");

    println!(
        "\nzoom frame: old {old:.2} ms -> new {:.3} ms ({:.0}x faster; egui frame overhead {empty_frame:.3} ms)",
        per_frame - empty_frame,
        old / (per_frame - empty_frame).max(1e-6)
    );
    println!("new column: old {old:.2} ms -> new {per_column:.3} ms");
    println!("regrid {regrid:.2} ms, full recolor {full_upload:.2} ms (rare events)");
}

/// Frozen copy of the pre-ring renderer (`OrderBookApp::build_heatmap_image`
/// as of commit 9040db2), kept only as the benchmark baseline.
mod legacy {
    use crate::models::DepthSlice;
    use eframe::egui::{Color32, ColorImage};
    use std::sync::Arc;

    #[allow(clippy::too_many_arguments)]
    pub fn build_heatmap_image(
        slices: &[Arc<DepthSlice>],
        w: usize,
        h: usize,
        t0: f64,
        t1: f64,
        price_min: f64,
        price_max: f64,
        min_qty: f64,
    ) -> ColorImage {
        let bg = Color32::from_rgb(13, 17, 23);
        let span = price_max - price_min;
        let n = slices.len();
        let mut bid = vec![0.0f32; n * h];
        let mut ask = vec![0.0f32; n * h];
        let mut max_q = 0.0f32;
        for (si, slice) in slices.iter().enumerate() {
            for (price, qty, is_bid) in slice.levels_in_range(price_min, price_max) {
                if qty < min_qty {
                    continue;
                }
                let row = ((price_max - price) / span * h as f64) as usize;
                if row < h {
                    let i = si * h + row;
                    if is_bid {
                        bid[i] += qty as f32
                    } else {
                        ask[i] += qty as f32
                    }
                    max_q = max_q.max(bid[i] + ask[i]);
                }
            }
        }
        let mut px = vec![bg; w * h];
        if max_q > 0.0 {
            let log_max = (1.0 + max_q as f64).ln().max(1e-12);
            let x_denom = (w.saturating_sub(1)).max(1) as f64;
            let time_span = (t1 - t0).max(1.0);
            let mut cursor = 0usize;
            for x in 0..w {
                let t = (t0 + (x as f64 / x_denom) * time_span).max(0.0) as u64;
                while cursor + 1 < n {
                    let a = (slices[cursor].timestamp_ms as i128 - t as i128).unsigned_abs();
                    let b = (slices[cursor + 1].timestamp_ms as i128 - t as i128).unsigned_abs();
                    if b <= a {
                        cursor += 1
                    } else {
                        break;
                    }
                }
                for y in 0..h {
                    let i = cursor * h + y;
                    let total = (bid[i] + ask[i]) as f64;
                    if total > 0.0 {
                        px[y * w + x] = color((1.0 + total).ln() / log_max, bid[i] >= ask[i]);
                    }
                }
            }
        }
        ColorImage::new([w, h], px)
    }

    fn color(intensity: f64, is_bid: bool) -> Color32 {
        let t = intensity.clamp(0.0, 1.0) as f32;
        let stops: [(f32, [u8; 3]); 5] = if is_bid {
            [
                (0.0, [5, 10, 5]),
                (0.2, [0, 60, 30]),
                (0.5, [0, 180, 120]),
                (0.8, [180, 230, 80]),
                (1.0, [255, 255, 220]),
            ]
        } else {
            [
                (0.0, [10, 5, 5]),
                (0.2, [60, 0, 20]),
                (0.5, [180, 30, 60]),
                (0.8, [230, 160, 50]),
                (1.0, [255, 255, 220]),
            ]
        };
        for w in stops.windows(2) {
            if t <= w[1].0 {
                let s = (t - w[0].0) / (w[1].0 - w[0].0);
                let m =
                    |i: usize| (w[0].1[i] as f32 + (w[1].1[i] as f32 - w[0].1[i] as f32) * s) as u8;
                return Color32::from_rgb(m(0), m(1), m(2));
            }
        }
        Color32::from_rgb(255, 255, 220)
    }
}
