use crate::models::{OrderBook, Trade};
use std::collections::VecDeque;

const FILL_KILL_MAX_SAMPLES: usize = 10_000;
pub const ROLLING_WINDOW_MS: u64 = 180_000;
const CUMULATIVE_MAX_SAMPLES: usize = 10_000;
const CUMULATIVE_CARRY_FORWARD_INTERVAL_MS: u64 = 500;
const BURST_MAX_GAP_MS: u64 = 80;
const BURST_MAX_AGE_MS: u64 = 100;
const RATIO_EPS: f64 = 1e-9;
const SIGNED_LOG_RATIO_EPS: f64 = 1e-2;
const SIGNED_LOG_RATIO_CLAMP: f64 = 3.0;
const OVERFILL_THRESHOLD_MULTIPLIER: f64 = 1.02;
/// Levels of the hit side kept as a burst's pre-trade book. A 100 ms burst walking
/// further than this is vanishingly rare; the old code cloned the whole book
/// (up to 6000 levels in two BTreeMaps) on every burst.
const PRE_BOOK_MAX_LEVELS: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RatioValue {
    Na,
    Finite(f64),
    Infinite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BurstDirection {
    Buy,
    Sell,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CumulativeSample {
    pub timestamp_ms: u64,
    pub cum_fill_qty: f64,
    pub cum_kill_qty: f64,
    pub cum_net_qty: f64,
    pub cum_ratio: RatioValue,
}

#[derive(Clone, Debug)]
pub struct CumulativeHistory {
    pub samples: VecDeque<CumulativeSample>,
    pub max_samples: usize,
}

impl Default for CumulativeHistory {
    fn default() -> Self {
        Self {
            samples: VecDeque::new(),
            max_samples: CUMULATIVE_MAX_SAMPLES,
        }
    }
}

impl CumulativeHistory {
    pub fn push(&mut self, sample: CumulativeSample) {
        self.samples.push_back(sample);
        while self.samples.len() > self.max_samples {
            self.samples.pop_front();
        }
    }

    pub fn trim_window(&mut self, now_ms: u64, window_ms: u64) {
        let cutoff = now_ms.saturating_sub(window_ms);
        while let Some(front) = self.samples.front() {
            if front.timestamp_ms < cutoff {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn reset(&mut self) {
        self.samples.clear();
    }

    pub fn latest(&self) -> Option<&CumulativeSample> {
        self.samples.back()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FillKillKpis {
    pub cum_fill_qty: f64,
    pub cum_kill_qty: f64,
    pub cum_ratio: RatioValue,
    pub cum_net_qty: f64,
    pub overfill_pct: f64,
    pub cum_overfill_count: u64,
    pub cum_event_count: u64,
}

impl Default for FillKillKpis {
    fn default() -> Self {
        Self {
            cum_fill_qty: 0.0,
            cum_kill_qty: 0.0,
            cum_ratio: RatioValue::Na,
            cum_net_qty: 0.0,
            overfill_pct: 0.0,
            cum_overfill_count: 0,
            cum_event_count: 0,
        }
    }
}

#[derive(Clone, Debug)]
struct BurstState {
    start_timestamp_ms: u64,
    last_trade_timestamp_ms: u64,
    direction: BurstDirection,
    worst_trade_price: f64,
    fill_qty: f64,
    /// Hit side of the pre-trade book, ordered outward from the touch
    /// (asks ascending for buys, bids descending for sells).
    pre_levels: Vec<(f64, f64)>,
    epoch_id: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FillKillSample {
    pub timestamp_ms: u64,
    pub fill_qty: f64,
    pub kill_qty: f64,
    pub pre_resting_walked_qty: f64,
    pub levels_moved: u64,
    pub ratio: RatioValue,
    pub direction: BurstDirection,
    pub signed_log_ratio: Option<f64>,
    pub overfill: bool,
}

#[derive(Clone, Debug)]
pub struct FillKillHistory {
    pub samples: VecDeque<FillKillSample>,
    pub max_samples: usize,
    active_burst: Option<BurstState>,
    /// Buffer from the last flushed burst, reused to avoid an allocation per burst.
    spare_levels: Vec<(f64, f64)>,
}

#[derive(Clone, Copy, Debug, Default)]
struct PrunedFillKillTotals {
    fill_qty: f64,
    kill_qty: f64,
    event_count: u64,
    overfill_count: u64,
    removed_samples: usize,
}

impl Default for FillKillHistory {
    fn default() -> Self {
        Self {
            samples: VecDeque::new(),
            max_samples: FILL_KILL_MAX_SAMPLES,
            active_burst: None,
            spare_levels: Vec::new(),
        }
    }
}

impl FillKillHistory {
    fn reset(&mut self) {
        self.samples.clear();
        self.active_burst = None;
    }

    fn on_trade(
        &mut self,
        trade: &Trade,
        depth_epoch: u64,
        tick_size: f64,
        book: &OrderBook,
    ) -> Option<FillKillSample> {
        let timestamp_ms = trade.timestamp_ms;
        let price = trade.price;
        let qty = trade.quantity;
        if !price.is_finite() || !qty.is_finite() || qty <= 0.0 {
            return None;
        }

        let mut flushed = self.flush_if_needed(timestamp_ms, depth_epoch, tick_size);

        let direction = if trade.is_buy {
            BurstDirection::Buy
        } else {
            BurstDirection::Sell
        };

        let should_start_new = self
            .active_burst
            .as_ref()
            .map(|burst| {
                should_flush_for_trade_boundary(burst, timestamp_ms, direction, depth_epoch)
            })
            .unwrap_or(true);

        if should_start_new {
            if flushed.is_none() {
                flushed = self.flush_open_burst(tick_size);
            }
            self.start_new_burst(timestamp_ms, price, qty, direction, depth_epoch, book);
            return flushed;
        }

        if let Some(burst) = &mut self.active_burst {
            burst.last_trade_timestamp_ms = timestamp_ms;
            burst.fill_qty += qty;
            match burst.direction {
                BurstDirection::Buy => {
                    if price > burst.worst_trade_price {
                        burst.worst_trade_price = price;
                    }
                }
                BurstDirection::Sell => {
                    if price < burst.worst_trade_price {
                        burst.worst_trade_price = price;
                    }
                }
            }
        }

        flushed
    }

    fn on_depth_epoch_advance(
        &mut self,
        now_ms: u64,
        depth_epoch: u64,
        tick_size: f64,
    ) -> Option<FillKillSample> {
        self.flush_if_needed(now_ms, depth_epoch, tick_size)
    }

    fn flush_if_needed(
        &mut self,
        now_ms: u64,
        depth_epoch: u64,
        tick_size: f64,
    ) -> Option<FillKillSample> {
        let should_flush = self
            .active_burst
            .as_ref()
            .map(|burst| {
                now_ms.saturating_sub(burst.start_timestamp_ms) > BURST_MAX_AGE_MS
                    || burst.epoch_id != depth_epoch
            })
            .unwrap_or(false);

        if should_flush {
            return self.flush_open_burst(tick_size);
        }

        None
    }

    fn flush_open_burst(&mut self, tick_size: f64) -> Option<FillKillSample> {
        let burst = self.active_burst.take()?;
        let sample = build_fill_kill_sample(&burst, tick_size);
        self.spare_levels = burst.pre_levels;
        self.push_sample(sample.clone());
        Some(sample)
    }

    fn start_new_burst(
        &mut self,
        timestamp_ms: u64,
        price: f64,
        qty: f64,
        direction: BurstDirection,
        depth_epoch: u64,
        book: &OrderBook,
    ) {
        let mut pre_levels = std::mem::take(&mut self.spare_levels);
        pre_levels.clear();
        match direction {
            BurstDirection::Buy => pre_levels.extend(
                book.asks
                    .iter()
                    .take(PRE_BOOK_MAX_LEVELS)
                    .map(|(p, &q)| (p.0, q)),
            ),
            BurstDirection::Sell => pre_levels.extend(
                book.bids
                    .iter()
                    .rev()
                    .take(PRE_BOOK_MAX_LEVELS)
                    .map(|(p, &q)| (p.0, q)),
            ),
        }
        self.active_burst = Some(BurstState {
            start_timestamp_ms: timestamp_ms,
            last_trade_timestamp_ms: timestamp_ms,
            direction,
            worst_trade_price: price,
            fill_qty: qty,
            pre_levels,
            epoch_id: depth_epoch,
        });
    }

    fn push_sample(&mut self, sample: FillKillSample) {
        self.samples.push_back(sample);
        while self.samples.len() > self.max_samples {
            self.samples.pop_front();
        }
    }

    fn prune_window(&mut self, now_ms: u64, window_ms: u64) -> PrunedFillKillTotals {
        let cutoff = now_ms.saturating_sub(window_ms);
        let mut pruned = PrunedFillKillTotals::default();
        while let Some(front) = self.samples.front() {
            if front.timestamp_ms < cutoff {
                let removed = self.samples.pop_front().expect("front exists");
                pruned.fill_qty += removed.fill_qty;
                pruned.kill_qty += removed.kill_qty;
                pruned.event_count = pruned.event_count.saturating_add(1);
                if removed.overfill {
                    pruned.overfill_count = pruned.overfill_count.saturating_add(1);
                }
                pruned.removed_samples += 1;
            } else {
                break;
            }
        }
        pruned
    }
}

#[derive(Clone, Debug, Default)]
pub struct MicroMetrics {
    pub fill_kill_history: FillKillHistory,
    pub fill_kill_epoch: u64,
    pub cum_fill_qty: f64,
    pub cum_kill_qty: f64,
    pub cum_overfill_count: u64,
    pub cum_event_count: u64,
    pub cumulative_history: CumulativeHistory,
    pub cumulative_epoch: u64,
    last_cumulative_sample_ms: u64,
}

impl MicroMetrics {
    pub fn on_trade(&mut self, trade: &Trade, depth_epoch: u64, tick_size: f64, book: &OrderBook) {
        if let Some(sample) = self
            .fill_kill_history
            .on_trade(trade, depth_epoch, tick_size, book)
        {
            self.on_fill_kill_sample(&sample);
        }
    }

    pub fn on_depth_epoch_advance(&mut self, now_ms: u64, depth_epoch: u64, tick_size: f64) {
        if let Some(sample) =
            self.fill_kill_history
                .on_depth_epoch_advance(now_ms, depth_epoch, tick_size)
        {
            self.on_fill_kill_sample(&sample);
        }
    }

    pub fn flush_fill_kill_if_needed(&mut self, now_ms: u64, depth_epoch: u64, tick_size: f64) {
        if let Some(sample) = self
            .fill_kill_history
            .flush_if_needed(now_ms, depth_epoch, tick_size)
        {
            self.on_fill_kill_sample(&sample);
        }
    }

    pub fn on_fill_kill_sample(&mut self, sample: &FillKillSample) {
        self.fill_kill_epoch = self.fill_kill_epoch.wrapping_add(1);
        self.cum_fill_qty += sample.fill_qty;
        self.cum_kill_qty += sample.kill_qty;
        self.cum_event_count = self.cum_event_count.saturating_add(1);
        if sample.overfill {
            self.cum_overfill_count = self.cum_overfill_count.saturating_add(1);
        }
        self.append_cumulative_sample(sample.timestamp_ms);
    }

    pub fn sample_cumulative(&mut self, now_ms: u64) {
        if self.cumulative_history.samples.is_empty() {
            return;
        }
        if self.last_cumulative_sample_ms > 0
            && now_ms.saturating_sub(self.last_cumulative_sample_ms)
                < CUMULATIVE_CARRY_FORWARD_INTERVAL_MS
        {
            return;
        }
        if self
            .cumulative_history
            .latest()
            .is_some_and(|sample| sample.timestamp_ms == now_ms)
        {
            return;
        }

        self.append_cumulative_sample(now_ms);
    }

    pub fn prune_rolling_window(&mut self, now_ms: u64) {
        let pruned = self
            .fill_kill_history
            .prune_window(now_ms, ROLLING_WINDOW_MS);
        if pruned.removed_samples > 0 {
            self.cum_fill_qty = normalize_non_negative(self.cum_fill_qty - pruned.fill_qty);
            self.cum_kill_qty = normalize_non_negative(self.cum_kill_qty - pruned.kill_qty);
            self.cum_event_count = self.cum_event_count.saturating_sub(pruned.event_count);
            self.cum_overfill_count = self
                .cum_overfill_count
                .saturating_sub(pruned.overfill_count);
            if self.cum_overfill_count > self.cum_event_count {
                self.cum_overfill_count = self.cum_event_count;
            }
            for sample in &mut self.cumulative_history.samples {
                sample.cum_fill_qty = normalize_non_negative(sample.cum_fill_qty - pruned.fill_qty);
                sample.cum_kill_qty = normalize_non_negative(sample.cum_kill_qty - pruned.kill_qty);
                sample.cum_net_qty = sample.cum_fill_qty - sample.cum_kill_qty;
                sample.cum_ratio =
                    compute_fill_kill_ratio(sample.cum_fill_qty, sample.cum_kill_qty);
            }
            self.fill_kill_epoch = self.fill_kill_epoch.wrapping_add(1);
            self.cumulative_epoch = self.cumulative_epoch.wrapping_add(1);
        }

        let initial_cumulative_len = self.cumulative_history.samples.len();
        self.cumulative_history
            .trim_window(now_ms, ROLLING_WINDOW_MS);
        if self.cumulative_history.samples.len() != initial_cumulative_len {
            self.cumulative_epoch = self.cumulative_epoch.wrapping_add(1);
        }
        self.last_cumulative_sample_ms = self
            .cumulative_history
            .latest()
            .map(|sample| sample.timestamp_ms)
            .unwrap_or(0);
    }

    pub fn kpi_snapshot(&self) -> FillKillKpis {
        let cum_ratio = compute_fill_kill_ratio(self.cum_fill_qty, self.cum_kill_qty);
        let overfill_pct = if self.cum_event_count > 0 {
            (self.cum_overfill_count as f64 / self.cum_event_count as f64) * 100.0
        } else {
            0.0
        };

        FillKillKpis {
            cum_fill_qty: self.cum_fill_qty,
            cum_kill_qty: self.cum_kill_qty,
            cum_ratio,
            cum_net_qty: self.cum_fill_qty - self.cum_kill_qty,
            overfill_pct,
            cum_overfill_count: self.cum_overfill_count,
            cum_event_count: self.cum_event_count,
        }
    }

    pub fn reset_fill_kill(&mut self) {
        self.fill_kill_history.reset();
        self.fill_kill_epoch = self.fill_kill_epoch.wrapping_add(1);
        self.cum_fill_qty = 0.0;
        self.cum_kill_qty = 0.0;
        self.cum_overfill_count = 0;
        self.cum_event_count = 0;
        self.cumulative_history.reset();
        self.cumulative_epoch = self.cumulative_epoch.wrapping_add(1);
        self.last_cumulative_sample_ms = 0;
    }

    fn append_cumulative_sample(&mut self, timestamp_ms: u64) {
        let cumulative = CumulativeSample {
            timestamp_ms,
            cum_fill_qty: self.cum_fill_qty,
            cum_kill_qty: self.cum_kill_qty,
            cum_net_qty: self.cum_fill_qty - self.cum_kill_qty,
            cum_ratio: compute_fill_kill_ratio(self.cum_fill_qty, self.cum_kill_qty),
        };

        if self
            .cumulative_history
            .latest()
            .is_some_and(|sample| sample.timestamp_ms == timestamp_ms)
        {
            if let Some(last) = self.cumulative_history.samples.back_mut() {
                *last = cumulative;
            }
        } else {
            self.cumulative_history.push(cumulative);
        }

        self.cumulative_epoch = self.cumulative_epoch.wrapping_add(1);
        self.last_cumulative_sample_ms = timestamp_ms;
    }
}

fn build_fill_kill_sample(burst: &BurstState, tick_size: f64) -> FillKillSample {
    let fill_qty = sanitize_qty(burst.fill_qty);

    let Some(touch_price) = burst.pre_levels.first().map(|&(price, _)| price) else {
        return build_na_sample(burst.last_trade_timestamp_ms, fill_qty, burst.direction);
    };
    let Some(touch_idx) = price_to_tick_index(touch_price, tick_size) else {
        return build_na_sample(burst.last_trade_timestamp_ms, fill_qty, burst.direction);
    };
    let Some(worst_idx) = price_to_tick_index(burst.worst_trade_price, tick_size) else {
        return build_na_sample(burst.last_trade_timestamp_ms, fill_qty, burst.direction);
    };

    let lower_idx = touch_idx.min(worst_idx);
    let upper_idx = touch_idx.max(worst_idx);
    let levels_moved = touch_idx.abs_diff(worst_idx);

    let pre_resting_walked_qty = sanitize_qty(sum_walked_qty(
        &burst.pre_levels,
        lower_idx,
        upper_idx,
        tick_size,
    ));

    let kill_qty = (pre_resting_walked_qty - fill_qty).max(0.0);
    let ratio = compute_fill_kill_ratio(fill_qty, kill_qty);
    let signed_log_ratio = compute_signed_log_ratio(fill_qty, kill_qty);
    let overfill = fill_qty > pre_resting_walked_qty * OVERFILL_THRESHOLD_MULTIPLIER;

    FillKillSample {
        timestamp_ms: burst.last_trade_timestamp_ms,
        fill_qty,
        kill_qty,
        pre_resting_walked_qty,
        levels_moved,
        ratio,
        direction: burst.direction,
        signed_log_ratio,
        overfill,
    }
}

fn build_na_sample(timestamp_ms: u64, fill_qty: f64, direction: BurstDirection) -> FillKillSample {
    FillKillSample {
        timestamp_ms,
        fill_qty,
        kill_qty: 0.0,
        pre_resting_walked_qty: 0.0,
        levels_moved: 0,
        ratio: RatioValue::Na,
        direction,
        signed_log_ratio: None,
        overfill: false,
    }
}

fn sanitize_qty(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

fn normalize_non_negative(value: f64) -> f64 {
    if !value.is_finite() || value <= RATIO_EPS {
        0.0
    } else {
        value
    }
}

fn sum_walked_qty(levels: &[(f64, f64)], lower_idx: i64, upper_idx: i64, tick_size: f64) -> f64 {
    let mut total = 0.0;
    for &(price, qty) in levels {
        if !qty.is_finite() || qty <= 0.0 {
            continue;
        }
        let Some(level_idx) = price_to_tick_index(price, tick_size) else {
            continue;
        };
        if level_idx >= lower_idx && level_idx <= upper_idx {
            total += qty;
        }
    }
    if total.is_finite() {
        total
    } else {
        0.0
    }
}

fn price_to_tick_index(price: f64, tick_size: f64) -> Option<i64> {
    if !price.is_finite() || !tick_size.is_finite() || tick_size <= 0.0 {
        return None;
    }
    let raw = (price / tick_size).round();
    if !raw.is_finite() || raw < i64::MIN as f64 || raw > i64::MAX as f64 {
        return None;
    }
    Some(raw as i64)
}

fn should_flush_for_trade_boundary(
    burst: &BurstState,
    timestamp_ms: u64,
    direction: BurstDirection,
    depth_epoch: u64,
) -> bool {
    if burst.direction != direction || burst.epoch_id != depth_epoch {
        return true;
    }
    if timestamp_ms < burst.last_trade_timestamp_ms {
        return true;
    }
    if timestamp_ms.saturating_sub(burst.last_trade_timestamp_ms) > BURST_MAX_GAP_MS {
        return true;
    }
    timestamp_ms.saturating_sub(burst.start_timestamp_ms) > BURST_MAX_AGE_MS
}

fn compute_fill_kill_ratio(fill_qty: f64, kill_qty: f64) -> RatioValue {
    if !fill_qty.is_finite() || !kill_qty.is_finite() {
        return RatioValue::Na;
    }
    if fill_qty <= RATIO_EPS && kill_qty <= RATIO_EPS {
        return RatioValue::Na;
    }
    if kill_qty <= RATIO_EPS && fill_qty > RATIO_EPS {
        return RatioValue::Infinite;
    }
    RatioValue::Finite(fill_qty / kill_qty)
}

fn compute_signed_log_ratio(fill_qty: f64, kill_qty: f64) -> Option<f64> {
    if !fill_qty.is_finite() || !kill_qty.is_finite() || fill_qty < 0.0 || kill_qty < 0.0 {
        return None;
    }
    if fill_qty <= RATIO_EPS && kill_qty <= RATIO_EPS {
        return None;
    }
    if kill_qty <= RATIO_EPS && fill_qty > RATIO_EPS {
        return None;
    }

    let ratio = ((fill_qty + SIGNED_LOG_RATIO_EPS) / (kill_qty + SIGNED_LOG_RATIO_EPS)).log10();
    if !ratio.is_finite() {
        return None;
    }

    Some(ratio.clamp(-SIGNED_LOG_RATIO_CLAMP, SIGNED_LOG_RATIO_CLAMP))
}

// ---------------------------------------------------------------------------
// Sweep analysis (replacement for Fill:Kill). All times are EXCHANGE ms.
// ---------------------------------------------------------------------------

/// Rolling window for sweep aggregates (exchange ms).
pub const SWEEP_WINDOW_MS: u64 = 180_000;
const SWEEP_MAX_SAMPLES: usize = 10_000;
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
    agg: SweepAgg,
    window_ms: u64,
    cap: usize,
}

impl SweepWindow {
    pub fn new(window_ms: u64, cap: usize) -> Self {
        Self {
            samples: VecDeque::new(),
            agg: SweepAgg::default(),
            window_ms,
            cap: cap.max(1),
        }
    }

    pub fn push(&mut self, s: SweepSample) {
        self.samples.push_back(s);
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

    pub fn clear(&mut self) {
        self.samples.clear();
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
            let Some(snap) = self
                .ring
                .iter()
                .rev()
                .find(|s| s.ts < ts)
                .or_else(|| self.ring.front())
            else {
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
    let truncated = b.pre.len() >= SWEEP_SNAP_LEVELS
        && b.pre.last().is_some_and(|l| d_of(l.0) < range_end);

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
