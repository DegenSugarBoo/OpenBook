use crate::metrics::MetricsEngine;
use ordered_float::OrderedFloat;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

pub const HISTORY_MAX_AGE_MS: u64 = 180_000;
pub const ORDER_BOOK_MAX_LEVELS_PER_SIDE: usize = 3000;
/// Spacing between heatmap columns. 180 s / 250 ms = 720 columns, about one per pixel
/// at the heatmap's maximum texture width of 800.
pub const DEPTH_COLUMN_INTERVAL_MS: u64 = 250;

#[derive(Debug, Deserialize)]
pub struct RestDepthResponse {
    #[serde(rename = "lastUpdateId")]
    pub last_update_id: u64,
    pub bids: Vec<[String; 2]>,
    pub asks: Vec<[String; 2]>,
}

#[derive(Debug, Deserialize)]
pub struct ServerTimeResponse {
    #[serde(rename = "serverTime")]
    pub server_time: u64,
}

#[derive(Debug, Deserialize)]
pub struct ExchangeInfoResponse {
    pub symbols: Vec<ExchangeSymbolInfo>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ExchangeSymbolInfo {
    pub symbol: String,
    pub filters: Vec<serde_json::Value>,
    #[serde(rename = "baseAsset", default)]
    pub base_asset: String,
    #[serde(rename = "quoteAsset", default)]
    pub quote_asset: String,
    #[serde(rename = "contractType", default)]
    pub contract_type: String,
    #[serde(rename = "status", default)]
    pub status: String,
    /// COIN-M: quote units (USD) per contract.
    #[serde(rename = "contractSize", default)]
    pub contract_size: f64,
}

#[derive(Debug, Deserialize, Clone)]
pub struct WsDepthUpdate {
    #[serde(rename = "E", default)]
    pub event_time: u64,
    #[serde(rename = "U")]
    pub first_update_id: u64,
    #[serde(rename = "u")]
    pub final_update_id: u64,
    /// Futures only; 0 on spot.
    #[serde(rename = "pu", default)]
    pub prev_final_update_id: u64,
    #[serde(rename = "b")]
    pub bids: Vec<[String; 2]>,
    #[serde(rename = "a")]
    pub asks: Vec<[String; 2]>,
}

#[derive(Clone, Debug)]
pub struct OrderBook {
    pub bids: BTreeMap<OrderedFloat<f64>, f64>,
    pub asks: BTreeMap<OrderedFloat<f64>, f64>,
    pub last_event_time: u64,
    pub clock_offset: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MarketImpact {
    pub avg_fill_price: f64,
    pub worst_fill_price: f64,
    pub slippage_bps: f64,
    pub slippage_pct: f64,
    pub levels_consumed: usize,
    pub total_qty_filled: f64,
    pub total_notional: f64,
    pub fully_filled: bool,
}

impl OrderBook {
    pub fn new() -> Self {
        Self {
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            last_event_time: 0,
            clock_offset: 0,
        }
    }

    /// Replaces the book. Levels with a non-positive size are skipped.
    pub fn replace(&mut self, bids: &[(f64, f64)], asks: &[(f64, f64)]) {
        self.bids.clear();
        self.asks.clear();
        self.apply_levels(bids, asks, self.last_event_time);
    }

    /// Applies a delta: a size of 0 removes the level.
    pub fn apply_levels(&mut self, bids: &[(f64, f64)], asks: &[(f64, f64)], event_time: u64) {
        fn side(map: &mut BTreeMap<OrderedFloat<f64>, f64>, levels: &[(f64, f64)]) {
            for &(p, q) in levels {
                if !p.is_finite() {
                    continue;
                }
                if q > 0.0 {
                    map.insert(OrderedFloat(p), q);
                } else {
                    map.remove(&OrderedFloat(p));
                }
            }
        }
        side(&mut self.bids, bids);
        side(&mut self.asks, asks);
        self.last_event_time = event_time;
    }

    pub fn mid(&self) -> Option<f64> {
        match (self.best_bid(), self.best_ask()) {
            (Some((b, _)), Some((a, _))) => Some((a + b) / 2.0),
            _ => None,
        }
    }

    pub fn best_bid(&self) -> Option<(f64, f64)> {
        self.bids.iter().next_back().map(|(p, q)| (p.0, *q))
    }

