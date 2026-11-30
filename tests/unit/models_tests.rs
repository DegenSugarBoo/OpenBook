use super::{
    DepthColumnHistory, DepthSlice, LiveTicker, MarketImpact, OrderBook, Trade, TradeHistory,
    HISTORY_MAX_AGE_MS,
};
use ordered_float::OrderedFloat;

fn assert_close(left: f64, right: f64, tol: f64) {
    assert!(
        (left - right).abs() <= tol,
        "left={left}, right={right}, tol={tol}"
    );
}

#[test]
fn estimate_market_impact_buy_with_partial_last_level() {
    let mut book = OrderBook::new();
    book.asks.insert(OrderedFloat(100.0), 1.0);
    book.asks.insert(OrderedFloat(101.0), 2.0);

    let impact = book.estimate_market_impact(150.0, true, 100.0);

    assert!(impact.fully_filled);
    assert_eq!(impact.levels_consumed, 2);
    assert_close(impact.total_notional, 150.0, 1e-9);
    assert_close(impact.total_qty_filled, 1.495049504950495, 1e-12);
    assert_close(impact.avg_fill_price, 100.33112582781457, 1e-10);
    assert_close(impact.worst_fill_price, 101.0, 1e-9);
    assert_close(impact.slippage_bps, 33.11258278145695, 1e-9);
}

#[test]
fn estimate_market_impact_sell_partial_when_book_is_thin() {
    let mut book = OrderBook::new();
    book.bids.insert(OrderedFloat(99.0), 1.0);
    book.bids.insert(OrderedFloat(98.0), 1.0);

    let impact = book.estimate_market_impact(300.0, false, 100.0);

    assert!(!impact.fully_filled);
    assert_eq!(impact.levels_consumed, 2);
    assert_close(impact.total_notional, 197.0, 1e-9);
    assert_close(impact.total_qty_filled, 2.0, 1e-9);
    assert_close(impact.avg_fill_price, 98.5, 1e-9);
    assert_close(impact.worst_fill_price, 98.0, 1e-9);
    assert_close(impact.slippage_pct, 1.5, 1e-9);
}

#[test]
fn estimate_market_impact_zero_notional_returns_default() {
    let book = OrderBook::new();
    let impact = book.estimate_market_impact(0.0, true, 100.0);
    assert_eq!(
        impact,
        MarketImpact {
            avg_fill_price: 0.0,
            worst_fill_price: 0.0,
            slippage_bps: 0.0,
            slippage_pct: 0.0,
            levels_consumed: 0,
            total_qty_filled: 0.0,
            total_notional: 0.0,
            fully_filled: false,
        }
    );
}

#[test]
fn rolling_tps_returns_zero_for_empty_history() {
    let history = TradeHistory::new(300_000);
    assert_eq!(history.rolling_tps(100_000, 10_000), 0.0);
}

#[test]
fn rolling_tps_returns_zero_when_all_trades_are_older_than_window() {
    let mut history = TradeHistory::new(300_000);
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 89_000,
        received_at_ms: 89_000,
        price: 100.0,
        quantity: 1.0,
        is_buy: true,
    });
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 89_500,
        received_at_ms: 89_500,
        price: 100.0,
        quantity: 1.0,
        is_buy: false,
    });

    assert_eq!(history.rolling_tps(100_000, 10_000), 0.0);
}

#[test]
fn rolling_tps_counts_only_trades_inside_window() {
    let mut history = TradeHistory::new(300_000);
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 89_999,
        received_at_ms: 89_999,
        price: 100.0,
        quantity: 1.0,
        is_buy: true,
    });
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 90_000,
        received_at_ms: 90_000,
        price: 101.0,
        quantity: 2.0,
        is_buy: false,
    });
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 95_000,
        received_at_ms: 95_000,
        price: 102.0,
        quantity: 1.0,
        is_buy: true,
    });
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 99_500,
        received_at_ms: 99_500,
        price: 103.0,
        quantity: 3.0,
        is_buy: false,
    });

    let tps = history.rolling_tps(100_000, 10_000);
    assert_close(tps, 0.3, 1e-12);
}

