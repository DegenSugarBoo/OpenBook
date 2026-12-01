use crate::models::{OrderBook, Trade};
use std::collections::VecDeque;

/// Taker side of a burst of trades.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BurstDirection {
    Buy,
    Sell,
}

// ---------------------------------------------------------------------------
// Sweep analysis (replacement for Fill:Kill). All times are EXCHANGE ms.
// ---------------------------------------------------------------------------

/// Rolling window for sweep aggregates (exchange ms).
pub const SWEEP_WINDOW_MS: u64 = 180_000;
const SWEEP_MAX_SAMPLES: usize = 10_000;
/// Sweeps kept for the chart: as much history as the heatmap, so both share
/// one time axis.
pub const SWEEP_HISTORY_MS: u64 = crate::models::HISTORY_MAX_AGE_MS;
const SWEEP_HISTORY_MAX: usize = 20_000;
/// Levels per side kept in each book snapshot.
const SWEEP_SNAP_LEVELS: usize = 512;
const SWEEP_RING: usize = 8;
/// Ticks beyond the worst traded price in which removals count as "pulled".
pub const SWEEP_PULL_EXTRA_TICKS: i64 = 10;
const SWEEP_GAP_MS: u64 = 80;
const SWEEP_MAX_AGE_MS: u64 = 100;
const SWEEP_RECENT_TRADES_MAX: usize = 4096;
const SWEEP_RECENT_TRADES_AGE_MS: u64 = 5_000;
const SWEEP_PENDING_MAX: usize = 64;

/// Classification of a sweep burst.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SweepRegime {
    /// Refilled >= 50% of fill and price moved <= 1 tick (iceberg / replenish).
    Absorbed,
    /// Walked >= 3 levels with little liquidity pulled (pulled <= 25% of fill).
    Sweep,
    /// More liquidity vanished than was filled (pulled > fill).
    Vacuum,
    Normal,
}

/// One finished aggressive burst. Immutable once written.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SweepSample {
    /// Exchange ms of the last trade in the burst.
    pub ts_ms: u64,
    /// Exchange ms of the first trade in the burst.
    pub start_ts_ms: u64,
    pub direction: BurstDirection,
    /// Executed base quantity.
    pub fill_qty: f64,
    /// Executed USDT notional.
    pub fill_notional: f64,
    /// Volume weighted average execution price (quote units).
    pub vwap: f64,
    /// Pre-burst touch price on the hit side.
    pub touch_price: f64,
    /// Worst (furthest from touch) traded price.
    pub worst_price: f64,
    /// Populated pre-book levels between touch and worst price, inclusive.
    pub levels_walked: u32,
    /// Price move touch -> worst, in ticks (>= 0).
    pub ticks_moved: f64,
    /// Price move touch -> worst, in bps of touch (>= 0).
    pub price_move_bps: f64,
    /// (vwap - touch) in the adverse direction, bps of touch (>= 0).
    pub slippage_bps: f64,
    /// Base qty removed beyond what was filled, >= 0.
    pub pulled_qty: f64,
    /// `pulled_qty` valued at level prices, USDT.
    pub pulled_notional: f64,
    /// Base qty re-appearing at walked levels beyond pre - filled, >= 0.
    pub refilled_qty: f64,
    /// fill / (fill + pulled), 0..=1. Scale free.
    pub fill_share: f64,
    pub regime: SweepRegime,
    /// True when the worst price lies beyond the retained pre-book depth.
    pub truncated: bool,
}

/// Aggregate over the rolling sweep window. Maintained by add/subtract.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SweepAgg {
    pub count: u64,
    pub buy_count: u64,
    pub sell_count: u64,
    /// Base qty.
    pub fill_qty: f64,
    /// USDT.
    pub fill_notional: f64,
    /// Base qty.
    pub pulled_qty: f64,
    /// USDT.
    pub pulled_notional: f64,
    /// Base qty.
    pub refilled_qty: f64,
    pub absorbed: u64,
    pub sweep: u64,
    pub vacuum: u64,
    pub normal: u64,
}

