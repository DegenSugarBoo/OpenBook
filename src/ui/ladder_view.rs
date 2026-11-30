//! Price ladder: the live book as a painted DOM.
//!
//! Every row is painted directly (no widgets), so a 60-row ladder costs a few
//! dozen shapes per frame. Bars ease toward their size and the bar scale eases
//! toward the visible maximum, so 100 ms book updates read as motion instead of
//! flicker. A level that grows flashes in its side colour and one that shrinks
//! flashes amber. Walls (much bigger than the visible median) are highlighted.
//! Hovering a row shows what sweeping to that level would cost.

use super::heatmap_view::{compact_notional, compact_qty};
use super::venue_badge::venue_colour;
use super::{aggregate_ladder, format_price, StateSnapshot};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Rect, Sense, Stroke};
use std::collections::HashMap;
use std::time::Instant;

const LABEL: Color32 = Color32::from_rgb(110, 118, 132);
const VALUE: Color32 = Color32::from_rgb(226, 232, 240);
const BID: Color32 = Color32::from_rgb(52, 211, 153);
const ASK: Color32 = Color32::from_rgb(251, 113, 133);
const BID_BAR: Color32 = Color32::from_rgb(20, 83, 63);
const ASK_BAR: Color32 = Color32::from_rgb(105, 34, 52);
const SHRINK: Color32 = Color32::from_rgb(251, 191, 36);
const ROW_BG_ALT: Color32 = Color32::from_rgb(14, 18, 25);
const MID_BG: Color32 = Color32::from_rgb(22, 28, 38);

/// Grouping choices, in ticks.
pub(super) const GROUPS: [u32; 8] = [1, 2, 5, 10, 25, 50, 100, 250];
const ROW_H: f32 = 17.0;
const MID_H: f32 = 24.0;
const MAX_ROWS_PER_SIDE: usize = 150;
const TAU_BAR: f32 = 0.09;
const TAU_SCALE: f32 = 0.35;
const FLASH_S: f32 = 0.38;
/// A level at least this many times the visible median counts as a wall.
pub(super) const WALL_FACTOR: f64 = 4.0;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    is_bid: bool,
    bucket: i64,
}

struct Flash {
    at: Instant,
    grew: bool,
}

pub(super) struct LadderView {
    group_idx: usize,
    show_cumulative: bool,
    last_frame: Option<Instant>,
    last_epoch: u64,
    scale: f32,
    bars: HashMap<Key, f32>,
    prev_qty: HashMap<Key, f64>,
    flashes: HashMap<Key, Flash>,
    last_trade: Option<(f64, bool)>,
}

impl LadderView {
    fn set_group(&mut self, i: usize) {
        self.group_idx = i;
        self.bars.clear();
        self.prev_qty.clear();
        self.flashes.clear();
        self.last_epoch = u64::MAX;
    }

    pub fn new() -> Self {
        Self {
            group_idx: 0,
            show_cumulative: true,
            last_frame: None,
            last_epoch: u64::MAX,
            scale: 0.0,
            bars: HashMap::new(),
            prev_qty: HashMap::new(),
            flashes: HashMap::new(),
            last_trade: None,
        }
    }

    pub fn reset(&mut self) {
        let group_idx = self.group_idx;
        let show_cumulative = self.show_cumulative;
        *self = Self::new();
        self.group_idx = group_idx;
        self.show_cumulative = show_cumulative;
    }

    /// Draws the ladder. Returns true while an animation is in flight.
    pub fn show(&mut self, ui: &mut egui::Ui, state: &StateSnapshot) -> bool {
        let now = Instant::now();
        let dt = self
            .last_frame
            .map_or(0.016, |t| now.duration_since(t).as_secs_f32())
            .min(0.1);
        self.last_frame = Some(now);

        let tick = state.tick_size;
        self.toolbar(ui, state);
        let bucket = tick * GROUPS[self.group_idx] as f64;

        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        let painter = ui.painter_at(rect);
        if (state.bids.is_empty() && state.asks.is_empty()) || tick.is_nan() || tick <= 0.0 {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "Waiting for the book…",
                FontId::proportional(12.0),
                LABEL,
            );
            return false;
        }

