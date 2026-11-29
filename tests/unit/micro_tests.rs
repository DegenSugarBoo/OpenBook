use super::*;
use crate::models::OrderBook;
use ordered_float::OrderedFloat;

fn assert_close(left: f64, right: f64, tol: f64) {
    assert!(
        (left - right).abs() <= tol,
        "left={left}, right={right}, tol={tol}"
    );
}

fn make_book(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> OrderBook {
    let mut book = OrderBook::new();
    for (price, qty) in bids {
        book.bids.insert(OrderedFloat(*price), *qty);
    }
    for (price, qty) in asks {
        book.asks.insert(OrderedFloat(*price), *qty);
    }
    book.last_event_time = 1_000;
    book
}

fn make_trade(timestamp_ms: u64, price: f64, quantity: f64, is_buy: bool) -> Trade {
    Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms,
        received_at_ms: timestamp_ms,
        price,
        quantity,
        is_buy,
    }
}

fn make_sample(timestamp_ms: u64, fill_qty: f64, kill_qty: f64, overfill: bool) -> FillKillSample {
    FillKillSample {
        timestamp_ms,
        fill_qty,
        kill_qty,
        pre_resting_walked_qty: fill_qty + kill_qty,
        levels_moved: 1,
        ratio: compute_fill_kill_ratio(fill_qty, kill_qty),
        direction: BurstDirection::Buy,
        signed_log_ratio: compute_signed_log_ratio(fill_qty, kill_qty),
        overfill,
    }
}

fn record_sample(metrics: &mut MicroMetrics, sample: FillKillSample) {
    metrics.fill_kill_history.samples.push_back(sample.clone());
    metrics.on_fill_kill_sample(&sample);
}

#[test]
fn burst_flush_on_side_flip() {
    let mut history = FillKillHistory::default();
    let book = make_book(&[(100.0, 3.0)], &[(101.0, 3.0)]);

    history.on_trade(&make_trade(1_000, 101.0, 1.0, true), 10, 1.0, &book);
    history.on_trade(&make_trade(1_010, 100.0, 2.0, false), 10, 1.0, &book);

    assert_eq!(history.samples.len(), 1);
    let sample = history.samples.back().expect("sample");
    assert_close(sample.fill_qty, 1.0, 1e-12);
}

#[test]
fn burst_flush_on_gap() {
    let mut history = FillKillHistory::default();
    let book = make_book(&[(100.0, 3.0)], &[(101.0, 3.0)]);

    history.on_trade(&make_trade(1_000, 101.0, 1.0, true), 1, 1.0, &book);
    history.on_trade(&make_trade(1_081, 101.0, 1.0, true), 1, 1.0, &book);

    assert_eq!(history.samples.len(), 1);
    let sample = history.samples.back().expect("sample");
    assert_eq!(sample.timestamp_ms, 1_000);
}

#[test]
fn burst_flush_on_epoch_advance() {
    let mut history = FillKillHistory::default();
    let book = make_book(&[(100.0, 3.0)], &[(101.0, 3.0)]);

    history.on_trade(&make_trade(1_000, 101.0, 1.0, true), 1, 1.0, &book);
    history.on_depth_epoch_advance(1_010, 2, 1.0);

    assert_eq!(history.samples.len(), 1);
    assert!(history.active_burst.is_none());
}

#[test]
fn levels_moved_and_walked_qty_buy() {
    let mut history = FillKillHistory::default();
    let book = make_book(&[(99.0, 5.0)], &[(100.0, 2.0), (101.0, 3.0), (102.0, 4.0)]);

    history.on_trade(&make_trade(1_000, 102.0, 5.0, true), 1, 1.0, &book);
    history.on_depth_epoch_advance(1_001, 2, 1.0);

    let sample = history.samples.back().expect("sample");
    assert_eq!(sample.levels_moved, 2);
    assert_close(sample.pre_resting_walked_qty, 9.0, 1e-12);
    assert_close(sample.fill_qty, 5.0, 1e-12);
    assert_close(sample.kill_qty, 4.0, 1e-12);
    assert_eq!(sample.direction, BurstDirection::Buy);
    let RatioValue::Finite(ratio) = sample.ratio else {
        panic!("expected finite ratio");
    };
    assert_close(ratio, 1.25, 1e-12);
    assert!(sample.signed_log_ratio.is_some());
    assert!(!sample.overfill);
}