impl SweepAgg {
    /// fill / (fill + pulled) over the window; 1.0 when empty.
    pub fn fill_share(&self) -> f64 {
        let d = self.fill_qty + self.pulled_qty;
        if d > 0.0 {
            self.fill_qty / d
        } else {
            1.0
        }
    }

    fn apply(&mut self, s: &SweepSample, add: bool) {
        let sign = if add { 1.0 } else { -1.0 };
        let c = |n: u64| {
            if add {
                n.saturating_add(1)
            } else {
                n.saturating_sub(1)
            }
        };
        self.count = c(self.count);
        match s.direction {
            BurstDirection::Buy => self.buy_count = c(self.buy_count),
            BurstDirection::Sell => self.sell_count = c(self.sell_count),
        }
        match s.regime {
            SweepRegime::Absorbed => self.absorbed = c(self.absorbed),
            SweepRegime::Sweep => self.sweep = c(self.sweep),
            SweepRegime::Vacuum => self.vacuum = c(self.vacuum),
            SweepRegime::Normal => self.normal = c(self.normal),
        }
        self.fill_qty = clamp_tiny(self.fill_qty + sign * s.fill_qty);
        self.fill_notional = clamp_tiny(self.fill_notional + sign * s.fill_notional);
        self.pulled_qty = clamp_tiny(self.pulled_qty + sign * s.pulled_qty);
        self.pulled_notional = clamp_tiny(self.pulled_notional + sign * s.pulled_notional);
        self.refilled_qty = clamp_tiny(self.refilled_qty + sign * s.refilled_qty);
    }
}

fn clamp_tiny(v: f64) -> f64 {
    if v.is_finite() && v > 1e-9 {
        v
    } else {
        0.0
    }
}

/// Rolling sample window with subtract-on-evict aggregates (time and cap).
#[derive(Clone, Debug)]
pub struct SweepWindow {
    samples: VecDeque<SweepSample>,
    /// Longer record for the chart; the aggregates use `samples` only.
    history: VecDeque<SweepSample>,
    agg: SweepAgg,
    window_ms: u64,
    cap: usize,
}

impl SweepWindow {
    pub fn new(window_ms: u64, cap: usize) -> Self {
        Self {
            samples: VecDeque::new(),
            history: VecDeque::new(),
            agg: SweepAgg::default(),
            window_ms,
            cap: cap.max(1),
        }
    }

    pub fn push(&mut self, s: SweepSample) {
        self.samples.push_back(s);
        self.history.push_back(s);
        while self.history.len() > SWEEP_HISTORY_MAX {
            self.history.pop_front();
        }
        self.agg.apply(&s, true);
        while self.samples.len() > self.cap {
            self.pop_front();
        }
    }

    /// Evict samples older than `now_ms - window_ms` (exchange time).
    pub fn evict_older(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(self.window_ms);
        while self.samples.front().is_some_and(|f| f.ts_ms < cutoff) {
            self.pop_front();
        }
        let cutoff = now_ms.saturating_sub(SWEEP_HISTORY_MS);
        while self.history.front().is_some_and(|f| f.ts_ms < cutoff) {
            self.history.pop_front();
        }
    }

    fn pop_front(&mut self) {
        if let Some(old) = self.samples.pop_front() {
            self.agg.apply(&old, false);
        }
        if self.samples.is_empty() {
            self.agg = SweepAgg::default();
        }
    }

    pub fn agg(&self) -> SweepAgg {
        self.agg
    }

    pub fn samples(&self) -> &VecDeque<SweepSample> {
        &self.samples
    }

    pub fn history(&self) -> &VecDeque<SweepSample> {
        &self.history
    }

    pub fn clear(&mut self) {
        self.samples.clear();
        self.history.clear();
        self.agg = SweepAgg::default();
    }
}

#[derive(Clone, Debug, Default)]
struct BookSnap {
    ts: u64,
    /// Best (highest) first.
    bids: Vec<(f64, f64)>,
    /// Best (lowest) first.
    asks: Vec<(f64, f64)>,
}

