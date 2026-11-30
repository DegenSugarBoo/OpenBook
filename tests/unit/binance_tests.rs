use super::*;

// Samples follow the Binance USD-M futures WebSocket docs.
const DEPTH_FRAME: &str = r#"{"stream":"btcusdt@depth@100ms","data":{"e":"depthUpdate","E":1591270260907,"T":1591270260891,"s":"BTCUSDT","U":157,"u":160,"pu":149,"b":[["9638.00","10.5"],["9637.50","0"]],"a":[["9638.50","3.2"]]}}"#;
const AGG_TRADE_FRAME: &str = r#"{"stream":"btcusdt@aggTrade","data":{"e":"aggTrade","E":1591270260907,"a":26129,"s":"BTCUSDT","p":"9638.10","q":"0.250","f":100,"l":105,"T":1591270260900,"m":true}}"#;
const FORCE_ORDER_FRAME: &str = r#"{"stream":"btcusdt@forceOrder","data":{"e":"forceOrder","E":1568014460893,"o":{"s":"BTCUSDT","S":"SELL","o":"LIMIT","f":"IOC","q":"0.014","p":"9910","ap":"9910.50","X":"FILLED","l":"0.014","z":"0.012","T":1568014460893}}}"#;
const MARK_PRICE_FRAME: &str = r#"{"stream":"btcusdt@markPrice@1s","data":{"e":"markPriceUpdate","E":1562306400000,"s":"BTCUSDT","p":"11794.15000000","i":"11784.62659091","P":"11784.25641265","r":"0.00038167","T":1562306400000}}"#;
const MINI_TICKER_FRAME: &str = r#"{"stream":"!miniTicker@arr","data":[{"e":"24hrMiniTicker","E":1591270260907,"s":"BTCUSDT","c":"9700.0","o":"9500.0","h":"9800.0","l":"9400.0","v":"1000.0","q":"9650000.0"},{"e":"24hrMiniTicker","E":1591270260907,"s":"ETHUSDT","c":"230.5","o":"0","h":"240","l":"220","v":"5000","q":"1150000"},{"e":"24hrMiniTicker","E":1591270260907,"s":"BADUSDT","c":"x","o":"1","h":"1","l":"1","v":"1","q":"1"}]}"#;

#[test]
fn depth_frame_routes_to_depth_update() {
    match decode_market_frame(DEPTH_FRAME, 0) {
        Some(MarketEvent::Depth(u)) => {
            assert_eq!(u.event_time, 1591270260907);
            assert_eq!(u.first_update_id, 157);
            assert_eq!(u.final_update_id, 160);
            assert_eq!(u.prev_final_update_id, 149);
            assert_eq!(u.bids.len(), 2);
            assert_eq!(u.bids[0], ["9638.00".to_string(), "10.5".to_string()]);
            assert_eq!(u.asks.len(), 1);
        }
        other => panic!("expected depth, got {other:?}"),
    }
}

#[test]
fn agg_trade_frame_routes_to_trade() {
    match decode_market_frame(AGG_TRADE_FRAME, 42) {
        Some(MarketEvent::Trade(t)) => {
            assert_eq!(t.timestamp_ms, 1591270260900);
            assert_eq!(t.received_at_ms, 42);
            assert_eq!(t.price, 9638.10);
            assert_eq!(t.quantity, 0.25);
            // m = true: buyer is the maker, so the aggressor sold.
            assert!(!t.is_buy);
            assert_eq!((t.first_id, t.last_id), (100, 105));
        }
        other => panic!("expected trade, got {other:?}"),
    }
}

#[test]
fn agg_trade_buyer_taker_is_buy() {
    let frame = AGG_TRADE_FRAME.replace("\"m\":true", "\"m\":false");
    match decode_market_frame(&frame, 0) {
        Some(MarketEvent::Trade(t)) => assert!(t.is_buy),
        other => panic!("expected trade, got {other:?}"),
    }
}

#[test]
fn force_order_prefers_avg_price_and_filled_qty() {
    match decode_market_frame(FORCE_ORDER_FRAME, 0) {
        Some(MarketEvent::Liquidation(l)) => {
            assert_eq!(l.ts_ms, 1568014460893);
            assert!(l.side_is_sell);
            assert_eq!(l.price, 9910.50);
            assert_eq!(l.qty, 0.012);
        }
        other => panic!("expected liquidation, got {other:?}"),
    }
}

