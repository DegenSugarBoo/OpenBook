use super::*;

fn ev(first: u64, last: u64, prev: u64) -> DepthIds {
    DepthIds { first, last, prev }
}

fn upd(first: u64, last: u64, prev: u64) -> WsDepthUpdate {
    WsDepthUpdate {
        event_time: 0,
        first_update_id: first,
        final_update_id: last,
        prev_final_update_id: prev,
        bids: Vec::new(),
        asks: Vec::new(),
    }
}

fn synced(snapshot: u64, bridge: DepthIds) -> DepthSync {
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    s.on_snapshot(snapshot);
    assert_eq!(s.on_ids(bridge), SyncAction::Apply);
    s
}

#[test]
fn buffers_until_snapshot() {
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    assert_eq!(s.on_ids(ev(1, 5, 0)), SyncAction::Buffered);
    assert_eq!(s.on_ids(ev(6, 9, 5)), SyncAction::Buffered);
    assert!(!s.is_live());
    assert_eq!(s.phase(), SyncPhase::AwaitSnapshot);
}

#[test]
fn bridge_event_covers_snapshot_id() {
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    s.on_snapshot(100);
    assert_eq!(s.on_ids(ev(90, 99, 89)), SyncAction::Skip);
    assert_eq!(s.on_ids(ev(95, 105, 94)), SyncAction::Apply);
    assert_eq!(s.last_u(), Some(105));
    assert_eq!(s.on_ids(ev(106, 110, 105)), SyncAction::Apply);
    assert_eq!(s.last_u(), Some(110));
}

#[test]
fn bridge_boundaries_are_inclusive() {
    // U == lastUpdateId
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    s.on_snapshot(100);
    assert_eq!(s.on_ids(ev(100, 104, 99)), SyncAction::Apply);
    // u == lastUpdateId
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    s.on_snapshot(100);
    assert_eq!(s.on_ids(ev(96, 100, 95)), SyncAction::Apply);
    // single-id event exactly at the snapshot
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    s.on_snapshot(100);
    assert_eq!(s.on_ids(ev(100, 100, 99)), SyncAction::Apply);
}

#[test]
fn event_ending_below_snapshot_is_dropped() {
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    s.on_snapshot(100);
    assert_eq!(s.on_ids(ev(90, 99, 89)), SyncAction::Skip);
    assert_eq!(s.on_ids(ev(50, 60, 49)), SyncAction::Skip);
    assert!(!s.is_live());
}

#[test]
fn stale_snapshot_reports_gap() {
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    s.on_snapshot(100);
    // first surviving event starts after the snapshot: events 101..=109 lost
    assert_eq!(s.on_ids(ev(110, 115, 109)), SyncAction::Gap);
    assert!(!s.is_live());
}

#[test]
fn stale_snapshot_recovers_after_new_snapshot() {
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    s.on_snapshot(100);
    assert_eq!(s.on_ids(ev(110, 115, 109)), SyncAction::Gap);
    s.reset();
    assert_eq!(s.on_ids(ev(110, 115, 109)), SyncAction::Buffered);
    s.on_snapshot(112);
    assert_eq!(s.on_ids(ev(110, 115, 109)), SyncAction::Apply);
}

#[test]
fn gap_after_live() {
    let mut s = synced(100, ev(98, 105, 97));
    assert_eq!(s.on_ids(ev(106, 110, 105)), SyncAction::Apply);
    // pu != previous u: an event was lost
    assert_eq!(s.on_ids(ev(115, 120, 114)), SyncAction::Gap);
    // machine does not advance on a gap
    assert_eq!(s.last_u(), Some(110));
}

#[test]
fn duplicate_event_is_skipped() {
    let mut s = synced(100, ev(98, 105, 97));
    assert_eq!(s.on_ids(ev(106, 110, 105)), SyncAction::Apply);
    assert_eq!(s.on_ids(ev(106, 110, 105)), SyncAction::Skip);
    assert_eq!(s.last_u(), Some(110));
    // chain continues normally after the duplicate
    assert_eq!(s.on_ids(ev(111, 112, 110)), SyncAction::Apply);
}

