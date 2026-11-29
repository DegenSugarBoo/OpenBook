use super::{build_rows, thresholds, TapeRow};

fn t(ts: u64, price: f64, qty: f64, is_buy: bool) -> (u64, f64, f64, bool) {
    (ts, price, qty, is_buy)
}

#[test]
fn groups_same_side_same_timestamp_newest_first() {
    let trades = vec![
        t(1, 100.0, 1.0, true),
        t(2, 100.0, 1.0, true),
        t(2, 101.0, 2.0, true),
        t(2, 99.0, 1.0, false),
        t(3, 100.0, 1.0, true),
    ];
    let rows = build_rows(&trades, true, None, 100);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].ts, 3);
    assert_eq!(rows[1].prints, 1); // the sell at ts 2
    assert!(!rows[1].is_buy);
    let sweep = &rows[2];
    assert_eq!(sweep.prints, 2);
    assert_eq!(sweep.qty, 3.0);
    assert_eq!((sweep.lo, sweep.hi), (100.0, 101.0));
    assert!((sweep.vwap() - 302.0 / 3.0).abs() < 1e-9);
    assert_eq!(rows[3].ts, 1);
}

#[test]
fn ungrouped_keeps_every_print() {
    let trades = vec![t(2, 100.0, 1.0, true), t(2, 101.0, 2.0, true)];
    assert_eq!(build_rows(&trades, false, None, 100).len(), 2);
}

#[test]
fn min_filter_applies_after_grouping() {
    let trades = vec![
        t(5, 100.0, 0.6, true),
        t(5, 100.0, 0.6, true),
        t(6, 100.0, 0.5, true),
    ];
    let rows = build_rows(&trades, true, Some(100.0), 100);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].ts, 5);
    assert_eq!(build_rows(&trades, false, Some(100.0), 100).len(), 0);
}

#[test]
fn cap_is_respected() {
    let trades: Vec<_> = (0..50).map(|i| t(i, 1.0, 1.0, i % 2 == 0)).collect();
    let rows = build_rows(&trades, true, None, 7);
    assert_eq!(rows.len(), 7);
    assert_eq!(rows[0].ts, 49);
    assert!(build_rows(&trades, true, None, 0).is_empty());
    assert!(build_rows(&[], true, None, 10).is_empty());
}

#[test]
fn thresholds_need_a_sample_and_are_ordered() {
    let row = |n: f64| TapeRow {
        ts: 0,
        is_buy: true,
        qty: 1.0,
        notional: n,
        lo: n,
        hi: n,
        prints: 1,
    };
    let few: Vec<_> = (0..5).map(|i| row(i as f64)).collect();
    assert!(thresholds(&few).0.is_infinite());
    let many: Vec<_> = (1..=100).map(|i| row(i as f64)).collect();
    let (big, whale) = thresholds(&many);
    assert!(big < whale);
    assert!((89.0..=91.0).contains(&big));
    assert!((98.0..=100.0).contains(&whale));
}