#[test]
fn force_order_falls_back_to_limit_price_and_orig_qty() {
    let raw = r#"{"o":{"s":"BTCUSDT","S":"BUY","o":"LIMIT","f":"IOC","q":"0.5","p":"9910","ap":"0","X":"NEW","l":"0","z":"0","T":7}}"#;
    let l = parse_force_order(raw).expect("parse");
    assert!(!l.side_is_sell);
    assert_eq!(l.price, 9910.0);
    assert_eq!(l.qty, 0.5);
    assert_eq!(l.ts_ms, 7);
}

#[test]
fn force_order_with_no_usable_price_is_dropped() {
    let raw = r#"{"o":{"S":"BUY","q":"1","p":"0","ap":"0","z":"0","T":7}}"#;
    assert!(parse_force_order(raw).is_none());
    assert!(parse_force_order("{}").is_none());
}

#[test]
fn mark_price_frame_fields() {
    match decode_market_frame(MARK_PRICE_FRAME, 0) {
        Some(MarketEvent::Mark(m)) => {
            assert_eq!(m.mark_price, 11794.15);
            assert_eq!(m.index_price, 11784.62659091);
            assert_eq!(m.funding_rate, 0.00038167);
            assert_eq!(m.next_funding_ms, 1562306400000);
            assert_eq!(m.ts_ms, 1562306400000);
        }
        other => panic!("expected mark, got {other:?}"),
    }
}

#[test]
fn mark_price_tolerates_empty_index_and_rate() {
    let raw = r#"{"e":"markPriceUpdate","E":5,"s":"X","p":"10.5","i":"","P":"","r":"","T":9}"#;
    let m = parse_mark_price(raw).expect("parse");
    assert_eq!(m.mark_price, 10.5);
    assert_eq!(m.index_price, 0.0);
    assert_eq!(m.funding_rate, 0.0);
    assert_eq!((m.ts_ms, m.next_funding_ms), (5, 9));
}

