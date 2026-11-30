use super::*;

fn inst(kind: InstrumentKind, contract_size: f64, quote: &str) -> Instrument {
    Instrument {
        id: MarketId::new(Venue::BinanceUsdm, "btcusdt"),
        base: "BTC".into(),
        quote: quote.into(),
        kind,
        tick_size: 0.1,
        price_decimals: 1,
        lot_size: 0.001,
        contract_size,
    }
}

#[test]
fn market_id_normalizes_symbol() {
    let id = MarketId::new(Venue::BinanceUsdm, " btcusdt ");
    assert_eq!(id.symbol, "BTCUSDT");
    assert_eq!(id.to_string(), "BN-F BTCUSDT");
}

#[test]
fn base_qty_by_kind() {
    assert_eq!(
        inst(InstrumentKind::Spot, 1.0, "USDT").base_qty(50_000.0, 2.0),
        2.0
    );
    assert_eq!(
        inst(InstrumentKind::LinearPerp, 0.01, "USDT").base_qty(50_000.0, 300.0),
        3.0
    );
    // Inverse: 100 USD contracts, 1000 contracts at 50k = 2 BTC.
    let inv = inst(InstrumentKind::InversePerp, 100.0, "USD");
    assert!((inv.base_qty(50_000.0, 1_000.0) - 2.0).abs() < 1e-12);
    assert_eq!(inv.base_qty(0.0, 1_000.0), 0.0);
}

#[test]
fn usd_notional_only_for_dollar_quotes() {
    let usd = inst(InstrumentKind::LinearPerp, 1.0, "USDT");
    assert_eq!(usd.usd_notional(100.0, 2.0), Some(200.0));
    let btc = inst(InstrumentKind::Spot, 1.0, "BTC");
    assert_eq!(btc.usd_notional(0.05, 2.0), None);
}

#[test]
fn snapshot_then_delta_updates_book_and_epochs() {
    let mut st = SharedState::new();
    st.apply(FeedEvent::Instrument(inst(
        InstrumentKind::LinearPerp,
        1.0,
        "USDT",
    )));
    assert_eq!(st.tick_size, 0.1);
    assert!(st.apply(FeedEvent::BookSnapshot {
        bids: vec![(100.0, 1.0), (99.9, 2.0), (99.8, 0.0)],
        asks: vec![(100.1, 1.5)],
    }));
    assert_eq!(st.order_book.bids.len(), 2, "zero-size level skipped");
    let e = st.depth_epoch;
    st.apply(FeedEvent::BookDelta {
        event_ms: 5,
        bids: vec![(100.0, 0.0)],
        asks: vec![(100.2, 3.0)],
    });
    assert_eq!(st.depth_epoch, e + 1);
    assert_eq!(st.order_book.best_bid(), Some((99.9, 2.0)));
    assert_eq!(st.order_book.asks.len(), 2);
    assert_eq!(st.order_book.last_event_time, 5);
}

#[test]
fn trades_feed_metrics_only_when_live() {
    let mut st = SharedState::new();
    let trade = Trade {
        timestamp_ms: 1,
        received_at_ms: 1,
        price: 100.0,
        quantity: 1.0,
        is_buy: true,
        first_id: 1,
        last_id: 1,
    };
    st.apply(FeedEvent::Trade(trade.clone()));
    assert_eq!(st.trade_history.trades.len(), 1);
    st.apply(FeedEvent::Status(ConnState::Live, "Live".into()));
    assert!(st.connected);
    assert_eq!(st.status_msg, "Live (latency N/A)");
    st.apply(FeedEvent::Trade(trade));
    assert_eq!(st.trade_history.trades.len(), 2);
}

#[test]
fn open_interest_values_at_mark_or_mid() {
    let mut st = SharedState::new();
    st.apply(FeedEvent::BookSnapshot {
        bids: vec![(99.0, 1.0)],
        asks: vec![(101.0, 1.0)],
    });
    st.apply(FeedEvent::OpenInterest {
        ts_ms: 1,
        base_qty: 10.0,
    });
    assert_eq!(st.oi.oi_notional, 1000.0);
    st.apply(FeedEvent::Mark(MarkInfo {
        mark_price: 110.0,
        ..Default::default()
    }));
    st.apply(FeedEvent::OpenInterest {
        ts_ms: 2,
        base_qty: 10.0,
    });
    assert_eq!(st.oi.oi_notional, 1100.0);
}
