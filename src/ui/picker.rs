//! The market picker: venue tabs, fuzzy search, lookback-based change and
//! volume columns, sortable headers, recent markets and a virtualised list.
//!
//! Rows are rebuilt only when the query, venue, sort, lookback or ticker data
//! change, and at most twice a second for ticker updates. The selection follows
//! the symbol (not the row index), so re-sorting under the cursor never jumps.

use std::time::{Duration, Instant};

use eframe::egui::{
    self, pos2, text::LayoutJob, vec2, Align2, Color32, FontId, Rect, Sense, Stroke, TextFormat,
};

use super::venue_badge::{badge_width, paint_badge, venue_colour};
use crate::market::{MarketId, Venue};
use crate::models::{LiveTicker, PickerSharedState, PickerStatus};

const WIDTH: f32 = 640.0;
const ROW_H: f32 = 24.0;
const VISIBLE_ROWS: f32 = 14.0;
const REFRESH: Duration = Duration::from_millis(500);
const RECENTS_KEPT: usize = 8;

const BG_SEL: Color32 = Color32::from_rgb(34, 44, 64);
const BG_HOVER: Color32 = Color32::from_rgb(24, 30, 42);
const TEXT: Color32 = Color32::from_rgb(226, 232, 240);
const DIM: Color32 = Color32::from_rgb(110, 118, 132);
const FAINT: Color32 = Color32::from_rgb(70, 78, 92);
const MATCH: Color32 = Color32::from_rgb(255, 196, 70);
const UP: Color32 = Color32::from_rgb(52, 211, 153);
const DOWN: Color32 = Color32::from_rgb(251, 113, 133);

/// Change and volume lookbacks: label and window.
pub const LOOKBACKS: [(&str, u64); 5] = [
    ("5m", 300_000),
    ("15m", 900_000),
    ("1h", 3_600_000),
    ("4h", 14_400_000),
    ("24h", 86_400_000),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Symbol,
    Price,
    Change,
    Volume,
}

#[derive(Clone, Debug)]
pub struct Row {
    /// What is shown and connected to.
    pub symbol: String,
    /// The ticker map key (differs from `symbol` on the combined venue).
    pub key: String,
    pub base: String,
    pub last: f64,
    pub change: f64,
    pub change_cover: f32,
    pub volume: f64,
    pub vol_cover: f32,
    score: i32,
    /// Byte range of the query inside `symbol`.
    hit: Option<(usize, usize)>,
}

/// Match score of `query` (upper case) against a symbol and base; -1 = no match.
pub fn score(sym: &str, base: &str, query: &str) -> (i32, Option<(usize, usize)>) {
    if query.is_empty() {
        return (0, None);
    }
    if sym == query || base == query {
        let at = sym.find(query);
        return (300, at.map(|a| (a, a + query.len())));
    }
    if sym.starts_with(query) {
        return (200, Some((0, query.len())));
    }
    if base.starts_with(query) {
        return (180, sym.find(query).map(|a| (a, a + query.len())));
    }
    if let Some(a) = sym.find(query) {
        return (120, Some((a, a + query.len())));
    }
    if base.contains(query) {
        return (100, None);
    }
    let mut qi = query.chars().peekable();
    for ch in sym.chars() {
        if qi.peek() == Some(&ch) {
            qi.next();
        }
    }
    if qi.peek().is_none() {
        (30, None)
    } else {
        (-1, None)
    }
}

