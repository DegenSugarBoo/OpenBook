//! Pure-logic market metrics (no UI types).
//!
//! Every window and flush uses EXCHANGE time: depth event time `E` and trade
//! time `T`. "Now" is the latest exchange timestamp seen. The only local-clock
//! inputs are the receive time passed to `on_depth` (latency) and `tick`
//! (stale detection), both converted through the clock offset.

use crate::micro::{SweepAgg, SweepEngine, SweepSample};
use crate::models::{OrderBook, Trade};
use std::collections::VecDeque;
use std::sync::Arc;

/// Depth bands, in bps of mid.
pub const BAND_BPS: [f64; 3] = [5.0, 10.0, 25.0];
/// OFI rolling windows (exchange ms).
pub const OFI_WINDOWS_MS: [u64; 2] = [10_000, 60_000];
/// Trade-flow windows (exchange ms).
pub const FLOW_WINDOWS_MS: [u64; 3] = [1_000, 10_000, 60_000];
const FLOW_BUCKET_MS: u64 = 100;
const FLOW_BUCKETS: usize = 600; // 60 s of 100 ms buckets
/// CVD series sampling period (exchange ms).
pub const CVD_SAMPLE_MS: u64 = 250;
/// CVD series retention (exchange ms).
pub const CVD_WINDOW_MS: u64 = 180_000;
const CVD_MAX_SAMPLES: usize = (CVD_WINDOW_MS / CVD_SAMPLE_MS) as usize + 8;
/// Liquidation windows (exchange ms).
pub const LIQ_WINDOWS_MS: [u64; 2] = [60_000, 300_000];
const LIQ_BUCKET_MS: u64 = 1_000;
const LIQ_BUCKETS: usize = 300;
const LIQ_RECENT_MAX: usize = 256;
const OFI_MAX_EVENTS: usize = 4096;
const LATENCY_SAMPLES: usize = 200;
/// No depth event for longer than this (exchange-estimated) means stale.
pub const STALE_AFTER_MS: i64 = 2_000;
const SNAPSHOT_SWEEPS_MAX: usize = 3_000;
const OFFSET_SAMPLES: usize = 8;

/// Top-of-book statistics. Prices in quote units, qty in base units.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TouchStats {
    /// False when either side is empty (all other fields are 0).
    pub valid: bool,
    pub best_bid: f64,
    pub best_ask: f64,
    pub bid_qty: f64,
    pub ask_qty: f64,
    pub mid: f64,
    /// ask - bid, quote units.
    pub spread: f64,
    pub spread_ticks: f64,
    pub spread_bps: f64,
    /// (Pa*Qb + Pb*Qa) / (Qb + Qa), quote units.
    pub microprice: f64,
    /// (microprice - mid) / mid * 1e4, bps. Positive = pressure up.
    pub micro_minus_mid_bps: f64,
}

/// Resting liquidity within +-`bps` of mid.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BandDepth {
    pub bps: f64,
    /// USDT notional of bids with price >= mid*(1-bps/1e4).
    pub bid_notional: f64,
    /// USDT notional of asks with price <= mid*(1+bps/1e4).
    pub ask_notional: f64,
    /// (bid - ask) / (bid + ask), -1..1; 0 when both are 0.
    pub imbalance: f64,
}

/// Order-flow imbalance over a rolling exchange-time window.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OfiStats {
    pub window_ms: u64,
    /// Sum of per-update OFI, base qty (positive = net buying pressure).
    pub ofi: f64,
    /// `ofi` / mean touch depth ((Qb+Qa)/2) over the window; dimensionless.
    pub ofi_norm: f64,
    /// Depth updates in the window.
    pub events: u32,
}

/// One point of the CVD series.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CvdPoint {
    /// Exchange ms (multiple of `CVD_SAMPLE_MS`).
    pub ts_ms: u64,
    /// Cumulative signed taker volume since session start, base qty.
    pub cvd_qty: f64,
    /// Cumulative signed taker notional since session start, USDT.
    pub cvd_notional: f64,
    /// Last trade price (or mid before the first trade), quote units.
    pub price: f64,
}

