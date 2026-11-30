use super::{
    compact_notional, compact_qty, format_time, nice_price_step, nice_time_step, wheel_zoom_factor,
    HeatmapView, View,
};

#[test]
fn wheel_zoom_is_proportional_and_symmetric() {
    let a = wheel_zoom_factor(10.0);
    let b = wheel_zoom_factor(-10.0);
    assert!(a < 1.0 && b > 1.0);
    assert!((a * b - 1.0).abs() < 1e-12);
    // Ten small deltas equal one big one.
    let small: f64 = (0..10).map(|_| wheel_zoom_factor(5.0)).product();
    assert!((small - wheel_zoom_factor(50.0)).abs() < 1e-12);
    assert_eq!(wheel_zoom_factor(10_000.0), 0.5);
}

#[test]
fn price_steps_are_tick_multiples_on_a_1_2_25_5_ladder() {
    assert_eq!(nice_price_step(0.05, 0.1), 0.1);
    assert!((nice_price_step(0.21, 0.1) - 0.25).abs() < 1e-12);
    assert!((nice_price_step(3.3, 0.1) - 5.0).abs() < 1e-9);
    assert!((nice_price_step(7.0, 0.1) - 10.0).abs() < 1e-9);
    assert!((nice_price_step(0.0003, 0.0001) - 0.0005).abs() < 1e-12);
}

#[test]
fn time_steps_snap_up_and_saturate() {
    assert_eq!(nice_time_step(80.0), 100.0);
    assert_eq!(nice_time_step(1_200.0), 2_000.0);
    assert_eq!(nice_time_step(14_000.0), 15_000.0);
    assert_eq!(nice_time_step(1e9), 600_000.0);
}

#[test]
fn time_format_adds_millis_only_for_sub_second_steps() {
    // 01:02:03.456 UTC
    let t = ((3600 + 2 * 60 + 3) * 1000 + 456) as f64;
    assert_eq!(format_time(t, 5_000.0), "01:02:03");
    assert_eq!(format_time(t, 250.0), "01:02:03.456");
}

#[test]
fn compact_formats() {
    assert_eq!(compact_notional(950.0), "$950");
    assert_eq!(compact_notional(12_345.0), "$12.3K");
    assert_eq!(compact_notional(2_500_000.0), "$2.50M");
    assert_eq!(compact_qty(0.1234), "0.123");
    assert_eq!(compact_qty(1_500.0), "1.50K");
}

#[test]
fn eased_price_zoom_keeps_cursor_anchor_fixed() {
    let mut v = HeatmapView::new();
    v.follow_price = false;
    v.shown = View {
        center: 100.0,
        range: 10.0,
        offset_ms: 0.0,
        window_ms: 60_000.0,
    };
    v.target = v.shown;
    let f = 0.2_f64; // cursor 20% down from the top
    let price_at = |view: &View| view.center + view.range * (0.5 - f);
    let anchor = price_at(&v.shown);
    // Zoom in around the anchor, then step the easing several times.
    let factor = wheel_zoom_factor(120.0);
    let new_range = v.target.range * factor;
    v.target.center = anchor - new_range * (0.5 - f);
    v.target.range = new_range;
    let k = 0.3;
    for _ in 0..8 {
        v.shown.center += (v.target.center - v.shown.center) * k;
        v.shown.range += (v.target.range - v.shown.range) * k;
        assert!((price_at(&v.shown) - anchor).abs() < 1e-9);
    }
}

#[test]
fn bubble_outline_cell_keeps_stroke_near_one_point() {
    use super::ring_cell;
    // Small bubbles get the thickest ring, big ones the thinnest.
    assert_eq!(ring_cell(4.0), 1);
    assert_eq!(ring_cell(26.0), 4);
    assert!(ring_cell(8.0) <= ring_cell(14.0));
}