    pub fn best_ask(&self) -> Option<(f64, f64)> {
        self.asks.iter().next().map(|(p, q)| (p.0, *q))
    }

    pub fn spread(&self) -> Option<f64> {
        match (self.best_bid(), self.best_ask()) {
            (Some((bid, _)), Some((ask, _))) => Some(ask - bid),
            _ => None,
        }
    }

    /// Prune each side of the book to at most `max_levels` closest to the
    /// best bid/ask. Uses `BTreeMap::split_off` which is O(log N).
    pub fn prune_to_max_levels(&mut self, max_levels: usize) {
        // Bids: keep the highest `max_levels` entries (closest to best bid).
        if self.bids.len() > max_levels {
            let split_idx = self.bids.len() - max_levels;
            if let Some(&key) = self.bids.keys().nth(split_idx) {
                self.bids = self.bids.split_off(&key);
            }
        }
        // Asks: keep the lowest `max_levels` entries (closest to best ask).
        if self.asks.len() > max_levels {
            if let Some(&key) = self.asks.keys().nth(max_levels) {
                self.asks.split_off(&key);
            }
        }
    }

    /// Simulate a market order of `notional_usd` and estimate fill/slippage.
    pub fn estimate_market_impact(
        &self,
        notional_usd: f64,
        is_buy: bool,
        mid_price: f64,
    ) -> MarketImpact {
        if notional_usd <= 0.0 {
            return MarketImpact::default();
        }

        let mut total_qty_filled = 0.0;
        let mut total_notional = 0.0;
        let mut worst_fill_price = 0.0;
        let mut levels_consumed = 0usize;
        let mut fully_filled = false;

        let consume_level = |price: f64,
                             qty: f64,
                             total_qty_filled: &mut f64,
                             total_notional: &mut f64,
                             worst_fill_price: &mut f64,
                             levels_consumed: &mut usize,
                             fully_filled: &mut bool| {
            if price <= 0.0 || qty <= 0.0 {
                return;
            }

            let level_notional = price * qty;
            if level_notional <= 0.0 {
                return;
            }

            *levels_consumed += 1;
            *worst_fill_price = price;

            if *total_notional + level_notional >= notional_usd {
                let remaining_notional = notional_usd - *total_notional;
                let partial_qty = remaining_notional / price;
                *total_qty_filled += partial_qty;
                *total_notional += remaining_notional;
                *fully_filled = true;
            } else {
                *total_qty_filled += qty;
                *total_notional += level_notional;
            }
        };

        if is_buy {
            for (&price, &qty) in &self.asks {
                consume_level(
                    price.0,
                    qty,
                    &mut total_qty_filled,
                    &mut total_notional,
                    &mut worst_fill_price,
                    &mut levels_consumed,
                    &mut fully_filled,
                );
                if fully_filled {
                    break;
                }
            }
        } else {
            for (&price, &qty) in self.bids.iter().rev() {
                consume_level(
                    price.0,
                    qty,
                    &mut total_qty_filled,
                    &mut total_notional,
                    &mut worst_fill_price,
                    &mut levels_consumed,
                    &mut fully_filled,
                );
                if fully_filled {
                    break;
                }
            }
        }

        let avg_fill_price = if total_qty_filled > 0.0 {
            total_notional / total_qty_filled
        } else {
            0.0
        };
        let slippage_pct = if avg_fill_price > 0.0 && mid_price > 0.0 {
            ((avg_fill_price - mid_price).abs() / mid_price) * 100.0
        } else {
            0.0
        };

        MarketImpact {
            avg_fill_price,
            worst_fill_price,
            slippage_bps: slippage_pct * 100.0,
            slippage_pct,
            levels_consumed,
            total_qty_filled,
            total_notional,
            fully_filled,
        }
    }
}

/// A compact snapshot of the order book at one point in time (one heatmap column).
///
/// Prices are stored as `f32` offsets from `base_price` and quantities as `f32`,
/// so a level costs 8 bytes instead of 16. Bids come first, then asks; each side
/// stays sorted by ascending price, which lets range queries use binary search.
#[derive(Clone, Debug)]
pub struct DepthSlice {
    pub timestamp_ms: u64,
    pub base_price: f64,
    levels: Vec<(f32, f32)>,
    pub bids_len: usize,
}

impl DepthSlice {
    /// Build a slice from absolute `(price, qty)` levels (bids first, then asks,
    /// each side sorted by ascending price).
    pub fn from_levels(timestamp_ms: u64, levels: &[(f64, f64)], bids_len: usize) -> Self {
        let bids_len = bids_len.min(levels.len());
        let base_price = Self::pick_base(
            levels[..bids_len].last().map(|l| l.0),
            levels[bids_len..].first().map(|l| l.0),
        );
        let levels = levels
            .iter()
            .map(|&(p, q)| ((p - base_price) as f32, q as f32))
            .collect();
        Self {
            timestamp_ms,
            base_price,
            levels,
            bids_len,
        }
    }