#[test]
fn levels_moved_and_walked_qty_sell() {
    let mut history = FillKillHistory::default();
    let book = make_book(&[(100.0, 2.0), (99.0, 3.0), (98.0, 4.0)], &[(101.0, 5.0)]);

    history.on_trade(&make_trade(1_000, 98.0, 5.0, false), 1, 1.0, &book);
    history.on_depth_epoch_advance(1_001, 2, 1.0);

    let sample = history.samples.back().expect("sample");
    assert_eq!(sample.levels_moved, 2);
    assert_close(sample.pre_resting_walked_qty, 9.0, 1e-12);
    assert_close(sample.fill_qty, 5.0, 1e-12);
    assert_close(sample.kill_qty, 4.0, 1e-12);
    assert_eq!(sample.direction, BurstDirection::Sell);
    let RatioValue::Finite(ratio) = sample.ratio else {
        panic!("expected finite ratio");
    };
    assert_close(ratio, 1.25, 1e-12);
}

#[test]
fn ratio_infinite_when_kill_zero() {
    let mut history = FillKillHistory::default();
    let book = make_book(&[(99.0, 1.0)], &[(100.0, 1.0), (101.0, 1.0)]);

    history.on_trade(&make_trade(1_000, 101.0, 3.0, true), 1, 1.0, &book);
    history.on_depth_epoch_advance(1_001, 2, 1.0);

    let sample = history.samples.back().expect("sample");
    assert_close(sample.kill_qty, 0.0, 1e-12);
    assert_eq!(sample.ratio, RatioValue::Infinite);
    assert!(sample.signed_log_ratio.is_none());
}

#[test]
fn ratio_na_when_no_signal() {
    assert_eq!(compute_fill_kill_ratio(0.0, 0.0), RatioValue::Na);
}

#[test]
fn signed_log_ratio_is_none_for_infinite_and_clamped_for_finite() {
    assert!(compute_signed_log_ratio(1.0, 0.0).is_none());

    let value = compute_signed_log_ratio(1000.0, 0.0001).expect("finite log ratio");
    assert!(value <= 3.0);
    assert!(value > 0.0);

    let negative = compute_signed_log_ratio(0.0, 1000.0).expect("negative log ratio");
    assert!(negative >= -3.0);
    assert!(negative < 0.0);
}

#[test]
fn overfill_flag_when_fill_exceeds_walked_by_threshold() {
    let mut history = FillKillHistory::default();
    let book = make_book(&[(99.0, 1.0)], &[(100.0, 10.0)]);

    history.on_trade(&make_trade(1_000, 100.0, 10.21, true), 1, 1.0, &book);
    history.on_depth_epoch_advance(1_001, 2, 1.0);

    let sample = history.samples.back().expect("sample");
    assert!(sample.overfill);
    assert_eq!(sample.ratio, RatioValue::Infinite);
}

#[test]
fn history_retention_max_samples() {
    let mut history = FillKillHistory {
        max_samples: 5,
        ..Default::default()
    };
    let book = make_book(&[(99.0, 1.0)], &[(100.0, 1.0)]);

    for i in 0..20u64 {
        let ts = i * 1_000;
        history.on_trade(&make_trade(ts, 100.0, 1.0, true), i, 1.0, &book);
        history.on_depth_epoch_advance(ts + 1, i + 1, 1.0);
    }

    assert_eq!(history.samples.len(), 5);
    let first_ts = history.samples.front().map(|s| s.timestamp_ms).unwrap_or(0);
    let last_ts = history.samples.back().map(|s| s.timestamp_ms).unwrap_or(0);
    assert!(first_ts > 0);
    assert!(last_ts > first_ts);
}

