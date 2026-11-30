use crate::market::{MarketId, Venue};
use crate::markets::Markets;
use crate::models::{
    DepthSlice, MarketImpact, PickerSharedState, PickerStatus, SharedState, HISTORY_MAX_AGE_MS,
};
use crate::spawn_ticker_task;
use crate::workspace::{
    build_default_tree, ensure_all_panes, migrate_legacy_prefs, migrate_v1_store,
    sanitize_layout_store, LayoutStoreV2, LegacyLayoutPrefs, LegacyLayoutStore, PaneKind,
    PaneRenderer, WorkspaceBehavior, DEFAULT_LAYOUT_PROFILE_NAME, LAYOUT_PREFS_KEY,
    LAYOUT_STORE_V1_KEY, LAYOUT_STORE_V2_KEY,
};
use eframe::egui;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod flow_view;
mod frame_probe;
mod heatmap_view;
mod ladder_view;
mod stats_bar;
mod tape_view;
mod venue_badge;

const BID_COLOR: egui::Color32 = egui::Color32::from_rgb(0, 200, 80);
const BID_BRIGHT: egui::Color32 = egui::Color32::from_rgb(50, 255, 100);
const ASK_COLOR: egui::Color32 = egui::Color32::from_rgb(220, 50, 50);
const ASK_BRIGHT: egui::Color32 = egui::Color32::from_rgb(255, 80, 80);
const AMBER_COLOR: egui::Color32 = egui::Color32::from_rgb(255, 180, 70);
const PICKER_MAX_ROWS: usize = 8;
const REPAINT_MS_IDLE: u64 = 66;
const REPAINT_MS_ACTIVE: u64 = 16;
const INTERACTION_DECAY_MS: u64 = 200;
/// Converts axis drag pixels into the wheel-delta units `wheel_zoom_factor` expects.

// Temporary perf instrumentation for FPS/rebuild benchmarking.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PickerSortMode {
    Volume,
    Change,
    Alphabetical,
}

#[derive(Clone, Debug)]
struct PickerRow {
    symbol: String,
    base_asset: String,
    last_price: f64,
    change_pct: f64,
    quote_volume: f64,
    fuzzy_score: i32,
}

/// Aggregate book levels into ladder buckets using integer tick indexes.
/// Bids round down and asks round up to the bucket, so the ladder never looks crossed.
/// Returns at most `max_rows` rows, best price first (bids descending, asks ascending).
///
/// Levels normally arrive best-first (the snapshot order), which lets this stop
/// after `max_rows` buckets instead of walking the whole book. Unsorted input
/// falls back to a full sort-and-merge.
fn aggregate_ladder(
    levels: &[(f64, f64)],
    bucket_size: f64,
    tick_size: f64,
    round_up: bool,
    max_rows: usize,
) -> Vec<(f64, f64)> {
    if !(tick_size.is_finite() && tick_size > 0.0 && bucket_size.is_finite() && bucket_size > 0.0) {
        return Vec::new();
    }
    let bucket_ticks = ((bucket_size / tick_size).round() as i64).max(1);
    let bucket_of = |price: f64| {
        let tick_idx = (price / tick_size).round() as i64;
        if round_up {
            -(-tick_idx).div_euclid(bucket_ticks)
        } else {
            tick_idx.div_euclid(bucket_ticks)
        }
    };
    let to_price = |idx: i64| (idx * bucket_ticks) as f64 * tick_size;
    // Best-first means asks ascend and bids descend.
    let in_order = |prev: i64, next: i64| if round_up { next >= prev } else { next <= prev };

    let mut rows: Vec<(i64, f64)> = Vec::with_capacity(max_rows.min(levels.len()));
    for &(price, qty) in levels {
        let idx = bucket_of(price);
        match rows.last_mut() {
            Some(last) if last.0 == idx => last.1 += qty,
            Some(last) if !in_order(last.0, idx) => {
                return aggregate_ladder_unsorted(levels, &bucket_of, &to_price, round_up, max_rows)
            }
            _ => {
                if rows.len() == max_rows {
                    break;
                }
                rows.push((idx, qty));
            }
        }
    }
    rows.into_iter().map(|(i, q)| (to_price(i), q)).collect()
}

fn aggregate_ladder_unsorted(
    levels: &[(f64, f64)],
    bucket_of: &dyn Fn(f64) -> i64,
    to_price: &dyn Fn(i64) -> f64,
    round_up: bool,
    max_rows: usize,
) -> Vec<(f64, f64)> {
    let mut buckets: BTreeMap<i64, f64> = BTreeMap::new();
    for &(price, qty) in levels {
        *buckets.entry(bucket_of(price)).or_insert(0.0) += qty;
    }
    let to_row = |(&idx, &qty): (&i64, &f64)| (to_price(idx), qty);
    if round_up {
        buckets.iter().take(max_rows).map(to_row).collect()
    } else {
        buckets.iter().rev().take(max_rows).map(to_row).collect()
    }
}

/// Header text for the feed state.
fn conn_label(state: &StateSnapshot) -> (egui::Color32, String) {
    use crate::models::ConnState;
    let amber = egui::Color32::from_rgb(251, 191, 36);
    match &state.conn {
        ConnState::Live => (egui::Color32::from_rgb(52, 211, 153), "● Live".into()),
        ConnState::Connecting => (amber, "◌ Connecting".into()),
        ConnState::Syncing => (amber, "◌ Syncing book".into()),
        ConnState::Reconnecting {
            attempt,
            retry_at_ms,
        } => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            let secs = retry_at_ms.saturating_sub(now) as f64 / 1e3;
            (amber, format!("↻ Reconnecting in {secs:.1}s (#{attempt})"))
        }
        ConnState::Stopped => (
            egui::Color32::from_rgb(148, 156, 170),
            format!("■ {}", state.status_msg),
        ),
    }
}

fn format_price(value: f64, decimals: usize) -> String {
    format!("{:.*}", decimals, value)
}

fn format_volume(vol: f64) -> String {
    if vol >= 1_000_000_000.0 {
        format!("{:.1}B", vol / 1_000_000_000.0)
    } else if vol >= 1_000_000.0 {
        format!("{:.1}M", vol / 1_000_000.0)
    } else if vol >= 1_000.0 {
        format!("{:.1}K", vol / 1_000.0)
    } else {
        format!("{:.0}", vol)
    }
}
fn format_hms_millis(timestamp_ms: u64) -> String {
    let day_ms = timestamp_ms % 86_400_000;
    let hours = day_ms / 3_600_000;
    let minutes = (day_ms % 3_600_000) / 60_000;
    let seconds = (day_ms % 60_000) / 1_000;
    let millis = day_ms % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
}

