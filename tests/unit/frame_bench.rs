//! Headless whole-UI frame benchmark (no window, no GPU).
//!
//! Builds a busy synthetic market through the real ingest paths (order book,
//! depth history, trade history, metrics), takes real `StateSnapshot`s and
//! renders every pane into a 1200×800 point screen at 2× pixels-per-point,
//! the way the default layout does. Each frame is timed in three parts:
//! UI code (layout + painting shapes), tessellation (shapes to triangles) and
//! the total. New data arrives every 6 frames, i.e. every 100 ms at 60 fps.
//!
//! Run: cargo test --release frame_bench -- --ignored --nocapture

use super::{flow_view, heatmap_view, ladder_view, stats_bar, tape_view, StateSnapshot};
use crate::models::{ConnState, MarkInfo, SharedState, Trade};
use eframe::egui::{self, pos2, vec2, Rect};
use ordered_float::OrderedFloat;
use std::time::Instant;

const TICK: f64 = 0.1;
const LEVELS: usize = 1000;
const STEP_MS: u64 = 100;
const WARM_MS: u64 = 180_000;
const FRAMES: usize = 3_000;
const PPP: f32 = 2.0;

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

struct Market {
    st: SharedState,
    rng: Lcg,
    mid: f64,
    ts: u64,
}

impl Market {
    fn new() -> Self {
        let mut st = SharedState::new();
        st.tick_size = TICK;
        st.price_decimals = 1;
        st.conn = ConnState::Live;
        st.connected = true;
        Self {
            st,
            rng: Lcg(7),
            mid: 95_000.0,
            ts: 1_700_000_000_000,
        }
    }

    /// One 100 ms step: new book, a handful of trades (some multi-level sweeps).
    fn step(&mut self) {
        self.ts += STEP_MS;
        let r = &mut self.rng;
        self.mid += (r.next() - 0.5) * 3.0;
        let best_bid = (self.mid / TICK).floor() * TICK;
        let book = &mut self.st.order_book;
        book.bids.clear();
        book.asks.clear();
        for i in 0..LEVELS {
            let wall_b = if i % 97 == 13 { 30.0 } else { 1.0 };
            let wall_a = if i % 89 == 7 { 30.0 } else { 1.0 };
            book.bids.insert(
                OrderedFloat(best_bid - i as f64 * TICK),
                (r.next() * 2.0).powi(2) * wall_b + 0.001,
            );
            book.asks.insert(
                OrderedFloat(best_bid + (i + 1) as f64 * TICK),
                (r.next() * 2.0).powi(2) * wall_a + 0.001,
            );
        }
        self.st.depth_epoch = self.st.depth_epoch.wrapping_add(1);
        self.st
            .metrics
            .on_depth(&self.st.order_book, self.ts, self.ts + 80, TICK);
        if self
            .st
            .depth_history
            .on_book_update(self.ts, &self.st.order_book)
        {
            self.st.depth_history_epoch = self.st.depth_history_epoch.wrapping_add(1);
        }
        // ~60 prints/s, a sweep every ~2 s.
        let n = (r.next() * 12.0) as usize;
        for k in 0..n {
            let is_buy = r.next() > 0.5;
            let sweep = r.next() < 0.02;
            let levels = if sweep {
                3 + (r.next() * 10.0) as usize
            } else {
                1
            };
            let ts = self.ts - STEP_MS + k as u64 * 7;
            for l in 0..levels {
                let px = if is_buy {
                    best_bid + TICK * (1 + l) as f64
                } else {
                    best_bid - TICK * l as f64
                };
                let trade = Trade {
                    timestamp_ms: ts,
                    received_at_ms: ts,
                    price: px,
                    quantity: (r.next() * 0.3).powi(3) * 40.0 + 0.001,
                    is_buy,
                    first_id: 0,
                    last_id: 0,
                };
                self.st.metrics.on_trade(&trade);
                self.st.trade_history.add_trade(trade);
            }
            self.st.trade_epoch = self.st.trade_epoch.wrapping_add(1);
        }
        if r.next() < 0.01 {
            self.st.metrics.on_liquidation(
                self.ts,
                r.next() > 0.5,
                self.mid,
                2.0 + r.next() * 20.0,
            );
        }
        self.st.metrics.tick(self.ts);
        let cutoff = self.ts.saturating_sub(WARM_MS);
        if self.st.depth_history.prune_before(cutoff) {
            self.st.depth_history_epoch = self.st.depth_history_epoch.wrapping_add(1);
        }
        self.st.mark = MarkInfo {
            mark_price: self.mid,
            index_price: self.mid - 3.0,
            funding_rate: 0.0001,
            next_funding_ms: self.ts + 3_600_000,
            ts_ms: self.ts,
        };
        self.st
            .oi
            .push(self.ts, 80_000.0 + r.next() * 100.0, self.mid);
    }