#[test]
fn cumulative_accumulates_and_kpi_snapshot_matches() {
    let mut metrics = MicroMetrics::default();
    metrics.on_fill_kill_sample(&make_sample(1_000, 3.0, 1.0, false));
    metrics.on_fill_kill_sample(&make_sample(1_100, 2.0, 0.0, true));

    assert_close(metrics.cum_fill_qty, 5.0, 1e-12);
    assert_close(metrics.cum_kill_qty, 1.0, 1e-12);
    assert_eq!(metrics.cum_event_count, 2);
    assert_eq!(metrics.cum_overfill_count, 1);
    assert_eq!(metrics.cumulative_history.samples.len(), 2);

    let latest = metrics
        .cumulative_history
        .latest()
        .expect("latest cumulative");
    assert_close(latest.cum_net_qty, 4.0, 1e-12);
    let RatioValue::Finite(ratio) = latest.cum_ratio else {
        panic!("expected finite cumulative ratio");
    };
    assert_close(ratio, 5.0, 1e-12);

    let kpis = metrics.kpi_snapshot();
    assert_close(kpis.overfill_pct, 50.0, 1e-12);
    assert_eq!(kpis.cum_event_count, 2);
    assert_eq!(kpis.cum_overfill_count, 1);
}

#[test]
fn cumulative_ratio_infinite_when_no_cumulative_kill() {
    let mut metrics = MicroMetrics::default();
    metrics.on_fill_kill_sample(&make_sample(1_000, 2.0, 0.0, false));

    let kpis = metrics.kpi_snapshot();
    assert_eq!(kpis.cum_ratio, RatioValue::Infinite);
    assert_eq!(
        metrics
            .cumulative_history
            .latest()
            .expect("latest")
            .cum_ratio,
        RatioValue::Infinite
    );
}

#[test]
fn sample_cumulative_adds_carry_forward_points() {
    let mut metrics = MicroMetrics::default();
    metrics.on_fill_kill_sample(&make_sample(1_000, 2.0, 1.0, false));

    metrics.sample_cumulative(1_200);
    assert_eq!(metrics.cumulative_history.samples.len(), 1);

    metrics.sample_cumulative(1_500);
    assert_eq!(metrics.cumulative_history.samples.len(), 2);
    let latest = metrics.cumulative_history.latest().expect("latest");
    assert_eq!(latest.timestamp_ms, 1_500);
    assert_close(latest.cum_fill_qty, 2.0, 1e-12);
    assert_close(latest.cum_kill_qty, 1.0, 1e-12);
}

#[test]
fn reset_fill_kill_clears_event_and_cumulative_state() {
    let mut metrics = MicroMetrics::default();
    let sample = make_sample(1_000, 2.0, 1.0, true);
    metrics.fill_kill_history.samples.push_back(sample.clone());
    metrics.on_fill_kill_sample(&sample);

    metrics.reset_fill_kill();

    assert!(metrics.fill_kill_history.samples.is_empty());
    assert!(metrics.fill_kill_history.active_burst.is_none());
    assert!(metrics.cumulative_history.samples.is_empty());
    assert_close(metrics.cum_fill_qty, 0.0, 1e-12);
    assert_close(metrics.cum_kill_qty, 0.0, 1e-12);
    assert_eq!(metrics.cum_event_count, 0);
    assert_eq!(metrics.cum_overfill_count, 0);
}