pub struct OrderBookApp {
    markets: Markets,
    /// Panes pinned to a market; the rest follow the primary market.
    pane_markets: HashMap<PaneKind, MarketId>,
    /// Market each pane last drew, to reset its view when that changes.
    pane_rendered: HashMap<PaneKind, MarketId>,
    picker_state: Arc<Mutex<PickerSharedState>>,
    ticker_shutdown: Arc<AtomicBool>,
    /// Venue the symbol picker lists and connects on.
    picker_venue: Venue,
    /// Catalog per venue, started the first time the venue is picked.
    picker_feeds: HashMap<Venue, Arc<Mutex<PickerSharedState>>>,
    picker_shutdowns: Vec<crate::net::ShutdownHandle>,
    symbol_input: String,
    picker_open: bool,
    picker_query: String,
    picker_selected_idx: usize,
    picker_sort_mode: PickerSortMode,
    picker_last_epoch: u64,
    picker_last_query: String,
    picker_filtered: Vec<PickerRow>,
    impact_notional_usd: f64,
    impact_notional_input: String,
    impact_side_is_buy: bool,
    dock_tree: egui_tiles::Tree<PaneKind>,
    pane_tile_ids: HashMap<PaneKind, egui_tiles::TileId>,
    layout_store: LayoutStoreV2,
    active_profile_idx: usize,
    selected_profile_idx: usize,
    layout_dirty: bool,
    save_as_modal_open: bool,
    save_as_name_input: String,
    rename_modal_open: bool,
    rename_name_input: String,
    delete_confirm_open: bool,
    layout_error_message: Option<String>,
    persist_layout_store_on_next_frame: bool,
    heatmap_view: heatmap_view::HeatmapView,
    stats_bar: stats_bar::StatsBar,
    flow_view: flow_view::FlowView,
    ladder_view: ladder_view::LadderView,
    tape_view: tape_view::TapeView,
    frame_probe: Option<frame_probe::FrameProbe>,
    // Heatmap state
    last_interaction_time: Instant,
    started: Instant,
    /// Repaint-on-data hook handed to the network tasks.
    on_data: Option<crate::net::OnData>,
}

struct AppPaneRenderer<'a> {
    app: &'a mut OrderBookApp,
    snaps: &'a BTreeMap<MarketId, StateSnapshot>,
    ctx: &'a egui::Context,
}

impl PaneRenderer for AppPaneRenderer<'_> {
    fn render_pane(&mut self, ui: &mut egui::Ui, pane: PaneKind) {
        let id = self.app.pane_market(pane).clone();
        let Some(state) = self
            .snaps
            .get(&id)
            .or_else(|| self.snaps.get(self.app.markets.primary()))
        else {
            return;
        };
        if self.app.pane_rendered.get(&pane) != Some(&id) {
            self.app.reset_pane_view(pane);
            self.app.pane_rendered.insert(pane, id);
        }
        match pane {
            PaneKind::Heatmap => self.app.render_heatmap_pane_body(ui, self.ctx, state),
            PaneKind::OrderBook => self.app.render_order_book_pane_body(ui, state),
            PaneKind::MarketImpact => self.app.render_market_impact_pane_body(ui, state),
            PaneKind::FillKill => self.app.render_fill_kill_pane_body(ui, state),
            PaneKind::TradesTape => self.app.render_trades_tape_pane_body(ui, state),
        }
    }

    fn tab_title(&mut self, pane: PaneKind) -> egui::WidgetText {
        match self.app.pane_markets.get(&pane) {
            Some(id) => format!("{} · {id}", pane.title()).into(),
            None => pane.title().into(),
        }
    }
}