        let per_side =
            (((rect.height() - MID_H) / 2.0 / ROW_H).floor() as usize).clamp(1, MAX_ROWS_PER_SIDE);
        let asks = aggregate_ladder(&state.asks, bucket, tick, true, per_side);
        let bids = aggregate_ladder(&state.bids, bucket, tick, false, per_side);
        let key = |is_bid: bool, price: f64| Key {
            is_bid,
            bucket: (price / bucket).round() as i64,
        };
        // Each venue's size per ladder row, for the stacked bars.
        let venue_rows = |is_bid: bool| -> Vec<HashMap<i64, f64>> {
            state
                .sources
                .iter()
                .map(|s| {
                    let side = if is_bid { &s.bids } else { &s.asks };
                    aggregate_ladder(side, bucket, tick, !is_bid, per_side + 4)
                        .into_iter()
                        .map(|(p, q)| ((p / bucket).round() as i64, q))
                        .collect()
                })
                .collect()
        };
        let venue_asks = venue_rows(false);
        let venue_bids = venue_rows(true);
        let shares = |is_bid: bool, price: f64| -> Vec<f64> {
            let k = (price / bucket).round() as i64;
            let maps = if is_bid { &venue_bids } else { &venue_asks };
            maps.iter()
                .map(|m| m.get(&k).copied().unwrap_or(0.0))
                .collect()
        };

        // Flashes: compare against the previous book only when the book moved.
        if state.depth_history_epoch != self.last_epoch {
            let first = self.last_epoch == u64::MAX;
            self.last_epoch = state.depth_history_epoch;
            let mut next = HashMap::with_capacity(asks.len() + bids.len());
            for (is_bid, side) in [(false, &asks), (true, &bids)] {
                for &(price, qty) in side.iter() {
                    let k = key(is_bid, price);
                    if !first {
                        let prev = self.prev_qty.get(&k).copied().unwrap_or(0.0);
                        if let Some(grew) = size_change(prev, qty) {
                            self.flashes.insert(k, Flash { at: now, grew });
                        }
                    }
                    next.insert(k, qty);
                }
            }
            self.prev_qty = next;
        }
        self.flashes
            .retain(|_, f| now.duration_since(f.at).as_secs_f32() < FLASH_S);

        // Bar scale eases toward the visible max so bars don't jump.
        let visible_max = asks
            .iter()
            .chain(bids.iter())
            .map(|&(_, q)| q)
            .fold(0.0f64, f64::max) as f32;
        let ks = 1.0 - (-dt / TAU_SCALE).exp();
        if self.scale <= 0.0 {
            self.scale = visible_max;
        } else {
            // Grow fast (never clip for long), shrink slowly.
            let k = if visible_max > self.scale {
                (ks * 3.0).min(1.0)
            } else {
                ks
            };
            self.scale += (visible_max - self.scale) * k;
        }
        let scale = self.scale.max(f32::EPSILON);

        let median = median_qty(asks.iter().chain(bids.iter()).map(|&(_, q)| q));
        let wall = median * WALL_FACTOR;

        // Columns.
        let font = FontId::monospace(11.5);
        let price_w = painter
            .layout_no_wrap(
                format_price(
                    asks.last().or(bids.first()).map_or(0.0, |r| r.0),
                    state.price_decimals,
                ),
                font.clone(),
                VALUE,
            )
            .size()
            .x
            .max(56.0);
        let size_w = 64.0;
        let pad = 6.0;
        let x_price = rect.left() + pad;
        let x_size_r = x_price + price_w + 8.0 + size_w;
        let bar_left = x_size_r + 8.0;
        let bar_w = (rect.right() - pad - bar_left).max(10.0);