#[test]
fn rolling_tps_includes_trade_at_exact_cutoff() {
    let mut history = TradeHistory::new(300_000);
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 90_000,
        received_at_ms: 90_000,
        price: 100.0,
        quantity: 1.0,
        is_buy: true,
    });

    let tps = history.rolling_tps(100_000, 10_000);
    assert_close(tps, 0.1, 1e-12);
}

#[test]
fn rolling_tps_handles_dense_burst_with_decimal_result() {
    let mut history = TradeHistory::new(300_000);
    for i in 0..37_u64 {
        history.trades.push_back(Trade {
            first_id: 0,
            last_id: 0,
            timestamp_ms: 90_000 + i,
            received_at_ms: 90_000 + i,
            price: 100.0,
            quantity: 1.0,
            is_buy: i % 2 == 0,
        });
    }

    let tps = history.rolling_tps(100_000, 10_000);
    assert_close(tps, 3.7, 1e-12);
}

fn book_with(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> OrderBook {
    let mut book = OrderBook::new();
    for &(p, q) in bids {
        book.bids.insert(OrderedFloat(p), q);
    }
    for &(p, q) in asks {
        book.asks.insert(OrderedFloat(p), q);
    }
    book
}

#[test]
fn depth_column_history_gates_on_interval() {
    let book = book_with(&[(100.0, 1.0)], &[(101.0, 1.0)]);
    let mut history = DepthColumnHistory::new();
    history.reset_from_book(&book, 1_000);

    assert!(!history.on_book_update(1_100, &book));
    assert!(!history.on_book_update(1_249, &book));
    assert_eq!(history.columns.len(), 1);

    assert!(history.on_book_update(1_250, &book));
    assert_eq!(history.columns.len(), 2);
    // Interval is measured from the last column, not the first.
    assert!(!history.on_book_update(1_400, &book));
    assert!(history.on_book_update(1_500, &book));
    assert_eq!(history.columns.len(), 3);
    assert_eq!(history.time_range(), Some((1_000, 1_500)));
}

#[test]
fn depth_column_history_first_update_on_empty_adds_column() {
    let book = book_with(&[(100.0, 1.0)], &[]);
    let mut history = DepthColumnHistory::new();
    assert!(history.time_range().is_none());
    assert!(history.on_book_update(5_000, &book));
    assert_eq!(history.columns.len(), 1);
}

#[test]
fn depth_column_history_prunes_by_age_keeping_newest() {
    let book = book_with(&[(100.0, 1.0)], &[(101.0, 1.0)]);
    let mut history = DepthColumnHistory::new();
    history.reset_from_book(&book, 100_000);
    assert!(history.on_book_update(200_000, &book));
    assert!(history.on_book_update(350_000, &book));

    // cutoff at 350_000 - 180_000 = 170_000: the 100_000 column is dropped.
    let times: Vec<u64> = history.columns.iter().map(|c| c.timestamp_ms).collect();
    assert_eq!(times, vec![200_000, 350_000]);

    // Pruning past everything still keeps the newest column.
    assert!(history.prune_before(10_000_000));
    assert_eq!(history.columns.len(), 1);
    assert_eq!(history.columns[0].timestamp_ms, 350_000);
    assert!(!history.prune_before(10_000_000));
}

#[test]
fn depth_column_history_reset_clears_old_columns() {
    let book = book_with(&[(100.0, 1.0)], &[]);
    let mut history = DepthColumnHistory::new();
    history.reset_from_book(&book, 1_000);
    history.on_book_update(2_000, &book);
    history.on_book_update(3_000, &book);
    assert_eq!(history.columns.len(), 3);

    let new_book = book_with(&[(200.0, 5.0)], &[]);
    history.reset_from_book(&new_book, 10_000);

    assert_eq!(history.columns.len(), 1);
    assert_eq!(history.columns[0].timestamp_ms, 10_000);
    let levels: Vec<_> = history.columns[0].iter_levels().collect();
    assert_eq!(levels, vec![(200.0, 5.0, true)]);
}

#[test]
fn depth_column_captures_book_at_that_moment() {
    let mut book = book_with(&[(100.0, 5.0)], &[(101.0, 3.0)]);
    let mut history = DepthColumnHistory::new();
    history.reset_from_book(&book, 1_000);

    book.bids.insert(OrderedFloat(100.0), 10.0);
    book.asks.insert(OrderedFloat(102.0), 4.0);
    assert!(history.on_book_update(1_500, &book));

    let first: Vec<_> = history.columns[0].iter_levels().collect();
    assert_eq!(first, vec![(100.0, 5.0, true), (101.0, 3.0, false)]);

    let second: Vec<_> = history.columns[1].iter_levels().collect();
    assert_eq!(
        second,
        vec![
            (100.0, 10.0, true),
            (101.0, 3.0, false),
            (102.0, 4.0, false)
        ]
    );
    assert_eq!(history.columns[1].bids_len, 1);
}

#[test]
fn levels_in_range_returns_exact_levels_on_both_sides() {
    let slice = DepthSlice::from_levels(
        1_000,
        &[
            (98.0, 1.0),
            (99.0, 2.0),
            (100.0, 3.0),
            (101.0, 4.0),
            (102.0, 5.0),
            (103.0, 6.0),
        ],
        3,
    );
    assert_eq!(slice.len(), 6);
    assert!(!slice.is_empty());

    let got: Vec<_> = slice.levels_in_range(99.0, 102.0).collect();
    assert_eq!(
        got,
        vec![
            (99.0, 2.0, true),
            (100.0, 3.0, true),
            (101.0, 4.0, false),
            (102.0, 5.0, false),
        ]
    );

    // Only bids / only asks.
    let bids_only: Vec<_> = slice.levels_in_range(97.0, 100.4).collect();
    assert_eq!(
        bids_only,
        vec![(98.0, 1.0, true), (99.0, 2.0, true), (100.0, 3.0, true)]
    );
    let asks_only: Vec<_> = slice.levels_in_range(100.6, 110.0).collect();
    assert!(asks_only.iter().all(|l| !l.2));
    assert_eq!(asks_only.len(), 3);

    // Empty ranges.
    assert_eq!(slice.levels_in_range(200.0, 300.0).count(), 0);
    assert_eq!(slice.levels_in_range(0.0, 50.0).count(), 0);
    assert_eq!(slice.levels_in_range(100.2, 100.8).count(), 0);
    assert_eq!(slice.levels_in_range(102.0, 99.0).count(), 0);

    // Covers everything.
    let all: Vec<_> = slice.levels_in_range(f64::MIN, f64::MAX).collect();
    let expected: Vec<_> = slice.iter_levels().collect();
    assert_eq!(all, expected);
    assert_eq!(all.iter().filter(|l| l.2).count(), 3);
}

#[test]
fn levels_in_range_on_empty_slice_is_empty() {
    let slice = DepthSlice::from_levels(1, &[], 0);
    assert!(slice.is_empty());
    assert_eq!(slice.levels_in_range(0.0, 1e9).count(), 0);
    assert_eq!(slice.iter_levels().count(), 0);
}

#[test]
fn depth_slice_f32_roundtrip_within_one_tick_for_btc_price() {
    let tick = 0.1;
    let bids: Vec<(f64, f64)> = (0..50)
        .map(|i| (97_123.4 - (49 - i) as f64 * tick, 1.5 + i as f64))
        .collect();
    let asks: Vec<(f64, f64)> = (0..50)
        .map(|i| (97_123.5 + i as f64 * tick, 2.5 + i as f64))
        .collect();
    let mut levels = bids.clone();
    levels.extend(asks.iter().cloned());
    let slice = DepthSlice::from_levels(1, &levels, bids.len());

    for ((p, q, _), (ep, eq)) in slice.iter_levels().zip(levels.iter()) {
        assert!((p - ep).abs() < tick, "price {p} vs {ep}");
        assert_close(q, *eq, eq.abs() * 1e-6);
    }
}

#[test]
fn depth_slice_f32_roundtrip_for_tiny_price() {
    let tick = 0.00000001;
    let levels = [
        (0.00001230, 100.0),
        (0.00001234, 250.0),
        (0.00001240, 75.0),
        (0.00001250, 10.0),
    ];
    let slice = DepthSlice::from_levels(1, &levels, 2);
    for ((p, _, _), (ep, _)) in slice.iter_levels().zip(levels.iter()) {
        assert!((p - ep).abs() < tick, "price {p} vs {ep}");
    }
    // Range queries still discriminate at this scale.
    let got: Vec<_> = slice.levels_in_range(0.00001233, 0.00001241).collect();
    assert_eq!(got.len(), 2);
    assert!(got[0].2 && !got[1].2);
}

#[test]
fn depth_column_history_memory_is_bounded() {
    let mut book = OrderBook::new();
    for i in 0..500 {
        book.bids.insert(OrderedFloat(100.0 - i as f64 * 0.1), 10.0);
        book.asks.insert(OrderedFloat(100.1 + i as f64 * 0.1), 10.0);
    }
    assert_eq!(book.bids.len() + book.asks.len(), 1000);

    let mut history = DepthColumnHistory::new();
    history.reset_from_book(&book, 0);
    let max_cols = (history.max_age_ms / history.interval_ms + 1) as usize;
    for i in 1..10_000u64 {
        history.on_book_update(i * 250, &book);
        assert!(history.columns.len() <= max_cols);
    }
    assert!(history.columns.len() <= max_cols);
    assert!(history.columns.len() > 1);
    assert!(history.approx_bytes() <= max_cols * (1000 * 8 + 128));
}

#[test]
fn trade_history_prunes_without_new_trades() {
    let mut history = TradeHistory::new(HISTORY_MAX_AGE_MS);
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 1_000,
        received_at_ms: 1_000,
        price: 100.0,
        quantity: 1.0,
        is_buy: true,
    });
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 2_000,
        received_at_ms: 2_000,
        price: 101.0,
        quantity: 1.0,
        is_buy: false,
    });
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 310_000,
        received_at_ms: 310_000,
        price: 102.0,
        quantity: 1.0,
        is_buy: true,
    });

    let removed = history.prune_now(400_000);

    assert_eq!(removed, 2);
    assert_eq!(history.trades.len(), 1);
    assert_eq!(
        history.trades.front().map(|trade| trade.received_at_ms),
        Some(310_000)
    );
}