    fn from_book(timestamp_ms: u64, book: &OrderBook) -> Self {
        let base_price = Self::pick_base(
            book.best_bid().map(|(p, _)| p),
            book.best_ask().map(|(p, _)| p),
        );
        let mut levels = Vec::with_capacity(book.bids.len() + book.asks.len());
        levels.extend(
            book.bids
                .iter()
                .map(|(p, &q)| ((p.0 - base_price) as f32, q as f32)),
        );
        let bids_len = levels.len();
        levels.extend(
            book.asks
                .iter()
                .map(|(p, &q)| ((p.0 - base_price) as f32, q as f32)),
        );
        Self {
            timestamp_ms,
            base_price,
            levels,
            bids_len,
        }
    }

    fn pick_base(best_bid: Option<f64>, best_ask: Option<f64>) -> f64 {
        match (best_bid, best_ask) {
            (Some(b), Some(a)) => (b + a) / 2.0,
            (Some(b), None) => b,
            (None, Some(a)) => a,
            (None, None) => 0.0,
        }
    }

    pub fn len(&self) -> usize {
        self.levels.len()
    }

    pub fn is_empty(&self) -> bool {
        self.levels.is_empty()
    }

    /// All levels as `(price, qty, is_bid)`.
    pub fn iter_levels(&self) -> impl Iterator<Item = (f64, f64, bool)> + '_ {
        let base = self.base_price;
        let bids_len = self.bids_len;
        self.levels
            .iter()
            .enumerate()
            .map(move |(i, &(off, q))| (base + off as f64, q as f64, i < bids_len))
    }

    /// Best bid and best ask of this column (bids are stored ascending, asks ascending).
    pub fn best_bid_ask(&self) -> (Option<f64>, Option<f64>) {
        let base = self.base_price;
        let (bids, asks) = self.levels.split_at(self.bids_len);
        (
            bids.last().map(|l| base + l.0 as f64),
            asks.first().map(|l| base + l.0 as f64),
        )
    }

    /// Levels whose price lies in `[price_min, price_max]`, as `(price, qty, is_bid)`.
    /// Uses binary search on each side, so cost is proportional to the levels returned.
    pub fn levels_in_range(
        &self,
        price_min: f64,
        price_max: f64,
    ) -> impl Iterator<Item = (f64, f64, bool)> + '_ {
        let base = self.base_price;
        let lo = (price_min - base) as f32;
        let hi = (price_max - base) as f32;
        let (bids, asks) = self.levels.split_at(self.bids_len);
        let side_range = |side: &[(f32, f32)]| {
            let start = side.partition_point(|l| l.0 < lo);
            let end = side.partition_point(|l| l.0 <= hi);
            start..end.max(start)
        };
        let bid_range = side_range(bids);
        let ask_range = side_range(asks);
        bids[bid_range]
            .iter()
            .map(move |&(off, q)| (base + off as f64, q as f64, true))
            .chain(
                asks[ask_range]
                    .iter()
                    .map(move |&(off, q)| (base + off as f64, q as f64, false)),
            )
    }

    fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.levels.capacity() * std::mem::size_of::<(f32, f32)>()
    }
}

/// Rolling heatmap history: one compact book snapshot every `interval_ms`,
/// kept for `max_age_ms`. Memory is bounded by
/// `(max_age_ms / interval_ms) * levels_per_book * 8 bytes`
/// (about 35 MB worst case at the defaults with a 6000-level book).
pub struct DepthColumnHistory {
    pub columns: VecDeque<Arc<DepthSlice>>,
    pub max_age_ms: u64,
    pub interval_ms: u64,
}