        let mid_top = rect.top() + per_side as f32 * ROW_H;
        let mid_rect = Rect::from_min_size(pos2(rect.left(), mid_top), vec2(rect.width(), MID_H));
        let kb = 1.0 - (-dt / TAU_BAR).exp();
        let mut animating = !self.flashes.is_empty();
        let mut seen: Vec<Key> = Vec::with_capacity(asks.len() + bids.len());
        let hover = response.hover_pos();
        let mut hovered: Option<(bool, usize)> = None;

        let max_cum = |side: &[(f64, f64)]| side.iter().map(|&(_, q)| q).sum::<f64>();
        let cum_scale = max_cum(&asks).max(max_cum(&bids)).max(f64::EPSILON);

        for (is_bid, side) in [(false, &asks), (true, &bids)] {
            let color = if is_bid { BID } else { ASK };
            let bar_color = if is_bid { BID_BAR } else { ASK_BAR };
            let mut cum = 0.0f64;
            for (i, &(price, qty)) in side.iter().enumerate() {
                cum += qty;
                // Asks stack upward from the mid row, bids downward.
                let y = if is_bid {
                    mid_rect.bottom() + i as f32 * ROW_H
                } else {
                    mid_top - (i + 1) as f32 * ROW_H
                };
                let row = Rect::from_min_size(pos2(rect.left(), y), vec2(rect.width(), ROW_H));
                if i % 2 == 1 {
                    painter.rect_filled(row, 0.0, ROW_BG_ALT);
                }
                let k = key(is_bid, price);
                seen.push(k);

                if self.show_cumulative {
                    let w = (cum / cum_scale) as f32 * bar_w;
                    painter.rect_filled(
                        Rect::from_min_size(pos2(bar_left, y + 1.0), vec2(w, ROW_H - 2.0)),
                        0.0,
                        bar_color.gamma_multiply(0.28),
                    );
                }
                let target = (qty as f32 / scale).min(1.0) * bar_w;
                let bar = self.bars.entry(k).or_insert(target);
                *bar += (target - *bar) * kb;
                if (*bar - target).abs() > 0.4 {
                    animating = true;
                }
                let parts = shares(is_bid, price);
                let parts_sum: f64 = parts.iter().sum();
                if parts_sum > 0.0 {
                    // Segregated: the bar split by each venue's share.
                    let mut x = bar_left;
                    for (src, q) in state.sources.iter().zip(&parts) {
                        let w = (*q / parts_sum) as f32 * *bar;
                        if w > 0.0 {
                            painter.rect_filled(
                                Rect::from_min_size(pos2(x, y + 2.0), vec2(w, ROW_H - 4.0)),
                                0.0,
                                venue_colour(src.id.venue).gamma_multiply(0.62),
                            );
                        }
                        x += w;
                    }
                } else {
                    painter.rect_filled(
                        Rect::from_min_size(pos2(bar_left, y + 2.0), vec2(*bar, ROW_H - 4.0)),
                        1.5,
                        bar_color,
                    );
                }

                if let Some(f) = self.flashes.get(&k) {
                    let a = 1.0 - now.duration_since(f.at).as_secs_f32() / FLASH_S;
                    let c = if f.grew { color } else { SHRINK };
                    painter.rect_filled(row, 0.0, c.gamma_multiply(0.22 * a.max(0.0)));
                }

                // Combined book: a venue-coloured notch on the row holding
                // each venue's own best bid/ask, so a crossed book shows who
                // is quoting where.
                if !state.sources.is_empty() {
                    let eps = tick * 1e-6;
                    let mut notch_x = rect.left() + 1.0;
                    for src in state.sources.iter().filter(|s| s.live) {
                        let best = if is_bid { src.best_bid } else { src.best_ask };
                        let here = best > 0.0
                            && if is_bid {
                                best >= price - eps && best < price + bucket - eps
                            } else {
                                best <= price + eps && best > price - bucket + eps
                            };
                        if here {
                            painter.rect_filled(
                                Rect::from_min_size(pos2(notch_x, y + 1.0), vec2(3.0, ROW_H - 2.0)),
                                0.0,
                                venue_colour(src.id.venue),
                            );
                            notch_x += 4.0;
                        }
                    }
                }

                let is_wall = qty >= wall && median > 0.0;
                let is_best = i == 0;
                if is_wall {
                    painter.rect_stroke(
                        row.shrink2(vec2(1.0, 0.5)),
                        2.0,
                        Stroke::new(1.0, color.gamma_multiply(0.55)),
                        egui::StrokeKind::Inside,
                    );
                }
                let text_y = y + ROW_H / 2.0;
                painter.text(
                    pos2(x_price, text_y),
                    Align2::LEFT_CENTER,
                    format_price(price, state.price_decimals),
                    font.clone(),
                    if is_best {
                        color
                    } else {
                        color.gamma_multiply(0.85)
                    },
                );
                painter.text(
                    pos2(x_size_r, text_y),
                    Align2::RIGHT_CENTER,
                    compact_qty(qty),
                    font.clone(),
                    if is_wall || is_best {
                        VALUE
                    } else {
                        VALUE.gamma_multiply(0.7)
                    },
                );
                if let Some(p) = hover {
                    if row.contains(p) {
                        hovered = Some((is_bid, i));
                        painter.rect_stroke(
                            row,
                            0.0,
                            Stroke::new(1.0, VALUE.gamma_multiply(0.35)),
                            egui::StrokeKind::Inside,
                        );
                    }
                }
            }
        }
        self.bars.retain(|k, _| seen.contains(k));