/// Rolling trade-flow stats.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FlowStats {
    pub window_ms: u64,
    /// Real executions: sum of (l - f + 1).
    pub trade_count: u64,
    /// aggTrade records.
    pub agg_count: u64,
    /// Taker buy volume, base qty.
    pub buy_qty: f64,
    pub sell_qty: f64,
    /// Taker buy notional, USDT.
    pub buy_notional: f64,
    pub sell_notional: f64,
    /// (buy_qty + sell_qty) / trade_count, base qty; 0 when no trades.
    pub avg_trade_qty: f64,
    /// Total notional / trade_count, USDT.
    pub avg_trade_notional: f64,
    /// Real trades per second over the effective window (shorter right after start).
    pub trades_per_sec: f64,
    pub aggs_per_sec: f64,
}

/// Rolling liquidation totals.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LiqStats {
    pub window_ms: u64,
    /// Liquidated longs (forced SELL orders), USDT.
    pub long_notional: f64,
    /// Liquidated shorts (forced BUY orders), USDT.
    pub short_notional: f64,
    pub count: u32,
}

/// A liquidation event for chart markers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiqEvent {
    /// Exchange ms.
    pub ts_ms: u64,
    /// True for a liquidated long (forced sell).
    pub is_long_liq: bool,
    pub price: f64,
    /// Base qty.
    pub qty: f64,
    /// USDT.
    pub notional: f64,
}

/// Feed health. Latency = local receive time - exchange `E` - clock offset.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LatencyStats {
    /// False until an offset is known and a sample exists.
    pub valid: bool,
    /// Rolling median (last <=200 depth events), ms. May be negative (offset error).
    pub median_ms: f64,
    pub p95_ms: f64,
    pub last_ms: f64,
    pub samples: u32,
    /// No depth event for > 2 s exchange-estimated (as of the last `tick`).
    pub stale: bool,
    /// Exchange-estimated ms since the last depth event (as of the last `tick`).
    pub since_last_depth_ms: i64,
    /// Offset in use: local - exchange, ms.
    pub offset_ms: i64,
}

/// Everything the UI needs for one frame. Cheap to clone (Arcs for series).
#[derive(Clone, Debug)]
pub struct MetricsSnapshot {
    /// Latest exchange ms seen (the "now" of all windows).
    pub now_ms: u64,
    pub touch: TouchStats,
    /// Bands in `BAND_BPS` order (5, 10, 25).
    pub bands: [BandDepth; 3],
    /// Windows in `OFI_WINDOWS_MS` order (10 s, 60 s).
    pub ofi: [OfiStats; 2],
    /// OFI of the most recent depth update, base qty.
    pub last_ofi: f64,
    /// Session CVD, base qty / USDT.
    pub cvd_qty: f64,
    pub cvd_notional: f64,
    /// Windows in `FLOW_WINDOWS_MS` order (1 s, 10 s, 60 s).
    pub flow: [FlowStats; 3],
    /// Windows in `LIQ_WINDOWS_MS` order (60 s, 5 min).
    pub liq: [LiqStats; 2],
    pub latency: LatencyStats,
    /// Sweep aggregate over the last 180 s.
    pub sweep_agg: SweepAgg,
    /// CVD series, 250 ms spacing, last 180 s, oldest first.
    pub cvd_series: Arc<Vec<CvdPoint>>,
    /// Sweeps from the last `SWEEP_HISTORY_MS`, oldest first, at most
    /// `SNAPSHOT_SWEEPS_MAX` (the oldest Normal ones go first).
    pub sweeps: Arc<Vec<SweepSample>>,
    /// Recent liquidations (<= 256, last 5 min), oldest first.
    pub liquidations: Arc<Vec<LiqEvent>>,
    /// Bumped whenever a series changed; lets the UI cache derived data.
    pub series_epoch: u64,
}

#[derive(Clone, Copy)]
struct FlowBucket {
    id: u64,
    trades: u64,
    aggs: u64,
    buy_qty: f64,
    sell_qty: f64,
    buy_not: f64,
    sell_not: f64,
}

const EMPTY_FLOW: FlowBucket = FlowBucket {
    id: u64::MAX,
    trades: 0,
    aggs: 0,
    buy_qty: 0.0,
    sell_qty: 0.0,
    buy_not: 0.0,
    sell_not: 0.0,
};

