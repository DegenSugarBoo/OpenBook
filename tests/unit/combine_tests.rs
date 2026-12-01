use super::*;
use crate::models::Trade;

#[test]
fn sources_cover_perps_and_optional_spot() {
    let p = sources_for("btc");
    assert_eq!(
        p.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
        ["BN-F BTCUSDT", "BY-F BTCUSDT", "HL BTC"]
    );
    assert_eq!(sources_for("BTC+SPOT").len(), 5);
}

#[test]
fn bucketing_rounds_bids_down_asks_up_and_merges() {
    let bids = bucket_levels(
        [(100.9, 1.0), (100.1, 2.0), (99.5, 3.0)].into_iter(),
        1.0,
        false,
        10,
    );
    assert_eq!(bids, vec![(100.0, 3.0), (99.0, 3.0)]);
    let asks = bucket_levels(
        [(101.1, 1.0), (101.9, 2.0), (103.0, 1.0)].into_iter(),
        1.0,
        true,
        1,
    );
    assert_eq!(asks, vec![(102.0, 3.0)]);
}

fn source(tick: f64, bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Arc<Mutex<SharedState>> {
    let mut st = SharedState::new();
    st.apply(FeedEvent::Instrument(Instrument {
        id: MarketId::new(Venue::BinanceUsdm, "X"),
        base: "X".into(),
        quote: "USDT".into(),
        kind: InstrumentKind::LinearPerp,
        tick_size: tick,
        price_decimals: 1,
        lot_size: 0.0,
        contract_size: 1.0,
    }));
    st.apply(FeedEvent::BookSnapshot {
        bids: bids.to_vec(),
        asks: asks.to_vec(),
    });
    st.apply(FeedEvent::Status(ConnState::Live, "Live".into()));
    Arc::new(Mutex::new(st))
}

#[test]
fn combines_books_on_the_coarsest_tick_and_keeps_each_share() {
    let a = source(0.1, &[(100.3, 1.0), (99.8, 1.0)], &[(100.4, 2.0)]);
    let b = source(1.0, &[(100.0, 5.0)], &[(101.0, 1.0)]);
    let id = MarketId::new(Venue::Combined, "X");
    let mut c = Combiner::new(
        id,
        vec![
            (MarketId::new(Venue::BinanceUsdm, "XUSDT"), Arc::clone(&a)),
            (MarketId::new(Venue::Hyperliquid, "X"), Arc::clone(&b)),
        ],
    );
    let mut st = SharedState::new();
    let mut out = Vec::new();
    c.step(&mut out); // learns the tick
    let books = c.step(&mut out);
    for ev in out.drain(..) {
        st.apply(ev);
    }
    assert_eq!(st.tick_size, 1.0);
    // 100.3 + 100.0 land in the 100 bucket; 99.8 in 99.
    assert_eq!(st.order_book.best_bid(), Some((100.0, 6.0)));
    assert_eq!(st.order_book.best_ask(), Some((101.0, 3.0)));
    assert_eq!(st.conn, ConnState::Live);
    assert_eq!(books.len(), 2);
    assert_eq!(*books[0].bids, vec![(100.0, 1.0), (99.0, 1.0)]);
    assert_eq!(*books[1].bids, vec![(100.0, 5.0)]);

    // A level that empties on one venue becomes a delta.
    a.lock().unwrap().apply(FeedEvent::BookDelta {
        event_ms: 1,
        bids: vec![(100.3, 0.0)],
        asks: vec![],
    });
    let trade = Trade {
        timestamp_ms: 5,
        received_at_ms: crate::net::http::now_ms(),
        price: 100.0,
        quantity: 2.0,
        is_buy: true,
        first_id: 0,
        last_id: 0,
    };
    b.lock().unwrap().apply(FeedEvent::Trade(trade));
    c.step(&mut out);
    for ev in out.drain(..) {
        st.apply(ev);
    }
    assert_eq!(st.order_book.best_bid(), Some((100.0, 5.0)));
    assert_eq!(st.trade_history.trades.len(), 1, "new trade forwarded once");
    c.step(&mut out);
    for ev in out.drain(..) {
        st.apply(ev);
    }
    assert_eq!(st.trade_history.trades.len(), 1, "not forwarded twice");
}

fn mark(price: f64, ts_ms: u64) -> FeedEvent {
    FeedEvent::Mark(crate::models::MarkInfo {
        mark_price: price,
        ts_ms,
        ..Default::default()
    })
}

fn pair(a: &Arc<Mutex<SharedState>>, b: &Arc<Mutex<SharedState>>) -> Combiner {
    Combiner::new(
        MarketId::new(Venue::Combined, "X"),
        vec![
            (MarketId::new(Venue::BinanceUsdm, "XUSDT"), Arc::clone(a)),
            (MarketId::new(Venue::Hyperliquid, "X"), Arc::clone(b)),
        ],
    )
}

#[test]
fn mark_comes_from_a_live_venue() {
    let a = source(1.0, &[(99.0, 1.0)], &[(101.0, 1.0)]);
    let b = source(1.0, &[(99.0, 1.0)], &[(101.0, 1.0)]);
    a.lock().unwrap().apply(mark(100.0, 1));
    let mut c = pair(&a, &b);
    let mut st = SharedState::new();
    let mut out = Vec::new();
    for _ in 0..2 {
        c.step(&mut out);
    }
    for ev in out.drain(..) {
        st.apply(ev);
    }
    assert_eq!(st.mark.mark_price, 100.0);

    a.lock().unwrap().apply(FeedEvent::Status(
        ConnState::Reconnecting {
            attempt: 1,
            retry_at_ms: 0,
        },
        "gone".into(),
    ));
    b.lock().unwrap().apply(mark(110.0, 2));
    c.step(&mut out);
    for ev in out.drain(..) {
        st.apply(ev);
    }
    assert_eq!(st.mark.mark_price, 110.0, "dead venue's mark not used");
}

#[test]
fn open_interest_is_sampled_without_a_mark() {
    let a = source(1.0, &[(99.0, 1.0)], &[(101.0, 1.0)]);
    let b = source(1.0, &[(99.0, 1.0)], &[(101.0, 1.0)]);
    a.lock().unwrap().oi.oi_qty = 5.0;
    let mut c = pair(&a, &b);
    let mut out = Vec::new();
    for _ in 0..2 {
        c.step(&mut out);
    }
    assert!(out
        .iter()
        .any(|e| matches!(e, FeedEvent::OpenInterest { base_qty, .. } if *base_qty == 5.0)));
}

#[test]
fn trades_survive_a_tick_change() {
    let a = source(0.1, &[(99.0, 1.0)], &[(101.0, 1.0)]);
    let b = Arc::new(Mutex::new(SharedState::new()));
    let mut c = pair(&a, &b);
    let mut st = SharedState::new();
    let mut out = Vec::new();
    c.step(&mut out); // learns 0.1 from the first venue
    c.step(&mut out);
    // The second venue connects with a coarser tick in the same pass as a trade.
    b.lock().unwrap().apply(FeedEvent::Instrument(Instrument {
        id: MarketId::new(Venue::Hyperliquid, "X"),
        base: "X".into(),
        quote: "USD".into(),
        kind: InstrumentKind::LinearPerp,
        tick_size: 1.0,
        price_decimals: 0,
        lot_size: 0.0,
        contract_size: 1.0,
    }));
    a.lock().unwrap().apply(FeedEvent::Trade(Trade {
        timestamp_ms: 5,
        received_at_ms: crate::net::http::now_ms(),
        price: 100.0,
        quantity: 2.0,
        is_buy: true,
        first_id: 0,
        last_id: 0,
    }));
    c.step(&mut out); // tick change pass
    c.step(&mut out);
    for ev in out.drain(..) {
        st.apply(ev);
    }
    assert_eq!(st.tick_size, 1.0);
    assert_eq!(st.trade_history.trades.len(), 1, "forwarded exactly once");
}