#[test]
fn prune_rolling_window_keeps_cutoff_sample_and_updates_kpis() {
    let mut metrics = MicroMetrics::default();
    record_sample(&mut metrics, make_sample(1_000, 3.0, 1.0, false));
    metrics.sample_cumulative(1_500);
    record_sample(&mut metrics, make_sample(2_000, 2.0, 1.0, true));
    metrics.sample_cumulative(2_500);
    record_sample(&mut metrics, make_sample(250_000, 4.0, 2.0, false));
    metrics.sample_cumulative(250_500);

    let fill_epoch_before = metrics.fill_kill_epoch;
    let cumulative_epoch_before = metrics.cumulative_epoch;

    metrics.prune_rolling_window(302_000);

    assert_eq!(metrics.fill_kill_history.samples.len(), 1);
    assert_eq!(
        metrics
            .fill_kill_history
            .samples
            .front()
            .expect("first sample")
            .timestamp_ms,
        250_000
    );
    assert_close(metrics.cum_fill_qty, 4.0, 1e-12);
    assert_close(metrics.cum_kill_qty, 2.0, 1e-12);
    assert_eq!(metrics.cum_event_count, 1);
    assert_eq!(metrics.cum_overfill_count, 0);
    assert!(metrics
        .cumulative_history
        .samples
        .iter()
        .all(|sample| sample.timestamp_ms >= 250_000));
    let latest = metrics.cumulative_history.latest().expect("latest");
    assert_close(latest.cum_fill_qty, 4.0, 1e-12);
    assert_close(latest.cum_kill_qty, 2.0, 1e-12);
    assert!(metrics.fill_kill_epoch > fill_epoch_before);
    assert!(metrics.cumulative_epoch > cumulative_epoch_before);
}

#[test]
fn prune_rolling_window_expires_all_data_and_resets_kpis() {
    let mut metrics = MicroMetrics::default();
    record_sample(&mut metrics, make_sample(1_000, 2.0, 1.0, true));
    metrics.sample_cumulative(1_500);
    record_sample(&mut metrics, make_sample(2_000, 1.0, 1.0, false));
    metrics.sample_cumulative(2_500);

    metrics.prune_rolling_window(700_000);

    assert!(metrics.fill_kill_history.samples.is_empty());
    assert!(metrics.cumulative_history.samples.is_empty());
    assert_close(metrics.cum_fill_qty, 0.0, 1e-12);
    assert_close(metrics.cum_kill_qty, 0.0, 1e-12);
    assert_eq!(metrics.cum_event_count, 0);
    assert_eq!(metrics.cum_overfill_count, 0);
    let kpis = metrics.kpi_snapshot();
    assert_close(kpis.cum_fill_qty, 0.0, 1e-12);
    assert_close(kpis.cum_kill_qty, 0.0, 1e-12);
    assert_eq!(kpis.cum_ratio, RatioValue::Na);
    assert_eq!(kpis.cum_event_count, 0);
    assert_eq!(kpis.cum_overfill_count, 0);
}

#[test]
fn rolling_window_trim_helper_is_non_destructive_when_used_on_clone() {
    let mut canonical = CumulativeHistory::default();
    canonical.push(CumulativeSample {
        timestamp_ms: 0,
        cum_fill_qty: 1.0,
        cum_kill_qty: 0.5,
        cum_net_qty: 0.5,
        cum_ratio: RatioValue::Finite(2.0),
    });
    canonical.push(CumulativeSample {
        timestamp_ms: 100_000,
        cum_fill_qty: 2.0,
        cum_kill_qty: 1.0,
        cum_net_qty: 1.0,
        cum_ratio: RatioValue::Finite(2.0),
    });
    canonical.push(CumulativeSample {
        timestamp_ms: 400_000,
        cum_fill_qty: 3.0,
        cum_kill_qty: 1.5,
        cum_net_qty: 1.5,
        cum_ratio: RatioValue::Finite(2.0),
    });

    let mut rolling = canonical.clone();
    rolling.trim_window(400_000, ROLLING_WINDOW_MS);

    assert_eq!(canonical.samples.len(), 3);
    assert_eq!(rolling.samples.len(), 1);
    assert_eq!(
        rolling.samples.front().expect("first").timestamp_ms,
        400_000
    );
}

// ---------------------------------------------------------------------------
// Sweep analysis
// ---------------------------------------------------------------------------

fn close(a: f64, b: f64) {
    assert_close(a, b, 1e-6);
}

fn sweep_trade(ts: u64, price: f64, qty: f64, is_buy: bool) -> Trade {
    make_trade(ts, price, qty, is_buy)
}