#[derive(Clone, Copy)]
struct LiqBucket {
    id: u64,
    long_not: f64,
    short_not: f64,
    count: u32,
}

const EMPTY_LIQ: LiqBucket = LiqBucket {
    id: u64::MAX,
    long_not: 0.0,
    short_not: 0.0,
    count: 0,
};

/// OFI window with subtract-on-evict running sums.
struct OfiWindow {
    window_ms: u64,
    q: VecDeque<(u64, f64, f64)>, // (ts, ofi, touch depth)
    sum_ofi: f64,
    sum_depth: f64,
}

impl OfiWindow {
    fn new(window_ms: u64) -> Self {
        Self {
            window_ms,
            q: VecDeque::new(),
            sum_ofi: 0.0,
            sum_depth: 0.0,
        }
    }

    fn push(&mut self, ts: u64, ofi: f64, depth: f64) {
        self.q.push_back((ts, ofi, depth));
        self.sum_ofi += ofi;
        self.sum_depth += depth;
        let cutoff = ts.saturating_sub(self.window_ms);
        while self
            .q
            .front()
            .is_some_and(|f| f.0 < cutoff || self.q.len() > OFI_MAX_EVENTS)
        {
            let (_, o, d) = self.q.pop_front().expect("front exists");
            self.sum_ofi -= o;
            self.sum_depth -= d;
        }
        if self.q.is_empty() {
            self.sum_ofi = 0.0;
            self.sum_depth = 0.0;
        }
    }

    fn stats(&self) -> OfiStats {
        let n = self.q.len();
        let norm = if n > 0 && self.sum_depth > 0.0 {
            self.sum_ofi / (self.sum_depth / n as f64)
        } else {
            0.0
        };
        OfiStats {
            window_ms: self.window_ms,
            ofi: self.sum_ofi,
            ofi_norm: norm,
            events: n as u32,
        }
    }
}

#[derive(Clone)]
struct SeriesCache {
    key: (u64, u64),
    cvd: Arc<Vec<CvdPoint>>,
    sweeps: Arc<Vec<SweepSample>>,
    liquidations: Arc<Vec<LiqEvent>>,
}

pub struct MetricsEngine {
    /// Sweep (replacement for Fill:Kill) analysis; fed by this engine.
    pub sweeps: SweepEngine,
    latest_ts: u64,
    first_ts: Option<u64>,
    series_epoch: u64,
    /// Series Arcs handed out by the last `snapshot`, reused until a series changes.
    series_cache: std::cell::RefCell<Option<SeriesCache>>,

    touch: TouchStats,
    bands: [BandDepth; 3],

    prev_touch: Option<(f64, f64, f64, f64)>, // (Pb, Qb, Pa, Qa)
    last_ofi: f64,
    ofi_windows: [OfiWindow; 2],

    cvd_qty: f64,
    cvd_notional: f64,
    last_price: f64,
    next_cvd_ts: Option<u64>,
    cvd_series: VecDeque<CvdPoint>,

    flow: Vec<FlowBucket>,

    liq: Vec<LiqBucket>,
    liq_recent: VecDeque<LiqEvent>,

    // latency
    has_offset: bool,
    offset_ms: i64,
    offset_samples: VecDeque<(i64, i64)>, // (rtt, offset)
    lat: [i64; LATENCY_SAMPLES],
    lat_len: usize,
    lat_head: usize,
    lat_stats: LatencyStats,
    last_depth_ts: u64,
}

impl Default for MetricsEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsEngine {
    pub fn new() -> Self {
        Self {
            sweeps: SweepEngine::new(),
            latest_ts: 0,
            first_ts: None,
            series_epoch: 0,
            series_cache: std::cell::RefCell::new(None),
            touch: TouchStats::default(),
            bands: [BandDepth::default(); 3],
            prev_touch: None,
            last_ofi: 0.0,
            ofi_windows: [
                OfiWindow::new(OFI_WINDOWS_MS[0]),
                OfiWindow::new(OFI_WINDOWS_MS[1]),
            ],
            cvd_qty: 0.0,
            cvd_notional: 0.0,
            last_price: 0.0,
            next_cvd_ts: None,
            cvd_series: VecDeque::with_capacity(CVD_MAX_SAMPLES),
            flow: vec![EMPTY_FLOW; FLOW_BUCKETS],
            liq: vec![EMPTY_LIQ; LIQ_BUCKETS],
            liq_recent: VecDeque::new(),
            has_offset: false,
            offset_ms: 0,
            offset_samples: VecDeque::new(),
            lat: [0; LATENCY_SAMPLES],
            lat_len: 0,
            lat_head: 0,
            lat_stats: LatencyStats::default(),
            last_depth_ts: 0,
        }
    }