#[test]
fn trade_history_uses_received_at_for_retention() {
    let mut history = TradeHistory::new(HISTORY_MAX_AGE_MS);
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 399_000,  // recent exchange timestamp
        received_at_ms: 90_000, // stale local timestamp
        price: 101.0,
        quantity: 1.0,
        is_buy: false,
    });
    history.trades.push_back(Trade {
        first_id: 0,
        last_id: 0,
        timestamp_ms: 1_000,     // old exchange timestamp
        received_at_ms: 350_000, // recent local timestamp
        price: 100.0,
        quantity: 1.0,
        is_buy: true,
    });

    let removed = history.prune_now(400_000);

    assert_eq!(removed, 1);
    assert_eq!(history.trades.len(), 1);
    assert_eq!(
        history.trades.front().map(|trade| trade.timestamp_ms),
        Some(1_000)
    );
    assert_eq!(
        history.trades.front().map(|trade| trade.received_at_ms),
        Some(350_000)
    );
}

#[test]
fn ticker_lookbacks_use_recorded_history() {
    let mut t = LiveTicker::default();
    let t0 = 1_000_000_000;
    // One sample a second for two hours: price +1 every minute, volume +60/min.
    for i in 0..=7200u64 {
        let ts = t0 + i * 1000;
        t.update(ts, 100.0 + (i / 60) as f64, 100.0, 1_000_000.0 + i as f64);
    }
    // ~110 minute samples + ~26 five-minute samples, never one per update.
    assert!(t.history.len() < 120, "history len {}", t.history.len());
    let (chg, cover) = t.change_over(3_600_000);
    assert!((cover - 1.0).abs() < 0.02, "cover {cover}");
    // 220 now against 160 an hour ago.
    assert!(
        (chg - (220.0 / 160.0 - 1.0) * 100.0).abs() < 1.5,
        "chg {chg}"
    );
    // Only two hours recorded: a 4 h window is about half covered.
    let (_, cover4) = t.change_over(4 * 3_600_000);
    assert!((0.45..0.55).contains(&cover4), "cover4 {cover4}");
    // 24 h comes straight from the exchange fields.
    assert_eq!(t.change_over(86_400_000).1, 1.0);
    let (v, _) = t.volume_over(3_600_000);
    assert!(v > 3_600.0, "1h volume estimate {v}");
}