#[test]
fn unknown_or_malformed_frames_are_ignored() {
    assert!(decode_market_frame("not json", 0).is_none());
    assert!(decode_market_frame(r#"{"result":null,"id":1}"#, 0).is_none());
    assert!(decode_market_frame(r#"{"stream":"btcusdt@kline_1m","data":{}}"#, 0).is_none());
    assert!(decode_market_frame(r#"{"stream":"btcusdt","data":{}}"#, 0).is_none());
    // right stream, wrong payload
    assert!(decode_market_frame(r#"{"stream":"btcusdt@aggTrade","data":{"p":"1"}}"#, 0).is_none());
}

#[test]
fn envelope_routing_uses_stream_suffix_only() {
    // The payload of a depth stream must not be taken for a trade.
    let swapped = DEPTH_FRAME.replace("btcusdt@depth@100ms", "btcusdt@aggTrade");
    assert!(decode_market_frame(&swapped, 0).is_none());
}

#[test]
fn ticker_frame_parses_valid_rows_and_skips_bad_ones() {
    let rows = decode_ticker_frame(MINI_TICKER_FRAME);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].symbol, "BTCUSDT");
    assert_eq!(rows[0].last_price, 9700.0);
    assert_eq!(rows[0].quote_volume_24h, 9650000.0);
    assert!((rows[0].change_pct_24h() - 100.0 * 200.0 / 9500.0).abs() < 1e-9);
    // open price 0 must not divide by zero
    assert_eq!(rows[1].change_pct_24h(), 0.0);
}

#[test]
fn ticker_frame_ignores_other_streams() {
    assert!(decode_ticker_frame(AGG_TRADE_FRAME).is_empty());
    assert!(decode_ticker_frame("garbage").is_empty());
}

#[test]
fn rest_ticker_converts_to_the_same_row_type() {
    let raw = r#"{"symbol":"BTCUSDT","lastPrice":"9700.0","openPrice":"9500.0","quoteVolume":"9650000.0","closeTime":1591270260907}"#;
    let row = serde_json::from_str::<RestTicker24hr>(raw)
        .unwrap()
        .into_row()
        .unwrap();
    assert_eq!(row.symbol, "BTCUSDT");
    assert_eq!(row.event_time_ms, 1591270260907);
    assert_eq!(row.last_price, 9700.0);
}

#[test]
fn open_interest_json() {
    let raw = r#"{"openInterest":"10659.509","symbol":"BTCUSDT","time":1589437530011}"#;
    let oi: RestOpenInterest = serde_json::from_str(raw).unwrap();
    assert_eq!(oi.qty(), Some(10659.509));
    assert_eq!(oi.time, 1589437530011);
    let bad: RestOpenInterest = serde_json::from_str(r#"{"openInterest":"abc"}"#).unwrap();
    assert_eq!(bad.qty(), None);
}

#[test]
fn urls_use_the_split_endpoints() {
    assert_eq!(
        Product::Usdm.depth_ws_url("btcusdt"),
        "wss://fstream.binance.com/public/stream?streams=btcusdt@depth@100ms"
    );
    let m = Product::Usdm.market_ws_url("btcusdt");
    assert!(m.starts_with("wss://fstream.binance.com/market/stream?streams="));
    assert!(m.contains("btcusdt@aggTrade"));
    assert!(m.contains("btcusdt@forceOrder"));
    assert!(m.contains("btcusdt@markPrice@1s"));
    assert!(!m.contains("@depth"));
    assert!(ticker_ws_url().starts_with("wss://fstream.binance.com/market/stream"));
}

#[test]
fn product_urls() {
    assert_eq!(
        Product::Coinm.depth_snapshot_url("BTCUSD_PERP"),
        "https://dapi.binance.com/dapi/v1/depth?symbol=BTCUSD_PERP&limit=1000"
    );
    assert!(Product::Spot
        .market_ws_url("btcusdt")
        .ends_with("streams=btcusdt@aggTrade"));
    assert!(!Product::Spot.has_open_interest());
    assert_eq!(Product::Spot.seq_rule(), SeqRule::Contiguous);
    assert_eq!(
        Product::Spot.exchange_info_url("BTCUSDT"),
        "https://api.binance.com/api/v3/exchangeInfo?symbol=BTCUSDT"
    );
}

#[test]
fn coinm_instrument_is_inverse_with_contract_size() {
    let raw = r#"{"symbols":[{"symbol":"BTCUSD_PERP","baseAsset":"BTC","quoteAsset":"USD","contractSize":100,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"1"}]}]}"#;
    let info: crate::models::ExchangeInfoResponse = serde_json::from_str(raw).unwrap();
    let i = instrument(Product::Coinm, &info, "BTCUSD_PERP").unwrap();
    assert_eq!(i.kind, InstrumentKind::InversePerp);
    assert_eq!(i.contract_size, 100.0);
    // 600 contracts of $100 at $60k = 1 BTC.
    assert!((i.base_qty(60_000.0, 600.0) - 1.0).abs() < 1e-12);
}

#[test]
fn derive_decimals_from_tick_size() {
    assert_eq!(derive_price_decimals("0.1"), 1);
    assert_eq!(derive_price_decimals("0.01"), 2);
    assert_eq!(derive_price_decimals("0.01000000"), 2);
    assert_eq!(derive_price_decimals("1.00000000"), 0);
}

#[test]
fn integer_tick_size_has_zero_decimals() {
    assert_eq!(derive_price_decimals("1"), 0);
    assert_eq!(derive_price_decimals("10.00000000"), 0);
}

#[test]
fn invalid_tick_size_is_rejected() {
    assert!(parse_tick_size_and_decimals("invalid").is_none());
    assert!(parse_tick_size_and_decimals("0").is_none());
    assert_eq!(parse_tick_size_and_decimals("0.10"), Some((0.1, 1)));
}

#[test]
fn tick_size_from_exchange_info() {
    let raw = r#"{"symbols":[{"symbol":"BTCUSDT","filters":[{"filterType":"LOT_SIZE","stepSize":"0.001"},{"filterType":"PRICE_FILTER","tickSize":"0.10"}]},{"symbol":"ETHUSDT","filters":[]}]}"#;
    let info: crate::models::ExchangeInfoResponse = serde_json::from_str(raw).unwrap();
    let btc = instrument(Product::Usdm, &info, "BTCUSDT").unwrap();
    assert_eq!((btc.tick_size, btc.price_decimals), (0.1, 1));
    assert_eq!(btc.lot_size, 0.001);
    assert_eq!(btc.quote, "USDT");
    assert_eq!(btc.id.to_string(), "BN-F BTCUSDT");
    // Listed but no PRICE_FILTER: defaults.
    let eth = instrument(Product::Usdm, &info, "ETHUSDT").unwrap();
    assert_eq!(eth.tick_size, DEFAULT_TICK_SIZE);
    assert!(instrument(Product::Usdm, &info, "XRPUSDT").is_none());
}