    /// Clear all data (new session / resync) but keep the clock offset.
    pub fn reset(&mut self) {
        let (has, off, samples) = (
            self.has_offset,
            self.offset_ms,
            std::mem::take(&mut self.offset_samples),
        );
        *self = Self::new();
        self.has_offset = has;
        self.offset_ms = off;
        self.offset_samples = samples;
        self.lat_stats.offset_ms = off;
    }

    /// Set the clock offset (local - exchange, ms).
    pub fn set_clock_offset(&mut self, offset_ms: i64) {
        self.has_offset = true;
        self.offset_ms = offset_ms;
        self.lat_stats.offset_ms = offset_ms;
    }

    /// Current best clock offset (local - exchange, ms), if one was measured.
    /// Feed latency as of the last depth event.
    pub fn latency(&self) -> LatencyStats {
        self.lat_stats
    }

    pub fn clock_offset(&self) -> Option<i64> {
        self.has_offset.then_some(self.offset_ms)
    }

    /// Re-sync hook: feed one `/fapi/v1/time` measurement. Keeps the last 8 and
    /// uses the minimum-RTT sample (least asymmetric-delay error).
    pub fn add_offset_sample(&mut self, local_before_ms: i64, local_after_ms: i64, server_ms: i64) {
        let rtt = (local_after_ms - local_before_ms).max(0);
        let offset = (local_before_ms + local_after_ms) / 2 - server_ms;
        if self.offset_samples.len() >= OFFSET_SAMPLES {
            self.offset_samples.pop_front();
        }
        self.offset_samples.push_back((rtt, offset));
        if let Some(&(_, best)) = self.offset_samples.iter().min_by_key(|s| s.0) {
            self.set_clock_offset(best);
        }
    }

    /// Latest exchange ms seen.
    pub fn now_ms(&self) -> u64 {
        self.latest_ts
    }

    fn touch_time(&mut self, ts: u64) {
        if ts > self.latest_ts {
            self.latest_ts = ts;
        }
        if self.first_ts.is_none() {
            self.first_ts = Some(ts);
        }
    }

    /// Call on every applied depth update with the post-update book.
    /// `event_ts` is exchange `E`; `local_recv_ms` the local receive time.
    pub fn on_depth(&mut self, book: &OrderBook, event_ts: u64, local_recv_ms: u64, tick: f64) {
        self.touch_time(event_ts);
        self.last_depth_ts = self.last_depth_ts.max(event_ts);
        self.lat_stats.stale = false;
        self.lat_stats.since_last_depth_ms = 0;
        self.advance_cvd(event_ts);

        // Latency (signed, never clamped).
        if self.has_offset {
            let lat = local_recv_ms as i64 - event_ts as i64 - self.offset_ms;
            self.lat[self.lat_head] = lat;
            self.lat_head = (self.lat_head + 1) % LATENCY_SAMPLES;
            self.lat_len = (self.lat_len + 1).min(LATENCY_SAMPLES);
            let mut buf = self.lat;
            let n = self.lat_len;
            let s = &mut buf[..n];
            s.sort_unstable();
            let p95 = ((n as f64 * 0.95).ceil() as usize).clamp(1, n) - 1;
            self.lat_stats.valid = true;
            self.lat_stats.median_ms = if n % 2 == 1 {
                s[n / 2] as f64
            } else {
                (s[n / 2 - 1] + s[n / 2]) as f64 / 2.0
            };
            self.lat_stats.p95_ms = s[p95] as f64;
            self.lat_stats.last_ms = lat as f64;
            self.lat_stats.samples = n as u32;
            self.lat_stats.offset_ms = self.offset_ms;
        }

        self.update_touch(book, tick);
        self.sweeps.on_depth(book, event_ts, tick);
    }