impl OrderBookApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // Dark theme
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = egui::Color32::from_rgb(13, 17, 23);
        visuals.window_fill = egui::Color32::from_rgb(13, 17, 23);
        visuals.extreme_bg_color = egui::Color32::from_rgb(22, 27, 34);
        visuals.faint_bg_color = egui::Color32::from_rgb(22, 27, 34);
        cc.egui_ctx.set_visuals(visuals);

        // Use a monospace font for numbers
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "mono".to_owned(),
            std::sync::Arc::new(egui::FontData::from_static(include_bytes!(
                "../assets/JetBrainsMono-Regular.ttf"
            ))),
        );
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .insert(0, "mono".to_owned());
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "mono".to_owned());
        cc.egui_ctx.set_fonts(fonts);

        let picker_state = Arc::new(Mutex::new(PickerSharedState::new()));
        let ticker_shutdown = Arc::new(AtomicBool::new(false));

        let (mut layout_store, persist_layout_store_on_next_frame) = if let Some(store) = cc
            .storage
            .and_then(|storage| eframe::get_value::<LayoutStoreV2>(storage, LAYOUT_STORE_V2_KEY))
            .map(sanitize_layout_store)
        {
            (store, false)
        } else if let Some(store_v1) = cc.storage.and_then(|storage| {
            eframe::get_value::<LegacyLayoutStore>(storage, LAYOUT_STORE_V1_KEY)
        }) {
            (migrate_v1_store(store_v1), true)
        } else if let Some(prefs) = cc
            .storage
            .and_then(|storage| eframe::get_value::<LegacyLayoutPrefs>(storage, LAYOUT_PREFS_KEY))
        {
            (migrate_legacy_prefs(prefs), true)
        } else {
            (LayoutStoreV2::default(), false)
        };
        let active_profile_idx = layout_store.active_index();
        let mut dock_tree = layout_store
            .profiles
            .get(active_profile_idx)
            .map(|profile| profile.dock_tree.clone())
            .unwrap_or_else(build_default_tree);
        let pane_tile_ids = ensure_all_panes(&mut dock_tree);
        if let Some(profile) = layout_store.profiles.get_mut(active_profile_idx) {
            profile.dock_tree = dock_tree.clone();
        }

        // Start WS immediately
        let on_data: crate::net::OnData = Arc::new({
            let c = cc.egui_ctx.clone();
            move || c.request_repaint()
        });
        let mut markets = Markets::new(
            MarketId::new(Venue::BinanceUsdm, "btcusdt"),
            Some(Arc::clone(&on_data)),
        );
        // OPENBOOK_MARKETS=btcusdt,ethusdt: the first is primary, the rest stay open.
        if let Ok(raw) = std::env::var("OPENBOOK_MARKETS") {
            let ids = Markets::from_env_list(&raw);
            if let Some((first, rest)) = ids.split_first() {
                markets.set_primary(first.clone());
                for id in rest {
                    markets.keep_open(id.clone());
                }
                markets.retain_used([]);
            }
        }
        spawn_ticker_task(
            Arc::clone(&picker_state),
            Arc::clone(&ticker_shutdown),
            Some(Arc::clone(&on_data)),
        );

        let mut app = Self::from_parts(
            markets,
            picker_state,
            ticker_shutdown,
            dock_tree,
            pane_tile_ids,
            layout_store,
            active_profile_idx,
            persist_layout_store_on_next_frame,
        );
        app.on_data = Some(on_data);
        app
    }

    /// Builds the app around already-created shared state, without touching the
    /// network. `new` spawns the feeds first; tests call this directly.
    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        markets: Markets,
        picker_state: Arc<Mutex<PickerSharedState>>,
        ticker_shutdown: Arc<AtomicBool>,
        dock_tree: egui_tiles::Tree<PaneKind>,
        pane_tile_ids: HashMap<PaneKind, egui_tiles::TileId>,
        layout_store: LayoutStoreV2,
        active_profile_idx: usize,
        persist_layout_store_on_next_frame: bool,
    ) -> Self {
        let symbol_input = markets.primary().symbol.clone();
        let picker_venue = markets.primary().venue;
        let mut picker_feeds = HashMap::new();
        picker_feeds.insert(Venue::BinanceUsdm, Arc::clone(&picker_state));
        Self {
            picker_venue,
            picker_feeds,
            picker_shutdowns: Vec::new(),
            markets,
            pane_markets: HashMap::new(),
            pane_rendered: HashMap::new(),
            picker_state,
            ticker_shutdown,
            symbol_input,
            picker_open: false,
            picker_query: String::new(),
            picker_selected_idx: 0,
            picker_sort_mode: PickerSortMode::Volume,
            picker_last_epoch: 0,
            picker_last_query: String::new(),
            picker_filtered: Vec::new(),
            impact_notional_usd: 10_000.0,
            impact_notional_input: "10000".to_string(),
            impact_side_is_buy: true,
            dock_tree,
            pane_tile_ids,
            layout_store,
            active_profile_idx,
            selected_profile_idx: active_profile_idx,
            layout_dirty: false,
            save_as_modal_open: false,
            save_as_name_input: String::new(),
            rename_modal_open: false,
            rename_name_input: String::new(),
            delete_confirm_open: false,
            layout_error_message: None,
            persist_layout_store_on_next_frame,
            heatmap_view: heatmap_view::HeatmapView::new(),
            stats_bar: stats_bar::StatsBar::new(),
            flow_view: flow_view::FlowView::new(),
            ladder_view: ladder_view::LadderView::new(),
            tape_view: tape_view::TapeView::new(),
            frame_probe: frame_probe::FrameProbe::from_env(),
            last_interaction_time: Instant::now(),
            started: Instant::now(),
            on_data: None,
        }
    }

    fn reconnect(&mut self) {
        if !self.picker_query.trim().is_empty() {
            self.symbol_input = self.picker_query.trim().to_string();
        }

        let typed = self.symbol_input.trim();
        let typed = if typed.is_empty() {
            self.picker_venue.default_symbol()
        } else {
            typed
        };
        // Use the catalog's spelling (Hyperliquid names are case-sensitive).
        let symbol = crate::net::lock(&self.picker_state)
            .catalog
            .iter()
            .find(|e| e.symbol.eq_ignore_ascii_case(typed))
            .map(|e| e.symbol.clone())
            .unwrap_or_else(|| typed.to_string());
        let id = MarketId::new(self.picker_venue, &symbol);
        if &id == self.markets.primary() {
            // Same market: start over from a fresh feed.
            self.markets.restart(&id);
            self.pane_rendered.retain(|_, m| m != &id);
        } else {
            self.markets.set_primary(id);
        }
        self.markets.retain_used(self.pane_markets.values());
    }

    /// The market `pane` shows: its pin if that market is open, else the primary.
    fn pane_market(&self, pane: PaneKind) -> &MarketId {
        match self.pane_markets.get(&pane) {
            Some(id) if self.markets.shared(id).is_some() => id,
            _ => self.markets.primary(),
        }
    }

    fn reset_pane_view(&mut self, pane: PaneKind) {
        match pane {
            PaneKind::Heatmap => self.heatmap_view.reset(),
            PaneKind::OrderBook => self.ladder_view.reset(),
            PaneKind::TradesTape => self.tape_view.reset(),
            PaneKind::FillKill => self.flow_view = flow_view::FlowView::new(),
            PaneKind::MarketImpact => {}
        }
    }

    /// One snapshot per market on screen, primary first.
    fn market_snapshots(&self) -> BTreeMap<MarketId, StateSnapshot> {
        let mut snaps = BTreeMap::new();
        let wanted = std::iter::once(self.markets.primary()).chain(self.pane_markets.values());
        for id in wanted {
            if snaps.contains_key(id) {
                continue;
            }
            if let Some(shared) = self.markets.shared(id) {
                let snap = crate::net::lock(shared).clone_snapshot(self.impact_notional_usd);
                snaps.insert(id.clone(), snap);
            }
        }
        snaps
    }

    /// Header menu: pin panes to open markets.
    fn markets_menu(&mut self, ui: &mut egui::Ui) {
        let open: Vec<MarketId> = self.markets.ids().cloned().collect();
        let title = format!("Markets ({}) ▾", open.len());
        let mut changed = false;
        ui.menu_button(title, |ui| {
            ui.label(
                egui::RichText::new("Pin a pane to keep it on its market when you switch symbol.")
                    .color(egui::Color32::GRAY)
                    .small(),
            );
            ui.separator();
            egui::Grid::new("pane_markets_grid")
                .num_columns(2)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    for pane in PaneKind::ALL {
                        ui.label(pane.title());
                        let current = self.pane_markets.get(&pane).cloned();
                        let follow = format!("Follow ({})", self.markets.primary().symbol);
                        let text = current
                            .as_ref()
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| follow.clone());
                        egui::ComboBox::from_id_salt(("pane_market", pane.id_str()))
                            .selected_text(text)
                            .show_ui(ui, |ui| {
                                if ui.selectable_label(current.is_none(), follow).clicked() {
                                    self.pane_markets.remove(&pane);
                                    changed = true;
                                }
                                for id in &open {
                                    let on = current.as_ref() == Some(id);
                                    if ui.selectable_label(on, id.to_string()).clicked() {
                                        self.pane_markets.insert(pane, id.clone());
                                        changed = true;
                                    }
                                }
                            });
                        ui.end_row();
                    }
                });
            if !self.pane_markets.is_empty() && ui.button("Unpin all").clicked() {
                self.pane_markets.clear();
                changed = true;
            }
        });
        if changed {
            self.markets.retain_used(self.pane_markets.values());
        }
    }

    fn recompute_picker_list(&mut self) {
        let state = self.picker_state.lock().unwrap();
        let query = self.picker_query.trim().to_uppercase();

        let mut rows: Vec<PickerRow> = Vec::with_capacity(state.catalog.len());
        for entry in &state.catalog {
            let sym = entry.symbol.to_uppercase();
            let base = entry.base_asset.to_uppercase();
            let score = if query.is_empty() {
                0
            } else if sym.starts_with(&query) {
                100
            } else if base.starts_with(&query) {
                90
            } else if sym.contains(&query) {
                70
            } else if base.contains(&query) {
                60
            } else {
                let mut qi = query.chars().peekable();
                for ch in sym.chars() {
                    if qi.peek() == Some(&ch) {
                        qi.next();
                    }
                }
                if qi.peek().is_none() {
                    30
                } else {
                    -1
                }
            };

            if !query.is_empty() && score < 0 {
                continue;
            }

            let ticker = state.live_tickers.get(&entry.symbol);
            rows.push(PickerRow {
                symbol: entry.symbol.clone(),
                base_asset: entry.base_asset.clone(),
                last_price: ticker.map(|t| t.last_price).unwrap_or(0.0),
                change_pct: ticker.map(|t| t.change_pct_24h).unwrap_or(0.0),
                quote_volume: ticker.map(|t| t.quote_volume_24h).unwrap_or(0.0),
                fuzzy_score: score,
            });
        }

        rows.sort_by(|a, b| {
            if !query.is_empty() {
                let score_cmp = b.fuzzy_score.cmp(&a.fuzzy_score);
                if score_cmp != std::cmp::Ordering::Equal {
                    return score_cmp;
                }
            }
            match self.picker_sort_mode {
                PickerSortMode::Volume => b
                    .quote_volume
                    .partial_cmp(&a.quote_volume)
                    .unwrap_or(std::cmp::Ordering::Equal),
                PickerSortMode::Change => b
                    .change_pct
                    .partial_cmp(&a.change_pct)
                    .unwrap_or(std::cmp::Ordering::Equal),
                PickerSortMode::Alphabetical => a.symbol.cmp(&b.symbol),
            }
        });

        rows.truncate(PICKER_MAX_ROWS);

        self.picker_last_epoch = state.ticker_epoch;
        self.picker_last_query = self.picker_query.clone();
        drop(state);
        self.picker_filtered = rows;
        if self.picker_selected_idx >= self.picker_filtered.len() {
            self.picker_selected_idx = self.picker_filtered.len().saturating_sub(1);
        }
    }

    /// Points the picker at `venue`, starting its catalog feed if needed.
    fn set_picker_venue(&mut self, venue: Venue) {
        if venue == self.picker_venue {
            return;
        }
        self.picker_venue = venue;
        let state = self.picker_feeds.entry(venue).or_insert_with(|| {
            let state = Arc::new(Mutex::new(PickerSharedState::new()));
            let (handle, shutdown) = crate::net::ShutdownHandle::new();
            crate::net::spawn_catalog_task(
                venue,
                Arc::clone(&state),
                shutdown,
                self.on_data.clone(),
            );
            self.picker_shutdowns.push(handle);
            state
        });
        self.picker_state = Arc::clone(state);
        self.picker_query.clear();
        self.picker_selected_idx = 0;
        self.picker_last_epoch = u64::MAX;
        self.recompute_picker_list();
    }

    fn select_symbol_for_reconnect(&mut self, symbol: &str) {
        self.picker_query = symbol.to_string();
        self.symbol_input = self.picker_query.clone();
        self.picker_open = false;
    }

    fn pane_visible(&self, pane: PaneKind) -> bool {
        self.pane_tile_ids
            .get(&pane)
            .copied()
            .is_some_and(|tile_id| self.dock_tree.tiles.is_visible(tile_id))
    }

    fn set_pane_visible(&mut self, pane: PaneKind, visible: bool) {
        if let Some(tile_id) = self.pane_tile_ids.get(&pane).copied() {
            self.dock_tree.tiles.set_visible(tile_id, visible);
            self.layout_dirty = true;
        }
    }

    fn sync_profile_indices(&mut self) {
        if self.layout_store.profiles.is_empty() {
            self.layout_store = LayoutStoreV2::default();
        }
        self.active_profile_idx = self.layout_store.active_index();
        if self.selected_profile_idx >= self.layout_store.profiles.len() {
            self.selected_profile_idx = self.active_profile_idx;
        }
    }

    fn persist_layout_store(&self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, LAYOUT_STORE_V2_KEY, &self.layout_store);
    }

    fn save_active_profile(&mut self) {
        self.sync_profile_indices();
        if let Some(profile) = self.layout_store.profiles.get_mut(self.active_profile_idx) {
            profile.dock_tree = self.dock_tree.clone();
            self.layout_store.active_profile = profile.name.clone();
        }
        self.layout_dirty = false;
    }

    fn apply_profile(&mut self, idx: usize) {
        if idx >= self.layout_store.profiles.len() {
            return;
        }
        self.dock_tree = self.layout_store.profiles[idx].dock_tree.clone();
        self.pane_tile_ids = ensure_all_panes(&mut self.dock_tree);
        if let Some(profile) = self.layout_store.profiles.get_mut(idx) {
            profile.dock_tree = self.dock_tree.clone();
        }
        self.layout_store.set_active_index(idx);
        self.active_profile_idx = idx;
        self.selected_profile_idx = idx;
        self.layout_dirty = false;
    }

    fn create_profile(&mut self, name: &str) -> Result<(), String> {
        let idx = self
            .layout_store
            .create_profile(name, self.dock_tree.clone())?;
        self.active_profile_idx = idx;
        self.selected_profile_idx = idx;
        self.layout_dirty = false;
        Ok(())
    }

    fn rename_profile(&mut self, idx: usize, name: &str) -> Result<(), String> {
        self.layout_store.rename_profile(idx, name)?;
        self.sync_profile_indices();
        Ok(())
    }

    fn delete_profile(&mut self, idx: usize) -> Result<bool, String> {
        let deleted_active = self.layout_store.delete_profile(idx)?;
        self.sync_profile_indices();
        Ok(deleted_active)
    }

    fn reset_layout(&mut self) {
        self.dock_tree = build_default_tree();
        self.pane_tile_ids = ensure_all_panes(&mut self.dock_tree);
        self.layout_dirty = true;
    }
}

