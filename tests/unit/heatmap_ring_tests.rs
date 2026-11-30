use super::{nice_bucket, ramp, HeatRing, HEATMAP_BG, LUT_N};
use crate::models::DepthSlice;
use std::sync::Arc;

fn slice(ts: u64, mid: f64, qty: f64) -> Arc<DepthSlice> {
    // 50 bids below mid, 50 asks above, 0.1 tick.
    let mut levels = Vec::new();
    for i in (1..=50).rev() {
        levels.push((mid - i as f64 * 0.1, qty));
    }
    for i in 1..=50 {
        levels.push((mid + i as f64 * 0.1, qty));
    }
    Arc::new(DepthSlice::from_levels(ts, &levels, 50))
}

#[test]
fn nice_bucket_snaps_to_1_2_5_tick_multiples() {
    assert_eq!(nice_bucket(0.05, 0.1), 0.1);
    assert!((nice_bucket(0.15, 0.1) - 0.2).abs() < 1e-12);
    assert!((nice_bucket(0.3, 0.1) - 0.5).abs() < 1e-12);
    assert!((nice_bucket(0.7, 0.1) - 1.0).abs() < 1e-12);
    assert!((nice_bucket(13.0, 0.1) - 20.0).abs() < 1e-9);
    assert_eq!(nice_bucket(f64::NAN, 0.1), 0.1);
}

#[test]
fn rows_are_centered_on_bucket_prices() {
    let mut ring = HeatRing::new(16, 64);
    ring.sync(&[slice(1_000, 100.0, 1.0)], 99.0, 101.0, 0.1, 0.0);
    let b = ring.bucket();
    assert!(b >= 0.1);
    let row = ring.row_of(100.0).unwrap();
    assert!((ring.row_price(row) - 100.0).abs() < b * 0.5 + 1e-9);
    // Prices a hair off a bucket center land in the same row.
    assert_eq!(ring.row_of(ring.row_price(row) + b * 0.49), Some(row));
    assert_eq!(ring.row_of(ring.row_price(row) - b * 0.49), Some(row));
}

#[test]
fn only_new_columns_are_ingested_without_regrid() {
    let mut ring = HeatRing::new(16, 512);
    let mut slices = vec![slice(1_000, 100.0, 1.0), slice(1_250, 100.0, 1.0)];
    ring.sync(&slices, 99.0, 101.0, 0.1, 0.0);
    assert_eq!(ring.regrid_count(), 1);
    assert_eq!(ring.column_count(), 2);

    slices.push(slice(1_500, 100.0, 1.0));
    ring.sync(&slices, 99.0, 101.0, 0.1, 0.0);
    ring.sync(&slices, 99.2, 100.8, 0.1, 0.0); // small zoom: no regrid
    assert_eq!(ring.regrid_count(), 1);
    assert_eq!(ring.column_count(), 3);
}

#[test]
fn large_zoom_or_pan_out_of_grid_regrids() {
    let mut ring = HeatRing::new(16, 512);
    let slices = vec![slice(1_000, 100.0, 1.0)];
    ring.sync(&slices, 99.0, 101.0, 0.1, 0.0);
    ring.sync(&slices, 50.0, 150.0, 0.1, 0.0); // 50× zoom out: grid too fine
    assert_eq!(ring.regrid_count(), 2);
    ring.sync(&slices, 500.0, 520.0, 0.1, 0.0); // pan far away
    assert_eq!(ring.regrid_count(), 3);
}

#[test]
fn evicted_history_columns_are_dropped() {
    let mut ring = HeatRing::new(16, 512);
    let all: Vec<_> = (0..5).map(|i| slice(1_000 + i * 250, 100.0, 1.0)).collect();
    ring.sync(&all, 99.0, 101.0, 0.1, 0.0);
    assert_eq!(ring.column_count(), 5);
    ring.sync(&all[2..], 99.0, 101.0, 0.1, 0.0);
    assert_eq!(ring.column_count(), 3);
}

#[test]
fn ring_overwrites_oldest_when_full() {
    let mut ring = HeatRing::new(4, 512);
    let all: Vec<_> = (0..10)
        .map(|i| slice(1_000 + i * 250, 100.0, 1.0))
        .collect();
    ring.sync(&all[..1], 99.0, 101.0, 0.1, 0.0);
    ring.sync(&all, 99.0, 101.0, 0.1, 0.0);
    assert_eq!(ring.column_count(), 4);
    // The newest column is the one in effect at the latest time.
    assert!(ring.sample(3_250.0, 100.1).is_some());
}

#[test]
fn sample_reports_side_and_min_qty_filters() {
    let mut ring = HeatRing::new(16, 512);
    let slices = vec![slice(1_000, 100.0, 2.0)];
    ring.sync(&slices, 99.0, 101.0, 0.1, 0.0);
    let (_, q, is_bid) = ring.sample(1_100.0, 99.9).unwrap();
    assert!(q >= 2.0 && is_bid);
    let (_, _, is_bid) = ring.sample(1_100.0, 100.1).unwrap();
    assert!(!is_bid);
    assert!(ring.sample(500.0, 99.9).is_none(), "before first column");

    ring.sync(&slices, 99.0, 101.0, 0.1, 5.0);
    assert!(ring.sample(1_100.0, 99.9).is_none(), "filtered by min qty");
}

