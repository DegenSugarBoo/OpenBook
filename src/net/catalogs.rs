//! Symbol-picker catalogs for every venue except Binance USD-M (which has its
//! own live `!miniTicker@arr` feed in `tickers`). Each is one REST call (one
//! per dex on Hyperliquid) that returns the symbol list with 24 h tickers,
//! refreshed every minute.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tokio::time::sleep;

use super::binance::{Product, RestTicker24hr, TickerRow};
use super::hyperliquid;
use super::{backoff_ms, jitter, lock, OnData, Shutdown, Wake};
use crate::market::Venue;
use crate::models::{LiveTicker, PickerSharedState, PickerStatus, SymbolCatalogEntry};

const REFRESH: Duration = Duration::from_secs(60);

/// One picker row before it is split into catalog entry and ticker.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogRow {
    pub symbol: String,
    pub base: String,
    pub quote: String,
    pub last: f64,
    pub open_24h: f64,
    /// 24 h volume in quote currency (USD for every venue here).
    pub quote_volume: f64,
}

fn num(s: &str) -> f64 {
    s.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

const SPOT_QUOTES: [&str; 3] = ["USDT", "USDC", "FDUSD"];

/// Binance spot and COIN-M `ticker/24hr`.
pub fn binance_rows(product: Product, body: &str) -> Result<Vec<CatalogRow>, String> {
    let raw: Vec<serde_json::Value> = serde_json::from_str(body).map_err(|e| e.to_string())?;
    if product == Product::Coinm {
        return Ok(raw.iter().filter_map(coinm_row).collect());
    }
    Ok(raw
        .into_iter()
        .filter_map(|v| serde_json::from_value::<RestTicker24hr>(v).ok()?.into_row())
        .filter_map(|row| {
            let TickerRow {
                symbol,
                last_price,
                open_24h,
                quote_volume_24h,
                ..
            } = row;
            let quote = SPOT_QUOTES.iter().find(|q| symbol.ends_with(*q))?;
            // Delisted pairs keep a zero ticker.
            (quote_volume_24h > 0.0).then(|| CatalogRow {
                base: symbol[..symbol.len() - quote.len()].to_string(),
                quote: quote.to_string(),
                last: last_price,
                open_24h,
                quote_volume: quote_volume_24h,
                symbol,
            })
        })
        .collect())
}

fn coinm_row(v: &serde_json::Value) -> Option<CatalogRow> {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    let symbol = s("symbol").to_string();
    let last = num(s("lastPrice"));
    if symbol.is_empty() || last <= 0.0 {
        return None;
    }
    let pair = s("pair");
    Some(CatalogRow {
        base: pair.strip_suffix("USD").unwrap_or(pair).to_string(),
        quote: "USD".into(),
        quote_volume: num(s("baseVolume")) * last,
        open_24h: num(s("openPrice")),
        last,
        symbol,
    })
}

/// Bybit `/v5/market/tickers?category=…` (with `instruments-info` names implied
/// by the symbol: base is the symbol minus its quote).
pub fn bybit_rows(venue: Venue, body: &str) -> Result<Vec<CatalogRow>, String> {
    #[derive(Deserialize)]
    struct Env {
        result: Option<List>,
    }
    #[derive(Deserialize)]
    struct List {
        list: Vec<T>,
    }
    #[derive(Deserialize)]
    struct T {
        symbol: String,
        #[serde(rename = "lastPrice", default)]
        last: String,
        #[serde(rename = "prevPrice24h", default)]
        prev: String,
        #[serde(rename = "turnover24h", default)]
        turnover: String,
        #[serde(rename = "volume24h", default)]
        volume: String,
    }
    let env: Env = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let list = env.result.map(|r| r.list).unwrap_or_default();
    Ok(list
        .into_iter()
        .filter_map(|t| {
            let (base, quote) = ["USDT", "USDC", "USD"].iter().find_map(|q| {
                t.symbol
                    .strip_suffix(q)
                    .map(|b| (b.to_string(), q.to_string()))
            })?;
            // Inverse turnover is in coins; its volume is in USD contracts.
            let quote_volume = if venue == Venue::BybitInverse {
                num(&t.volume)
            } else {
                num(&t.turnover)
            };
            Some(CatalogRow {
                base,
                quote,
                last: num(&t.last),
                open_24h: num(&t.prev),
                quote_volume,
                symbol: t.symbol,
            })
        })
        .filter(|r| r.last > 0.0)
        .collect())
}

/// Hyperliquid `metaAndAssetCtxs` for one dex.
pub fn hyperliquid_rows(body: &str) -> Result<Vec<CatalogRow>, String> {
    Ok(hyperliquid::parse_meta_and_ctxs(body)?
        .into_iter()
        .filter(|(a, _)| !a.delisted)
        .filter_map(|(a, c)| {
            let last = c.mark()?;
            let base = a
                .name
                .split_once(':')
                .map(|(_, b)| b)
                .unwrap_or(&a.name)
                .to_string();
            Some(CatalogRow {
                base,
                quote: "USD".into(),
                last,
                open_24h: c.prev_day().unwrap_or(0.0),
                quote_volume: c.day_volume().unwrap_or(0.0),
                symbol: a.name,
            })
        })
        .collect())
}

async fn get(url: &str) -> Result<String, String> {
    super::http::client()
        .get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())
}