impl DepthColumnHistory {
    pub fn new() -> Self {
        Self {
            columns: VecDeque::new(),
            max_age_ms: HISTORY_MAX_AGE_MS,
            interval_ms: DEPTH_COLUMN_INTERVAL_MS,
        }
    }

    pub fn reset_from_book(&mut self, book: &OrderBook, timestamp_ms: u64) {
        self.columns = VecDeque::new();
        self.columns
            .push_back(Arc::new(DepthSlice::from_book(timestamp_ms, book)));
    }

    /// Record the book if at least `interval_ms` has passed since the last column.
    /// Returns true if a column was added.
    pub fn on_book_update(&mut self, timestamp_ms: u64, book: &OrderBook) -> bool {
        if let Some(last) = self.columns.back() {
            if timestamp_ms < last.timestamp_ms.saturating_add(self.interval_ms) {
                return false;
            }
        }
        self.columns
            .push_back(Arc::new(DepthSlice::from_book(timestamp_ms, book)));
        self.prune_before(timestamp_ms.saturating_sub(self.max_age_ms));
        true
    }

    /// Drop columns older than `cutoff_ms`, always keeping the newest one.
    pub fn prune_before(&mut self, cutoff_ms: u64) -> bool {
        let initial = self.columns.len();
        while self.columns.len() > 1 && self.columns[0].timestamp_ms < cutoff_ms {
            self.columns.pop_front();
        }
        let cap = self.columns.capacity();
        if cap > 64 && cap > self.columns.len() * 2 {
            self.columns.shrink_to(self.columns.len() * 3 / 2);
        }
        self.columns.len() != initial
    }

    pub fn approx_bytes(&self) -> usize {
        self.columns.iter().map(|c| c.estimated_bytes()).sum()
    }

    pub fn time_range(&self) -> Option<(u64, u64)> {
        let first = self.columns.front()?.timestamp_ms;
        let last = self.columns.back()?.timestamp_ms;
        Some((first, last))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Trade {
    pub timestamp_ms: u64,
    pub received_at_ms: u64,
    pub price: f64,
    pub quantity: f64,
    pub is_buy: bool,
    /// aggTrade `f`: first underlying trade id merged into this record.
    pub first_id: u64,
    /// aggTrade `l`: last underlying trade id merged into this record.
    pub last_id: u64,
}

impl Trade {
    /// Real number of executions merged into this aggTrade record (`l - f + 1`).
    pub fn trade_count(&self) -> u64 {
        self.last_id.saturating_sub(self.first_id) + 1
    }
}

#[derive(Clone)]
pub struct TradeHistory {
    pub trades: VecDeque<Trade>,
    pub window_ms: u64,
    /// Trades ever added; lets a reader pick up only new ones.
    pub total: u64,
}

impl TradeHistory {
    pub fn new(window_ms: u64) -> Self {
        Self {
            trades: VecDeque::new(),
            window_ms,
            total: 0,
        }
    }

    pub fn add_trade(&mut self, trade: Trade) {
        let now_ms = trade.received_at_ms;
        self.trades.push_back(trade);
        self.total += 1;
        self.prune_now(now_ms);
    }

    pub fn prune_now(&mut self, now_ms: u64) -> usize {
        let cutoff = now_ms.saturating_sub(self.window_ms);
        let initial_len = self.trades.len();
        while let Some(trade) = self.trades.front() {
            if trade.received_at_ms < cutoff {
                self.trades.pop_front();
            } else {
                break;
            }
        }
        let removed = initial_len.saturating_sub(self.trades.len());
        // Reclaim memory when capacity is much larger than usage (e.g. after
        // a burst of high TPS subsides).  We use 2× as the threshold and
        // shrink to 1.5× to leave some headroom.
        if removed > 0 {
            let cap = self.trades.capacity();
            let len = self.trades.len();
            if cap > 1024 && cap > len * 2 {
                self.trades.shrink_to(len * 3 / 2);
            }
        }
        removed
    }

    pub fn rolling_tps(&self, now_exchange_ms: u64, window_ms: u64) -> f64 {
        if self.trades.is_empty() || window_ms == 0 {
            return 0.0;
        }

        let cutoff = now_exchange_ms.saturating_sub(window_ms);
        let trades_in_window = self
            .trades
            .iter()
            .filter(|trade| trade.timestamp_ms >= cutoff)
            .count();

        trades_in_window as f64 / (window_ms as f64 / 1000.0)
    }
}

/// Connection lifecycle of the market-data session (owned by `net::session`).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ConnState {
    /// Opening the WebSocket connections.
    #[default]
    Connecting,
    /// Connected; buffering diffs and bridging the REST snapshot.
    Syncing,
    /// Book is synced and diffs are applied contiguously.
    Live,
    /// Waiting to retry. `retry_at_ms` is local unix time in milliseconds.
    Reconnecting { attempt: u32, retry_at_ms: u64 },
    /// Shut down (symbol switch, app exit or unknown symbol).
    Stopped,
}

/// Latest `<symbol>@markPrice@1s` payload.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MarkInfo {
    pub mark_price: f64,
    pub index_price: f64,
    pub funding_rate: f64,
    pub next_funding_ms: u64,
    pub ts_ms: u64,
}

