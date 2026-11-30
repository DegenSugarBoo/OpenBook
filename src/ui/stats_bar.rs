//! The market stats strip under the header: one compact chip per signal.
//!
//! Every value comes from `MetricsSnapshot` (exchange-time windows, scale-free
//! where it matters). Gauges ease toward their targets so 100 ms book updates
//! read as motion rather than flicker; the mid price flashes on each tick.

use super::heatmap_view::{compact_notional, compact_qty};
use super::{format_price, StateSnapshot};
use crate::metrics::{CvdPoint, MetricsSnapshot, BAND_BPS};
use eframe::egui::{self, pos2, vec2, Color32, FontId, Rect, Sense, Stroke};
use std::collections::HashMap;
use std::time::Instant;

const LABEL: Color32 = Color32::from_rgb(110, 118, 132);
const VALUE: Color32 = Color32::from_rgb(226, 232, 240);
const UP: Color32 = Color32::from_rgb(52, 211, 153);
const DOWN: Color32 = Color32::from_rgb(251, 113, 133);
const DIM: Color32 = Color32::from_rgb(70, 78, 92);
const WARN: Color32 = Color32::from_rgb(251, 191, 36);
const DIVIDER: Color32 = Color32::from_rgb(30, 37, 48);
const TAU_GAUGE: f32 = 0.12;
const FLASH_MS: f32 = 450.0;

pub(super) struct StatsBar {
    last_frame: Option<Instant>,
    last_mid: f64,
    flash_up: bool,
    flash_at: Option<Instant>,
    imbalance: f32,
    buy_share: f32,
    /// Market the tile widths belong to.
    market: String,
    /// Settled (inner, outer) width per tile; they only grow within a market.
    widths: HashMap<&'static str, (f32, f32)>,
}

/// Tiles by importance: when the strip is too narrow the last ones are hidden
/// rather than wrapped onto a second row.
const PRIORITY: [&str; 11] = [
    "MID",
    "SPREAD",
    "BOOK ±10bp",
    "CVD 1m",
    "FLOW 10s",
    "OI",
    "FUNDING",
    "LIQ 5m",
    "MICRO",
    "OFI 10s",
    "FEED",
];

struct Strip<'a> {
    widths: &'a mut HashMap<&'static str, (f32, f32)>,
    visible: Vec<&'static str>,
    reserve: f32,
}

impl StatsBar {
    pub fn new() -> Self {
        Self {
            last_frame: None,
            last_mid: 0.0,
            flash_up: true,
            flash_at: None,
            imbalance: 0.0,
            buy_share: 0.5,
            market: String::new(),
            widths: HashMap::new(),
        }
    }

