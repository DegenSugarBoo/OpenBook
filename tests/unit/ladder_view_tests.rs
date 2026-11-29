use super::{median_qty, size_change, GROUPS};

#[test]
fn size_change_ignores_tiny_moves() {
    assert_eq!(size_change(100.0, 100.2), None);
    assert_eq!(size_change(100.0, 101.0), Some(true));
    assert_eq!(size_change(100.0, 90.0), Some(false));
    assert_eq!(size_change(0.0, 5.0), Some(true));
    assert_eq!(size_change(5.0, 0.0), Some(false));
    assert_eq!(size_change(0.0, 0.0), None);
}

#[test]
fn median_skips_empty_levels() {
    assert_eq!(median_qty([0.0, 1.0, 3.0, 2.0].into_iter()), 2.0);
    assert_eq!(median_qty(std::iter::empty()), 0.0);
}

#[test]
fn groups_are_strictly_increasing() {
    assert!(GROUPS.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(GROUPS[0], 1);
}