/// Open-interest history window kept in memory.
pub const OI_SERIES_MAX_AGE_MS: u64 = 3_600_000;

/// Open interest polled over REST (`/fapi/v1/openInterest`).
#[derive(Clone, Debug, Default)]
pub struct OiInfo {
    /// Open interest in contracts (base-asset quantity).
    pub oi_qty: f64,
    /// `oi_qty` valued at the mark price (or book mid when no mark yet).
    pub oi_notional: f64,
    pub ts_ms: u64,
    /// `(ts_ms, oi_qty)` samples, capped to the last hour.
    pub series: VecDeque<(u64, f64)>,
}

impl OiInfo {
    pub fn push(&mut self, ts_ms: u64, qty: f64, ref_price: f64) {
        self.oi_qty = qty;
        self.oi_notional = qty * ref_price;
        self.ts_ms = ts_ms;
        if let Some(&(last_ts, _)) = self.series.back() {
            if ts_ms <= last_ts {
                return;
            }
        }
        self.series.push_back((ts_ms, qty));
        let cutoff = ts_ms.saturating_sub(OI_SERIES_MAX_AGE_MS);
        while self.series.front().is_some_and(|&(t, _)| t < cutoff) {
            self.series.pop_front();
        }
    }

    /// Change in open interest (contracts) over the last 5 minutes, measured
    /// against the newest sample at least 5 minutes old. `None` until the
    /// series spans that long.
    pub fn oi_delta_5m(&self) -> Option<f64> {
        let &(now_ts, now_qty) = self.series.back()?;
        let cutoff = now_ts.checked_sub(300_000)?;
        let &(_, past) = self.series.iter().rev().find(|&&(t, _)| t <= cutoff)?;
        Some(now_qty - past)
    }
}

/// Shared state between the async WS task and the GUI thread.
pub struct SharedState {
    pub order_book: OrderBook,
    pub trade_history: TradeHistory,
    pub depth_history: DepthColumnHistory,
    pub depth_epoch: u64,
    pub depth_history_epoch: u64,
    pub trade_epoch: u64,
    pub metrics: MetricsEngine,
    pub snapshot_trade_epoch: u64,
    pub snapshot_book_epoch: u64,
    pub snapshot_bids: Arc<Vec<(f64, f64)>>,
    pub snapshot_asks: Arc<Vec<(f64, f64)>>,
    pub snapshot_trades: Arc<Vec<(u64, f64, f64, bool)>>,
    pub snapshot_depth_slices: Arc<Vec<Arc<DepthSlice>>>,
    pub snapshot_depth_slices_epoch: u64,
    /// Legacy flag; true only while `conn == ConnState::Live`.
    pub connected: bool,
    /// Human-readable status mirrored from `conn` (UI still reads it).
    pub status_msg: String,
    pub conn: ConnState,
    /// Bumped on every `conn` transition.
    pub conn_epoch: u64,
    pub mark: MarkInfo,
    pub oi: OiInfo,
    pub latency_ms: i64,
    pub tick_size: f64,
    pub price_decimals: usize,
    pub instrument: Option<crate::market::Instrument>,
    /// Combined markets: each source's book on the combined tick, best first.
    pub sources: Arc<Vec<SourceBook>>,
    /// Recent liquidations (newest last) and how many were ever seen.
    pub liquidations: VecDeque<crate::market::Liquidation>,
    pub liquidation_total: u64,
}