    /// Draws the strip. Returns true while an animation is in flight.
    pub fn show(&mut self, ui: &mut egui::Ui, state: &StateSnapshot) -> bool {
        let now = Instant::now();
        let dt = self
            .last_frame
            .map_or(0.016, |t| now.duration_since(t).as_secs_f32())
            .min(0.1);
        self.last_frame = Some(now);
        let k = 1.0 - (-dt / TAU_GAUGE).exp();
        let m = &state.metrics;

        let mid = if m.touch.valid {
            m.touch.mid
        } else {
            state.mid_price
        };
        if mid > 0.0 && self.last_mid > 0.0 && (mid - self.last_mid).abs() > f64::EPSILON {
            self.flash_up = mid > self.last_mid;
            self.flash_at = Some(now);
        }
        if mid > 0.0 {
            self.last_mid = mid;
        }
        let band = m.bands[1];
        self.imbalance += (band.imbalance as f32 - self.imbalance) * k;
        let flow = m.flow[1];
        let total = flow.buy_notional + flow.sell_notional;
        let share = if total > 0.0 {
            (flow.buy_notional / total) as f32
        } else {
            0.5
        };
        self.buy_share += (share - self.buy_share) * k;

        let mut animating = (band.imbalance as f32 - self.imbalance).abs() > 1e-3
            || (share - self.buy_share).abs() > 1e-3;

        let market = format!("{}|{}", state.base_asset, state.tick_size);
        if market != self.market {
            // New market: every tile sizes itself afresh.
            self.market = market;
            self.widths.clear();
        }
        let present = |l: &str| match l {
            "FUNDING" => state.mark.ts_ms > 0,
            "OI" => state.oi_notional > 0.0,
            _ => true,
        };
        let avail = ui.available_width();
        let mut used = 0.0;
        let mut visible = Vec::new();
        for l in PRIORITY.into_iter().filter(|l| present(l)) {
            let w = self.widths.get(l).map_or(90.0, |w| w.1);
            if used + w <= avail {
                used += w;
                visible.push(l);
            }
        }
        let mut strip = Strip {
            widths: &mut self.widths,
            visible,
            reserve: 0.0,
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

            // MID with tick flash.
            let flash = self
                .flash_at
                .map(|t| 1.0 - (now.duration_since(t).as_secs_f32() * 1e3 / FLASH_MS))
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            animating |= flash > 0.0;
            let base = if self.flash_up { UP } else { DOWN };
            let mid_color = lerp(VALUE, base, 0.35 + 0.65 * flash);
            strip.tile(ui, "MID", |ui| {
                mono(ui, &format_price(mid, state.price_decimals), mid_color, 14.0);
                // Always laid out so the chip's width never changes with the flash.
                mono(ui, if self.flash_up { "▲" } else { "▼" }, base.gamma_multiply(flash), 11.0);
            })
            .on_hover_text("Mid price; flashes on every change");

            strip.tile(ui, "SPREAD", |ui| {
                if m.touch.valid {
                    mono(ui, &format!("{:.0}t", m.touch.spread_ticks), VALUE, 12.0);
                    mono(ui, &format!("{:.2}bp", m.touch.spread_bps), LABEL, 11.0);
                } else {
                    mono(ui, "—", DIM, 12.0);
                }
            })
            .on_hover_text("Best ask − best bid, in ticks and basis points of mid");

            strip.tile(ui, "MICRO", |ui| {
                let v = m.touch.micro_minus_mid_bps;
                mono(ui, &format!("{v:+.2}bp"), signed_color(v, 0.05), 12.0);
            })
            .on_hover_text(
                "Microprice − mid (bps). Microprice weights the touch by the opposite side's size:\n\
                 positive = more size bid than offered, pressure up.",
            );

            strip.tile(ui, "BOOK ±10bp", |ui| {
                gauge(ui, self.imbalance * 0.5 + 0.5, 70.0);
                let pct = self.imbalance * 100.0;
                mono(ui, &format!("{pct:+.0}%"), signed_color(pct as f64, 5.0), 12.0);
            })
            .on_hover_ui(|ui| band_tooltip(ui, m));

            strip.tile(ui, "CVD 1m", |ui| {
                let (delta, series) = cvd_window(&m.cvd_series, 60_000);
                mono(ui, &signed_notional(delta), signed_color(delta, 1.0), 12.0);
                sparkline(ui, series, 64.0);
            })
            .on_hover_text(format!(
                "Cumulative taker buy − sell notional over the last minute.\nSession: {} ({} {})",
                signed_notional(m.cvd_notional),
                if m.cvd_qty >= 0.0 { "+" } else { "" },
                compact_qty(m.cvd_qty)
            ));

            strip.tile(ui, "FLOW 10s", |ui| {
                mono(ui, &trade_rate(flow.trades_per_sec), VALUE, 12.0);
                gauge(ui, self.buy_share, 44.0);
                let buy = if total > 0.0 {
                    format!("{:.0}% buy", self.buy_share * 100.0)
                } else {
                    "no trades".into()
                };
                mono(ui, &buy, LABEL, 11.0);
            })
            .on_hover_text(format!(
                "Real executions per second (Σ l−f+1 of aggTrades) over 10 s.\n\
                 Buy {} · Sell {} · avg trade {}",
                compact_notional(flow.buy_notional),
                compact_notional(flow.sell_notional),
                compact_notional(flow.avg_trade_notional)
            ));

            strip.tile(ui, "OFI 10s", |ui| {
                let v = m.ofi[0].ofi_norm;
                mono(ui, &format!("{v:+.2}"), signed_color(v, 0.1), 12.0);
            })
            .on_hover_text(format!(
                "Order-flow imbalance at the touch (Cont–Kukanov–Stoikov), normalised by\n\
                 average touch depth. Captures adds and cancels, not just trades.\n\
                 10 s: {:+.3} · 60 s: {:+.3} ({} updates)",
                m.ofi[0].ofi, m.ofi[1].ofi, m.ofi[1].events
            ));

            if state.mark.ts_ms > 0 {
                let rate = state.mark.funding_rate * 100.0;
                let to_next = state.mark.next_funding_ms.saturating_sub(state.mark.ts_ms) / 1000;
                strip.tile(ui, "FUNDING", |ui| {
                    mono(ui, &format!("{rate:+.4}%"), signed_color(rate, 0.01), 12.0);
                    mono(
                        ui,
                        &format!("{:02}:{:02}", to_next / 3600, (to_next % 3600) / 60),
                        LABEL,
                        11.0,
                    );
                })
                .on_hover_text(format!(
                    "Funding rate for the current interval; longs pay shorts when positive.\n\
                     Next funding in {}h {:02}m. Mark {} · index {} (basis {:+.1} bps).",
                    to_next / 3600,
                    (to_next % 3600) / 60,
                    format_price(state.mark.mark_price, state.price_decimals),
                    format_price(state.mark.index_price, state.price_decimals),
                    if state.mark.index_price > 0.0 {
                        (state.mark.mark_price / state.mark.index_price - 1.0) * 1e4
                    } else {
                        0.0
                    }
                ));
            }

            if state.oi_notional > 0.0 {
                strip.tile(ui, "OI", |ui| {
                    mono(ui, &compact_notional(state.oi_notional), VALUE, 12.0);
                    if let Some(d) = state.oi_delta_5m {
                        mono(ui, &format!("{:+.2}%", d * 100.0), signed_color(d, 0.0005), 11.0);
                    }
                })
                .on_hover_text(
                    "Open interest valued at mark, polled every 10 s.\n\
                     Change over 5 min: rising OI with price = new positions; falling = closing.",
                );
            }

            strip.reserve(ui, "L $99.9M S $99.9M");
            strip.tile(ui, "LIQ 5m", |ui| {
                let l = m.liq[1];
                if l.count == 0 {
                    mono(ui, "—", DIM, 12.0);
                } else {
                    mono(ui, &format!("L {}", compact_notional(l.long_notional)), DOWN, 12.0);
                    mono(ui, &format!("S {}", compact_notional(l.short_notional)), UP, 12.0);
                }
            })
            .on_hover_text("Forced liquidations: L = longs liquidated (forced sells), S = shorts");

            let lat = m.latency;
            // Combined book: the slowest venue that reports latency.
            let venue_lat: Vec<_> = state
                .sources
                .iter()
                .filter_map(|s| Some((s.id.venue, s.latency?)))
                .collect();
            let worst = venue_lat
                .iter()
                .map(|&(_, l)| l)
                .max_by(|a, b| a.0.total_cmp(&b.0));
            strip.reserve(ui, "999ms p95 999");
            let feed = strip.tile(ui, "FEED", |ui| {
                let (text, color) = if !state.sources.is_empty() {
                    match worst {
                        Some((med, _)) => (
                            format!("{med:.0}ms"),
                            if med > 250.0 { WARN } else { VALUE },
                        ),
                        None => ("—".into(), DIM),
                    }
                } else if lat.stale {
                    (format!("STALE {:.1}s", lat.since_last_depth_ms as f64 / 1e3), DOWN)
                } else if lat.valid {
                    let c = if lat.median_ms > 250.0 { WARN } else { VALUE };
                    (format!("{:.0}ms", lat.median_ms), c)
                } else if state.latency_ms >= 0 {
                    (format!("{}ms", state.latency_ms), VALUE)
                } else {
                    ("—".into(), DIM)
                };
                mono(ui, &text, color, 12.0);
                if !state.sources.is_empty() {
                    if let Some((_, p95)) = worst {
                        mono(ui, &format!("p95 {p95:.0}"), LABEL, 11.0);
                    }
                } else if lat.valid && !lat.stale {
                    mono(ui, &format!("p95 {:.0}", lat.p95_ms), LABEL, 11.0);
                }
            });
            if state.sources.is_empty() {
                feed.on_hover_text(format!(
                    "Exchange event → local receive latency (rolling median / p95 of {} depth events).\n\
                     Clock offset {} ms.",
                    lat.samples, lat.offset_ms
                ));
            } else {
                let mut tip = String::from(
                    "Exchange event → local receive latency, slowest venue shown.\n",
                );
                for s in state.sources.iter() {
                    match s.latency {
                        Some((med, p95)) => {
                            tip += &format!("\n{}: {med:.0}ms (p95 {p95:.0})", s.id.venue.short())
                        }
                        None => tip += &format!("\n{}: n/a (no exchange clock)", s.id.venue.short()),
                    }
                }
                feed.on_hover_text(tip);
            }
        });
        animating
    }
}

