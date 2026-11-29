//! Time & sales, grouped by taker order.
//!
//! Binance stamps every aggTrade of one taker order with the same transaction
//! time, so prints with the same side and timestamp are one sweep. Grouping
//! them turns a wall of 40 one-lot rows into one row that says what actually
//! happened: size, VWAP, how many levels it walked through.
//!
//! "Big" and "whale" thresholds adapt to the symbol: they are the 90th and
//! 99th percentile of recent row notional, so the tape highlights the same
//! share of activity on BTC and on a small alt. Rows are virtualised
//! (`show_rows`), and only rebuilt when the trade epoch changes.

use super::heatmap_view::{compact_notional, compact_qty};
use super::{format_hms_millis, format_price, StateSnapshot};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Rect, Sense};
use std::collections::VecDeque;
use std::time::Instant;

const LABEL: Color32 = Color32::from_rgb(110, 118, 132);
const VALUE: Color32 = Color32::from_rgb(226, 232, 240);
const BID: Color32 = Color32::from_rgb(52, 211, 153);
const ASK: Color32 = Color32::from_rgb(251, 113, 133);
const ROW_H: f32 = 17.0;
/// Rows kept after grouping and filtering.
pub(super) const MAX_ROWS: usize = 5_000;
/// Rows used to estimate the adaptive thresholds.
const THRESHOLD_SAMPLE: usize = 2_000;
const FRESH_S: f32 = 0.6;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct TapeRow {
    pub ts: u64,
    pub is_buy: bool,
    pub qty: f64,
    pub notional: f64,
    pub lo: f64,
    pub hi: f64,
    pub prints: u32,
}

impl TapeRow {
    pub fn vwap(&self) -> f64 {
        if self.qty > 0.0 {
            self.notional / self.qty
        } else {
            self.lo
        }
    }
}

/// Newest-first rows. With `group`, consecutive prints with the same side and
/// timestamp merge into one row. `min_notional` filters after grouping, so a
/// sweep of many small prints still shows up as the big order it was.
pub(super) fn build_rows(
    trades: &[(u64, f64, f64, bool)],
    group: bool,
    min_notional: Option<f64>,
    cap: usize,
) -> Vec<TapeRow> {
    let mut rows: Vec<TapeRow> = Vec::with_capacity(cap.min(trades.len()));
    let mut open: Option<TapeRow> = None;
    let min = min_notional.filter(|m| m.is_finite()).map(|m| m.max(0.0));
    let push = |row: TapeRow, rows: &mut Vec<TapeRow>| -> bool {
        if min.is_none_or(|m| row.notional >= m) {
            rows.push(row);
        }
        rows.len() >= cap
    };
    for &(ts, price, qty, is_buy) in trades.iter().rev() {
        if cap == 0 {
            break;
        }
        if let Some(r) = open.as_mut() {
            if group && r.ts == ts && r.is_buy == is_buy {
                r.qty += qty;
                r.notional += price * qty;
                r.lo = r.lo.min(price);
                r.hi = r.hi.max(price);
                r.prints += 1;
                continue;
            }
        }
        let next = TapeRow {
            ts,
            is_buy,
            qty,
            notional: price * qty,
            lo: price,
            hi: price,
            prints: 1,
        };
        if let Some(done) = open.replace(next) {
            if push(done, &mut rows) {
                return rows;
            }
        }
    }
    if let Some(done) = open {
        if cap > 0 {
            push(done, &mut rows);
        }
    }
    rows
}

/// (big, whale): the 90th and 99th percentile of row notional.
pub(super) fn thresholds(rows: &[TapeRow]) -> (f64, f64) {
    let mut v: Vec<f64> = rows
        .iter()
        .take(THRESHOLD_SAMPLE)
        .map(|r| r.notional)
        .collect();
    if v.len() < 20 {
        return (f64::INFINITY, f64::INFINITY);
    }
    v.sort_unstable_by(|a, b| a.total_cmp(b));
    let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    (at(0.90), at(0.99))
}

struct Cache {
    epoch: u64,
    group: bool,
    min: Option<f64>,
    rows: Vec<TapeRow>,
    big: f64,
    whale: f64,
}