/// Feeds pre-book at 1000, the trades, the post-book at `post_ts`, and a
/// closing batch; returns the engine.
fn run_sweep(
    pre: &OrderBook,
    trades: &[Trade],
    post: &OrderBook,
    post_ts: u64,
) -> SweepEngine {
    let mut e = SweepEngine::new();
    e.on_depth(pre, 1_000, 0.1);
    for t in trades {
        e.on_trade(t);
    }
    e.on_depth(post, post_ts, 0.1);
    e.on_depth(post, post_ts + 200, 0.1);
    e
}

#[test]
fn sweep_partial_touch_hit_is_not_pulled() {
    let pre = make_book(&[(100.0, 10.0)], &[(100.1, 50.0)]);
    let post = make_book(&[(100.0, 10.0)], &[(100.1, 49.0)]);
    let e = run_sweep(&pre, &[sweep_trade(1_010, 100.1, 1.0, true)], &post, 1_020);
    let s = e.samples().back().copied().unwrap();
    close(s.pulled_qty, 0.0);
    close(s.refilled_qty, 0.0);
    close(s.fill_share, 1.0);
    close(s.fill_qty, 1.0);
    assert_eq!(s.levels_walked, 1);
    assert_eq!(s.regime, SweepRegime::Normal);
}

#[test]
fn sweep_genuine_pull_is_vacuum() {
    let pre = make_book(&[(100.0, 10.0)], &[(100.1, 10.0), (100.2, 10.0)]);
    // Buy 5 at touch; 100.2 liquidity vanished entirely.
    let post = make_book(&[(100.0, 10.0)], &[(100.1, 5.0)]);
    let e = run_sweep(&pre, &[sweep_trade(1_010, 100.1, 5.0, true)], &post, 1_020);
    let s = e.samples().back().copied().unwrap();
    close(s.pulled_qty, 10.0);
    close(s.pulled_notional, 10.0 * 100.2);
    close(s.fill_share, 5.0 / 15.0);
    assert_eq!(s.regime, SweepRegime::Vacuum);
}

#[test]
fn sweep_iceberg_refill_is_absorbed() {
    let pre = make_book(&[(100.0, 10.0)], &[(100.1, 5.0), (100.2, 5.0)]);
    // 3 lots traded but the level shows 5 again.
    let post = make_book(&[(100.0, 10.0)], &[(100.1, 5.0), (100.2, 5.0)]);
    let e = run_sweep(&pre, &[sweep_trade(1_010, 100.1, 3.0, true)], &post, 1_020);
    let s = e.samples().back().copied().unwrap();
    close(s.refilled_qty, 3.0);
    close(s.pulled_qty, 0.0);
    assert!(s.ticks_moved <= 1.0);
    assert_eq!(s.regime, SweepRegime::Absorbed);
}

#[test]
fn sweep_multi_level_walk() {
    let asks: Vec<(f64, f64)> = (1..=6).map(|i| (100.0 + i as f64 * 0.1, 2.0)).collect();
    let pre = make_book(&[(100.0, 10.0)], &asks);
    // Levels 100.1..100.4 fully consumed.
    let post_asks: Vec<(f64, f64)> = (5..=6).map(|i| (100.0 + i as f64 * 0.1, 2.0)).collect();
    let post = make_book(&[(100.0, 10.0)], &post_asks);
    let trades = [
        sweep_trade(1_010, 100.1, 2.0, true),
        sweep_trade(1_015, 100.2, 2.0, true),
        sweep_trade(1_020, 100.3, 2.0, true),
        sweep_trade(1_025, 100.4, 2.0, true),
    ];
    let e = run_sweep(&pre, &trades, &post, 1_030);
    assert_eq!(e.samples().len(), 1);
    let s = e.samples()[0];
    assert_eq!(s.levels_walked, 4);
    close(s.ticks_moved, 3.0);
    close(s.fill_qty, 8.0);
    close(s.pulled_qty, 0.0);
    close(s.touch_price, 100.1);
    close(s.worst_price, 100.4);
    close(s.price_move_bps, 0.3 / 100.1 * 1e4);
    close(s.vwap, 100.25);
    close(s.slippage_bps, 0.15 / 100.1 * 1e4);
    assert_eq!(s.regime, SweepRegime::Sweep);
}