/// Trades per second: whole numbers, with a decimal below 10/s so a thin
/// market doesn't read "0/s".
pub(super) fn trade_rate(per_sec: f64) -> String {
    if per_sec > 0.0 && per_sec < 10.0 {
        format!("{per_sec:.1}/s")
    } else {
        format!("{per_sec:.0}/s")
    }
}

impl Strip<'_> {
    /// Body width the next tile keeps room for, so a value that appears later
    /// (the first liquidation, a slow feed) doesn't widen it.
    fn reserve(&mut self, ui: &egui::Ui, template: &str) {
        self.reserve = ui
            .painter()
            .layout_no_wrap(template.into(), FontId::monospace(12.0), VALUE)
            .size()
            .x;
    }

    /// A label over its value, with a hairline divider on the right. Hidden
    /// tiles take no space.
    fn tile(
        &mut self,
        ui: &mut egui::Ui,
        label: &'static str,
        body: impl FnOnce(&mut egui::Ui),
    ) -> egui::Response {
        let reserve = std::mem::take(&mut self.reserve);
        if !self.visible.contains(&label) {
            return ui.allocate_response(egui::Vec2::ZERO, Sense::hover());
        }
        let (inner_w, outer_w) = self.widths.get(label).copied().unwrap_or((0.0, 0.0));
        let mut content_w = 0.0;
        let resp = egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(12, 2))
            .show(ui, |ui| {
                let r = ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(5.0, 1.0);
                    ui.set_min_width(inner_w);
                    ui.label(egui::RichText::new(label).color(LABEL).size(9.0));
                    ui.horizontal(|ui| {
                        ui.set_min_height(18.0);
                        body(ui);
                        if ui.min_rect().width() < reserve {
                            ui.set_min_width(reserve);
                        }
                    });
                });
                content_w = r.response.rect.width();
            })
            .response;
        let x = resp.rect.right();
        ui.painter().line_segment(
            [
                pos2(x, resp.rect.top() + 6.0),
                pos2(x, resp.rect.bottom() - 6.0),
            ],
            Stroke::new(1.0_f32, DIVIDER),
        );
        self.widths.insert(
            label,
            (inner_w.max(content_w), outer_w.max(resp.rect.width())),
        );
        resp.interact(Sense::hover())
    }
}