pub(super) struct TapeView {
    group: bool,
    min_enabled: bool,
    min_input: String,
    cache: Option<Cache>,
    newest_ts: u64,
    arrivals: VecDeque<(u64, Instant)>,
}

impl TapeView {
    pub fn new() -> Self {
        Self {
            group: true,
            min_enabled: false,
            min_input: "10000".to_string(),
            cache: None,
            newest_ts: 0,
            arrivals: VecDeque::new(),
        }
    }

    pub fn reset(&mut self) {
        self.cache = None;
        self.newest_ts = 0;
        self.arrivals.clear();
    }

    /// Draws the tape. Returns true while a new-row highlight is fading.
    pub fn show(&mut self, ui: &mut egui::Ui, state: &StateSnapshot) -> bool {
        let now = Instant::now();
        ui.horizontal(|ui| {
            ui.toggle_value(&mut self.group, egui::RichText::new("Group sweeps").small())
                .on_hover_text("Merge prints of one taker order (same side and time)");
            ui.separator();
            ui.checkbox(&mut self.min_enabled, egui::RichText::new("Min $").small());
            ui.add_enabled(
                self.min_enabled,
                egui::TextEdit::singleline(&mut self.min_input)
                    .desired_width(70.0)
                    .font(egui::TextStyle::Monospace),
            );
        });
        let min = if self.min_enabled {
            self.min_input
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
        } else {
            None
        };

        let stale = self
            .cache
            .as_ref()
            .is_none_or(|c| c.epoch != state.trade_epoch || c.group != self.group || c.min != min);
        if stale {
            let rows = build_rows(&state.trades, self.group, min, MAX_ROWS);
            // Thresholds come from the unfiltered tape so a filter doesn't move them.
            let (big, whale) = if min.is_some() {
                thresholds(&build_rows(
                    &state.trades,
                    self.group,
                    None,
                    THRESHOLD_SAMPLE,
                ))
            } else {
                thresholds(&rows)
            };
            for r in rows.iter().take_while(|r| r.ts > self.newest_ts) {
                if self.newest_ts != 0 {
                    self.arrivals.push_back((r.ts, now));
                }
            }
            if let Some(r) = rows.first() {
                self.newest_ts = self.newest_ts.max(r.ts);
            }
            self.cache = Some(Cache {
                epoch: state.trade_epoch,
                group: self.group,
                min,
                rows,
                big,
                whale,
            });
        }
        while self
            .arrivals
            .front()
            .is_some_and(|(_, t)| now.duration_since(*t).as_secs_f32() > FRESH_S)
        {
            self.arrivals.pop_front();
        }
        let Some(cache) = self.cache.as_ref() else {
            return false;
        };

        let legend = if cache.big.is_finite() {
            format!(
                "{} rows · big ≥ {} · whale ≥ {}",
                cache.rows.len(),
                compact_notional(cache.big),
                compact_notional(cache.whale)
            )
        } else {
            format!("{} rows", cache.rows.len())
        };
        ui.label(egui::RichText::new(legend).color(LABEL).small());

        if cache.rows.is_empty() {
            ui.label(
                egui::RichText::new(if state.trades.is_empty() {
                    "No trades yet."
                } else {
                    "No trades match the filter."
                })
                .color(LABEL)
                .italics(),
            );
            return false;
        }

        // Header.
        let (hdr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 14.0), Sense::hover());
        let cols = Columns::new(hdr);
        let p = ui.painter();
        let hf = FontId::proportional(10.0);
        p.text(
            pos2(cols.time, hdr.center().y),
            Align2::LEFT_CENTER,
            "TIME",
            hf.clone(),
            LABEL,
        );
        p.text(
            pos2(cols.price_r, hdr.center().y),
            Align2::RIGHT_CENTER,
            "PRICE",
            hf.clone(),
            LABEL,
        );
        p.text(
            pos2(cols.size_r, hdr.center().y),
            Align2::RIGHT_CENTER,
            "SIZE",
            hf.clone(),
            LABEL,
        );
        p.text(
            pos2(cols.value_r, hdr.center().y),
            Align2::RIGHT_CENTER,
            "VALUE",
            hf,
            LABEL,
        );

