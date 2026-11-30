//! "Flow" pane: who is hitting whom, and what the book did about it.
//!
//! Replaces the old Fill:Kill pane. "Kill" there was mostly the unfilled rest of
//! the last level walked (see docs/METRICS_AUDIT.md); this pane shows the
//! measured replacement from `micro::SweepEngine`:
//! * KPIs over 3 minutes: sweeps by regime, fill share (fill / (fill + pulled)).
//! * CVD (taker buy − sell notional) with price overlaid, to spot divergences.
//! * Sweep timeline: each aggressive burst placed by time and signed price
//!   impact, sized by notional, coloured by regime (absorbed / sweep / vacuum).

use super::heatmap_view::compact_notional;
use super::StateSnapshot;
use crate::metrics::CvdPoint;
use crate::micro::{BurstDirection, SweepRegime, SweepSample};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke};

const LABEL: Color32 = Color32::from_rgb(110, 118, 132);
const VALUE: Color32 = Color32::from_rgb(226, 232, 240);
const UP: Color32 = Color32::from_rgb(52, 211, 153);
const DOWN: Color32 = Color32::from_rgb(251, 113, 133);
const PRICE: Color32 = Color32::from_rgb(148, 163, 184);
const GRID: Color32 = Color32::from_rgba_premultiplied(255, 255, 255, 10);
const ABSORBED: Color32 = Color32::from_rgb(56, 189, 248);
const SWEEP: Color32 = Color32::from_rgb(251, 191, 36);
const VACUUM: Color32 = Color32::from_rgb(232, 121, 249);
const NORMAL: Color32 = Color32::from_rgb(100, 116, 139);
const PANEL: Color32 = Color32::from_rgb(11, 14, 19);

pub(super) fn regime_color(r: SweepRegime) -> Color32 {
    match r {
        SweepRegime::Absorbed => ABSORBED,
        SweepRegime::Sweep => SWEEP,
        SweepRegime::Vacuum => VACUUM,
        SweepRegime::Normal => NORMAL,
    }
}

fn regime_name(r: SweepRegime) -> &'static str {
    match r {
        SweepRegime::Absorbed => "Absorbed",
        SweepRegime::Sweep => "Sweep",
        SweepRegime::Vacuum => "Vacuum",
        SweepRegime::Normal => "Normal",
    }
}

pub(super) struct FlowView {
    show_normal: bool,
    min_notional: f64,
    min_notional_input: String,
}

impl FlowView {
    pub fn new() -> Self {
        Self {
            show_normal: false,
            min_notional: 0.0,
            min_notional_input: "0".into(),
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, state: &StateSnapshot) {
        let m = &state.metrics;
        let agg = m.sweep_agg;

        // KPI row.
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(10.0, 4.0);
            kpi(ui, "SWEEPS 3m", &format!("{}", agg.count), VALUE)
                .on_hover_text(format!("{} buy-side · {} sell-side bursts", agg.buy_count, agg.sell_count));
            let share = agg.fill_share();
            kpi(ui, "FILL SHARE", &format!("{:.0}%", share * 100.0), share_color(share)).on_hover_text(
                "fill / (fill + pulled) over 3 minutes.\n\
                 100% = aggressors got everything they walked into; low = liquidity was pulled\n\
                 ahead of them. Measured from the book before vs after each burst (100 ms depth).",
            );
            kpi(ui, "FILLED", &compact_notional(agg.fill_notional), VALUE);
            kpi(ui, "PULLED", &compact_notional(agg.pulled_notional), VACUUM)
                .on_hover_text("Resting liquidity removed beyond what was filled, valued at level prices");
            ui.separator();
            pill(ui, "Absorbed", agg.absorbed, ABSORBED).on_hover_text(
                "Refilled ≥ 50% of what was taken and price moved ≤ 1 tick: iceberg / replenishing size",
            );
            pill(ui, "Sweep", agg.sweep, SWEEP).on_hover_text("Walked ≥ 3 levels with little liquidity pulled");
            pill(ui, "Vacuum", agg.vacuum, VACUUM)
                .on_hover_text("More liquidity vanished than was filled: the book stepped away");
            pill(ui, "Normal", agg.normal, NORMAL);
            if !state.sources.is_empty() {
                ui.label(egui::RichText::new("≈ combined").color(LABEL).small())
                    .on_hover_text(
                        "Bursts are classified against the summed book. Venues update at \
                         different times (and Hyperliquid depth is polled), so liquidity can \
                         look pulled when one venue's book simply hasn't refreshed yet: \
                         PULLED and Vacuum read high here. Open a single venue for exact numbers.",
                    );
            }
        });
        ui.add_space(4.0);