impl eframe::App for OrderBookApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.save_active_profile();
        self.persist_layout_store(storage);
    }

    fn on_exit(&mut self) {
        self.markets.close_all();
        self.ticker_shutdown
            .store(true, std::sync::atomic::Ordering::Relaxed);
        for h in &self.picker_shutdowns {
            h.trigger();
        }
    }

    fn ui(&mut self, root_ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Some(probe) = self.frame_probe.as_mut() {
            probe.on_frame(frame.info().cpu_usage);
        }
        let ctx = &root_ui.ctx().clone();
        frame_probe::snapshot_tick(ctx, self.started);

        let repaint_ms =
            if self.last_interaction_time.elapsed() < Duration::from_millis(INTERACTION_DECAY_MS) {
                REPAINT_MS_ACTIVE
            } else {
                REPAINT_MS_IDLE
            };
        ctx.request_repaint_after(Duration::from_millis(repaint_ms));

        let snaps = self.market_snapshots();
        let Some(state) = snaps.get(self.markets.primary()) else {
            return;
        };
        let state = state.clone();

        self.sync_profile_indices();
        if self.persist_layout_store_on_next_frame {
            if let Some(storage) = frame.storage_mut() {
                self.persist_layout_store(storage);
                self.persist_layout_store_on_next_frame = false;
            }
        }

        let popup_id = egui::Id::unique("symbol_picker_popup");
        let mut picker_input_rect: Option<egui::Rect> = None;
        let mut picker_popup_rect: Option<egui::Rect> = None;
        let mut symbol_has_focus = false;
        let mut trigger_reconnect = false;
        let mut reset_layout = false;
        let mut picker_force_recompute = false;
        let mut load_profile_idx: Option<usize> = None;
        let mut save_layout = false;
        let mut open_save_as = false;
        let mut open_rename = false;
        let mut open_delete_confirm = false;
        let mut persist_layout_store_now = false;

        // Top panel: controls + status
        egui::Panel::top("header").show(root_ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("⬡ DEPTH HEATMAP")
                        .color(egui::Color32::from_rgb(255, 200, 50))
                        .strong()
                        .size(16.0),
                );

                ui.separator();

                let mut venue_pick = None;
                egui::ComboBox::from_id_salt("picker_venue")
                    .selected_text(self.picker_venue.label())
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        for v in Venue::ALL {
                            ui.horizontal(|ui| {
                                venue_badge::venue_badge(ui, v, 16.0);
                                if ui
                                    .selectable_label(v == self.picker_venue, v.label())
                                    .clicked()
                                {
                                    venue_pick = Some(v);
                                }
                            });
                        }
                    });
                if let Some(v) = venue_pick {
                    self.set_picker_venue(v);
                    self.picker_open = true;
                    picker_force_recompute = true;
                }
                venue_badge::venue_badge(ui, self.picker_venue, 18.0);
                let sym_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.picker_query)
                        .desired_width(120.0)
                        .font(egui::TextStyle::Monospace)
                        .hint_text(self.picker_venue.example_symbol()),
                );
                picker_input_rect = Some(sym_resp.rect);
                symbol_has_focus = sym_resp.has_focus();

                if sym_resp.gained_focus() || sym_resp.changed() {
                    self.picker_open = true;
                }
                if sym_resp.gained_focus() {
                    picker_force_recompute = true;
                }
                if sym_resp.changed() {
                    self.picker_selected_idx = 0;
                    picker_force_recompute = true;
                }

                if ui.button("▶ Connect").clicked() {
                    trigger_reconnect = true;
                    self.picker_open = false;
                }

                ui.separator();

                self.markets_menu(ui);

                ui.menu_button("Layout ▾", |ui| {
                    let active_name = self
                        .layout_store
                        .profiles
                        .get(self.active_profile_idx)
                        .map(|profile| profile.name.as_str())
                        .unwrap_or(DEFAULT_LAYOUT_PROFILE_NAME);
                    ui.label(
                        egui::RichText::new(format!("Active: {}", active_name))
                            .color(egui::Color32::GRAY)
                            .small(),
                    );
                    ui.separator();

                    ui.label(
                        egui::RichText::new("Profile")
                            .color(egui::Color32::GRAY)
                            .small(),
                    );
                    egui::ComboBox::from_id_salt("layout_profile_combo")
                        .selected_text(
                            self.layout_store
                                .profiles
                                .get(self.selected_profile_idx)
                                .map(|profile| profile.name.clone())
                                .unwrap_or_else(|| DEFAULT_LAYOUT_PROFILE_NAME.to_string()),
                        )
                        .show_ui(ui, |ui| {
                            for (idx, profile) in self.layout_store.profiles.iter().enumerate() {
                                ui.selectable_value(
                                    &mut self.selected_profile_idx,
                                    idx,
                                    profile.name.as_str(),
                                );
                            }
                        });

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.button("Load").clicked() {
                            load_profile_idx = Some(self.selected_profile_idx);
                            ui.close();
                        }
                        if ui.button("Save").clicked() {
                            save_layout = true;
                            ui.close();
                        }
                    });
                    ui.horizontal(|ui| {
                        if ui.button("Save As").clicked() {
                            open_save_as = true;
                            ui.close();
                        }
                        if ui.button("Rename").clicked() {
                            open_rename = true;
                            ui.close();
                        }
                    });

                    if ui
                        .add_enabled(
                            self.layout_store.profiles.len() > 1,
                            egui::Button::new("Delete"),
                        )
                        .clicked()
                    {
                        open_delete_confirm = true;
                        ui.close();
                    }

                    if ui.button("Reset Layout").clicked() {
                        reset_layout = true;
                        ui.close();
                    }

                    ui.separator();
                    for (pane, label) in [
                        (PaneKind::Heatmap, "Heatmap"),
                        (PaneKind::OrderBook, "Book"),
                        (PaneKind::MarketImpact, "Impact"),
                        (PaneKind::FillKill, "Flow"),
                        (PaneKind::TradesTape, "Tape"),
                    ] {
                        ui.push_id(pane.id_str(), |ui| {
                            let mut visible = self.pane_visible(pane);
                            if ui.checkbox(&mut visible, label).changed() {
                                self.set_pane_visible(pane, visible);
                            }
                        });
                    }

                    if self.layout_dirty {
                        ui.separator();
                        ui.label(
                            egui::RichText::new("Unsaved layout changes")
                                .color(AMBER_COLOR)
                                .small(),
                        );
                    }
                    if let Some(message) = &self.layout_error_message {
                        ui.label(egui::RichText::new(message).color(ASK_BRIGHT).small());
                    }
                });

                ui.separator();

                // Connection status
                let (status_color, status_text) = conn_label(&state);
                ui.label(egui::RichText::new(status_text).color(status_color))
                    .on_hover_text(state.status_msg.clone());

                // Right-aligned info
                let history_span_secs = state
                    .depth_slices
                    .first()
                    .zip(state.depth_slices.last())
                    .map(|(first, last)| last.timestamp_ms.saturating_sub(first.timestamp_ms))
                    .unwrap_or(0)
                    .min(HISTORY_MAX_AGE_MS)
                    / 1_000;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let latency_text = if state.latency_ms >= 0 {
                        format!("{}ms", state.latency_ms)
                    } else {
                        "N/A".to_string()
                    };
                    ui.label(
                        egui::RichText::new(latency_text)
                            .color(egui::Color32::from_rgb(255, 200, 50))
                            .small(),
                    );
                    ui.label(
                        egui::RichText::new("Latency:")
                            .color(egui::Color32::GRAY)
                            .small(),
                    );

                    // Heatmap slice count
                    ui.label(
                        egui::RichText::new(format!("{}s", history_span_secs))
                            .color(egui::Color32::from_rgb(100, 180, 255))
                            .small(),
                    );
                    ui.label(
                        egui::RichText::new("History:")
                            .color(egui::Color32::GRAY)
                            .small(),
                    );
                });
            });
            ui.add_space(2.0);
        });

        if save_layout {
            self.save_active_profile();
            self.layout_error_message = None;
            persist_layout_store_now = true;
        }
        if let Some(idx) = load_profile_idx {
            self.apply_profile(idx);
            self.layout_error_message = None;
            persist_layout_store_now = true;
        }
        if open_save_as {
            self.save_as_modal_open = true;
            self.save_as_name_input.clear();
            self.layout_error_message = None;
        }
        if open_rename {
            self.rename_modal_open = true;
            self.rename_name_input = self
                .layout_store
                .profiles
                .get(self.selected_profile_idx)
                .map(|profile| profile.name.clone())
                .unwrap_or_default();
            self.layout_error_message = None;
        }
        if open_delete_confirm {
            self.delete_confirm_open = true;
            self.layout_error_message = None;
        }

        let mut apply_after_delete: Option<usize> = None;

        if self.save_as_modal_open {
            let mut open = self.save_as_modal_open;
            let mut create_clicked = false;
            let mut cancel_clicked = false;
            egui::Window::new("Save Layout As")
                .id(egui::Id::unique("layout_save_as_modal"))
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label("New profile name");
                    let input = ui.add(
                        egui::TextEdit::singleline(&mut self.save_as_name_input)
                            .desired_width(260.0)
                            .font(egui::TextStyle::Monospace),
                    );
                    if input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        create_clicked = true;
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Create").clicked() {
                            create_clicked = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancel_clicked = true;
                        }
                    });
                });
            if create_clicked {
                let profile_name = self.save_as_name_input.clone();
                match self.create_profile(&profile_name) {
                    Ok(()) => {
                        open = false;
                        self.layout_error_message = None;
                        persist_layout_store_now = true;
                    }
                    Err(err) => self.layout_error_message = Some(err),
                }
            }
            if cancel_clicked {
                open = false;
            }
            self.save_as_modal_open = open;
        }

        if self.rename_modal_open {
            let mut open = self.rename_modal_open;
            let mut rename_clicked = false;
            let mut cancel_clicked = false;
            egui::Window::new("Rename Layout")
                .id(egui::Id::unique("layout_rename_modal"))
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label("Profile name");
                    let input = ui.add(
                        egui::TextEdit::singleline(&mut self.rename_name_input)
                            .desired_width(260.0)
                            .font(egui::TextStyle::Monospace),
                    );
                    if input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        rename_clicked = true;
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Rename").clicked() {
                            rename_clicked = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancel_clicked = true;
                        }
                    });
                });
            if rename_clicked {
                let idx = self.selected_profile_idx;
                let profile_name = self.rename_name_input.clone();
                match self.rename_profile(idx, &profile_name) {
                    Ok(()) => {
                        open = false;
                        self.layout_error_message = None;
                        persist_layout_store_now = true;
                    }
                    Err(err) => self.layout_error_message = Some(err),
                }
            }
            if cancel_clicked {
                open = false;
            }
            self.rename_modal_open = open;
        }

        if self.delete_confirm_open {
            let mut open = self.delete_confirm_open;
            let mut delete_clicked = false;
            let mut cancel_clicked = false;
            let selected_name = self
                .layout_store
                .profiles
                .get(self.selected_profile_idx)
                .map(|profile| profile.name.as_str())
                .unwrap_or(DEFAULT_LAYOUT_PROFILE_NAME);
            egui::Window::new("Delete Layout")
                .id(egui::Id::unique("layout_delete_modal"))
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(format!("Delete profile \"{}\"?", selected_name));
                    ui.horizontal(|ui| {
                        if ui.button("Delete").clicked() {
                            delete_clicked = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancel_clicked = true;
                        }
                    });
                });
            if delete_clicked {
                let idx = self.selected_profile_idx;
                match self.delete_profile(idx) {
                    Ok(deleted_active) => {
                        if deleted_active {
                            apply_after_delete = Some(self.active_profile_idx);
                        }
                        open = false;
                        self.layout_error_message = None;
                        persist_layout_store_now = true;
                    }
                    Err(err) => self.layout_error_message = Some(err),
                }
            }
            if cancel_clicked {
                open = false;
            }
            self.delete_confirm_open = open;
        }

        if let Some(idx) = apply_after_delete {
            self.apply_profile(idx);
            persist_layout_store_now = true;
        }

        if persist_layout_store_now {
            if let Some(storage) = frame.storage_mut() {
                self.persist_layout_store(storage);
            }
        }

        let needs_recompute = {
            let picker_state = self.picker_state.lock().unwrap();
            self.picker_query != self.picker_last_query
                || (self.picker_open && picker_state.ticker_epoch != self.picker_last_epoch)
        };
        if picker_force_recompute || needs_recompute {
            self.recompute_picker_list();
        }

        if self.picker_open {
            let max_idx = self.picker_filtered.len().saturating_sub(1);
            let mut selected_idx = self.picker_selected_idx.min(max_idx);
            let mut down_pressed = false;
            let mut up_pressed = false;
            let mut enter_pressed = false;
            let mut escape_pressed = false;
            ctx.input(|i| {
                down_pressed = i.key_pressed(egui::Key::ArrowDown);
                up_pressed = i.key_pressed(egui::Key::ArrowUp);
                enter_pressed = i.key_pressed(egui::Key::Enter);
                escape_pressed = i.key_pressed(egui::Key::Escape);
            });
            if down_pressed {
                selected_idx = (selected_idx + 1).min(max_idx);
            }
            if up_pressed {
                selected_idx = selected_idx.saturating_sub(1);
            }
            self.picker_selected_idx = selected_idx;

            if escape_pressed {
                self.picker_open = false;
            } else if enter_pressed {
                if self.picker_filtered.is_empty() {
                    self.picker_open = false;
                    trigger_reconnect = true;
                } else {
                    let symbol = self.picker_filtered[self.picker_selected_idx.min(max_idx)]
                        .symbol
                        .clone();
                    self.select_symbol_for_reconnect(&symbol);
                    trigger_reconnect = true;
                }
            }
        }

        if !self.picker_open && symbol_has_focus && ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
            trigger_reconnect = true;
        }

        if self.picker_open {
            if let Some(input_rect) = picker_input_rect {
                let popup_response = egui::Area::new(popup_id)
                    .order(egui::Order::Foreground)
                    .fixed_pos(egui::pos2(input_rect.left(), input_rect.bottom() + 2.0))
                    .show(ctx, |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.set_min_width(500.0);

                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Sort:")
                                        .color(egui::Color32::GRAY)
                                        .small(),
                                );
                                for (mode, label) in [
                                    (PickerSortMode::Volume, "Vol"),
                                    (PickerSortMode::Change, "Chg"),
                                    (PickerSortMode::Alphabetical, "ABC"),
                                ] {
                                    let text = if self.picker_sort_mode == mode {
                                        egui::RichText::new(label).strong().color(AMBER_COLOR)
                                    } else {
                                        egui::RichText::new(label).color(egui::Color32::GRAY)
                                    };
                                    if ui.add(egui::Button::new(text).frame(false)).clicked() {
                                        self.picker_sort_mode = mode;
                                        self.recompute_picker_list();
                                    }
                                }

                                let picker_status = {
                                    let picker_state = self.picker_state.lock().unwrap();
                                    picker_state.status.clone()
                                };
                                let (status_text, status_color) = match picker_status {
                                    PickerStatus::Live => {
                                        ("●", egui::Color32::from_rgb(50, 255, 100))
                                    }
                                    PickerStatus::Loading => ("◌", egui::Color32::YELLOW),
                                    PickerStatus::Stale => ("◌ stale", egui::Color32::YELLOW),
                                    PickerStatus::Reconnecting => ("↻", egui::Color32::YELLOW),
                                    PickerStatus::Error(_) => ("✗", egui::Color32::RED),
                                };
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(status_text)
                                                .color(status_color)
                                                .small(),
                                        );
                                    },
                                );
                            });

                            ui.separator();

                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [170.0, 16.0],
                                    egui::Label::new(
                                        egui::RichText::new("Symbol")
                                            .color(egui::Color32::GRAY)
                                            .small(),
                                    ),
                                );
                                ui.add_sized(
                                    [95.0, 16.0],
                                    egui::Label::new(
                                        egui::RichText::new("Last")
                                            .color(egui::Color32::GRAY)
                                            .small(),
                                    ),
                                );
                                ui.add_sized(
                                    [70.0, 16.0],
                                    egui::Label::new(
                                        egui::RichText::new("24h %")
                                            .color(egui::Color32::GRAY)
                                            .small(),
                                    ),
                                );
                                ui.add_sized(
                                    [90.0, 16.0],
                                    egui::Label::new(
                                        egui::RichText::new("Volume")
                                            .color(egui::Color32::GRAY)
                                            .small(),
                                    ),
                                );
                            });

                            let mut clicked_symbol: Option<String> = None;
                            let picker_venue = self.picker_venue;
                            egui::ScrollArea::vertical()
                                .max_height(400.0)
                                .show(ui, |ui| {
                                    for (idx, row) in self.picker_filtered.iter().enumerate() {
                                        let is_selected = idx == self.picker_selected_idx;
                                        let bg = if is_selected {
                                            egui::Color32::from_rgb(40, 50, 70)
                                        } else {
                                            egui::Color32::TRANSPARENT
                                        };

                                        let price_text = if row.last_price > 0.0 {
                                            if row.last_price >= 1000.0 {
                                                format!("{:.2}", row.last_price)
                                            } else {
                                                format!("{:.4}", row.last_price)
                                            }
                                        } else {
                                            "—".to_string()
                                        };
                                        let sign = if row.change_pct > 0.0 { "+" } else { "" };
                                        let change_color = if row.change_pct > 0.0 {
                                            BID_COLOR
                                        } else if row.change_pct < 0.0 {
                                            ASK_COLOR
                                        } else {
                                            egui::Color32::GRAY
                                        };

                                        let row_response = egui::Frame::NONE
                                            .fill(bg)
                                            .inner_margin(egui::Margin::symmetric(4, 2))
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    venue_badge::venue_badge(
                                                        ui,
                                                        picker_venue,
                                                        14.0,
                                                    );
                                                    ui.add_sized(
                                                        [150.0, 18.0],
                                                        egui::Label::new(
                                                            egui::RichText::new(format!(
                                                                "{} ({})",
                                                                row.symbol, row.base_asset
                                                            ))
                                                            .color(egui::Color32::WHITE)
                                                            .monospace(),
                                                        ),
                                                    );
                                                    ui.add_sized(
                                                        [95.0, 18.0],
                                                        egui::Label::new(
                                                            egui::RichText::new(price_text)
                                                                .color(egui::Color32::from_rgb(
                                                                    200, 200, 200,
                                                                ))
                                                                .monospace(),
                                                        ),
                                                    );
                                                    ui.add_sized(
                                                        [70.0, 18.0],
                                                        egui::Label::new(
                                                            egui::RichText::new(format!(
                                                                "{}{:.2}%",
                                                                sign, row.change_pct
                                                            ))
                                                            .color(change_color)
                                                            .monospace(),
                                                        ),
                                                    );
                                                    ui.add_sized(
                                                        [90.0, 18.0],
                                                        egui::Label::new(
                                                            egui::RichText::new(format_volume(
                                                                row.quote_volume,
                                                            ))
                                                            .color(egui::Color32::from_rgb(
                                                                150, 150, 150,
                                                            ))
                                                            .monospace(),
                                                        ),
                                                    );
                                                });
                                            })
                                            .response
                                            .interact(egui::Sense::click());

                                        if is_selected {
                                            row_response.scroll_to_me(Some(egui::Align::Center));
                                        }
                                        if row_response.hovered() {
                                            self.picker_selected_idx = idx;
                                        }
                                        if row_response.clicked() {
                                            clicked_symbol = Some(row.symbol.clone());
                                        }
                                    }
                                });

                            if self.picker_filtered.is_empty() {
                                ui.label(
                                    egui::RichText::new("No symbols found")
                                        .color(egui::Color32::GRAY)
                                        .italics(),
                                );
                            }

                            if let Some(symbol) = clicked_symbol {
                                self.select_symbol_for_reconnect(&symbol);
                                trigger_reconnect = true;
                            }
                        });
                    });
                picker_popup_rect = Some(popup_response.response.rect);
            }
        }

        if self.picker_open {
            let clicked_elsewhere = ctx.input(|i| {
                if !i.pointer.any_click() {
                    return false;
                }
                let pos = i.pointer.interact_pos().unwrap_or(egui::Pos2::ZERO);
                let in_input = picker_input_rect.is_some_and(|rect| rect.contains(pos));
                let in_popup = picker_popup_rect.is_some_and(|rect| rect.contains(pos));
                !in_input && !in_popup
            });
            if clicked_elsewhere {
                self.picker_open = false;
            }
        }

        if trigger_reconnect {
            self.reconnect();
            return;
        }

        if reset_layout {
            self.reset_layout();
        }

        // Stats bar
        egui::Panel::top("stats_bar").show(root_ui, |ui| {
            ui.add_space(3.0);
            if self.stats_bar.show(ui, &state) {
                ui.ctx().request_repaint();
            }
            ui.add_space(3.0);
        });

        let mut dock_tree = std::mem::replace(
            &mut self.dock_tree,
            egui_tiles::Tree::empty(egui::Id::unique("workspace_tmp")),
        );
        let mut tree_edited = false;
        egui::CentralPanel::default().show(root_ui, |ui| {
            let mut renderer = AppPaneRenderer {
                app: self,
                snaps: &snaps,
                ctx,
            };
            let mut behavior = WorkspaceBehavior {
                renderer: &mut renderer,
                edited: &mut tree_edited,
            };
            dock_tree.ui(&mut behavior, ui);
        });
        self.dock_tree = dock_tree;
        if tree_edited {
            self.layout_dirty = true;
        }
    }
}