        let arrivals = &self.arrivals;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, ROW_H, cache.rows.len(), |ui, range| {
                let font = FontId::monospace(11.5);
                for i in range {
                    let r = &cache.rows[i];
                    let (row, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::hover());
                    let p = ui.painter();
                    let c = if r.is_buy { BID } else { ASK };
                    let tier = if r.notional >= cache.whale {
                        2
                    } else if r.notional >= cache.big {
                        1
                    } else {
                        0
                    };
                    // Size bar from the right edge, log-scaled up to the whale line.
                    if cache.whale.is_finite() && cache.whale > 0.0 {
                        let f = ((1.0 + r.notional).ln() / (1.0 + cache.whale).ln()).clamp(0.0, 1.0)
                            as f32;
                        let w = row.width() * 0.45 * f * f;
                        p.rect_filled(
                            Rect::from_min_max(
                                pos2(row.right() - w, row.top() + 1.0),
                                pos2(row.right(), row.bottom() - 1.0),
                            ),
                            0.0,
                            c.gamma_multiply(0.10),
                        );
                    }
                    match tier {
                        2 => {
                            p.rect_filled(row, 0.0, c.gamma_multiply(0.30));
                        }
                        1 => {
                            p.rect_filled(row, 0.0, c.gamma_multiply(0.13));
                        }
                        _ => {}
                    }
                    if let Some((_, t)) = arrivals.iter().find(|(ts, _)| *ts == r.ts) {
                        let a = 1.0 - now.duration_since(*t).as_secs_f32() / FRESH_S;
                        p.rect_filled(row, 0.0, VALUE.gamma_multiply(0.10 * a.max(0.0)));
                    }
                    let cols = Columns::new(row);
                    let y = row.center().y;
                    let text_c = if tier == 2 { VALUE } else { c };
                    p.text(
                        pos2(cols.time, y),
                        Align2::LEFT_CENTER,
                        format_hms_millis(r.ts),
                        FontId::monospace(10.5),
                        LABEL,
                    );
                    let price = if r.prints > 1 && r.hi > r.lo {
                        format!(
                            "{}{}",
                            format_price(if r.is_buy { r.hi } else { r.lo }, state.price_decimals),
                            if r.is_buy { "↑" } else { "↓" }
                        )
                    } else {
                        format!("{} ", format_price(r.lo, state.price_decimals))
                    };
                    p.text(
                        pos2(cols.price_r, y),
                        Align2::RIGHT_CENTER,
                        price,
                        font.clone(),
                        text_c,
                    );
                    p.text(
                        pos2(cols.size_r, y),
                        Align2::RIGHT_CENTER,
                        compact_qty(r.qty),
                        font.clone(),
                        if tier > 0 {
                            VALUE
                        } else {
                            VALUE.gamma_multiply(0.75)
                        },
                    );
                    p.text(
                        pos2(cols.value_r, y),
                        Align2::RIGHT_CENTER,
                        compact_notional(r.notional),
                        font.clone(),
                        text_c,
                    );
                    if resp.hovered() {
                        resp.on_hover_ui(|ui| row_tooltip(ui, r, state.price_decimals));
                    }
                }
            });

        !self.arrivals.is_empty()
    }
}

fn row_tooltip(ui: &mut egui::Ui, r: &TapeRow, decimals: usize) {
    ui.label(
        egui::RichText::new(format!(
            "{} {} · {}",
            if r.is_buy { "Buy" } else { "Sell" },
            compact_qty(r.qty),
            compact_notional(r.notional)
        ))
        .color(if r.is_buy { BID } else { ASK }),
    );
    ui.label(format!("VWAP {}", format_price(r.vwap(), decimals)));
    if r.prints > 1 {
        let (from, to) = if r.is_buy { (r.lo, r.hi) } else { (r.hi, r.lo) };
        ui.label(format!(
            "{} prints, {} → {}",
            r.prints,
            format_price(from, decimals),
            format_price(to, decimals)
        ));
    }
}

struct Columns {
    time: f32,
    price_r: f32,
    size_r: f32,
    value_r: f32,
}

impl Columns {
    fn new(r: Rect) -> Self {
        let w = r.width();
        let left = r.left() + 4.0;
        Self {
            time: left,
            price_r: left + (w * 0.50).max(170.0).min(w - 140.0),
            size_r: left + (w * 0.72).max(240.0).min(w - 70.0),
            value_r: r.right() - 6.0,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tape_view_tests.rs"]
mod tests;