        let avail = ui.available_size();
        if avail.y < 60.0 {
            return;
        }
        let cvd_h = (avail.y * 0.42).max(50.0);
        let (cvd_rect, _) = ui.allocate_exact_size(vec2(avail.x, cvd_h), Sense::hover());
        draw_cvd(ui, cvd_rect, &m.cvd_series);
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Sweeps").color(LABEL).small());
            ui.toggle_value(&mut self.show_normal, "Normal");
            ui.label(egui::RichText::new("min $").color(LABEL).small());
            if ui
                .add(egui::TextEdit::singleline(&mut self.min_notional_input).desired_width(56.0))
                .changed()
            {
                self.min_notional = self
                    .min_notional_input
                    .trim()
                    .parse::<f64>()
                    .unwrap_or(0.0)
                    .max(0.0);
            }
        });
        let rest = ui.available_size();
        if rest.y < 30.0 {
            return;
        }
        let (rect, resp) = ui.allocate_exact_size(rest, Sense::hover());
        // Same time axis as the heatmap when it shows this market; otherwise
        // the full history the heatmap would hold.
        let now = m.now_ms.max(m.cvd_series.last().map_or(0, |p| p.ts_ms)) as f64;
        let (t0, t1) = super::heatmap_view::time_axis_for(ui.ctx(), state)
            .unwrap_or((now - crate::micro::SWEEP_HISTORY_MS as f64, now));
        self.draw_sweeps(ui, rect, &resp, &m.sweeps, (t0, t1), state.price_decimals);
    }

    fn draw_sweeps(
        &self,
        ui: &egui::Ui,
        rect: Rect,
        resp: &egui::Response,
        sweeps: &[SweepSample],
        (t0, t1): (f64, f64),
        decimals: usize,
    ) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 4.0, PANEL);
        let visible: Vec<&SweepSample> = sweeps
            .iter()
            .filter(|s| {
                (s.ts_ms as f64) >= t0
                    && (s.ts_ms as f64) <= t1
                    && (self.show_normal || s.regime != SweepRegime::Normal)
                    && s.fill_notional >= self.min_notional
            })
            .collect();
        if visible.is_empty() {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "No sweeps yet",
                FontId::proportional(11.0),
                LABEL,
            );
            return;
        }
        let max_bps = visible
            .iter()
            .map(|s| s.price_move_bps)
            .fold(0.5_f64, f64::max);
        let max_notional = visible
            .iter()
            .map(|s| s.fill_notional)
            .fold(1.0_f64, f64::max);
        let mid_y = rect.center().y;
        painter.line_segment(
            [pos2(rect.left(), mid_y), pos2(rect.right(), mid_y)],
            Stroke::new(1.0_f32, GRID),
        );
        painter.text(
            rect.left_top() + vec2(4.0, 2.0),
            Align2::LEFT_TOP,
            format!("+{max_bps:.1}bp buys"),
            FontId::monospace(9.0),
            LABEL,
        );
        painter.text(
            rect.left_bottom() + vec2(4.0, -2.0),
            Align2::LEFT_BOTTOM,
            format!("−{max_bps:.1}bp sells"),
            FontId::monospace(9.0),
            LABEL,
        );

        let pos_of = |s: &SweepSample| -> Pos2 {
            let x = rect.left() + ((s.ts_ms as f64 - t0) / (t1 - t0)) as f32 * rect.width();
            let sign = if s.direction == BurstDirection::Buy {
                -1.0
            } else {
                1.0
            };
            let y =
                mid_y + sign * (s.price_move_bps / max_bps) as f32 * (rect.height() * 0.45 - 6.0);
            pos2(x, y)
        };
        let radius_of = |s: &SweepSample| {
            (3.0 + 13.0 * (s.fill_notional / max_notional).sqrt() as f32).min(16.0)
        };

        let hover = resp.hover_pos();
        let mut best: Option<(&SweepSample, f32)> = None;
        for s in &visible {
            let p = pos_of(s);
            let r = radius_of(s);
            let c = regime_color(s.regime);
            // Ring shows fill share: full ring = fully filled, gap = pulled.
            painter.circle_filled(p, r, c.gamma_multiply(0.30));
            let share = s.fill_share.clamp(0.0, 1.0) as f32;
            arc(&painter, p, r, share, Stroke::new(1.6_f32, c));
            if let Some(h) = hover {
                let d = h.distance(p);
                if d <= r + 3.0 && best.is_none_or(|(_, bd)| d < bd) {
                    best = Some((s, d));
                }
            }
        }

        if let Some((s, _)) = best {
            let p = pos_of(s);
            painter.circle_stroke(p, radius_of(s) + 2.0, Stroke::new(1.0_f32, Color32::WHITE));
            let side = if s.direction == BurstDirection::Buy {
                "BUY"
            } else {
                "SELL"
            };
            let text = format!(
                "{side} {} · {}\nfilled {} over {} level(s), {:.1} ticks\nVWAP {} · slip {:.2}bp\npulled {} · refilled {:.4}\nfill share {:.0}%{}",
                regime_name(s.regime),
                super::format_hms_millis(s.ts_ms),
                compact_notional(s.fill_notional),
                s.levels_walked,
                s.ticks_moved,
                super::format_price(s.vwap, decimals),
                s.slippage_bps,
                compact_notional(s.pulled_notional),
                s.refilled_qty,
                s.fill_share * 100.0,
                if s.truncated { "\n(beyond retained depth)" } else { "" }
            );
            let galley = painter.layout_no_wrap(text, FontId::monospace(10.0), VALUE);
            let size = galley.size() + vec2(12.0, 10.0);
            let mut o = p + vec2(12.0, 12.0);
            if o.x + size.x > rect.right() {
                o.x = p.x - 12.0 - size.x;
            }
            if o.y + size.y > rect.bottom() {
                o.y = (rect.bottom() - size.y).max(rect.top());
            }
            let r = Rect::from_min_size(o, size);
            painter.rect_filled(r, 5.0, Color32::from_rgba_unmultiplied(14, 18, 24, 240));
            painter.galley(r.min + vec2(6.0, 5.0), galley, VALUE);
        }
    }
}