fn mono(ui: &mut egui::Ui, text: &str, color: Color32, size: f32) {
    ui.label(
        egui::RichText::new(text)
            .font(FontId::monospace(size))
            .color(color),
    );
}

fn signed_color(v: f64, dead: f64) -> Color32 {
    if v > dead {
        UP
    } else if v < -dead {
        DOWN
    } else {
        VALUE
    }
}

fn signed_notional(v: f64) -> String {
    if v >= 0.0 {
        format!("+{}", compact_notional(v))
    } else {
        format!("−{}", compact_notional(-v))
    }
}

/// A bid/ask split bar: `frac` of the width is bid (green), the rest ask.
fn gauge(ui: &mut egui::Ui, frac: f32, width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 8.0), Sense::hover());
    let p = ui.painter();
    let split = rect.left() + rect.width() * frac.clamp(0.0, 1.0);
    p.rect_filled(
        Rect::from_min_max(rect.min, pos2(split, rect.bottom())),
        2.0,
        UP.gamma_multiply(0.85),
    );
    p.rect_filled(
        Rect::from_min_max(pos2(split, rect.top()), rect.max),
        2.0,
        DOWN.gamma_multiply(0.85),
    );
    p.line_segment(
        [
            pos2(rect.center().x, rect.top() - 1.0),
            pos2(rect.center().x, rect.bottom() + 1.0),
        ],
        Stroke::new(1.0_f32, Color32::from_white_alpha(90)),
    );
}

/// CVD notional change over the last `window_ms`, and the points in that window.
fn cvd_window(series: &[CvdPoint], window_ms: u64) -> (f64, &[CvdPoint]) {
    let Some(last) = series.last() else {
        return (0.0, series);
    };
    let cut = last.ts_ms.saturating_sub(window_ms);
    let start = series.partition_point(|p| p.ts_ms < cut);
    let window = &series[start..];
    let delta = window
        .first()
        .map_or(0.0, |f| last.cvd_notional - f.cvd_notional);
    (delta, window)
}

fn sparkline(ui: &mut egui::Ui, series: &[CvdPoint], width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 14.0), Sense::hover());
    if series.len() < 2 {
        return;
    }
    let (lo, hi) = series.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| {
        (lo.min(p.cvd_notional), hi.max(p.cvd_notional))
    });
    let span = (hi - lo).max(1e-9);
    let n = series.len() as f32 - 1.0;
    let pts: Vec<egui::Pos2> = series
        .iter()
        .enumerate()
        .map(|(i, p)| {
            pos2(
                rect.left() + rect.width() * i as f32 / n,
                rect.bottom() - ((p.cvd_notional - lo) / span) as f32 * rect.height(),
            )
        })
        .collect();
    let rising = series.last().unwrap().cvd_notional >= series[0].cvd_notional;
    ui.painter().add(egui::Shape::line(
        pts,
        Stroke::new(1.3_f32, if rising { UP } else { DOWN }),
    ));
}

fn band_tooltip(ui: &mut egui::Ui, m: &MetricsSnapshot) {
    ui.label("Resting liquidity near mid (USDT notional)");
    egui::Grid::new("bands").striped(true).show(ui, |ui| {
        ui.label("band");
        ui.label("bids");
        ui.label("asks");
        ui.label("imbalance");
        ui.end_row();
        for (b, bps) in m.bands.iter().zip(BAND_BPS) {
            ui.label(format!("±{bps:.0} bp"));
            ui.colored_label(UP, compact_notional(b.bid_notional));
            ui.colored_label(DOWN, compact_notional(b.ask_notional));
            ui.label(format!("{:+.0}%", b.imbalance * 100.0));
            ui.end_row();
        }
    });
}

fn lerp(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}
