use super::*;
use ordered_float::OrderedFloat;

fn close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-6, "left={a} right={b}");
}

fn book(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> OrderBook {
    let mut b = OrderBook::new();
    for (p, q) in bids {
        b.bids.insert(OrderedFloat(*p), *q);
    }
    for (p, q) in asks {
        b.asks.insert(OrderedFloat(*p), *q);
    }
    b
}

fn tr(ts: u64, price: f64, qty: f64, is_buy: bool, first: u64, last: u64) -> Trade {
    Trade {
        timestamp_ms: ts,
        received_at_ms: ts,
        price,
        quantity: qty,
        is_buy,
        first_id: first,
        last_id: last,
    }
}

#[test]
fn trade_count_is_l_minus_f_plus_one() {
    assert_eq!(tr(0, 1.0, 1.0, true, 10, 10).trade_count(), 1);
    assert_eq!(tr(0, 1.0, 1.0, true, 10, 14).trade_count(), 5);
}

#[test]
fn touch_stats_and_microprice() {
    let mut m = MetricsEngine::new();
    m.on_depth(&book(&[(100.0, 3.0)], &[(100.2, 1.0)]), 1000, 1000, 0.1);
    let t = m.snapshot().touch;
    assert!(t.valid);
    close(t.mid, 100.1);
    close(t.spread, 0.2);
    close(t.spread_ticks, 2.0);
    close(t.spread_bps, 0.2 / 100.1 * 1e4);
    // (Pa*Qb + Pb*Qa)/(Qb+Qa) = (100.2*3 + 100*1)/4
    close(t.microprice, (100.2 * 3.0 + 100.0) / 4.0);
    assert!(t.micro_minus_mid_bps > 0.0);
}

#[test]
fn empty_side_is_invalid() {
    let mut m = MetricsEngine::new();
    m.on_depth(&book(&[(100.0, 3.0)], &[]), 1000, 1000, 0.1);
    assert!(!m.snapshot().touch.valid);
}

#[test]
fn depth_bands_use_notional_and_distance() {
    let mut m = MetricsEngine::new();
    // mid 100.0; 5 bps = 0.05, 10 bps = 0.10, 25 bps = 0.25
    let b = book(
        &[(99.99, 1.0), (99.93, 2.0), (99.80, 4.0), (99.0, 100.0)],
        &[(100.01, 3.0), (100.07, 1.0), (100.2, 1.0), (101.0, 100.0)],
    );
    m.on_depth(&b, 1000, 1000, 0.01);
    let s = m.snapshot();
    close(s.bands[0].bid_notional, 99.99);
    close(s.bands[0].ask_notional, 100.01 * 3.0);
    close(s.bands[1].bid_notional, 99.99 + 99.93 * 2.0);
    close(s.bands[1].ask_notional, 100.01 * 3.0 + 100.07);
    close(s.bands[2].bid_notional, 99.99 + 99.93 * 2.0 + 99.80 * 4.0);
    close(s.bands[2].ask_notional, 100.01 * 3.0 + 100.07 + 100.2);
    let i = s.bands[0].imbalance;
    close(i, (99.99 - 300.03) / (99.99 + 300.03));
    assert!(s.bands[2].imbalance > -1.0 && s.bands[2].imbalance < 1.0);
    close(s.bands[1].bps, 10.0);
}

#[test]
fn ofi_formula_cases() {
    let mut m = MetricsEngine::new();
    m.on_depth(&book(&[(100.0, 5.0)], &[(100.1, 4.0)]), 1000, 1000, 0.1);
    // Bid qty up at same price: +3. Ask unchanged: 0. OFI = +3 (bid add).
    m.on_depth(&book(&[(100.0, 8.0)], &[(100.1, 4.0)]), 1100, 1100, 0.1);
    close(m.snapshot().last_ofi, 3.0);
    // Ask qty cancelled 4 -> 1 at same price: e_a = 1 - 4 = -3, OFI = +3.
    m.on_depth(&book(&[(100.0, 8.0)], &[(100.1, 1.0)]), 1200, 1200, 0.1);
    close(m.snapshot().last_ofi, 3.0);
    // Bid price rises to 100.05 qty 2: e_b = 2 (Pb>=Pb0, not <=). Ask same: OFI = 2 - (1-1)=2.
    m.on_depth(&book(&[(100.05, 2.0)], &[(100.1, 1.0)]), 1300, 1300, 0.01);
    close(m.snapshot().last_ofi, 2.0);
    // Bid price falls: e_b = -Qb_prev = -2; ask lifts away (price up): e_a = -Qa_prev=-1 => OFI = -2 + 1 = -1
    m.on_depth(&book(&[(100.0, 9.0)], &[(100.2, 7.0)]), 1400, 1400, 0.01);
    close(m.snapshot().last_ofi, -1.0);
}

#[test]
fn ofi_windows_evict_by_exchange_time() {
    let mut m = MetricsEngine::new();
    m.on_depth(&book(&[(100.0, 1.0)], &[(100.1, 1.0)]), 0, 0, 0.1);
    // Each update adds +1 bid qty -> OFI +1.
    for i in 1..=20u64 {
        let q = 1.0 + i as f64;
        m.on_depth(
            &book(&[(100.0, q)], &[(100.1, 1.0)]),
            i * 1000,
            i * 1000,
            0.1,
        );
    }
    let s = m.snapshot();
    // 10 s window at t=20000: events with ts >= 10000 => 11 events.
    assert_eq!(s.ofi[0].events, 11);
    close(s.ofi[0].ofi, 11.0);
    assert_eq!(s.ofi[1].events, 20);
    close(s.ofi[1].ofi, 20.0);
    assert!(s.ofi[0].ofi_norm > 0.0);
}

#[test]
fn cvd_signs_and_series() {
    let mut m = MetricsEngine::new();
    m.on_trade(&tr(1_000, 100.0, 2.0, true, 1, 1));
    m.on_trade(&tr(1_100, 101.0, 0.5, false, 2, 2));
    let s = m.snapshot();
    close(s.cvd_qty, 1.5);
    close(s.cvd_notional, 200.0 - 50.5);
    m.on_trade(&tr(2_000, 102.0, 1.0, true, 3, 3));
    let s = m.snapshot();
    let ser = &s.cvd_series;
    assert!(ser
        .windows(2)
        .all(|w| w[1].ts_ms - w[0].ts_ms == CVD_SAMPLE_MS));
    // Sample at 1750 is before the 2000 trade.
    let p = ser.iter().find(|p| p.ts_ms == 1750).unwrap();
    close(p.cvd_qty, 1.5);
    close(p.price, 101.0);
    let last = ser.last().unwrap();
    assert_eq!(last.ts_ms, 2000);
}

#[test]
fn cvd_series_is_bounded_to_window() {
    let mut m = MetricsEngine::new();
    m.on_trade(&tr(0, 100.0, 1.0, true, 1, 1));
    m.on_trade(&tr(1_000_000, 100.0, 1.0, true, 2, 2));
    let s = m.snapshot();
    assert!(s.cvd_series.len() <= CVD_MAX_SAMPLES);
    assert!(s.cvd_series.first().unwrap().ts_ms >= 1_000_000 - CVD_WINDOW_MS);
    close(s.cvd_qty, 2.0);
}

#[test]
fn flow_windows_count_real_trades() {
    let mut m = MetricsEngine::new();
    // aggTrade covering 5 real trades.
    m.on_trade(&tr(10_000, 100.0, 5.0, true, 1, 5));
    m.on_trade(&tr(10_500, 100.0, 1.0, false, 6, 6));
    let s = m.snapshot();
    assert_eq!(s.flow[0].trade_count, 6);
    assert_eq!(s.flow[0].agg_count, 2);
    close(s.flow[0].buy_qty, 5.0);
    close(s.flow[0].sell_qty, 1.0);
    close(s.flow[0].avg_trade_qty, 1.0);
    close(s.flow[0].buy_notional, 500.0);
    // Move time forward 5 s: gone from 1 s, still in 10 s.
    m.on_trade(&tr(15_500, 100.0, 1.0, true, 7, 7));
    let s = m.snapshot();
    assert_eq!(s.flow[0].trade_count, 1);
    assert_eq!(s.flow[1].trade_count, 7);
    assert_eq!(s.flow[2].trade_count, 7);
    // 70 s later: only the new one remains even in 60 s.
    m.on_trade(&tr(85_500, 100.0, 1.0, true, 8, 8));
    let s = m.snapshot();
    assert_eq!(s.flow[2].trade_count, 1);
}

#[test]
fn flow_rate_uses_effective_window_after_start() {
    let mut m = MetricsEngine::new();
    for i in 0..10u64 {
        m.on_trade(&tr(1_000 + i * 100, 100.0, 1.0, true, i, i));
    }
    let s = m.snapshot();
    // 10 trades in ~0.9 s of data: rate must exceed the naive 10 / 10 s.
    assert!(s.flow[1].trades_per_sec > 5.0);
}

#[test]
fn flow_ring_reuse_does_not_leak_old_buckets() {
    let mut m = MetricsEngine::new();
    m.on_trade(&tr(0, 100.0, 1.0, true, 1, 1));
    // Exactly one ring span later maps to the same slot.
    m.on_trade(&tr(60_000, 100.0, 2.0, true, 2, 2));
    let s = m.snapshot();
    assert_eq!(s.flow[2].trade_count, 1);
    close(s.flow[2].buy_qty, 2.0);
    // A late trade older than the ring span is ignored by flow but not fatal.
    m.on_trade(&tr(10, 100.0, 9.0, true, 3, 3));
    assert_eq!(m.snapshot().flow[2].trade_count, 1);
}

#[test]
fn liquidations_split_long_short_and_window() {
    let mut m = MetricsEngine::new();
    m.on_liquidation(1_000, true, 100.0, 2.0); // long liq (sell)
    m.on_liquidation(2_000, false, 100.0, 1.0); // short liq (buy)
    let s = m.snapshot();
    close(s.liq[0].long_notional, 200.0);
    close(s.liq[0].short_notional, 100.0);
    assert_eq!(s.liq[0].count, 2);
    assert_eq!(s.liquidations.len(), 2);
    assert!(s.liquidations[0].is_long_liq);
    // 90 s later: out of 60 s window, in 5 min window.
    m.on_liquidation(92_000, true, 100.0, 1.0);
    let s = m.snapshot();
    close(s.liq[0].long_notional, 100.0);
    close(s.liq[1].long_notional, 300.0);
    close(s.liq[1].short_notional, 100.0);
    // 6 min later all old ones leave the list and window.
    m.on_liquidation(500_000, false, 10.0, 1.0);
    let s = m.snapshot();
    assert_eq!(s.liquidations.len(), 1);
    close(s.liq[1].long_notional, 0.0);
}

#[test]
fn liquidation_recent_list_is_capped() {
    let mut m = MetricsEngine::new();
    for i in 0..(LIQ_RECENT_MAX as u64 + 50) {
        m.on_liquidation(1_000 + i, true, 10.0, 1.0);
    }
    assert_eq!(m.snapshot().liquidations.len(), LIQ_RECENT_MAX);
}

#[test]
fn latency_median_p95_and_no_clamp() {
    let mut m = MetricsEngine::new();
    let b = book(&[(100.0, 1.0)], &[(100.1, 1.0)]);
    assert!(!m.snapshot().latency.valid);
    m.set_clock_offset(50);
    // latency = recv - E - offset: 20 samples of 10..=29 ms, one of -5.
    for i in 0..20u64 {
        let e = 1_000 + i * 100;
        m.on_depth(&b, e, e + 50 + 10 + i, 0.1);
    }
    let l = m.snapshot().latency;
    assert!(l.valid);
    assert_eq!(l.samples, 20);
    close(l.median_ms, 19.5);
    close(l.p95_ms, 28.0);
    close(l.last_ms, 29.0);
    m.on_depth(&b, 5_000, 5_000 + 50 - 5, 0.1);
    close(m.snapshot().latency.last_ms, -5.0);
}

#[test]
fn latency_window_is_bounded() {
    let mut m = MetricsEngine::new();
    m.set_clock_offset(0);
    let b = book(&[(100.0, 1.0)], &[(100.1, 1.0)]);
    for i in 0..500u64 {
        m.on_depth(&b, 1_000 + i, 1_000 + i + 7, 0.1);
    }
    assert_eq!(m.snapshot().latency.samples, LATENCY_SAMPLES as u32);
}

#[test]
fn stale_flag_follows_exchange_estimated_gap() {
    let mut m = MetricsEngine::new();
    m.set_clock_offset(100);
    let b = book(&[(100.0, 1.0)], &[(100.1, 1.0)]);
    m.on_depth(&b, 10_000, 10_100, 0.1);
    m.tick(11_000 + 100);
    assert!(!m.snapshot().latency.stale);
    m.tick(12_100 + 100);
    let l = m.snapshot().latency;
    assert!(l.stale);
    assert_eq!(l.since_last_depth_ms, 2_100);
    m.on_depth(&b, 12_200, 12_300, 0.1);
    assert!(!m.snapshot().latency.stale);
}

#[test]
fn offset_resync_uses_min_rtt_sample() {
    let mut m = MetricsEngine::new();
    // rtt 200: offset = 1100 - 1000 = 100 ; rtt 20: offset = 1010 - 1000 = 10
    m.add_offset_sample(1_000, 1_200, 1_000);
    assert_eq!(m.snapshot().latency.offset_ms, 100);
    m.add_offset_sample(1_000, 1_020, 1_000);
    assert_eq!(m.snapshot().latency.offset_ms, 10);
    m.add_offset_sample(2_000, 2_300, 1_000);
    assert_eq!(m.snapshot().latency.offset_ms, 10);
}

#[test]
fn reset_clears_data_but_keeps_offset() {
    let mut m = MetricsEngine::new();
    m.set_clock_offset(42);
    m.on_trade(&tr(1_000, 100.0, 1.0, true, 1, 1));
    m.reset();
    let s = m.snapshot();
    assert_eq!(s.cvd_qty, 0.0);
    assert_eq!(s.flow[0].trade_count, 0);
    assert_eq!(s.latency.offset_ms, 42);
}

#[test]
fn snapshot_wires_sweeps_end_to_end() {
    let mut m = MetricsEngine::new();
    m.on_depth(&book(&[(100.0, 10.0)], &[(100.1, 5.0)]), 1_000, 1_000, 0.1);
    m.on_trade(&tr(1_010, 100.1, 3.0, true, 1, 3));
    m.on_depth(&book(&[(100.0, 10.0)], &[(100.1, 2.0)]), 1_020, 1_020, 0.1);
    m.on_depth(&book(&[(100.0, 10.0)], &[(100.1, 2.0)]), 1_200, 1_200, 0.1);
    let s = m.snapshot();
    assert_eq!(s.sweeps.len(), 1);
    assert_eq!(s.sweep_agg.count, 1);
    close(s.sweeps[0].pulled_qty, 0.0);
    assert!(s.series_epoch > 0);
}
