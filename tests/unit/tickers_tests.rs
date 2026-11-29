use super::*;
use crate::models::ExchangeInfoResponse;

fn row(symbol: &str, last: f64, open: f64) -> TickerRow {
    TickerRow {
        symbol: symbol.to_string(),
        last_price: last,
        open_24h: open,
        quote_volume_24h: 1_000.0,
        event_time_ms: 7,
    }
}

#[test]
fn apply_rows_updates_only_known_symbols_and_bumps_epoch() {
    let mut state = PickerSharedState::new();
    let valid: HashSet<String> = ["BTCUSDT".to_string()].into_iter().collect();
    let changed = apply_rows(
        &mut state,
        vec![row("BTCUSDT", 110.0, 100.0), row("JUNKUSDT", 1.0, 1.0)],
        &valid,
    );
    assert!(changed);
    assert_eq!(state.ticker_epoch, 1);
    assert_eq!(state.live_tickers.len(), 1);
    let t = &state.live_tickers["BTCUSDT"];
    assert!((t.change_pct_24h - 10.0).abs() < 1e-9);
    assert_eq!(t.event_time_ms, 7);

    assert!(!apply_rows(
        &mut state,
        vec![row("JUNKUSDT", 1.0, 1.0)],
        &valid
    ));
    assert_eq!(state.ticker_epoch, 1);
}

#[test]
fn catalog_keeps_only_trading_usdt_perpetuals() {
    let raw = r#"{"symbols":[
        {"symbol":"BTCUSDT","filters":[],"baseAsset":"BTC","quoteAsset":"USDT","contractType":"PERPETUAL","status":"TRADING"},
        {"symbol":"BTCUSDT_250627","filters":[],"baseAsset":"BTC","quoteAsset":"USDT","contractType":"CURRENT_QUARTER","status":"TRADING"},
        {"symbol":"OLDUSDT","filters":[],"baseAsset":"OLD","quoteAsset":"USDT","contractType":"PERPETUAL","status":"SETTLING"},
        {"symbol":"BTCUSDC","filters":[],"baseAsset":"BTC","quoteAsset":"USDC","contractType":"PERPETUAL","status":"TRADING"}
    ]}"#;
    let info: ExchangeInfoResponse = serde_json::from_str(raw).unwrap();
    let catalog = catalog_from_info(&info);
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].symbol, "BTCUSDT");
    assert_eq!(catalog[0].base_asset, "BTC");
}