/// Rows for `state`, filtered by `query` and sorted. `combined` maps the USD-M
/// catalog onto combined symbols (the base asset of each USDT perp).
pub fn build_rows(
    state: &PickerSharedState,
    query: &str,
    sort: SortKey,
    desc: bool,
    window_ms: u64,
    combined: bool,
) -> Vec<Row> {
    let q = query.trim().to_uppercase();
    let mut rows: Vec<Row> = Vec::with_capacity(state.catalog.len());
    for e in &state.catalog {
        if combined && e.quote_asset != "USDT" {
            continue;
        }
        let symbol = if combined {
            e.base_asset.clone()
        } else {
            e.symbol.clone()
        };
        let (score, hit) = score(&symbol.to_uppercase(), &e.base_asset.to_uppercase(), &q);
        if score < 0 {
            continue;
        }
        let t = state.live_tickers.get(&e.symbol);
        let (change, change_cover) = t.map_or((0.0, 0.0), |t| t.change_over(window_ms));
        let (volume, vol_cover) = t.map_or((0.0, 0.0), |t| t.volume_over(window_ms));
        rows.push(Row {
            key: e.symbol.clone(),
            base: e.base_asset.clone(),
            last: t.map_or(0.0, |t| t.last_price),
            change,
            change_cover,
            volume,
            vol_cover,
            score,
            hit,
            symbol,
        });
    }
    rows.sort_by(|a, b| {
        use std::cmp::Ordering::Equal;
        let by_score = b.score.cmp(&a.score);
        if by_score != Equal {
            return by_score;
        }
        let ord = match sort {
            SortKey::Symbol => a.symbol.cmp(&b.symbol),
            SortKey::Price => a.last.total_cmp(&b.last),
            SortKey::Change => a.change.total_cmp(&b.change),
            SortKey::Volume => a.volume.total_cmp(&b.volume),
        };
        let ord = if desc { ord.reverse() } else { ord };
        ord.then_with(|| b.volume.total_cmp(&a.volume))
    });
    rows
}

/// Price with about six significant figures.
pub fn format_last(p: f64) -> String {
    if p <= 0.0 || !p.is_finite() {
        return "—".into();
    }
    let dec = (5 - p.log10().floor() as i32).clamp(2, 10) as usize;
    format!("{p:.dec$}")
}

pub enum Action {
    None,
    Pick(MarketId),
    Venue(Venue),
    Close,
}

pub struct Picker {
    pub open: bool,
    pub query: String,
    pub recents: Vec<MarketId>,
    rows: Vec<Row>,
    sel: usize,
    sel_symbol: Option<String>,
    scroll_to_sel: bool,
    sort: SortKey,
    desc: bool,
    lookback: usize,
    built_for: Option<(u64, String, Venue, SortKey, bool, usize)>,
    built_at: Option<Instant>,
}

impl Picker {
    pub fn new() -> Self {
        Self {
            open: false,
            query: String::new(),
            recents: Vec::new(),
            rows: Vec::new(),
            sel: 0,
            sel_symbol: None,
            scroll_to_sel: false,
            sort: SortKey::Volume,
            desc: true,
            lookback: 4,
            built_for: None,
            built_at: None,
        }
    }

    pub fn remember(&mut self, id: &MarketId) {
        self.recents.retain(|r| r != id);
        self.recents.insert(0, id.clone());
        self.recents.truncate(RECENTS_KEPT);
    }

    /// Opens with an empty query, the selection on the first row.
    pub fn open_fresh(&mut self) {
        self.open = true;
        self.query.clear();
        self.sel = 0;
        self.sel_symbol = None;
        self.scroll_to_sel = true;
    }

    /// Rebuilds the rows when anything they depend on changed.
    pub fn refresh(&mut self, venue: Venue, state: &PickerSharedState) {
        let key = (
            state.ticker_epoch,
            self.query.clone(),
            venue,
            self.sort,
            self.desc,
            self.lookback,
        );
        let Some(old) = &self.built_for else {
            return self.rebuild(key, venue, state);
        };
        let only_tickers =
            old.1 == key.1 && old.2 == key.2 && old.3 == key.3 && old.4 == key.4 && old.5 == key.5;
        if old.0 == key.0 && only_tickers {
            return;
        }
        // Ticker-only changes are throttled; anything the user did is not.
        if only_tickers && self.built_at.is_some_and(|t| t.elapsed() < REFRESH) {
            return;
        }
        let query_changed = old.1 != key.1 || old.2 != key.2;
        self.rebuild(key, venue, state);
        if query_changed {
            self.sel = 0;
            self.sel_symbol = self.rows.first().map(|r| r.symbol.clone());
            self.scroll_to_sel = true;
        }
    }