#[test]
fn sweep_sell_side_mirrors_buy() {
    let pre = make_book(&[(100.0, 4.0), (99.9, 4.0), (99.8, 4.0)], &[(100.1, 10.0)]);
    let post = make_book(&[(99.8, 4.0)], &[(100.1, 10.0)]);
    let trades = [
        sweep_trade(1_010, 100.0, 4.0, false),
        sweep_trade(1_020, 99.9, 4.0, false),
    ];
    let e = run_sweep(&pre, &trades, &post, 1_030);
    let s = e.samples()[0];
    assert_eq!(s.direction, BurstDirection::Sell);
    close(s.ticks_moved, 1.0);
    close(s.pulled_qty, 0.0);
    assert!(s.slippage_bps > 0.0);
}

#[test]
fn sweep_burst_straddling_depth_batch_uses_covering_batch() {
    let pre = make_book(&[(100.0, 10.0)], &[(100.1, 2.0), (100.2, 2.0)]);
    // Batch at 1_020 reflects only the first trade.
    let mid = make_book(&[(100.0, 10.0)], &[(100.2, 2.0)]);
    // Batch at 1_060 reflects both.
    let post = make_book(&[(100.0, 10.0)], &[]);
    let mut e = SweepEngine::new();
    e.on_depth(&pre, 1_000, 0.1);
    e.on_trade(&sweep_trade(1_010, 100.1, 2.0, true));
    e.on_depth(&mid, 1_020, 0.1);
    assert!(e.samples().is_empty());
    e.on_trade(&sweep_trade(1_050, 100.2, 2.0, true));
    e.on_depth(&post, 1_060, 0.1);
    e.on_depth(&post, 1_300, 0.1);
    assert_eq!(e.samples().len(), 1);
    let s = e.samples()[0];
    close(s.fill_qty, 4.0);
    // Using the 1_020 batch as post would report 2 refilled at 100.2.
    close(s.refilled_qty, 0.0);
    close(s.pulled_qty, 0.0);
    assert_eq!(s.start_ts_ms, 1_010);
    assert_eq!(s.ts_ms, 1_050);
}

#[test]
fn sweep_uses_exchange_time_when_depth_is_applied_before_trade() {
    // Drain order in the app: the post-consumption batch is applied first.
    let pre = make_book(&[(100.0, 10.0)], &[(100.1, 50.0)]);
    let post = make_book(&[(100.0, 10.0)], &[(100.1, 49.0)]);
    let mut e = SweepEngine::new();
    e.on_depth(&pre, 1_000, 0.1);
    e.on_depth(&post, 1_010, 0.1);
    e.on_trade(&sweep_trade(1_005, 100.1, 1.0, true));
    e.on_depth(&post, 1_200, 0.1);
    let s = e.samples()[0];
    close(s.pulled_qty, 0.0);
    close(s.refilled_qty, 0.0);
}

#[test]
fn sweep_two_bursts_in_one_batch_do_not_leak_pull() {
    let pre = make_book(&[(100.0, 10.0)], &[(100.1, 10.0)]);
    let post = make_book(&[(100.0, 10.0)], &[(100.1, 4.0)]);
    let mut e = SweepEngine::new();
    e.on_depth(&pre, 1_000, 0.1);
    e.on_trade(&sweep_trade(1_010, 100.1, 3.0, true));
    // > gap: separate burst, same covering batch.
    e.on_trade(&sweep_trade(1_040, 100.1, 3.0, true));
    e.on_trade(&sweep_trade(1_200, 100.0, 1.0, false)); // closes previous burst
    e.on_depth(&post, 1_210, 0.1);
    e.on_depth(&post, 1_500, 0.1);
    for s in e.samples().iter().filter(|s| s.direction == BurstDirection::Buy) {
        close(s.pulled_qty, 0.0);
    }
}