async fn post(body: String) -> Result<String, String> {
    super::http::client()
        .post(hyperliquid::INFO_URL)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())
}

async fn fetch_rows(venue: Venue) -> Result<Vec<CatalogRow>, String> {
    match venue {
        Venue::BinanceSpot => binance_rows(
            Product::Spot,
            &get("https://api.binance.com/api/v3/ticker/24hr").await?,
        ),
        Venue::BinanceCoinm => binance_rows(
            Product::Coinm,
            &get("https://dapi.binance.com/dapi/v1/ticker/24hr").await?,
        ),
        Venue::BybitLinear | Venue::BybitInverse | Venue::BybitSpot => {
            let url = format!(
                "{}/v5/market/tickers?category={}",
                super::bybit::REST_BASE,
                super::bybit::category(venue)
            );
            bybit_rows(venue, &get(&url).await?)
        }
        Venue::Hyperliquid => {
            let dexs =
                hyperliquid::parse_perp_dexs(&post(hyperliquid::PERP_DEXS_REQUEST.into()).await?);
            let mut rows = hyperliquid_rows(&post(hyperliquid::meta_request(None)).await?)?;
            for d in dexs {
                match post(hyperliquid::meta_request(Some(&d))).await {
                    Ok(body) => rows.extend(hyperliquid_rows(&body).unwrap_or_default()),
                    Err(e) => tracing::debug!("hyperliquid dex {d}: {e}"),
                }
            }
            Ok(rows)
        }
        Venue::Combined => {
            // Assets listed as USD-M perps; the combined symbol is the base.
            let body = get("https://fapi.binance.com/fapi/v1/ticker/24hr").await?;
            Ok(binance_rows(Product::Spot, &body)?
                .into_iter()
                .filter(|r| r.quote == "USDT")
                .map(|r| CatalogRow {
                    symbol: r.base.clone(),
                    quote: "USD".into(),
                    ..r
                })
                .collect())
        }
        Venue::BinanceUsdm => Err("USD-M uses the live ticker feed".into()),
    }
}

/// Writes rows into the picker state; returns whether anything changed.
pub fn apply_catalog(state: &mut PickerSharedState, rows: Vec<CatalogRow>) -> bool {
    if rows.is_empty() {
        return false;
    }
    state.catalog = rows
        .iter()
        .map(|r| SymbolCatalogEntry {
            symbol: r.symbol.clone(),
            base_asset: r.base.clone(),
            quote_asset: r.quote.clone(),
        })
        .collect();
    state.live_tickers = rows
        .into_iter()
        .map(|r| {
            let change = if r.open_24h > 0.0 {
                (r.last - r.open_24h) / r.open_24h * 100.0
            } else {
                0.0
            };
            (
                r.symbol,
                LiveTicker {
                    last_price: r.last,
                    open_24h: r.open_24h,
                    change_pct_24h: change,
                    quote_volume_24h: r.quote_volume,
                    event_time_ms: super::http::now_ms(),
                },
            )
        })
        .collect();
    state.ticker_epoch = state.ticker_epoch.wrapping_add(1);
    state.status = PickerStatus::Live;
    true
}

/// Runs until shutdown, refreshing the catalog every minute.
pub async fn run_catalog(
    venue: Venue,
    picker: Arc<Mutex<PickerSharedState>>,
    shutdown: Shutdown,
    on_data: Option<OnData>,
) {
    let mut wake = Wake::new(on_data);
    let mut attempt = 0u32;
    loop {
        let res = tokio::select! {
            _ = shutdown.wait() => return,
            r = fetch_rows(venue) => r,
        };
        let delay = match res {
            Ok(rows) => {
                attempt = 0;
                if apply_catalog(&mut lock(&picker), rows) {
                    wake.data();
                }
                REFRESH
            }
            Err(e) => {
                tracing::warn!("{venue} catalog: {e}");
                attempt = attempt.saturating_add(1);
                lock(&picker).status = PickerStatus::Error(e);
                wake.data();
                Duration::from_millis(backoff_ms(attempt, jitter()))
            }
        };
        tokio::select! {
            _ = shutdown.wait() => return,
            _ = sleep(delay) => {}
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/catalogs_tests.rs"]
mod tests;