impl OrderBookApp {
    fn render_heatmap_pane_body(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        state: &StateSnapshot,
    ) {
        ui.set_min_size(egui::vec2(48.0, 48.0));
        let _ = ctx;
        let frame = self.heatmap_view.show(ui, state);
        if frame.animating {
            // Live scroll and view animations run at display refresh rate.
            ui.ctx().request_repaint();
        }
    }

    fn render_fill_kill_pane_body(&mut self, ui: &mut egui::Ui, state: &StateSnapshot) {
        ui.set_min_size(egui::vec2(48.0, 48.0));
        ui.add_space(2.0);
        self.flow_view.show(ui, state);
    }
    fn render_order_book_pane_body(&mut self, ui: &mut egui::Ui, state: &StateSnapshot) {
        ui.set_min_size(egui::vec2(48.0, 48.0));
        if self.ladder_view.show(ui, state) {
            ui.ctx().request_repaint();
        }
    }

    fn render_trades_tape_pane_body(&mut self, ui: &mut egui::Ui, state: &StateSnapshot) {
        ui.set_min_size(egui::vec2(48.0, 48.0));
        ui.add_space(2.0);
        if self.tape_view.show(ui, state) {
            ui.ctx().request_repaint();
        }
    }

    fn render_market_impact_pane_body(&mut self, ui: &mut egui::Ui, state: &StateSnapshot) {
        ui.set_min_size(egui::vec2(48.0, 48.0));
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(2.0);

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Size ($):").color(egui::Color32::GRAY));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.impact_notional_input)
                            .desired_width(100.0)
                            .font(egui::TextStyle::Monospace),
                    );
                });
                if let Ok(val) = self.impact_notional_input.trim().parse::<f64>() {
                    self.impact_notional_usd = val.max(0.0);
                }

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Side:").color(egui::Color32::GRAY));
                    ui.radio_value(&mut self.impact_side_is_buy, true, "Buy");
                    ui.radio_value(&mut self.impact_side_is_buy, false, "Sell");
                });
                ui.add_space(4.0);

                if self.impact_notional_usd <= 0.0 {
                    ui.label(
                        egui::RichText::new("Enter a positive notional value.")
                            .color(egui::Color32::GRAY),
                    );
                    return;
                }

                let impact = if self.impact_side_is_buy {
                    &state.buy_impact
                } else {
                    &state.sell_impact
                };

                if impact.total_qty_filled <= 0.0 {
                    ui.label(
                        egui::RichText::new("No order book data yet.")
                            .color(egui::Color32::GRAY)
                            .italics(),
                    );
                    return;
                }

                let side_color = if self.impact_side_is_buy {
                    BID_BRIGHT
                } else {
                    ASK_BRIGHT
                };
                let slippage_color = if impact.slippage_bps < 5.0 {
                    BID_COLOR
                } else if impact.slippage_bps <= 20.0 {
                    AMBER_COLOR
                } else {
                    ASK_COLOR
                };
                let qty_symbol = state.base_asset.as_str();

                let mut row = |label: &str, value: String, value_color: egui::Color32| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(label).color(egui::Color32::GRAY));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(egui::RichText::new(value).color(value_color).monospace());
                        });
                    });
                };

                row(
                    "Avg Fill:",
                    format_price(impact.avg_fill_price, state.price_decimals),
                    side_color,
                );
                row(
                    "Worst Fill:",
                    format_price(impact.worst_fill_price, state.price_decimals),
                    side_color,
                );
                row(
                    "Slippage:",
                    format!(
                        "{:.3}% ({:.1} bps)",
                        impact.slippage_pct, impact.slippage_bps
                    ),
                    slippage_color,
                );
                row(
                    "Levels Used:",
                    format!("{}", impact.levels_consumed),
                    egui::Color32::WHITE,
                );
                row(
                    "Qty Filled:",
                    format!("{:.6} {}", impact.total_qty_filled, qty_symbol),
                    egui::Color32::WHITE,
                );
                row(
                    "Notional:",
                    format!("${:.2}", impact.total_notional),
                    egui::Color32::WHITE,
                );

                let status = if impact.fully_filled {
                    (
                        format!("Fully filled (${:.2})", impact.total_notional),
                        BID_COLOR,
                    )
                } else {
                    (
                        format!(
                            "Partial fill (${:.2} of ${:.2})",
                            impact.total_notional, self.impact_notional_usd
                        ),
                        AMBER_COLOR,
                    )
                };
                row("Status:", status.0, status.1);
            });
    }
}

