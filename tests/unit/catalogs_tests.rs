use super::*;

#[test]
fn spot_rows_keep_stable_quotes_and_split_base() {
    let body = r#"[
        {"symbol":"BTCUSDT","lastPrice":"60000","openPrice":"59000","quoteVolume":"1000000","closeTime":1},
        {"symbol":"ETHBTC","lastPrice":"0.05","openPrice":"0.05","quoteVolume":"10","closeTime":1},
        {"symbol":"OLDUSDT","lastPrice":"0","openPrice":"0","quoteVolume":"0","closeTime":1}
    ]"#;
    let rows = binance_rows(Product::Spot, body).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].base.as_str(), rows[0].quote.as_str()),
        ("BTC", "USDT")
    );
}

#[test]
fn coinm_rows_value_volume_in_usd() {
    let body = r#"[{"symbol":"BTCUSD_PERP","pair":"BTCUSD","lastPrice":"60000","openPrice":"59000","baseVolume":"10","volume":"6000"}]"#;
    let rows = binance_rows(Product::Coinm, body).unwrap();
    assert_eq!(rows[0].base, "BTC");
    assert_eq!(rows[0].quote_volume, 600_000.0);
}

#[test]
fn bybit_inverse_volume_is_usd() {
    let body = r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSD","lastPrice":"60000","prevPrice24h":"59000","turnover24h":"2.5","volume24h":"150000"}]}}"#;
    let rows = bybit_rows(Venue::BybitInverse, body).unwrap();
    assert_eq!(rows[0].quote_volume, 150_000.0);
    let rows = bybit_rows(Venue::BybitLinear, body).unwrap();
    assert_eq!(rows[0].quote_volume, 2.5);
}

#[test]
fn hyperliquid_rows_strip_dex_prefix() {
    let body = r#"[{"universe":[{"name":"xyz:TSLA","szDecimals":3},{"name":"xyz:OLD","szDecimals":2,"isDelisted":true}]},
        [{"markPx":"407.5","prevDayPx":"399.3","dayNtlVlm":"17478920.9"},{"markPx":"1"}]]"#;
    let rows = hyperliquid_rows(body).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].symbol, "xyz:TSLA");
    assert_eq!(rows[0].base, "TSLA");
    let mut st = PickerSharedState::new();
    assert!(apply_catalog(&mut st, rows));
    assert!(st.live_tickers["xyz:TSLA"].change_pct_24h > 2.0);
    assert_eq!(st.status, PickerStatus::Live);
}