        self.draw_mid(&painter, mid_rect, state, &asks, &bids);

        if let Some((is_bid, i)) = hovered {
            let side = if is_bid { &bids } else { &asks };
            let mid = state.mid_price;
            let level = side[i].0;
            let parts = shares(is_bid, level);
            let (cq, cn) = side[..=i]
                .iter()
                .fold((0.0, 0.0), |(q, n), &(p, l)| (q + l, n + p * l));
            let avg = if cq > 0.0 { cn / cq } else { level };
            let dist_bps = if mid > 0.0 {
                (level - mid).abs() / mid * 1e4
            } else {
                0.0
            };
            let slip_bps = if mid > 0.0 {
                (avg - mid).abs() / mid * 1e4
            } else {
                0.0
            };
            response.on_hover_ui_at_pointer(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "{} {}  ·  {:.1} bps from mid",
                        if is_bid { "Bid" } else { "Ask" },
                        format_price(level, state.price_decimals),
                        dist_bps
                    ))
                    .color(if is_bid { BID } else { ASK }),
                );
                ui.label(format!(
                    "Level: {} ({})",
                    compact_qty(side[i].1),
                    compact_notional(side[i].1 * level)
                ));
                ui.label(format!(
                    "Sweep to here: {} ({})",
                    compact_qty(cq),
                    compact_notional(cn)
                ));
                ui.label(format!(
                    "Avg fill {}  ·  {:.1} bps slippage",
                    format_price(avg, state.price_decimals),
                    slip_bps
                ));
                let total: f64 = parts.iter().sum();
                if total > 0.0 {
                    ui.separator();
                    for (src, q) in state.sources.iter().zip(&parts) {
                        ui.horizontal(|ui| {
                            super::venue_badge::venue_badge(ui, src.id.venue, 14.0);
                            ui.label(format!("{}  ·  {:.0}%", compact_qty(*q), q / total * 100.0));
                        });
                    }
                }
            });
        }
        animating
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, state: &StateSnapshot) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.label(egui::RichText::new("Group").color(LABEL).small());
            for (i, &g) in GROUPS.iter().enumerate() {
                let text = format_price(state.tick_size * g as f64, state.price_decimals);
                let selected = self.group_idx == i;
                let b = egui::Button::selectable(
                    selected,
                    egui::RichText::new(text).monospace().size(10.5),
                );
                if ui
                    .add(b)
                    .on_hover_text(format!("{g} tick(s) per row"))
                    .clicked()
                {
                    self.set_group(i);
                }
            }
            ui.separator();
            ui.toggle_value(
                &mut self.show_cumulative,
                egui::RichText::new("Σ depth").small(),
            )
            .on_hover_text("Shade cumulative depth behind the level bars");
            if !state.sources.is_empty() {
                ui.separator();
                for src in state.sources.iter() {
                    let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                    ui.painter().rect_filled(r, 1.0, venue_colour(src.id.venue));
                    let t = egui::RichText::new(src.id.venue.short()).small();
                    ui.label(if src.live {
                        t.color(VALUE)
                    } else {
                        t.color(LABEL).strikethrough()
                    });
                }
            }
        });
        ui.add_space(2.0);
    }

    fn draw_mid(
        &mut self,
        painter: &egui::Painter,
        r: Rect,
        state: &StateSnapshot,
        asks: &[(f64, f64)],
        bids: &[(f64, f64)],
    ) {
        painter.rect_filled(r, 0.0, MID_BG);
        let tick = state.tick_size;
        if let Some(&(_, price, _, is_buy)) = state.trades.last() {
            self.last_trade = Some((price, is_buy));
        }
        let font = FontId::monospace(12.5);
        if let Some((price, is_buy)) = self.last_trade {
            let c = if is_buy { BID } else { ASK };
            let arrow = if is_buy { "▲" } else { "▼" };
            painter.text(
                pos2(r.left() + 6.0, r.center().y),
                Align2::LEFT_CENTER,
                format!("last {} {arrow}", format_price(price, state.price_decimals)),
                font.clone(),
                c,
            );
        }
        let (best_ask, best_bid) = (
            state.asks.first().map(|l| l.0),
            state.bids.first().map(|l| l.0),
        );
        if let (Some(a), Some(b)) = (best_ask, best_bid) {
            let spread = a - b;
            let mid = (a + b) / 2.0;
            let ticks = (spread / tick).round() as i64;
            let bps = if mid > 0.0 { spread / mid * 1e4 } else { 0.0 };
            painter.text(
                pos2(r.right() - 6.0, r.center().y),
                Align2::RIGHT_CENTER,
                if spread < 0.0 {
                    format!("crossed {}t · {:.2}bp", -ticks, -bps)
                } else {
                    format!("spread {ticks}t · {bps:.2}bp")
                },
                FontId::monospace(10.5),
                // Venues disagree on price: an arbitrage gap, not an error.
                if spread < 0.0 { SHRINK } else { LABEL },
            );
        }
        // Thin imbalance bar of the visible ladder along the bottom edge.
        let bq: f64 = bids.iter().map(|l| l.1).sum();
        let aq: f64 = asks.iter().map(|l| l.1).sum();
        if bq + aq > 0.0 {
            let share = (bq / (bq + aq)) as f32;
            let y = r.bottom() - 2.0;
            let split = r.left() + r.width() * share;
            painter.line_segment(
                [pos2(r.left(), y), pos2(split, y)],
                Stroke::new(2.0, BID.gamma_multiply(0.7)),
            );
            painter.line_segment(
                [pos2(split, y), pos2(r.right(), y)],
                Stroke::new(2.0, ASK.gamma_multiply(0.7)),
            );
        }
    }
}

/// `Some(true)` if a level grew, `Some(false)` if it shrank, `None` if it is
/// effectively unchanged (relative change under 0.5%).
pub(super) fn size_change(prev: f64, now: f64) -> Option<bool> {
    let diff = now - prev;
    if diff.abs() <= prev.max(now) * 0.005 {
        None
    } else {
        Some(diff > 0.0)
    }
}

pub(super) fn median_qty(qtys: impl Iterator<Item = f64>) -> f64 {
    let mut v: Vec<f64> = qtys.filter(|q| *q > 0.0).collect();
    if v.is_empty() {
        return 0.0;
    }
    let mid = v.len() / 2;
    let (_, m, _) = v.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
    *m
}

#[cfg(test)]
#[path = "../../tests/unit/ladder_view_tests.rs"]
mod tests;
