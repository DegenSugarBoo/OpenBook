use super::*;

fn book(ts: u64, bids: &[Level], asks: &[Level]) -> HlEvent {
    HlEvent::Book {
        ts_ms: ts,
        bids: bids.to_vec(),
        asks: asks.to_vec(),
    }
}

fn top(b: &HlBook) -> (f64, f64) {
    let bb = b.bids.keys().map(|p| p.0).fold(f64::MIN, f64::max);
    let ba = b.asks.keys().map(|p| p.0).fold(f64::MAX, f64::min);
    (bb, ba)
}

#[test]
fn decodes_bbo_frame() {
    let f = r#"{"channel":"bbo","data":{"coin":"xyz:TSLA","time":5,"bbo":[{"px":"408.59","sz":"0.812","n":1},{"px":"408.63","sz":"7.388","n":1}]}}"#;
    match decode(f, 0) {
        Some(HlEvent::Bbo { ts_ms, bid, ask }) => {
            assert_eq!(ts_ms, 5);
            assert_eq!(bid, Some((408.59, 0.812)));
            assert_eq!(ask, Some((408.63, 7.388)));
        }
        _ => panic!("not a bbo"),
    }
    let empty =
        r#"{"channel":"bbo","data":{"coin":"X","time":5,"bbo":[null,{"px":"1","sz":"2","n":1}]}}"#;
    assert!(matches!(
        decode(empty, 0),
        Some(HlEvent::Bbo { bid: None, .. })
    ));
}

#[test]
fn bbo_moves_the_top_between_snapshots() {
    let mut b = HlBook::new();
    let mut out = Vec::new();
    b.on_event(
        book(
            10,
            &[(100.0, 1.0), (99.0, 2.0)],
            &[(101.0, 1.0), (102.0, 3.0)],
        ),
        &mut out,
    );
    out.clear();
    // Ask lifted: 101 gone, best ask now 102 with a new size; bid steps up.
    b.on_event(
        HlEvent::Bbo {
            ts_ms: 20,
            bid: Some((100.5, 4.0)),
            ask: Some((102.0, 2.5)),
        },
        &mut out,
    );
    assert_eq!(top(&b), (100.5, 102.0));
    assert!(!b.asks.contains_key(&OrderedFloat(101.0)));
    assert_eq!(b.asks[&OrderedFloat(102.0)], 2.5);
    let FeedEvent::BookDelta { bids, asks, .. } = &out[0] else {
        panic!("expected a delta")
    };
    assert_eq!(bids, &vec![(100.5, 4.0)]);
    assert!(asks.contains(&(101.0, 0.0)) && asks.contains(&(102.0, 2.5)));
}

#[test]
fn older_snapshot_keeps_newer_bbo_on_top() {
    let mut b = HlBook::new();
    let mut out = Vec::new();
    b.on_event(book(10, &[(100.0, 1.0)], &[(101.0, 1.0)]), &mut out);
    b.on_event(
        HlEvent::Bbo {
            ts_ms: 30,
            bid: Some((101.0, 1.0)),
            ask: Some((102.0, 1.0)),
        },
        &mut out,
    );
    // A polled book from before that bbo must not drag the top back.
    b.on_event(
        book(20, &[(100.0, 1.0)], &[(101.0, 1.0), (103.0, 1.0)]),
        &mut out,
    );
    assert_eq!(top(&b), (101.0, 102.0));
}

#[test]
fn duplicate_and_stale_snapshots_are_ignored() {
    let mut b = HlBook::new();
    let mut out = Vec::new();
    b.on_event(book(10, &[(100.0, 1.0)], &[(101.0, 1.0)]), &mut out);
    out.clear();
    b.on_event(book(10, &[(100.0, 9.0)], &[(101.0, 1.0)]), &mut out);
    b.on_event(book(5, &[(100.0, 9.0)], &[(101.0, 1.0)]), &mut out);
    assert!(out.is_empty());
    assert_eq!(b.bids[&OrderedFloat(100.0)], 1.0);
}

#[test]
fn subscribes_to_bbo() {
    assert!(subscribe_msgs("BTC").iter().any(|m| m.contains("\"bbo\"")));
}

#[test]
fn first_snapshot_opens_on_a_newer_buffered_bbo() {
    let mut b = HlBook::new();
    let mut out = Vec::new();
    // Not live yet: the bbo is buffered.
    b.on_event(
        HlEvent::Bbo {
            ts_ms: 20,
            bid: Some((101.0, 1.0)),
            ask: Some((102.0, 1.0)),
        },
        &mut out,
    );
    b.on_event(
        book(
            10,
            &[(99.0, 2.0), (98.0, 1.0)],
            &[(100.0, 2.0), (103.0, 1.0)],
        ),
        &mut out,
    );
    assert_eq!(top(&b), (101.0, 102.0));
    let FeedEvent::BookSnapshot { bids, asks } = &out[0] else {
        panic!("expected a snapshot")
    };
    let best = |l: &[Level], ask: bool| {
        l.iter()
            .map(|&(p, _)| p)
            .fold(if ask { f64::MAX } else { f64::MIN }, |a, p| {
                if ask {
                    a.min(p)
                } else {
                    a.max(p)
                }
            })
    };
    assert_eq!((best(bids, false), best(asks, true)), (101.0, 102.0));
    assert!(
        !asks.iter().any(|&(p, _)| p == 100.0),
        "crossed ask removed"
    );
}