    fn snapshot(&mut self) -> StateSnapshot {
        self.st.clone_snapshot(250_000.0)
    }
}

struct Panes {
    heat: heatmap_view::HeatmapView,
    ladder: ladder_view::LadderView,
    tape: tape_view::TapeView,
    flow: flow_view::FlowView,
    stats: stats_bar::StatsBar,
}

/// Per-pane UI time of one frame, in ms.
#[derive(Default)]
struct PaneTimes([f64; 5]);

fn render(
    ctx: &egui::Context,
    panes: &mut Panes,
    state: &StateSnapshot,
    t: f64,
) -> (egui::FullOutput, PaneTimes) {
    render_only(ctx, panes, state, t, None)
}

fn render_only(
    ctx: &egui::Context,
    panes: &mut Panes,
    state: &StateSnapshot,
    t: f64,
    only: Option<usize>,
) -> (egui::FullOutput, PaneTimes) {
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 800.0))),
        time: Some(t),
        ..Default::default()
    };
    let mut times = PaneTimes::default();
    let out = ctx.run_ui(raw, |root| {
        egui::CentralPanel::default().show(root, |ui| {
            // Default layout: stats strip on top, heatmap + ladder, tape + flow below.
            let full = ui.max_rect();
            let stats = Rect::from_min_size(full.min, vec2(full.width(), 70.0));
            let body = Rect::from_min_max(pos2(full.left(), stats.bottom()), full.max);
            let right_w = 330.0;
            let top_h = body.height() * 0.62;
            let heat = Rect::from_min_size(body.min, vec2(body.width() - right_w, top_h));
            let ladder = Rect::from_min_max(
                pos2(heat.right(), body.top()),
                pos2(body.right(), body.top() + body.height() * 0.78),
            );
            let tape = Rect::from_min_max(
                pos2(body.left(), heat.bottom()),
                pos2(body.left() + 380.0, body.bottom()),
            );
            let flow = Rect::from_min_max(
                pos2(tape.right(), heat.bottom()),
                pos2(heat.right(), body.bottom()),
            );
            let mut timed = |i: usize, r: Rect, f: &mut dyn FnMut(&mut egui::Ui)| {
                if only.is_some_and(|o| o != i) {
                    return;
                }
                let t0 = Instant::now();
                ui.scope_builder(egui::UiBuilder::new().max_rect(r), |ui| {
                    ui.set_clip_rect(r);
                    f(ui)
                });
                times.0[i] += t0.elapsed().as_secs_f64() * 1e3;
            };
            timed(0, stats, &mut |ui| {
                panes.stats.show(ui, state);
            });
            timed(1, heat, &mut |ui| {
                panes.heat.show(ui, state);
            });
            timed(2, ladder, &mut |ui| {
                panes.ladder.show(ui, state);
            });
            timed(3, tape, &mut |ui| {
                panes.tape.show(ui, state);
            });
            timed(4, flow, &mut |ui| panes.flow.show(ui, state));
        });
    });
    (out, times)
}

fn pct(v: &mut [f64], q: f64) -> f64 {
    v.sort_unstable_by(|a, b| a.total_cmp(b));
    v[((v.len() - 1) as f64 * q).round() as usize]
}