    fn rebuild(
        &mut self,
        key: (u64, String, Venue, SortKey, bool, usize),
        venue: Venue,
        state: &PickerSharedState,
    ) {
        self.rows = build_rows(
            state,
            &self.query,
            self.sort,
            self.desc,
            LOOKBACKS[self.lookback].1,
            venue == Venue::Combined,
        );
        self.built_for = Some(key);
        self.built_at = Some(Instant::now());
        // Keep the selection on the same symbol across re-sorts.
        let found = self
            .sel_symbol
            .as_ref()
            .and_then(|s| self.rows.iter().position(|r| &r.symbol == s));
        self.sel = found.unwrap_or(0).min(self.rows.len().saturating_sub(1));
        self.sel_symbol = self.rows.get(self.sel).map(|r| r.symbol.clone());
    }

    fn select(&mut self, idx: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.sel = idx.min(self.rows.len() - 1);
        self.sel_symbol = Some(self.rows[self.sel].symbol.clone());
        self.scroll_to_sel = true;
    }

    /// Keyboard: arrows and page keys move, Enter opens, Esc closes and
    /// Tab / Shift+Tab switch venue.
    pub fn keys(&mut self, ctx: &egui::Context, venue: Venue) -> Action {
        let (down, up, pgdn, pgup, enter, esc, tab, shift) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::PageDown),
                i.key_pressed(egui::Key::PageUp),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::Tab),
                i.modifiers.shift,
            )
        });
        let page = VISIBLE_ROWS as usize - 1;
        if down {
            self.select(self.sel + 1);
        }
        if up {
            self.select(self.sel.saturating_sub(1));
        }
        if pgdn {
            self.select(self.sel + page);
        }
        if pgup {
            self.select(self.sel.saturating_sub(page));
        }
        if esc {
            return Action::Close;
        }
        if tab {
            let all = Venue::ALL;
            let i = all.iter().position(|v| *v == venue).unwrap_or(0);
            let n = all.len();
            let next = if shift { (i + n - 1) % n } else { (i + 1) % n };
            return Action::Venue(all[next]);
        }
        if enter {
            let typed = self.query.trim();
            let symbol = match self.rows.get(self.sel) {
                Some(r) => r.symbol.clone(),
                None if !typed.is_empty() => typed.to_string(),
                None => return Action::Close,
            };
            return Action::Pick(MarketId::new(venue, &symbol));
        }
        Action::None
    }

    /// Draws the popup under `anchor`. Returns the action and the popup rect.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        anchor: Rect,
        venue: Venue,
        state: &PickerSharedState,
    ) -> (Action, Rect) {
        let mut action = Action::None;
        let resp = egui::Area::new(egui::Id::unique("market_picker"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos2(anchor.left() - 40.0, anchor.bottom() + 4.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(WIDTH);
                        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                        self.venue_tabs(ui, venue, state, &mut action);
                        self.controls(ui, &mut action);
                        self.header(ui, venue);
                        self.list(ui, venue, state, &mut action);
                        self.footer(ui, state);
                    });
            });
        (action, resp.response.rect)
    }

    fn venue_tabs(
        &mut self,
        ui: &mut egui::Ui,
        venue: Venue,
        state: &PickerSharedState,
        action: &mut Action,
    ) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for v in Venue::ALL {
                let h = 18.0;
                let w = badge_width(ui.painter(), v, h) + 10.0;
                let (rect, r) = ui.allocate_exact_size(vec2(w, h + 8.0), Sense::click());
                let on = v == venue;
                let p = ui.painter();
                if on {
                    p.rect_filled(rect, 5.0, BG_SEL);
                    p.line_segment(
                        [
                            pos2(rect.left() + 4.0, rect.bottom() - 1.0),
                            pos2(rect.right() - 4.0, rect.bottom() - 1.0),
                        ],
                        Stroke::new(2.0, venue_colour(v)),
                    );
                } else if r.hovered() {
                    p.rect_filled(rect, 5.0, BG_HOVER);
                }
                let mut painter = p.clone();
                if !(on || r.hovered()) {
                    painter.set_opacity(0.55);
                }
                paint_badge(
                    &painter,
                    pos2(rect.left() + 5.0, rect.center().y - 1.0),
                    v,
                    h,
                );
                if r.on_hover_text(format!("{}  (Tab / Shift+Tab)", v.label()))
                    .clicked()
                    && !on
                {
                    *action = Action::Venue(v);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (dot, colour) = match &state.status {
                    PickerStatus::Live => ("●", UP),
                    PickerStatus::Loading => ("◌ loading", MATCH),
                    PickerStatus::Stale => ("◌ stale", MATCH),
                    PickerStatus::Reconnecting => ("↻", MATCH),
                    PickerStatus::Error(_) => ("✗", DOWN),
                };
                let r = ui.label(egui::RichText::new(dot).color(colour).small());
                if let PickerStatus::Error(e) = &state.status {
                    r.on_hover_text(e);
                }
                ui.label(
                    egui::RichText::new(format!("{} markets", self.rows.len()))
                        .color(DIM)
                        .small(),
                );
            });
        });
    }

    fn controls(&mut self, ui: &mut egui::Ui, action: &mut Action) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.label(
                egui::RichText::new("LOOKBACK")
                    .color(DIM)
                    .size(9.5)
                    .strong(),
            );
            ui.add_space(4.0);
            for (i, (label, _)) in LOOKBACKS.iter().enumerate() {
                let b = egui::Button::selectable(
                    self.lookback == i,
                    egui::RichText::new(*label).monospace().size(11.0),
                );
                if ui
                    .add(b)
                    .on_hover_text("Window for the change and volume columns")
                    .clicked()
                {
                    self.lookback = i;
                }
            }
            ui.add_space(10.0);
            for (label, key, desc, tip) in [
                (
                    "Top gainers",
                    SortKey::Change,
                    true,
                    "Largest rise over the lookback",
                ),
                (
                    "Top losers",
                    SortKey::Change,
                    false,
                    "Largest fall over the lookback",
                ),
                (
                    "Most active",
                    SortKey::Volume,
                    true,
                    "Highest volume over the lookback",
                ),
            ] {
                let on = self.sort == key && self.desc == desc;
                if ui
                    .add(egui::Button::selectable(
                        on,
                        egui::RichText::new(label).size(11.0),
                    ))
                    .on_hover_text(tip)
                    .clicked()
                {
                    self.sort = key;
                    self.desc = desc;
                    self.select(0);
                }
            }
        });
        if self.query.trim().is_empty() && !self.recents.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                ui.label(egui::RichText::new("RECENT").color(DIM).size(9.5).strong());
                ui.add_space(4.0);
                for id in self.recents.clone() {
                    let font = FontId::monospace(11.0);
                    let g = ui
                        .painter()
                        .layout_no_wrap(id.symbol.clone(), font.clone(), TEXT);
                    let bw = badge_width(ui.painter(), id.venue, 14.0);
                    let size = vec2(bw + g.size().x + 16.0, 20.0);
                    let (rect, r) = ui.allocate_exact_size(size, Sense::click());
                    let p = ui.painter();
                    p.rect_filled(rect, 4.0, if r.hovered() { BG_SEL } else { BG_HOVER });
                    let w =
                        paint_badge(p, pos2(rect.left() + 4.0, rect.center().y), id.venue, 14.0);
                    p.galley(
                        pos2(rect.left() + 10.0 + w, rect.center().y - g.size().y / 2.0),
                        g,
                        TEXT,
                    );
                    if r.on_hover_text(id.to_string()).clicked() {
                        *action = Action::Pick(id.clone());
                    }
                }
            });
        }
    }

    /// Column x positions relative to the row's left edge.
    fn cols() -> [f32; 5] {
        // symbol start, last right, change right, volume right, spark start
        [52.0, 330.0, 420.0, 505.0, 520.0]
    }

    fn header(&mut self, ui: &mut egui::Ui, venue: Venue) {
        let (rect, _) = ui.allocate_exact_size(vec2(WIDTH, 16.0), Sense::hover());
        let c = Self::cols();
        let lb = LOOKBACKS[self.lookback].0;
        let spark = if venue == Venue::Combined {
            "VENUES".to_string()
        } else {
            lb.to_uppercase()
        };
        let cells: [(&str, f32, Align2, Option<SortKey>); 5] = [
            ("SYMBOL", c[0], Align2::LEFT_CENTER, Some(SortKey::Symbol)),
            ("LAST", c[1], Align2::RIGHT_CENTER, Some(SortKey::Price)),
            ("CHG", c[2], Align2::RIGHT_CENTER, Some(SortKey::Change)),
            ("VOL", c[3], Align2::RIGHT_CENTER, Some(SortKey::Volume)),
            (&spark, c[4], Align2::LEFT_CENTER, None),
        ];
        for (label, x, align, key) in cells {
            let text = match key {
                Some(k) if k == self.sort => {
                    format!("{label} {}", if self.desc { "▼" } else { "▲" })
                }
                Some(SortKey::Change | SortKey::Volume) => format!("{label} {lb}"),
                _ => label.to_string(),
            };
            let on = key == Some(self.sort);
            let g = ui.painter().layout_no_wrap(
                text,
                FontId::monospace(10.0),
                if on { MATCH } else { DIM },
            );
            let pos = align.anchor_size(pos2(rect.left() + x, rect.center().y), g.size());
            let cell = Rect::from_min_size(pos.min, g.size()).expand(3.0);
            ui.painter().galley(pos.min, g, DIM);
            if let Some(k) = key {
                let r = ui.interact(
                    cell,
                    ui.scope_id().with(("picker_sort", label)),
                    Sense::click(),
                );
                if r.on_hover_text("Sort; click again to reverse").clicked() {
                    if self.sort == k {
                        self.desc = !self.desc;
                    } else {
                        self.sort = k;
                        self.desc = k != SortKey::Symbol;
                    }
                    self.select(0);
                }
            }
        }
        ui.painter().line_segment(
            [
                pos2(rect.left(), rect.bottom() + 2.0),
                pos2(rect.right(), rect.bottom() + 2.0),
            ],
            Stroke::new(1.0, Color32::from_rgb(30, 37, 48)),
        );
    }

    fn list(
        &mut self,
        ui: &mut egui::Ui,
        venue: Venue,
        state: &PickerSharedState,
        action: &mut Action,
    ) {
        if self.rows.is_empty() {
            let msg = match &state.status {
                PickerStatus::Loading => "Loading markets…".to_string(),
                _ if !self.query.trim().is_empty() => format!(
                    "No match for \"{}\". Enter opens it as typed.",
                    self.query.trim()
                ),
                _ => "No markets".to_string(),
            };
            ui.add_sized(
                [WIDTH, ROW_H * 3.0],
                egui::Label::new(egui::RichText::new(msg).color(DIM).italics()),
            );
            return;
        }
        let window = LOOKBACKS[self.lookback].1;
        let max_abs = self
            .rows
            .iter()
            .take(200)
            .map(|r| r.change.abs())
            .fold(0.0_f64, f64::max)
            .max(1e-9);
        let scroll_to = std::mem::take(&mut self.scroll_to_sel).then_some(self.sel);
        let mut sa = egui::ScrollArea::vertical()
            .max_height(ROW_H * VISIBLE_ROWS)
            .auto_shrink([false, true]);
        if let Some(i) = scroll_to {
            // Keep the selection in view without re-centring the list.
            let id = ui.make_persistent_id("market_picker_scroll");
            let off =
                egui::scroll_area::State::load(ui.ctx(), id).map_or(0.0, |s| s.clamped_offset().y);
            let top = i as f32 * ROW_H;
            let view = ROW_H * VISIBLE_ROWS;
            let y = if top < off {
                top
            } else if top + ROW_H > off + view {
                top + ROW_H - view
            } else {
                off
            };
            sa = sa.vertical_scroll_offset(y);
        }
        let mut pick: Option<usize> = None;
        sa.id_salt("market_picker_scroll")
            .show_rows(ui, ROW_H, self.rows.len(), |ui, range| {
                for i in range {
                    let row = &self.rows[i];
                    let (rect, r) = ui.allocate_exact_size(vec2(WIDTH, ROW_H), Sense::click());
                    if r.clicked() {
                        pick = Some(i);
                    }
                    let p = ui.painter();
                    if i == self.sel {
                        p.rect_filled(rect, 4.0, BG_SEL);
                    } else if r.hovered() {
                        p.rect_filled(rect, 4.0, BG_HOVER);
                    }
                    Self::paint_row(p, rect, row, venue, state, window, max_abs);
                }
            });
        if let Some(i) = pick {
            *action = Action::Pick(MarketId::new(venue, &self.rows[i].symbol));
        }
    }

    fn paint_row(
        p: &egui::Painter,
        rect: Rect,
        row: &Row,
        venue: Venue,
        state: &PickerSharedState,
        window: u64,
        max_abs: f64,
    ) {
        let c = Self::cols();
        let y = rect.center().y;
        let x = |dx: f32| rect.left() + dx;
        paint_badge(p, pos2(x(4.0), y), venue, 15.0);

        // Symbol: query match in amber, base asset bright, the rest dim.
        let base_len = if row.symbol.starts_with(&row.base) {
            row.base.len()
        } else {
            row.symbol.len()
        };
        let mut job = LayoutJob::default();
        let mut start = 0;
        let colour_at = |b: usize| -> Color32 {
            match row.hit {
                Some((a, e)) if b >= a && b < e => MATCH,
                _ if b < base_len => TEXT,
                _ => DIM,
            }
        };
        let bytes: Vec<usize> = row
            .symbol
            .char_indices()
            .map(|(b, _)| b)
            .chain(std::iter::once(row.symbol.len()))
            .collect();
        for w in bytes.windows(2) {
            let (b, nb) = (w[0], w[1]);
            if nb == row.symbol.len() || colour_at(nb) != colour_at(b) {
                job.append(
                    &row.symbol[start..nb],
                    0.0,
                    TextFormat::simple(FontId::monospace(12.5), colour_at(b)),
                );
                start = nb;
            }
        }
        let g = p.layout_job(job);
        p.galley(pos2(x(c[0]), y - g.size().y / 2.0), g, TEXT);

        let mono = FontId::monospace(12.0);
        p.text(
            pos2(x(c[1]), y),
            Align2::RIGHT_CENTER,
            format_last(row.last),
            mono.clone(),
            TEXT,
        );

        // Change with a tint bar sized against the largest visible move.
        let partial = row.change_cover < 0.95;
        if row.change_cover > 0.0 {
            let colour = if row.change > 0.0 {
                UP
            } else if row.change < 0.0 {
                DOWN
            } else {
                DIM
            };
            let w = ((row.change.abs() / max_abs) as f32).min(1.0) * 70.0;
            p.rect_filled(
                Rect::from_min_max(pos2(x(c[2]) - w, y - 8.0), pos2(x(c[2]) + 2.0, y + 8.0)),
                2.0,
                colour.gamma_multiply(0.14),
            );
            p.text(
                pos2(x(c[2]), y),
                Align2::RIGHT_CENTER,
                format!("{}{:+.2}%", if partial { "~" } else { "" }, row.change),
                mono.clone(),
                if partial {
                    colour.gamma_multiply(0.6)
                } else {
                    colour
                },
            );
        } else {
            p.text(
                pos2(x(c[2]), y),
                Align2::RIGHT_CENTER,
                "…",
                mono.clone(),
                FAINT,
            );
        }

        let estimated = window < LOOKBACKS[4].1;
        let vol = if row.vol_cover > 0.0 {
            format!(
                "{}{}",
                if estimated { "~" } else { "" },
                super::format_volume(row.volume)
            )
        } else {
            "…".into()
        };
        p.text(
            pos2(x(c[3]), y),
            Align2::RIGHT_CENTER,
            vol,
            mono,
            if row.vol_cover > 0.0 && !estimated {
                Color32::from_rgb(170, 178, 190)
            } else {
                DIM
            },
        );

        // Last column: the venues behind a combined symbol, else a sparkline.
        let left = x(c[4]);
        let right = rect.right() - 6.0;
        if venue == Venue::Combined {
            let mut bx = left;
            for id in crate::net::combine::sources_for(&row.symbol) {
                bx += paint_badge(p, pos2(bx, y), id.venue, 13.0) + 3.0;
            }
        } else if let Some(t) = state.live_tickers.get(&row.key) {
            spark(
                p,
                Rect::from_min_max(pos2(left, y - 8.0), pos2(right, y + 8.0)),
                t,
                window,
            );
        }
    }

    fn footer(&self, ui: &mut egui::Ui, state: &PickerSharedState) {
        let (label, window) = LOOKBACKS[self.lookback];
        let cover = self
            .rows
            .iter()
            .take(50)
            .map(|r| r.change_cover)
            .fold(0.0_f32, f32::max);
        let mut hint = String::from("↑↓ move · PgUp/PgDn · ⏎ open · ⇥ venue · esc close");
        if window < LOOKBACKS[4].1 {
            if cover < 0.95 {
                let have = (cover * window as f32 / 60_000.0).round() as u64;
                hint.push_str(&format!(
                    "   ·   {label} history: {have}m so far (~ = partial)"
                ));
            } else {
                hint.push_str("   ·   ~vol estimated from rolling 24h");
            }
        }
        let _ = state;
        ui.label(egui::RichText::new(hint).color(FAINT).size(10.0));
    }
}

/// Price path over the lookback, coloured by direction.
fn spark(p: &egui::Painter, rect: Rect, t: &LiveTicker, window: u64) {
    let pts: Vec<f32> = t
        .history
        .points(t.event_time_ms, window)
        .map(|s| s.price)
        .chain(std::iter::once(t.last_price as f32))
        .collect();
    if pts.len() < 3 {
        return;
    }
    let (lo, hi) = pts
        .iter()
        .fold((f32::MAX, f32::MIN), |(l, h), &v| (l.min(v), h.max(v)));
    let span = (hi - lo).max(hi.abs() * 1e-6).max(f32::EPSILON);
    let n = (pts.len() - 1) as f32;
    let line: Vec<egui::Pos2> = pts
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            pos2(
                rect.left() + rect.width() * i as f32 / n,
                rect.bottom() - (v - lo) / span * rect.height(),
            )
        })
        .collect();
    let colour = if pts.last() >= pts.first() { UP } else { DOWN };
    p.add(egui::Shape::line(
        line,
        Stroke::new(1.2, colour.gamma_multiply(0.85)),
    ));
}

#[cfg(test)]
#[path = "../../tests/unit/picker_tests.rs"]
mod tests;