/// One venue's share of a combined book.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceBook {
    pub id: crate::market::MarketId,
    pub live: bool,
    /// The venue feed's own status line ("Live", "symbol not found", …).
    pub status: String,
    /// Mid of the venue's unbucketed book (0 when it has none).
    pub mid: f64,
    /// Best bid and ask of the unbucketed book (0 when missing).
    pub best_bid: f64,
    pub best_ask: f64,
    /// Feed latency median and p95 in ms, when the venue has a clock.
    pub latency: Option<(f64, f64)>,
    pub bids: Arc<Vec<(f64, f64)>>,
    pub asks: Arc<Vec<(f64, f64)>>,
}

/// Liquidations kept for readers such as the combiner.
pub const LIQUIDATIONS_KEPT: usize = 256;

impl SharedState {
    pub fn new() -> Self {
        Self {
            order_book: OrderBook::new(),
            trade_history: TradeHistory::new(HISTORY_MAX_AGE_MS),
            depth_history: DepthColumnHistory::new(),
            depth_epoch: 0,
            depth_history_epoch: 0,
            trade_epoch: 0,
            metrics: MetricsEngine::new(),
            snapshot_trade_epoch: u64::MAX,
            snapshot_book_epoch: u64::MAX,
            snapshot_bids: Arc::new(Vec::new()),
            snapshot_asks: Arc::new(Vec::new()),
            snapshot_trades: Arc::new(Vec::new()),
            snapshot_depth_slices: Arc::new(Vec::new()),
            snapshot_depth_slices_epoch: u64::MAX,
            connected: false,
            status_msg: "Initializing...".to_string(),
            conn: ConnState::Connecting,
            conn_epoch: 0,
            mark: MarkInfo::default(),
            oi: OiInfo::default(),
            latency_ms: -1,
            tick_size: 0.1,
            price_decimals: 1,
            instrument: None,
            sources: Arc::new(Vec::new()),
            liquidations: VecDeque::new(),
            liquidation_total: 0,
        }
    }
}

/// A single symbol entry from the exchange catalog.
#[derive(Clone, Debug)]
pub struct SymbolCatalogEntry {
    pub symbol: String,
    pub base_asset: String,
    pub quote_asset: String,
}

/// Latest ticker snapshot for one symbol (from !miniTicker@arr).
#[derive(Clone, Debug, Default)]
pub struct LiveTicker {
    pub last_price: f64,
    pub open_24h: f64,
    pub change_pct_24h: f64,
    pub quote_volume_24h: f64,
    pub event_time_ms: u64,
    /// Samples recorded locally, for lookbacks shorter than 24 h.
    pub history: PriceHistory,
}

impl LiveTicker {
    /// Stores the latest values and records a history sample.
    pub fn update(&mut self, ts_ms: u64, last: f64, open_24h: f64, quote_volume_24h: f64) {
        self.last_price = last;
        self.open_24h = open_24h;
        self.change_pct_24h = if open_24h > 0.0 {
            (last - open_24h) / open_24h * 100.0
        } else {
            0.0
        };
        self.quote_volume_24h = quote_volume_24h;
        self.event_time_ms = ts_ms;
        self.history.record(ts_ms, last, quote_volume_24h);
    }

    /// Price change in percent over `window_ms`, and how much of the window
    /// the local history covers (1.0 = all of it). 24 h comes from the exchange.
    pub fn change_over(&self, window_ms: u64) -> (f64, f32) {
        if window_ms >= DAY_MS {
            return (self.change_pct_24h, 1.0);
        }
        match self.history.since(self.event_time_ms, window_ms) {
            Some((s, cover)) if s.price > 0.0 => {
                ((self.last_price / s.price as f64 - 1.0) * 100.0, cover)
            }
            _ => (0.0, 0.0),
        }
    }