    fn update_touch(&mut self, book: &OrderBook, tick: f64) {
        let (Some((pb, qb)), Some((pa, qa))) = (book.best_bid(), book.best_ask()) else {
            self.touch = TouchStats::default();
            self.bands = [BandDepth::default(); 3];
            self.prev_touch = None;
            return;
        };
        let mid = (pb + pa) / 2.0;
        let micro = if qb + qa > 0.0 {
            (pa * qb + pb * qa) / (qb + qa)
        } else {
            mid
        };
        let spread = pa - pb;
        self.touch = TouchStats {
            valid: mid > 0.0,
            best_bid: pb,
            best_ask: pa,
            bid_qty: qb,
            ask_qty: qa,
            mid,
            spread,
            spread_ticks: if tick > 0.0 { spread / tick } else { 0.0 },
            spread_bps: spread / mid * 1e4,
            microprice: micro,
            micro_minus_mid_bps: (micro - mid) / mid * 1e4,
        };

        // Depth bands (single pass per side, stops at the widest band).
        let mut bid_n = [0.0f64; 3];
        let mut ask_n = [0.0f64; 3];
        let lo: [f64; 3] = BAND_BPS.map(|b| mid * (1.0 - b / 1e4));
        let hi: [f64; 3] = BAND_BPS.map(|b| mid * (1.0 + b / 1e4));
        for (p, q) in book.bids.iter().rev() {
            if p.0 < lo[2] {
                break;
            }
            let n = p.0 * *q;
            for i in 0..3 {
                if p.0 >= lo[i] {
                    bid_n[i] += n;
                }
            }
        }
        for (p, q) in book.asks.iter() {
            if p.0 > hi[2] {
                break;
            }
            let n = p.0 * *q;
            for i in 0..3 {
                if p.0 <= hi[i] {
                    ask_n[i] += n;
                }
            }
        }
        for i in 0..3 {
            let tot = bid_n[i] + ask_n[i];
            self.bands[i] = BandDepth {
                bps: BAND_BPS[i],
                bid_notional: bid_n[i],
                ask_notional: ask_n[i],
                imbalance: if tot > 0.0 {
                    (bid_n[i] - ask_n[i]) / tot
                } else {
                    0.0
                },
            };
        }

        // OFI (Cont-Kukanov-Stoikov).
        if let Some((pb0, qb0, pa0, qa0)) = self.prev_touch {
            let eb = if pb >= pb0 { qb } else { 0.0 } - if pb <= pb0 { qb0 } else { 0.0 };
            let ea = if pa <= pa0 { qa } else { 0.0 } - if pa >= pa0 { qa0 } else { 0.0 };
            let ofi = eb - ea;
            self.last_ofi = ofi;
            let depth = (qb + qa) / 2.0;
            for w in self.ofi_windows.iter_mut() {
                w.push(self.latest_ts, ofi, depth);
            }
        }
        self.prev_touch = Some((pb, qb, pa, qa));
        if self.last_price == 0.0 {
            self.last_price = mid;
        }
    }

    /// Call on every trade (exchange time `T`).
    pub fn on_trade(&mut self, trade: &Trade) {
        let ts = trade.timestamp_ms;
        let (price, qty) = (trade.price, trade.quantity);
        if !price.is_finite() || !qty.is_finite() || qty <= 0.0 {
            return;
        }
        self.touch_time(ts);
        self.advance_cvd(ts);
        let notional = price * qty;
        let signed = if trade.is_buy { 1.0 } else { -1.0 };
        self.cvd_qty += signed * qty;
        self.cvd_notional += signed * notional;
        self.last_price = price;

        let id = ts / FLOW_BUCKET_MS;
        let b = &mut self.flow[(id % FLOW_BUCKETS as u64) as usize];
        if b.id != id {
            if b.id != u64::MAX && b.id > id {
                // Older than the ring span: drop from flow stats.
                self.sweeps.on_trade(trade);
                return;
            }
            *b = FlowBucket { id, ..EMPTY_FLOW };
        }
        b.trades += trade.trade_count();
        b.aggs += 1;
        if trade.is_buy {
            b.buy_qty += qty;
            b.buy_not += notional;
        } else {
            b.sell_qty += qty;
            b.sell_not += notional;
        }
        self.sweeps.on_trade(trade);
    }

