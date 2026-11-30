use super::*;
use crate::models::{LiveTicker, PickerSharedState, SymbolCatalogEntry};

fn state(rows: &[(&str, &str, &str, f64, f64)]) -> PickerSharedState {
    let mut st = PickerSharedState::new();
    for &(sym, base, quote, last, vol) in rows {
        st.catalog.push(SymbolCatalogEntry {
            symbol: sym.into(),
            base_asset: base.into(),
            quote_asset: quote.into(),
        });
        let mut t = LiveTicker::default();
        t.update(1_000, last, last * 0.9, vol);
        st.live_tickers.insert(sym.into(), t);
    }
    st
}

#[test]
fn exact_and_prefix_matches_rank_first() {
    let st = state(&[
        ("SOLUSDT", "SOL", "USDT", 150.0, 9e9),
        ("SOLVUSDT", "SOLV", "USDT", 0.03, 1e6),
        ("ASOLUSDT", "ASOL", "USDT", 1.0, 5e9),
    ]);
    let rows = build_rows(&st, "sol", SortKey::Volume, true, 86_400_000, false);
    let order: Vec<_> = rows.iter().map(|r| r.symbol.as_str()).collect();
    assert_eq!(order, ["SOLUSDT", "SOLVUSDT", "ASOLUSDT"]);
    assert_eq!(rows[0].hit, Some((0, 3)));
}

#[test]
fn empty_query_sorts_by_key_and_direction() {
    let st = state(&[
        ("AUSDT", "A", "USDT", 1.0, 10.0),
        ("BUSDT", "B", "USDT", 2.0, 30.0),
        ("CUSDT", "C", "USDT", 3.0, 20.0),
    ]);
    let vol = build_rows(&st, "", SortKey::Volume, true, 86_400_000, false);
    assert_eq!(vol[0].symbol, "BUSDT");
    let px = build_rows(&st, "", SortKey::Price, false, 86_400_000, false);
    assert_eq!(px[0].symbol, "AUSDT");
}

#[test]
fn combined_lists_usdt_perps_by_base() {
    let st = state(&[
        ("BTCUSDT", "BTC", "USDT", 60_000.0, 1e10),
        ("BTCUSDC", "BTC", "USDC", 60_000.0, 1e9),
    ]);
    let rows = build_rows(&st, "", SortKey::Volume, true, 86_400_000, true);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].symbol, "BTC");
    assert_eq!(rows[0].key, "BTCUSDT");
}

#[test]
fn selection_follows_symbol_across_resorts() {
    let mut st = state(&[
        ("AUSDT", "A", "USDT", 1.0, 10.0),
        ("BUSDT", "B", "USDT", 2.0, 30.0),
    ]);
    let mut p = Picker::new();
    p.open_fresh();
    p.refresh(crate::market::Venue::BinanceUsdm, &st);
    p.select(1); // AUSDT, the lower volume
    assert_eq!(p.sel_symbol.as_deref(), Some("AUSDT"));
    // A's volume overtakes B's: A moves to the top, the selection moves with it.
    st.live_tickers
        .get_mut("AUSDT")
        .unwrap()
        .update(2_000, 1.0, 0.9, 99.0);
    st.ticker_epoch += 1;
    p.built_at = None;
    p.refresh(crate::market::Venue::BinanceUsdm, &st);
    assert_eq!(p.sel, 0);
    assert_eq!(p.sel_symbol.as_deref(), Some("AUSDT"));
}

#[test]
fn prices_keep_about_six_significant_figures() {
    assert_eq!(format_last(60_312.5), "60312.50");
    assert_eq!(format_last(1.23456), "1.23456");
    assert_eq!(format_last(0.0137101), "0.0137101");
    assert_eq!(format_last(0.0), "—");
}