// A cloneable snapshot of the shared state for the UI to consume.
#[derive(Clone)]
pub struct StateSnapshot {
    pub bids: Arc<Vec<(f64, f64)>>,
    pub asks: Arc<Vec<(f64, f64)>>,
    pub depth_history_epoch: u64,
    pub trade_epoch: u64,
    pub spread: f64,
    pub mid_price: f64,
    pub connected: bool,
    pub status_msg: String,
    pub latency_ms: i64,
    pub trades: Arc<Vec<(u64, f64, f64, bool)>>, // (timestamp, price, qty, is_buy)
    pub depth_slices: Arc<Vec<Arc<DepthSlice>>>,
    pub buy_impact: MarketImpact,
    pub sell_impact: MarketImpact,
    pub tick_size: f64,
    pub price_decimals: usize,
    pub metrics: crate::metrics::MetricsSnapshot,
    pub conn: crate::models::ConnState,
    pub mark: crate::models::MarkInfo,
    pub oi_notional: f64,
    pub oi_delta_5m: Option<f64>,
    /// Base asset of the market, e.g. `BTC` (empty until the catalog loads).
    pub base_asset: String,
    /// Each venue's book on a combined market (empty otherwise).
    pub sources: Arc<Vec<crate::models::SourceBook>>,
}