    /// Quote volume over `window_ms`, and the window coverage. Below 24 h it is
    /// an estimate: the rise in rolling 24 h volume plus the share that rolled
    /// off, taken as the 24 h average.
    pub fn volume_over(&self, window_ms: u64) -> (f64, f32) {
        if window_ms >= DAY_MS {
            return (self.quote_volume_24h, 1.0);
        }
        match self.history.since(self.event_time_ms, window_ms) {
            Some((s, cover)) => {
                let span = self.event_time_ms.saturating_sub(s.ts_ms) as f64;
                let rolled_off = s.vol24 * span / DAY_MS as f64;
                (
                    (self.quote_volume_24h - s.vol24 + rolled_off).max(0.0),
                    cover,
                )
            }
            None => (0.0, 0.0),
        }
    }
}

pub const DAY_MS: u64 = 86_400_000;
const FINE_STEP_MS: u64 = 60_000;
const FINE_KEEP_MS: u64 = 3_600_000 + 2 * FINE_STEP_MS;
const COARSE_STEP_MS: u64 = 300_000;
const COARSE_KEEP_MS: u64 = 4 * 3_600_000 + 2 * COARSE_STEP_MS;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TickerSample {
    pub ts_ms: u64,
    pub price: f32,
    pub vol24: f64,
}

/// Minute samples for the last hour and five-minute samples for four hours:
/// about a hundred samples a symbol whatever the feed rate.
#[derive(Clone, Debug, Default)]
pub struct PriceHistory {
    fine: VecDeque<TickerSample>,
    coarse: VecDeque<TickerSample>,
}

impl PriceHistory {
    pub fn record(&mut self, ts_ms: u64, price: f64, vol24: f64) {
        if ts_ms == 0 || price <= 0.0 {
            return;
        }
        let s = TickerSample {
            ts_ms,
            price: price as f32,
            vol24,
        };
        for (q, step, keep) in [
            (&mut self.fine, FINE_STEP_MS, FINE_KEEP_MS),
            (&mut self.coarse, COARSE_STEP_MS, COARSE_KEEP_MS),
        ] {
            if q.back().is_none_or(|b| ts_ms >= b.ts_ms + step) {
                q.push_back(s);
            }
            while q.front().is_some_and(|f| f.ts_ms + keep < ts_ms) {
                q.pop_front();
            }
        }
    }

    /// The oldest sample inside `window_ms` before `now_ms`, with the share of
    /// the window it covers.
    pub fn since(&self, now_ms: u64, window_ms: u64) -> Option<(TickerSample, f32)> {
        let q = if window_ms <= FINE_KEEP_MS - 2 * FINE_STEP_MS {
            &self.fine
        } else {
            &self.coarse
        };
        let from = now_ms.saturating_sub(window_ms);
        let s = *q.iter().find(|s| s.ts_ms >= from)?;
        let cover = (now_ms.saturating_sub(s.ts_ms) as f32 / window_ms as f32).min(1.0);
        (cover > 0.0).then_some((s, cover))
    }

    pub fn len(&self) -> usize {
        self.fine.len() + self.coarse.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fine.is_empty() && self.coarse.is_empty()
    }

    /// Samples inside `window_ms` before `now_ms`, oldest first.
    pub fn points(&self, now_ms: u64, window_ms: u64) -> impl Iterator<Item = &TickerSample> {
        let q = if window_ms <= FINE_KEEP_MS - 2 * FINE_STEP_MS {
            &self.fine
        } else {
            &self.coarse
        };
        let from = now_ms.saturating_sub(window_ms);
        q.iter().filter(move |s| s.ts_ms >= from)
    }
}

/// Status of the picker data feed.
#[derive(Clone, Debug, PartialEq)]
pub enum PickerStatus {
    Loading,
    Live,
    Stale,
    Reconnecting,
    Error(String),
}

/// Shared state for the symbol picker.
pub struct PickerSharedState {
    pub catalog: Vec<SymbolCatalogEntry>,
    pub live_tickers: HashMap<String, LiveTicker>,
    pub ticker_epoch: u64,
    pub status: PickerStatus,
}

impl PickerSharedState {
    pub fn new() -> Self {
        Self {
            catalog: Vec::new(),
            live_tickers: HashMap::new(),
            ticker_epoch: 0,
            status: PickerStatus::Loading,
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/models_tests.rs"]
mod tests;