#[test]
fn duplicate_of_bridge_event_is_skipped() {
    let mut s = synced(100, ev(98, 105, 97));
    assert_eq!(s.on_ids(ev(98, 105, 97)), SyncAction::Skip);
}

#[test]
fn out_of_order_older_event_is_skipped() {
    let mut s = synced(100, ev(98, 105, 97));
    assert_eq!(s.on_ids(ev(106, 110, 105)), SyncAction::Apply);
    assert_eq!(s.on_ids(ev(101, 105, 100)), SyncAction::Skip);
    assert_eq!(s.last_u(), Some(110));
}

#[test]
fn out_of_order_newer_event_is_gap() {
    let mut s = synced(100, ev(98, 105, 97));
    // 111..=115 arrives before 106..=110
    assert_eq!(s.on_ids(ev(111, 115, 110)), SyncAction::Gap);
}

#[test]
fn overlapping_event_with_wrong_pu_is_gap() {
    let mut s = synced(100, ev(98, 105, 97));
    // extends past last_u but does not chain from it
    assert_eq!(s.on_ids(ev(104, 108, 103)), SyncAction::Gap);
}

#[test]
fn new_snapshot_while_live_restarts_bridging() {
    let mut s = synced(100, ev(98, 105, 97));
    s.on_snapshot(300);
    assert!(!s.is_live());
    assert_eq!(s.on_ids(ev(106, 110, 105)), SyncAction::Skip);
    assert_eq!(s.on_ids(ev(299, 305, 298)), SyncAction::Apply);
}

#[test]
fn replaying_a_buffer_after_snapshot() {
    let buffered = [
        ev(80, 89, 79),
        ev(90, 99, 89),
        ev(100, 108, 99),
        ev(109, 112, 108),
        ev(113, 120, 112),
    ];
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    for e in buffered {
        assert_eq!(s.on_ids(e), SyncAction::Buffered);
    }
    s.on_snapshot(105);
    let actions: Vec<_> = buffered.iter().map(|e| s.on_ids(*e)).collect();
    assert_eq!(
        actions,
        vec![
            SyncAction::Skip,
            SyncAction::Skip,
            SyncAction::Apply,
            SyncAction::Apply,
            SyncAction::Apply
        ]
    );
    assert_eq!(s.last_u(), Some(120));
}

#[test]
fn works_through_ws_depth_update() {
    let mut s = DepthSync::with_rule(SeqRule::PrevId);
    s.on_snapshot(10);
    assert_eq!(s.on_event(&upd(8, 12, 7)), SyncAction::Apply);
    assert_eq!(s.on_event(&upd(13, 14, 12)), SyncAction::Apply);
    assert_eq!(s.on_event(&upd(20, 21, 19)), SyncAction::Gap);
}

fn ids(first: u64, last: u64) -> DepthIds {
    DepthIds {
        first,
        last,
        prev: 0,
    }
}

#[test]
fn spot_rule_bridges_and_chains_contiguously() {
    let mut s = DepthSync::with_rule(SeqRule::Contiguous);
    s.on_snapshot(100);
    assert_eq!(s.on_ids(ids(95, 100)), SyncAction::Skip, "u <= id is stale");
    assert_eq!(
        s.on_ids(ids(101, 105)),
        SyncAction::Apply,
        "U == id + 1 bridges"
    );
    assert_eq!(s.on_ids(ids(106, 110)), SyncAction::Apply);
    assert_eq!(s.on_ids(ids(108, 110)), SyncAction::Skip);
    assert_eq!(s.on_ids(ids(112, 115)), SyncAction::Gap);
}

#[test]
fn spot_rule_rejects_too_new_first_event() {
    let mut s = DepthSync::with_rule(SeqRule::Contiguous);
    s.on_snapshot(100);
    assert_eq!(s.on_ids(ids(102, 105)), SyncAction::Gap);
}