#[test]
fn upload_and_paint_run_headless() {
    let ctx = eframe::egui::Context::default();
    let mut ring = HeatRing::new(16, 128);
    let mut slices = vec![slice(1_000, 100.0, 1.0)];
    ring.sync(&slices, 99.0, 101.0, 0.1, 0.0);
    let mut out = ctx.run_pass(Default::default(), |ctx| {
        ring.upload(ctx);
        slices.push(slice(1_250, 100.0, 1.0));
        ring.sync(&slices, 99.0, 101.0, 0.1, 0.0);
        ring.upload(ctx);
        let painter = ctx.layer_painter(eframe::egui::LayerId::background());
        let rect =
            eframe::egui::Rect::from_min_size(Default::default(), eframe::egui::vec2(200.0, 100.0));
        ring.paint(&painter, rect, 900.0, 1_600.0, 1_600.0, 99.0, 101.0);
    });
    // No renderer here to apply the texture uploads; epaint asserts on drop.
    out.textures_delta.clear();
}

#[test]
fn bucket_is_never_finer_than_a_pixel() {
    // 2 price units over 200 px: one row must span at least 0.01 units.
    let mut ring = HeatRing::new(16, 2048);
    ring.set_view_height(200.0);
    ring.sync(&[slice(1_000, 100.0, 1.0)], 99.0, 101.0, 0.001, 0.0);
    assert!(ring.bucket() >= 2.0 / 200.0 - 1e-12, "{}", ring.bucket());
    // Without the hint the grid is finer (about span * COVER / rows).
    let mut free = HeatRing::new(16, 2048);
    free.sync(&[slice(1_000, 100.0, 1.0)], 99.0, 101.0, 0.001, 0.0);
    assert!(free.bucket() < ring.bucket());
}

#[test]
fn ramp_is_monotonic_in_luminance_and_clears_the_background() {
    let lum = |c: eframe::egui::Color32| {
        0.2126 * c.r() as f32 + 0.7152 * c.g() as f32 + 0.0722 * c.b() as f32
    };
    let mut prev = lum(HEATMAP_BG);
    for i in 0..LUT_N {
        let l = lum(ramp(i as f32 / (LUT_N - 1) as f32));
        assert!(l > prev - 0.5, "luminance dips at {i}: {l} < {prev}");
        prev = l;
    }
    // Thinnest visible liquidity is distinguishable from empty cells.
    assert!(lum(ramp(0.0)) > lum(HEATMAP_BG) + 4.0);
}

#[test]
fn bid_and_ask_cells_share_one_ramp() {
    let ring = HeatRing::new(4, 4);
    assert_eq!(ring.ramp_color(0.7), ring.ramp_color(0.7));
    assert_eq!(ring.color(3.0, 1.0), ring.color(-3.0, 1.0));
}

#[test]
fn color_scale_follows_the_visible_window() {
    let mut slices = Vec::new();
    for c in 0..20u64 {
        slices.push(slice(1_000 + c * 250, 100.0, 100.0));
    }
    for c in 20..40u64 {
        slices.push(slice(1_000 + c * 250, 100.0, 1.0));
    }
    let mut all = HeatRing::new(64, 512);
    all.sync(&slices, 99.0, 101.0, 0.1, 0.0);
    assert!(all.scale().1 > 50.0, "{:?}", all.scale());

    let mut recent = HeatRing::new(64, 512);
    recent.set_visible_time(1_000.0 + 25.0 * 250.0, 1_000.0 + 40.0 * 250.0);
    recent.sync(&slices, 99.0, 101.0, 0.1, 0.0);
    assert!(recent.scale().1 < 2.0, "{:?}", recent.scale());
}

#[test]
fn color_scale_drifts_instead_of_jumping() {
    let mut ring = HeatRing::new(256, 512);
    let mut slices: Vec<_> = (0..4u64)
        .map(|c| slice(1_000 + c * 250, 100.0, 1.0))
        .collect();
    ring.sync(&slices, 99.0, 101.0, 0.1, 0.0);
    let start = ring.scale().1;
    // A 100x bigger book arrives: the ceiling must not follow in one step.
    for c in 4..4 + 16u64 {
        slices.push(slice(1_000 + c * 250, 100.0, 100.0));
        ring.sync(&slices, 99.0, 101.0, 0.1, 0.0);
    }
    let first = ring.scale().1;
    assert!(
        first > start && first < 100.0 * start * 0.5,
        "{start} -> {first}"
    );
    for c in 20..20 + 160u64 {
        slices.push(slice(1_000 + c * 250, 100.0, 100.0));
        ring.sync(&slices, 99.0, 101.0, 0.1, 0.0);
    }
    assert!(ring.scale().1 > 50.0, "{:?}", ring.scale());
}
