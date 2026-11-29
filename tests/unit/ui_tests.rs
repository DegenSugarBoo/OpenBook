use super::{aggregate_ladder, format_hms_millis};
use crate::models::SharedState;
use ordered_float::OrderedFloat;
use std::sync::Arc;

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() <= 1e-9,
        "expected {expected}, got {actual}"
    );
}

#[test]
fn ladder_bids_round_down_and_asks_round_up() {
    let bids = aggregate_ladder(
        &[(60000.5, 1.0), (60000.0, 2.0), (59999.9, 4.0)],
        1.0,
        0.1,
        false,
        10,
    );
    assert_eq!(bids.len(), 2);
    assert_close(bids[0].0, 60000.0);
    assert_close(bids[0].1, 3.0);
    assert_close(bids[1].0, 59999.0);
    let asks = aggregate_ladder(
        &[(60000.6, 1.0), (60001.0, 2.0), (60001.1, 4.0)],
        1.0,
        0.1,
        true,
        10,
    );
    assert_eq!(asks.len(), 2);
    assert_close(asks[0].0, 60001.0);
    assert_close(asks[0].1, 3.0);
    assert_close(asks[1].0, 60002.0);
    // Never crossed: best ask bucket is above best bid bucket.
    assert!(asks[0].0 > bids[0].0);
}

#[test]
fn ladder_bucketing_is_float_safe() {
    // 0.3 / 0.1 = 2.9999999999999996 in floats; integer ticks keep it in bucket 0.3.
    let bids = aggregate_ladder(&[(0.3, 1.0)], 0.1, 0.1, false, 10);
    assert_close(bids[0].0, 0.3);
    let asks = aggregate_ladder(&[(0.3, 1.0)], 0.1, 0.1, true, 10);
    assert_close(asks[0].0, 0.3);
    // Bucket smaller than tick degrades to one bucket per tick.
    let asks = aggregate_ladder(&[(10.1, 1.0), (10.2, 1.0)], 0.01, 0.1, true, 10);
    assert_eq!(asks.len(), 2);
    // Row cap keeps the best rows.
    let asks = aggregate_ladder(&[(1.0, 1.0), (2.0, 1.0), (3.0, 1.0)], 1.0, 1.0, true, 2);
    assert_eq!(asks.len(), 2);
    assert_close(asks[0].0, 1.0);
}

#[test]
fn format_hms_millis_formats_known_timestamps() {
    assert_eq!(format_hms_millis(0), "00:00:00.000");
    assert_eq!(format_hms_millis(3_723_004), "01:02:03.004");
}

#[test]
fn format_hms_millis_handles_boundaries() {
    assert_eq!(format_hms_millis(59_999), "00:00:59.999");
    assert_eq!(format_hms_millis(60_000), "00:01:00.000");
    assert_eq!(format_hms_millis(3_599_999), "00:59:59.999");
    assert_eq!(format_hms_millis(3_600_000), "01:00:00.000");
    assert_eq!(format_hms_millis(86_400_001), "00:00:00.001");
}

#[test]
fn clone_snapshot_reuses_depth_slices_until_epoch_changes() {
    let mut state = SharedState::new();
    state.order_book.bids.insert(OrderedFloat(100.0), 5.0);
    state.order_book.asks.insert(OrderedFloat(101.0), 3.0);
    state
        .depth_history
        .reset_from_book(&state.order_book, 1_000);
    state.depth_history_epoch = 1;

    let snapshot_1 = state.clone_snapshot(1_000.0);
    let snapshot_2 = state.clone_snapshot(1_000.0);

    assert!(Arc::ptr_eq(
        &snapshot_1.depth_slices,
        &snapshot_2.depth_slices
    ));

    state.order_book.bids.insert(OrderedFloat(100.0), 7.0);
    assert!(state.depth_history.on_book_update(1_500, &state.order_book));
    state.depth_history_epoch = 2;

    let snapshot_3 = state.clone_snapshot(1_000.0);
    assert!(!Arc::ptr_eq(
        &snapshot_2.depth_slices,
        &snapshot_3.depth_slices
    ));
}

#[test]
fn ladder_sorted_fast_path_matches_unsorted_fallback() {
    // Best-first bids (descending) and a shuffled copy must aggregate the same.
    let sorted: Vec<(f64, f64)> = (0..400)
        .map(|i| (1000.0 - i as f64 * 0.1, 1.0 + i as f64))
        .collect();
    let mut shuffled = sorted.clone();
    shuffled.reverse();
    shuffled.swap(3, 250);
    for bucket in [0.1, 0.5, 1.0, 2.5] {
        let a = aggregate_ladder(&sorted, bucket, 0.1, false, 12);
        let b = aggregate_ladder(&shuffled, bucket, 0.1, false, 12);
        assert_eq!(a.len(), 12);
        for (x, y) in a.iter().zip(&b) {
            assert_close(x.0, y.0);
            assert_close(x.1, y.1);
        }
    }
}
