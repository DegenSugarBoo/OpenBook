use super::*;

fn id(s: &str) -> MarketId {
    MarketId::new(Venue::BinanceUsdm, s)
}

fn offline() -> Markets {
    Markets::offline(id("btcusdt"), Arc::new(Mutex::new(SharedState::new())))
}

#[test]
fn env_list_parses_and_normalizes() {
    let ids = Markets::from_env_list(" btcusdt, ETHusdt,,solusdt ");
    assert_eq!(ids, vec![id("BTCUSDT"), id("ETHUSDT"), id("SOLUSDT")]);
}

#[test]
fn env_list_takes_venue_prefixes() {
    use crate::market::Venue;
    let ids = Markets::from_env_list("all:btc,HL:xyz:TSLA,by-f:ethusdt");
    assert_eq!(
        ids,
        vec![
            MarketId::new(Venue::Combined, "BTC"),
            MarketId::new(Venue::Hyperliquid, "xyz:TSLA"),
            MarketId::new(Venue::BybitLinear, "ETHUSDT"),
        ]
    );
}

#[test]
fn switching_primary_keeps_pinned_markets_only() {
    let mut m = offline();
    let btc = id("btcusdt");
    m.set_primary(id("ethusdt"));
    // BTC still pinned by a pane: stays open.
    m.retain_used([&btc]);
    assert_eq!(m.ids().count(), 2);
    m.set_primary(id("solusdt"));
    m.retain_used([&btc]);
    let open: Vec<_> = m.ids().map(|i| i.symbol.clone()).collect();
    assert_eq!(open, vec!["BTCUSDT", "SOLUSDT"]);
    // Unpinned: only the primary remains.
    m.retain_used([]);
    assert_eq!(m.ids().count(), 1);
    assert!(m.shared(&id("solusdt")).is_some());
}

#[test]
fn kept_markets_survive_retain() {
    let mut m = offline();
    m.keep_open(id("ethusdt"));
    m.retain_used([]);
    assert!(m.shared(&id("ethusdt")).is_some());
    m.close_all();
    assert_eq!(m.ids().count(), 0);
}

#[test]
fn each_market_has_its_own_state() {
    let mut m = offline();
    m.open(&id("ethusdt"));
    let a = m.shared(&id("btcusdt")).unwrap();
    let b = m.shared(&id("ethusdt")).unwrap();
    assert!(!Arc::ptr_eq(a, b));
}
