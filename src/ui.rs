use crate::market::{MarketId, Venue};
use crate::markets::Markets;
use crate::models::{DepthSlice, MarketImpact, PickerSharedState, SharedState, HISTORY_MAX_AGE_MS};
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
mod picker;
mod sources_strip;
mod stats_bar;
mod tape_view;
mod venue_badge;

const BID_COLOR: egui::Color32 = egui::Color32::from_rgb(0, 200, 80);
const BID_BRIGHT: egui::Color32 = egui::Color32::from_rgb(50, 255, 100);
const ASK_COLOR: egui::Color32 = egui::Color32::from_rgb(220, 50, 50);
const ASK_BRIGHT: egui::Color32 = egui::Color32::from_rgb(255, 80, 80);
const AMBER_COLOR: egui::Color32 = egui::Color32::from_rgb(255, 180, 70);
const REPAINT_MS_IDLE: u64 = 66;
const REPAINT_MS_ACTIVE: u64 = 16;
const INTERACTION_DECAY_MS: u64 = 200;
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
    picker: picker::Picker,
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
    demo_switched: bool,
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
        // Every catalog runs from launch so the picker's lookbacks have
        // history by the time it is opened.
        for v in Venue::ALL {
            app.ensure_feed(v);
        }
        let primary = app.markets.primary().venue;
        app.set_picker_venue(primary);
        // Dev aid for snapshots: open the picker on start with this query.
        if let Some(q) = std::env::var_os("OPENBOOK_SNAPSHOT_PICKER") {
            app.picker.open_fresh();
            app.picker.query = q.to_string_lossy().into_owned();
        }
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
            picker: picker::Picker::new(),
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
            demo_switched: false,
            on_data: None,
        }
    }

    /// Opens `id` as the primary market (restarting it if it already is),
    /// using the catalog's spelling of the symbol.
    /// Dev aid: plays `OPENBOOK_DEMO_SWITCH` (see `frame_probe::demo_switch`).
    fn demo_switch(&mut self, t: f64) {
        if self.demo_switched {
            return;
        }
        let Some((query, market)) = frame_probe::demo_switch(t) else {
            return;
        };
        if !self.picker.open {
            self.picker.open_fresh();
        }
        self.picker.query = query;
        if let Some(m) = market {
            self.demo_switched = true;
            if let Some(id) = crate::markets::Markets::from_env_list(&m)
                .into_iter()
                .next()
            {
                self.open_market(id);
            }
        }
    }

    fn open_market(&mut self, id: MarketId) {
        let typed = id.symbol.trim();
        let typed = if typed.is_empty() {
            id.venue.default_symbol()
        } else {
            typed
        };
        let symbol = if id.venue == Venue::Combined {
            typed.to_uppercase()
        } else {
            self.picker_feeds
                .get(&id.venue)
                .and_then(|f| {
                    crate::net::lock(f)
                        .catalog
                        .iter()
                        .find(|e| e.symbol.eq_ignore_ascii_case(typed))
                        .map(|e| e.symbol.clone())
                })
                .unwrap_or_else(|| typed.to_string())
        };
        let id = MarketId::new(id.venue, &symbol);
        self.picker.remember(&id);
        self.picker.open = false;
        self.picker.query.clear();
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

    /// Starts `venue`'s catalog feed if it isn't running. The combined venue
    /// lists the USD-M catalog, so it shares that feed.
    fn ensure_feed(&mut self, venue: Venue) -> Arc<Mutex<PickerSharedState>> {
        let venue = if venue == Venue::Combined {
            Venue::BinanceUsdm
        } else {
            venue
        };
        let on_data = self.on_data.clone();
        let shutdowns = &mut self.picker_shutdowns;
        Arc::clone(self.picker_feeds.entry(venue).or_insert_with(|| {
            let state = Arc::new(Mutex::new(PickerSharedState::new()));
            let (handle, shutdown) = crate::net::ShutdownHandle::new();
            crate::net::spawn_catalog_task(venue, Arc::clone(&state), shutdown, on_data);
            shutdowns.push(handle);
            state
        }))
    }

    /// Points the picker at `venue`, keeping the query.
    fn set_picker_venue(&mut self, venue: Venue) {
        self.picker_venue = venue;
        self.picker_state = self.ensure_feed(venue);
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
        frame_probe::record_tick(ctx, self.started, state.metrics.flow[1].trades_per_sec);
        if let Some(t) = frame_probe::record_elapsed() {
            self.demo_switch(t);
        }

        self.sync_profile_indices();
        if self.persist_layout_store_on_next_frame {
            if let Some(storage) = frame.storage_mut() {
                self.persist_layout_store(storage);
                self.persist_layout_store_on_next_frame = false;
            }
        }

        let mut picker_input_rect: Option<egui::Rect> = None;
        let mut focus_search = false;
        let mut search_focused = false;
        let mut pick: Option<MarketId> = None;
        let mut reset_layout = false;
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

                // Market picker: badge + search field; the popup does the rest.
                let primary = self.markets.primary().clone();
                if venue_badge::venue_badge(ui, primary.venue, 18.0)
                    .interact(egui::Sense::click())
                    .on_hover_text(format!("{}: click to pick a market", primary.venue.label()))
                    .clicked()
                {
                    self.set_picker_venue(primary.venue);
                    self.picker.open_fresh();
                    focus_search = true;
                }
                let hint = if self.picker.open {
                    format!("Search {}…", self.picker_venue.label())
                } else {
                    primary.symbol.clone()
                };
                let sym_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.picker.query)
                        .id(egui::Id::unique("market_search"))
                        .desired_width(150.0)
                        .font(egui::TextStyle::Monospace)
                        .lock_focus(true)
                        .hint_text(egui::RichText::new(hint).color(if self.picker.open {
                            egui::Color32::GRAY
                        } else {
                            egui::Color32::from_rgb(226, 232, 240)
                        })),
                );
                picker_input_rect = Some(sym_resp.rect);
                if sym_resp.gained_focus() && !self.picker.open {
                    self.set_picker_venue(primary.venue);
                    self.picker.open_fresh();
                }
                if sym_resp.changed() {
                    self.picker.open = true;
                }
                if focus_search {
                    sym_resp.request_focus();
                }
                search_focused = sym_resp.has_focus();
                if ui
                    .button("⟳")
                    .on_hover_text("Reconnect this market")
                    .clicked()
                {
                    pick = Some(primary.clone());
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

        if self.picker.open {
            let state_arc = Arc::clone(&self.picker_state);
            let st = crate::net::lock(&state_arc);
            self.picker.refresh(self.picker_venue, &st);
            let mut action = if search_focused {
                self.picker.keys(ctx, self.picker_venue)
            } else {
                picker::Action::None
            };
            let mut popup_rect = None;
            if let Some(anchor) = picker_input_rect {
                let (a, rect) = self.picker.show(ctx, anchor, self.picker_venue, &st);
                popup_rect = Some(rect);
                if !matches!(a, picker::Action::None) {
                    action = a;
                }
            }
            drop(st);
            let clicked_elsewhere = ctx.input(|i| {
                i.pointer.any_click()
                    && i.pointer.interact_pos().is_some_and(|pos| {
                        !picker_input_rect.is_some_and(|r| r.contains(pos))
                            && !popup_rect.is_some_and(|r| r.contains(pos))
                    })
            });
            match action {
                picker::Action::Pick(id) => pick = Some(id),
                picker::Action::Venue(v) => {
                    self.set_picker_venue(v);
                    ctx.memory_mut(|m| m.request_focus(egui::Id::unique("market_search")));
                }
                picker::Action::Close => {
                    self.picker.open = false;
                    self.picker.query.clear();
                    ctx.memory_mut(|m| m.surrender_focus(egui::Id::unique("market_search")));
                }
                picker::Action::None if clicked_elsewhere => {
                    self.picker.open = false;
                    self.picker.query.clear();
                }
                picker::Action::None => {}
            }
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        if let Some(id) = pick {
            ctx.memory_mut(|m| m.surrender_focus(egui::Id::unique("market_search")));
            self.open_market(id);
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
            if self.markets.primary().venue == Venue::Combined {
                ui.add_space(2.0);
                sources_strip::show(ui, &state);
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