impl BookSnap {
    fn fill_from(&mut self, book: &OrderBook, ts: u64) {
        self.ts = ts;
        self.bids.clear();
        self.asks.clear();
        self.bids.extend(
            book.bids
                .iter()
                .rev()
                .take(SWEEP_SNAP_LEVELS)
                .map(|(p, q)| (p.0, *q)),
        );
        self.asks.extend(
            book.asks
                .iter()
                .take(SWEEP_SNAP_LEVELS)
                .map(|(p, q)| (p.0, *q)),
        );
    }

    fn side(&self, dir: BurstDirection) -> &[(f64, f64)] {
        match dir {
            BurstDirection::Buy => &self.asks,
            BurstDirection::Sell => &self.bids,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct RecentTrade {
    ts: u64,
    price: f64,
    qty: f64,
    dir: BurstDirection,
}

#[derive(Debug)]
struct Burst {
    dir: BurstDirection,
    start_ts: u64,
    end_ts: u64,
    fill_qty: f64,
    fill_notional: f64,
    worst_price: f64,
    pre_ts: u64,
    /// Hit side of the book before the burst, touch first.
    pre: Vec<(f64, f64)>,
    /// Hit side of the first batch with event time >= end_ts, if seen.
    post: Vec<(f64, f64)>,
    post_ts: Option<u64>,
}

/// Burst detector + pull/refill measurement aligned by exchange time.
///
/// Pre-book: last depth snapshot with event time < first trade time.
/// Post-book: first depth snapshot with event time >= last trade time.
/// `pulled`/`refilled` are net of fills of ALL same-direction trades with
/// time in (pre_ts, post_ts], so neighbouring bursts do not leak into each other.
/// Resolution is the 100 ms diff batch; add/cancel pairs inside one batch net out.
#[derive(Debug)]
pub struct SweepEngine {
    tick_size: f64,
    latest_ts: u64,
    ring: VecDeque<BookSnap>,
    open: Option<Burst>,
    pending: VecDeque<Burst>,
    recent: VecDeque<RecentTrade>,
    pool: Vec<Vec<(f64, f64)>>,
    scratch: Vec<(i64, f64)>,
    window: SweepWindow,
    /// Bursts dropped because no pre-book was available.
    pub dropped: u64,
    /// Bumped whenever a sample is written.
    pub epoch: u64,
}

impl Default for SweepEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SweepEngine {
    pub fn new() -> Self {
        Self::with_window(SWEEP_WINDOW_MS, SWEEP_MAX_SAMPLES)
    }

    pub fn with_window(window_ms: u64, cap: usize) -> Self {
        Self {
            tick_size: 0.0,
            latest_ts: 0,
            ring: VecDeque::with_capacity(SWEEP_RING),
            open: None,
            pending: VecDeque::new(),
            recent: VecDeque::new(),
            pool: Vec::new(),
            scratch: Vec::new(),
            window: SweepWindow::new(window_ms, cap),
            dropped: 0,
            epoch: 0,
        }
    }

    pub fn reset(&mut self) {
        self.ring.clear();
        self.open = None;
        self.pending.clear();
        self.recent.clear();
        self.window.clear();
        self.latest_ts = 0;
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub fn samples(&self) -> &VecDeque<SweepSample> {
        self.window.samples()
    }

    /// Up to `SWEEP_HISTORY_MS` of sweeps, for the chart.
    pub fn history(&self) -> &VecDeque<SweepSample> {
        self.window.history()
    }

    pub fn agg(&self) -> SweepAgg {
        self.window.agg()
    }

    pub fn on_trade(&mut self, trade: &Trade) {
        let (ts, price, qty) = (trade.timestamp_ms, trade.price, trade.quantity);
        if !price.is_finite() || !qty.is_finite() || qty <= 0.0 || price <= 0.0 {
            return;
        }
        self.latest_ts = self.latest_ts.max(ts);
        let dir = if trade.is_buy {
            BurstDirection::Buy
        } else {
            BurstDirection::Sell
        };
        while self
            .recent
            .front()
            .is_some_and(|t| t.ts + SWEEP_RECENT_TRADES_AGE_MS < self.latest_ts)
            || self.recent.len() >= SWEEP_RECENT_TRADES_MAX
        {
            self.recent.pop_front();
        }
        self.recent.push_back(RecentTrade {
            ts,
            price,
            qty,
            dir,
        });

        let joins = self.open.as_ref().is_some_and(|b| {
            b.dir == dir
                && ts >= b.end_ts
                && ts - b.end_ts <= SWEEP_GAP_MS
                && ts - b.start_ts <= SWEEP_MAX_AGE_MS
        });
        if !joins {
            self.close_open();
            // Only a book seen strictly before the first trade can say what
            // was resting; without one the burst stays unclassified.
            let Some(snap) = self.ring.iter().rev().find(|s| s.ts < ts) else {
                self.dropped += 1;
                return;
            };
            let mut pre = self.pool.pop().unwrap_or_default();
            pre.clear();
            pre.extend_from_slice(snap.side(dir));
            let post = self.pool.pop().unwrap_or_default();
            self.open = Some(Burst {
                dir,
                start_ts: ts,
                end_ts: ts,
                fill_qty: 0.0,
                fill_notional: 0.0,
                worst_price: price,
                pre_ts: snap.ts,
                pre,
                post,
                post_ts: None,
            });
        }
        if let Some(b) = &mut self.open {
            b.end_ts = ts;
            b.fill_qty += qty;
            b.fill_notional += qty * price;
            let worse = match dir {
                BurstDirection::Buy => price > b.worst_price,
                BurstDirection::Sell => price < b.worst_price,
            };
            if worse {
                b.worst_price = price;
            }
            // End moved: the covering batch may be a different (later) one.
            b.post_ts = None;
            if let Some(s) = self.ring.iter().find(|s| s.ts >= ts) {
                b.post.clear();
                b.post.extend_from_slice(s.side(dir));
                b.post_ts = Some(s.ts);
            }
        }
    }

    /// Call on every applied depth update with the post-update book.
    pub fn on_depth(&mut self, book: &OrderBook, event_ts: u64, tick_size: f64) {
        self.tick_size = tick_size;
        self.latest_ts = self.latest_ts.max(event_ts);
        let mut snap = if self.ring.len() >= SWEEP_RING {
            self.ring.pop_front().unwrap_or_default()
        } else {
            BookSnap::default()
        };
        snap.fill_from(book, event_ts);
        self.ring.push_back(snap);

        let mut close = false;
        if let Some(b) = &mut self.open {
            if b.post_ts.is_none() && event_ts >= b.end_ts {
                if let Some(s) = self.ring.back() {
                    b.post.clear();
                    b.post.extend_from_slice(s.side(b.dir));
                    b.post_ts = Some(s.ts);
                }
            }
            close = event_ts.saturating_sub(b.end_ts) > SWEEP_GAP_MS;
        }
        if close {
            self.close_open();
        }
        for b in self.pending.iter_mut() {
            if b.post_ts.is_none() && event_ts >= b.end_ts {
                if let Some(s) = self.ring.back() {
                    b.post.clear();
                    b.post.extend_from_slice(s.side(b.dir));
                    b.post_ts = Some(s.ts);
                }
            }
        }
        while self.pending.front().is_some_and(|b| b.post_ts.is_some()) {
            let b = self.pending.pop_front().expect("front exists");
            self.finalize(b);
        }
        self.window.evict_older(self.latest_ts);
    }

    fn close_open(&mut self) {
        if let Some(b) = self.open.take() {
            if self.pending.len() >= SWEEP_PENDING_MAX {
                if let Some(old) = self.pending.pop_front() {
                    self.recycle(old);
                }
            }
            self.pending.push_back(b);
        }
    }

    fn recycle(&mut self, b: Burst) {
        self.pool.push(b.pre);
        self.pool.push(b.post);
        self.pool.truncate(16);
    }

    fn finalize(&mut self, b: Burst) {
        let sample = compute_sweep(&b, &self.recent, &mut self.scratch, self.tick_size);
        self.recycle(b);
        if let Some(s) = sample {
            self.window.push(s);
            self.window.evict_older(self.latest_ts);
            self.epoch = self.epoch.wrapping_add(1);
        }
    }
}

fn tick_idx(price: f64, tick: f64) -> i64 {
    (price / tick).round() as i64
}

fn compute_sweep(
    b: &Burst,
    recent: &VecDeque<RecentTrade>,
    scratch: &mut Vec<(i64, f64)>,
    tick: f64,
) -> Option<SweepSample> {
    if !(tick.is_finite() && tick > 0.0) || b.fill_qty <= 0.0 {
        return None;
    }
    let post_ts = b.post_ts?;
    let &(touch_price, _) = b.pre.first()?;
    let sign: i64 = if b.dir == BurstDirection::Buy { 1 } else { -1 };
    let touch_tick = tick_idx(touch_price, tick);
    let d_of = |p: f64| sign * (tick_idx(p, tick) - touch_tick);
    let worst_d = d_of(b.worst_price).max(0);
    let range_end = worst_d + SWEEP_PULL_EXTRA_TICKS;

    // Fills of every same-direction trade the (pre, post] interval covers.
    scratch.clear();
    let from = b.pre_ts.min(b.start_ts.saturating_sub(1));
    for t in recent.iter() {
        if t.dir == b.dir && t.ts > from && t.ts <= post_ts.max(b.end_ts) {
            scratch.push((d_of(t.price).max(0), t.qty));
        }
    }
    scratch.sort_unstable_by_key(|x| x.0);

    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    let (mut pulled, mut pulled_notional, mut refilled) = (0.0f64, 0.0f64, 0.0f64);
    let mut levels_walked = 0u32;
    let post = &b.post;
    while j < post.len() && d_of(post[j].0) < 0 {
        j += 1;
    }
    loop {
        let di = b.pre.get(i).map(|l| d_of(l.0));
        let dj = post.get(j).map(|l| d_of(l.0));
        let dk = scratch.get(k).map(|f| f.0);
        let Some(d) = [di, dj, dk].into_iter().flatten().min() else {
            break;
        };
        if d > range_end {
            break;
        }
        let (mut pre_q, mut post_q, mut filled, mut price) = (0.0, 0.0, 0.0, 0.0);
        while b.pre.get(i).is_some_and(|l| d_of(l.0) == d) {
            pre_q += b.pre[i].1;
            price = b.pre[i].0;
            i += 1;
        }
        while post.get(j).is_some_and(|l| d_of(l.0) == d) {
            post_q += post[j].1;
            if price == 0.0 {
                price = post[j].0;
            }
            j += 1;
        }
        while scratch.get(k).is_some_and(|f| f.0 == d) {
            filled += scratch[k].1;
            k += 1;
        }
        let expected = (pre_q - filled).max(0.0);
        let pull = (expected - post_q).max(0.0);
        pulled += pull;
        pulled_notional += pull * price;
        if d <= worst_d {
            refilled += (post_q - expected).max(0.0);
            if pre_q > 0.0 {
                levels_walked += 1;
            }
        }
    }
    let truncated =
        b.pre.len() >= SWEEP_SNAP_LEVELS && b.pre.last().is_some_and(|l| d_of(l.0) < range_end);

    let fill = b.fill_qty;
    let vwap = b.fill_notional / fill;
    let adverse = |p: f64| ((p - touch_price) * sign as f64).max(0.0);
    let ticks_moved = worst_d as f64;
    let price_move_bps = adverse(b.worst_price) / touch_price * 1e4;
    let slippage_bps = adverse(vwap) / touch_price * 1e4;
    let fill_share = fill / (fill + pulled);
    let regime = if pulled > fill {
        SweepRegime::Vacuum
    } else if refilled >= 0.5 * fill && ticks_moved <= 1.0 {
        SweepRegime::Absorbed
    } else if levels_walked >= 3 && pulled <= 0.25 * fill {
        SweepRegime::Sweep
    } else {
        SweepRegime::Normal
    };
    Some(SweepSample {
        ts_ms: b.end_ts,
        start_ts_ms: b.start_ts,
        direction: b.dir,
        fill_qty: fill,
        fill_notional: b.fill_notional,
        vwap,
        touch_price,
        worst_price: b.worst_price,
        levels_walked,
        ticks_moved,
        price_move_bps,
        slippage_bps,
        pulled_qty: pulled,
        pulled_notional,
        refilled_qty: refilled,
        fill_share,
        regime,
        truncated,
    })
}

#[cfg(test)]
#[path = "../tests/unit/micro_tests.rs"]
mod tests;