    /// Liquidation order. `side_is_sell` = forced SELL (a liquidated long).
    pub fn on_liquidation(&mut self, ts: u64, side_is_sell: bool, price: f64, qty: f64) {
        if !price.is_finite() || !qty.is_finite() || qty <= 0.0 {
            return;
        }
        self.touch_time(ts);
        let notional = price * qty;
        let id = ts / LIQ_BUCKET_MS;
        let b = &mut self.liq[(id % LIQ_BUCKETS as u64) as usize];
        if b.id != id {
            if b.id != u64::MAX && b.id > id {
                return;
            }
            *b = LiqBucket { id, ..EMPTY_LIQ };
        }
        if side_is_sell {
            b.long_not += notional;
        } else {
            b.short_not += notional;
        }
        b.count += 1;
        if self.liq_recent.len() >= LIQ_RECENT_MAX {
            self.liq_recent.pop_front();
        }
        self.liq_recent.push_back(LiqEvent {
            ts_ms: ts,
            is_long_liq: side_is_sell,
            price,
            qty,
            notional,
        });
        let cutoff = self.latest_ts.saturating_sub(LIQ_WINDOWS_MS[1]);
        while self.liq_recent.front().is_some_and(|e| e.ts_ms < cutoff) {
            self.liq_recent.pop_front();
        }
        self.series_epoch = self.series_epoch.wrapping_add(1);
    }

    /// Periodic call from the main loop with the LOCAL clock; updates stale state.
    pub fn tick(&mut self, local_now_ms: u64) {
        if !self.has_offset || self.last_depth_ts == 0 {
            return;
        }
        let est_exchange_now = local_now_ms as i64 - self.offset_ms;
        let since = est_exchange_now - self.last_depth_ts as i64;
        self.lat_stats.since_last_depth_ms = since.max(0);
        self.lat_stats.stale = since > STALE_AFTER_MS;
    }

    fn advance_cvd(&mut self, ts: u64) {
        let mut next = match self.next_cvd_ts {
            Some(n) => n,
            None => (ts / CVD_SAMPLE_MS) * CVD_SAMPLE_MS,
        };
        if ts > next + CVD_WINDOW_MS {
            next = (ts.saturating_sub(CVD_WINDOW_MS) / CVD_SAMPLE_MS) * CVD_SAMPLE_MS;
        }
        let mut pushed = false;
        while next <= ts {
            if self.cvd_series.len() >= CVD_MAX_SAMPLES {
                self.cvd_series.pop_front();
            }
            self.cvd_series.push_back(CvdPoint {
                ts_ms: next,
                cvd_qty: self.cvd_qty,
                cvd_notional: self.cvd_notional,
                price: self.last_price,
            });
            next += CVD_SAMPLE_MS;
            pushed = true;
        }
        self.next_cvd_ts = Some(next);
        if pushed {
            let cutoff = ts.saturating_sub(CVD_WINDOW_MS);
            while self.cvd_series.front().is_some_and(|p| p.ts_ms < cutoff) {
                self.cvd_series.pop_front();
            }
            self.series_epoch = self.series_epoch.wrapping_add(1);
        }
    }