#[test]
fn sweep_direction_change_and_gap_split_bursts() {
    let b = make_book(&[(100.0, 10.0)], &[(100.1, 10.0)]);
    let mut e = SweepEngine::new();
    e.on_depth(&b, 1_000, 0.1);
    e.on_trade(&sweep_trade(1_010, 100.1, 1.0, true));
    e.on_trade(&sweep_trade(1_020, 100.0, 1.0, false));
    e.on_trade(&sweep_trade(1_200, 100.0, 1.0, false)); // gap > 80ms
    e.on_depth(&b, 1_210, 0.1);
    e.on_depth(&b, 1_500, 0.1);
    assert_eq!(e.samples().len(), 3);
}

#[test]
fn sweep_without_book_is_dropped() {
    let mut e = SweepEngine::new();
    e.on_trade(&sweep_trade(1_000, 100.0, 1.0, true));
    assert_eq!(e.dropped, 1);
    assert!(e.samples().is_empty());
}

fn win_sample(ts: u64, fill: f64, pulled: f64, regime: SweepRegime) -> SweepSample {
    SweepSample {
        ts_ms: ts,
        start_ts_ms: ts,
        direction: BurstDirection::Buy,
        fill_qty: fill,
        fill_notional: fill * 100.0,
        vwap: 100.0,
        touch_price: 100.0,
        worst_price: 100.0,
        levels_walked: 1,
        ticks_moved: 0.0,
        price_move_bps: 0.0,
        slippage_bps: 0.0,
        pulled_qty: pulled,
        pulled_notional: pulled * 100.0,
        refilled_qty: 0.0,
        fill_share: fill / (fill + pulled),
        regime,
        truncated: false,
    }
}

#[test]
fn sweep_window_cap_eviction_subtracts() {
    let mut w = SweepWindow::new(180_000, 3);
    for i in 0..5u64 {
        w.push(win_sample(1_000 + i, (i + 1) as f64, 1.0, SweepRegime::Normal));
    }
    let a = w.agg();
    assert_eq!(a.count, 3);
    // Kept fills 3, 4, 5.
    close(a.fill_qty, 12.0);
    close(a.pulled_qty, 3.0);
    close(a.fill_share(), 12.0 / 15.0);
    assert_eq!(a.normal, 3);
}

#[test]
fn sweep_window_time_eviction_and_empty_reset() {
    let mut w = SweepWindow::new(180_000, 100);
    w.push(win_sample(1_000, 2.0, 1.0, SweepRegime::Vacuum));
    w.push(win_sample(100_000, 3.0, 0.0, SweepRegime::Sweep));
    w.evict_older(181_001);
    let a = w.agg();
    assert_eq!(a.count, 1);
    assert_eq!(a.vacuum, 0);
    assert_eq!(a.sweep, 1);
    close(a.fill_qty, 3.0);
    close(a.pulled_qty, 0.0);
    w.evict_older(1_000_000);
    assert_eq!(w.agg(), SweepAgg::default());
    close(w.agg().fill_share(), 1.0);
}

#[test]
fn sweep_samples_are_immutable_after_eviction_of_others() {
    let mut w = SweepWindow::new(180_000, 100);
    w.push(win_sample(1_000, 2.0, 1.0, SweepRegime::Normal));
    w.push(win_sample(50_000, 4.0, 0.0, SweepRegime::Normal));
    let before = w.samples()[1];
    w.evict_older(181_500);
    assert_eq!(w.samples()[0], before);
}

#[test]
fn sweep_engine_window_follows_exchange_time() {
    let b = make_book(&[(100.0, 10.0)], &[(100.1, 10.0)]);
    let mut e = SweepEngine::new();
    e.on_depth(&b, 1_000, 0.1);
    e.on_trade(&sweep_trade(1_010, 100.1, 1.0, true));
    e.on_depth(&b, 1_020, 0.1);
    e.on_depth(&b, 1_200, 0.1);
    assert_eq!(e.agg().count, 1);
    e.on_depth(&b, 200_000, 0.1);
    assert_eq!(e.agg().count, 0);
    assert!(e.samples().is_empty());
}

#[test]
fn trade_count_helper_on_trade_struct() {
    let mut t = make_trade(1, 1.0, 1.0, true);
    t.first_id = 5;
    t.last_id = 9;
    assert_eq!(t.trade_count(), 5);
}