impl SharedState {
    pub fn clone_snapshot(&mut self, impact_notional: f64) -> StateSnapshot {
        let best_bid = self.order_book.best_bid().map(|(p, _)| p).unwrap_or(0.0);
        let best_ask = self.order_book.best_ask().map(|(p, _)| p).unwrap_or(0.0);
        let mid = (best_bid + best_ask) / 2.0;
        let spread = self.order_book.spread().unwrap_or(0.0);
        let buy_impact = self
            .order_book
            .estimate_market_impact(impact_notional, true, mid);
        let sell_impact = self
            .order_book
            .estimate_market_impact(impact_notional, false, mid);

        if self.snapshot_book_epoch != self.depth_epoch {
            self.snapshot_bids = Arc::new(
                self.order_book
                    .bids
                    .iter()
                    .rev()
                    .map(|(p, q)| (p.0, *q))
                    .collect(),
            );
            self.snapshot_asks = Arc::new(
                self.order_book
                    .asks
                    .iter()
                    .map(|(p, q)| (p.0, *q))
                    .collect(),
            );
            self.snapshot_book_epoch = self.depth_epoch;
        }

        if self.snapshot_trade_epoch != self.trade_epoch {
            self.snapshot_trades = Arc::new(
                self.trade_history
                    .trades
                    .iter()
                    .map(|t| (t.timestamp_ms, t.price, t.quantity, t.is_buy))
                    .collect(),
            );
            self.snapshot_trade_epoch = self.trade_epoch;
        }
        // Share the rolling heatmap columns only when a new one was recorded.
        // This copies Arc pointers (cheap); the columns themselves are never rebuilt.
        if self.snapshot_depth_slices_epoch != self.depth_history_epoch {
            self.snapshot_depth_slices =
                Arc::new(self.depth_history.columns.iter().cloned().collect());
            self.snapshot_depth_slices_epoch = self.depth_history_epoch;
        }
        let depth_slices = Arc::clone(&self.snapshot_depth_slices);

        StateSnapshot {
            bids: Arc::clone(&self.snapshot_bids),
            asks: Arc::clone(&self.snapshot_asks),
            depth_history_epoch: self.depth_history_epoch,
            trade_epoch: self.trade_epoch,
            spread,
            mid_price: mid,
            connected: self.connected,
            status_msg: self.status_msg.clone(),
            latency_ms: self.latency_ms,
            trades: Arc::clone(&self.snapshot_trades),
            depth_slices,
            buy_impact,
            sell_impact,
            tick_size: self.tick_size,
            price_decimals: self.price_decimals,
            conn: self.conn.clone(),
            mark: self.mark.clone(),
            oi_notional: self.oi.oi_notional,
            // Relative 5-minute change of open interest.
            oi_delta_5m: self
                .oi
                .oi_delta_5m()
                .map(|d| d / (self.oi.oi_qty - d))
                .filter(|r| r.is_finite()),
            metrics: self.metrics.snapshot(),
            base_asset: self
                .instrument
                .as_ref()
                .map(|i| i.base.clone())
                .unwrap_or_default(),
            sources: Arc::clone(&self.sources),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/ui_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/frame_bench.rs"]
mod frame_bench;