    fn flow_stats(&self) -> [FlowStats; 3] {
        let now_id = self.latest_ts / FLOW_BUCKET_MS;
        let mut out = [FlowStats::default(); 3];
        let ns: [u64; 3] = FLOW_WINDOWS_MS.map(|w| w / FLOW_BUCKET_MS);
        for b in self.flow.iter() {
            if b.id == u64::MAX || b.id > now_id {
                continue;
            }
            let age = now_id - b.id;
            for (i, o) in out.iter_mut().enumerate() {
                if age < ns[i] {
                    o.trade_count += b.trades;
                    o.agg_count += b.aggs;
                    o.buy_qty += b.buy_qty;
                    o.sell_qty += b.sell_qty;
                    o.buy_notional += b.buy_not;
                    o.sell_notional += b.sell_not;
                }
            }
        }
        let elapsed = self
            .first_ts
            .map(|f| self.latest_ts.saturating_sub(f) + 1)
            .unwrap_or(0);
        for (i, o) in out.iter_mut().enumerate() {
            o.window_ms = FLOW_WINDOWS_MS[i];
            let eff = elapsed.clamp(FLOW_BUCKET_MS, FLOW_WINDOWS_MS[i]) as f64 / 1000.0;
            o.trades_per_sec = o.trade_count as f64 / eff;
            o.aggs_per_sec = o.agg_count as f64 / eff;
            if o.trade_count > 0 {
                o.avg_trade_qty = (o.buy_qty + o.sell_qty) / o.trade_count as f64;
                o.avg_trade_notional = (o.buy_notional + o.sell_notional) / o.trade_count as f64;
            }
        }
        out
    }

    fn liq_stats(&self) -> [LiqStats; 2] {
        let now_id = self.latest_ts / LIQ_BUCKET_MS;
        let mut out = [LiqStats::default(); 2];
        let ns: [u64; 2] = LIQ_WINDOWS_MS.map(|w| w / LIQ_BUCKET_MS);
        for b in self.liq.iter() {
            if b.id == u64::MAX || b.id > now_id {
                continue;
            }
            let age = now_id - b.id;
            for (i, o) in out.iter_mut().enumerate() {
                if age < ns[i] {
                    o.long_notional += b.long_not;
                    o.short_notional += b.short_not;
                    o.count += b.count;
                }
            }
        }
        for (i, o) in out.iter_mut().enumerate() {
            o.window_ms = LIQ_WINDOWS_MS[i];
        }
        out
    }

    /// Build the per-frame view. Cost: O(<=1000) buckets + copies of the series.
    pub fn snapshot(&self) -> MetricsSnapshot {
        let key = (self.series_epoch, self.sweeps.epoch);
        let cached = self
            .series_cache
            .borrow()
            .as_ref()
            .filter(|c| c.key == key)
            .cloned();
        let series = cached.unwrap_or_else(|| {
            let fresh = SeriesCache {
                key,
                cvd: Arc::new(self.cvd_series.iter().copied().collect()),
                sweeps: Arc::new(thin_sweeps(self.sweeps.history(), SNAPSHOT_SWEEPS_MAX)),
                liquidations: Arc::new(self.liq_recent.iter().copied().collect()),
            };
            *self.series_cache.borrow_mut() = Some(fresh.clone());
            fresh
        });
        MetricsSnapshot {
            now_ms: self.latest_ts,
            touch: self.touch,
            bands: self.bands,
            ofi: [self.ofi_windows[0].stats(), self.ofi_windows[1].stats()],
            last_ofi: self.last_ofi,
            cvd_qty: self.cvd_qty,
            cvd_notional: self.cvd_notional,
            flow: self.flow_stats(),
            liq: self.liq_stats(),
            latency: self.lat_stats,
            sweep_agg: self.sweeps.agg(),
            cvd_series: series.cvd,
            sweeps: series.sweeps,
            liquidations: series.liquidations,
            series_epoch: self.series_epoch.wrapping_add(self.sweeps.epoch),
        }
    }
}

/// At most `max` sweeps, oldest first. When there are more, the oldest Normal
/// sweeps are dropped first, so the notable ones keep the longest history.
pub fn thin_sweeps(
    history: &std::collections::VecDeque<crate::micro::SweepSample>,
    max: usize,
) -> Vec<crate::micro::SweepSample> {
    use crate::micro::SweepRegime;
    let excess = history.len().saturating_sub(max);
    if excess == 0 {
        return history.iter().copied().collect();
    }
    let mut drop_normal = excess;
    let mut out: Vec<_> = history
        .iter()
        .filter(|s| {
            if drop_normal > 0 && s.regime == SweepRegime::Normal {
                drop_normal -= 1;
                false
            } else {
                true
            }
        })
        .copied()
        .collect();
    let extra = out.len().saturating_sub(max);
    out.drain(..extra);
    out
}

#[cfg(test)]
#[path = "../tests/unit/metrics_tests.rs"]
mod tests;