#[test]
#[ignore]
fn frame_bench() {
    let mut m = Market::new();
    let warm_steps = WARM_MS / STEP_MS;
    for _ in 0..warm_steps {
        m.step();
    }
    let ctx = egui::Context::default();
    ctx.set_pixels_per_point(PPP);
    let mut panes = Panes {
        heat: heatmap_view::HeatmapView::new(),
        ladder: ladder_view::LadderView::new(),
        tape: tape_view::TapeView::new(),
        flow: flow_view::FlowView::new(),
        stats: stats_bar::StatsBar::new(),
    };
    let mut state = m.snapshot();
    // Let views initialise (first sync, regrid, full upload) before timing.
    for i in 0..30 {
        let _ = render(&ctx, &mut panes, &state, i as f64 / 60.0);
    }

    let (mut ui_ms, mut tess_ms, mut total_ms, mut snap_ms) = (vec![], vec![], vec![], vec![]);
    let mut pane_sum = [0.0f64; 5];
    let mut vertices = 0usize;
    for f in 0..FRAMES {
        let t_frame = Instant::now();
        if f % 6 == 0 {
            m.step();
            let t0 = Instant::now();
            state = m.snapshot();
            snap_ms.push(t0.elapsed().as_secs_f64() * 1e3);
        }
        let t0 = Instant::now();
        let (out, pt) = render(&ctx, &mut panes, &state, (30 + f) as f64 / 60.0);
        let t_ui = t0.elapsed().as_secs_f64() * 1e3;
        let t1 = Instant::now();
        let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        let t_tess = t1.elapsed().as_secs_f64() * 1e3;
        vertices = prims
            .iter()
            .map(|p| match &p.primitive {
                egui::epaint::Primitive::Mesh(m) => m.vertices.len(),
                _ => 0,
            })
            .sum();
        std::hint::black_box(&prims);
        ui_ms.push(t_ui);
        tess_ms.push(t_tess);
        total_ms.push(t_frame.elapsed().as_secs_f64() * 1e3);
        for (s, v) in pane_sum.iter_mut().zip(pt.0) {
            *s += v;
        }
    }

    println!("\n== whole UI frame, headless: 1200x800 pt @ {PPP}x, {LEVELS} levels/side, 180 s history, data every 6 frames ==");
    for (name, v) in [
        ("ui (layout + shapes)", &mut ui_ms),
        ("tessellation", &mut tess_ms),
        ("frame total", &mut total_ms),
        ("snapshot (on data)", &mut snap_ms),
    ] {
        let mean = v.iter().sum::<f64>() / v.len() as f64;
        println!(
            "{name:<22} mean={mean:7.3} ms  p50={:7.3}  p99={:7.3}  max={:7.3}",
            pct(v, 0.5),
            pct(v, 0.99),
            pct(v, 1.0)
        );
    }
    let names = ["stats strip", "heatmap", "ladder", "tape", "flow"];
    for (n, s) in names.iter().zip(pane_sum) {
        println!("  pane {n:<12} mean={:7.3} ms", s / FRAMES as f64);
    }
    let mean_total = total_ms.iter().sum::<f64>() / total_ms.len() as f64;
    println!("vertices/frame ≈ {vertices}");
    for (i, n) in names.iter().enumerate() {
        let (out, _) = render_only(&ctx, &mut panes, &state, 1e4 + i as f64, Some(i));
        let t0 = Instant::now();
        let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        let dt = t0.elapsed().as_secs_f64() * 1e3;
        let v: usize = prims
            .iter()
            .map(|p| match &p.primitive {
                egui::epaint::Primitive::Mesh(m) => m.vertices.len(),
                _ => 0,
            })
            .sum();
        println!("  pane {n:<12} vertices={v:>7}  tessellate={dt:6.3} ms");
    }
    // Shape mix per pane: which primitives the vertices come from.
    for (i, n) in names.iter().enumerate() {
        let (out, _) = render_only(&ctx, &mut panes, &state, 2e4 + i as f64, Some(i));
        let mut mix: std::collections::BTreeMap<&str, (usize, usize)> = Default::default();
        for cs in out.shapes {
            let kind = match &cs.shape {
                egui::Shape::Rect(_) => "rect",
                egui::Shape::Path(_) => "path",
                egui::Shape::LineSegment { .. } => "segment",
                egui::Shape::Mesh(_) => "mesh",
                egui::Shape::Text(_) => "text",
                egui::Shape::Circle(_) => "circle",
                egui::Shape::Vec(_) => "vec",
                _ => "other",
            };
            let prims = ctx.tessellate(vec![cs], PPP);
            let v: usize = prims
                .iter()
                .map(|p| match &p.primitive {
                    egui::epaint::Primitive::Mesh(m) => m.vertices.len(),
                    _ => 0,
                })
                .sum();
            let e = mix.entry(kind).or_default();
            e.0 += 1;
            e.1 += v;
        }
        let parts: Vec<String> = mix
            .iter()
            .map(|(k, (c, v))| format!("{k} {c}×→{v}v"))
            .collect();
        println!("  mix  {n:<12} {}", parts.join("  "));
    }
    println!(
        "CPU-bound ceiling ≈ {:.0} fps (mean), {:.0} fps (p99)",
        1e3 / mean_total,
        1e3 / pct(&mut total_ms, 0.99)
    );
}