/// CVD (notional) as a filled area with the trade price overlaid on its own scale.
fn draw_cvd(ui: &egui::Ui, rect: Rect, series: &[CvdPoint]) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, PANEL);
    painter.text(
        rect.left_top() + vec2(6.0, 4.0),
        Align2::LEFT_TOP,
        "CVD (taker buy − sell, USDT) · price",
        FontId::proportional(10.0),
        LABEL,
    );
    if series.len() < 2 {
        return;
    }
    let inner = rect.shrink2(vec2(6.0, 16.0)).translate(vec2(0.0, 6.0));
    let base = series[0].cvd_notional;
    let (lo, hi) = series.iter().fold((0.0_f64, 0.0_f64), |(lo, hi), p| {
        let v = p.cvd_notional - base;
        (lo.min(v), hi.max(v))
    });
    let span = (hi - lo).max(1.0);
    let (plo, phi) = series
        .iter()
        .filter(|p| p.price > 0.0)
        .fold((f64::MAX, f64::MIN), |(lo, hi), p| {
            (lo.min(p.price), hi.max(p.price))
        });
    let n = (series.len() - 1) as f32;
    let x = |i: usize| inner.left() + inner.width() * i as f32 / n;
    let y_cvd = |v: f64| inner.bottom() - ((v - lo) / span) as f32 * inner.height();
    let zero_y = y_cvd(0.0);

    // Area, split into above/below the window start so colour shows direction.
    let mut mesh = egui::Mesh::default();
    for (i, p) in series.iter().enumerate() {
        let v = p.cvd_notional - base;
        let c = if v >= 0.0 { UP } else { DOWN }.gamma_multiply(0.22);
        let idx = mesh.vertices.len() as u32;
        mesh.colored_vertex(pos2(x(i), y_cvd(v)), c);
        mesh.colored_vertex(pos2(x(i), zero_y), c.gamma_multiply(0.2));
        if i > 0 {
            mesh.add_triangle(idx - 2, idx - 1, idx);
            mesh.add_triangle(idx - 1, idx, idx + 1);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
    painter.line_segment(
        [pos2(inner.left(), zero_y), pos2(inner.right(), zero_y)],
        Stroke::new(1.0_f32, GRID),
    );
    let line: Vec<Pos2> = series
        .iter()
        .enumerate()
        .map(|(i, p)| pos2(x(i), y_cvd(p.cvd_notional - base)))
        .collect();
    let last = series.last().unwrap().cvd_notional - base;
    painter.add(egui::Shape::line(
        line,
        Stroke::new(1.5_f32, if last >= 0.0 { UP } else { DOWN }),
    ));

    if phi > plo {
        let pspan = phi - plo;
        let price: Vec<Pos2> = series
            .iter()
            .enumerate()
            .filter(|(_, p)| p.price > 0.0)
            .map(|(i, p)| {
                pos2(
                    x(i),
                    inner.bottom() - ((p.price - plo) / pspan) as f32 * inner.height(),
                )
            })
            .collect();
        painter.add(egui::Shape::line(
            price,
            Stroke::new(1.0_f32, PRICE.gamma_multiply(0.7)),
        ));
    }
    painter.text(
        rect.right_top() + vec2(-6.0, 4.0),
        Align2::RIGHT_TOP,
        format!(
            "{}{}",
            if last >= 0.0 { "+" } else { "−" },
            compact_notional(last.abs())
        ),
        FontId::monospace(11.0),
        if last >= 0.0 { UP } else { DOWN },
    );
}

fn arc(painter: &egui::Painter, c: Pos2, r: f32, frac: f32, stroke: Stroke) {
    if frac <= 0.0 {
        return;
    }
    let steps = ((24.0 * frac).ceil() as usize).max(2);
    let start = -std::f32::consts::FRAC_PI_2;
    let pts: Vec<Pos2> = (0..=steps)
        .map(|i| {
            let a = start + std::f32::consts::TAU * frac * i as f32 / steps as f32;
            c + vec2(a.cos(), a.sin()) * r
        })
        .collect();
    painter.add(egui::Shape::line(pts, stroke));
}

fn kpi(ui: &mut egui::Ui, label: &str, value: &str, color: Color32) -> egui::Response {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.label(egui::RichText::new(label).color(LABEL).size(9.0).strong());
        ui.label(
            egui::RichText::new(value)
                .font(FontId::monospace(14.0))
                .color(color),
        );
    })
    .response
    .interact(Sense::hover())
}

fn pill(ui: &mut egui::Ui, label: &str, count: u64, color: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0_f32, color.gamma_multiply(0.6)))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(format!("{label} {count}"))
                    .color(color)
                    .size(11.0),
            );
        })
        .response
        .interact(Sense::hover())
}

fn share_color(share: f64) -> Color32 {
    if share >= 0.8 {
        UP
    } else if share >= 0.5 {
        SWEEP
    } else {
        VACUUM
    }
}
