//! Symbol-picker feed: exchange catalog plus `!miniTicker@arr`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::time::{sleep, sleep_until, Instant};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::binance::{self, RestTicker24hr, TickerRow};
use super::{backoff_ms, jitter, lock, OnData, Shutdown, Wake};
use crate::models::*;

/// `!miniTicker@arr` ticks every second; this long without a frame is dead.
const STALE_AFTER: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTHY_AFTER: Duration = Duration::from_secs(10);

/// Build the picker catalog (USDT perpetuals in TRADING status).
pub fn catalog_from_info(info: &ExchangeInfoResponse) -> Vec<SymbolCatalogEntry> {
    info.symbols
        .iter()
        .filter(|s| {
            s.quote_asset == "USDT" && s.contract_type == "PERPETUAL" && s.status == "TRADING"
        })
        .map(|s| SymbolCatalogEntry {
            symbol: s.symbol.clone(),
            base_asset: s.base_asset.clone(),
            quote_asset: s.quote_asset.clone(),
        })
        .collect()
}

/// Shared by the REST snapshot and the WS feed. Returns whether anything changed.
pub fn apply_rows(
    state: &mut PickerSharedState,
    rows: impl IntoIterator<Item = TickerRow>,
    valid: &HashSet<String>,
) -> bool {
    let mut changed = false;
    for row in rows {
        if !valid.contains(&row.symbol) {
            continue;
        }
        let pct = row.change_pct_24h();
        let live = state.live_tickers.entry(row.symbol).or_default();
        live.last_price = row.last_price;
        live.open_24h = row.open_24h;
        live.change_pct_24h = pct;
        live.quote_volume_24h = row.quote_volume_24h;
        live.event_time_ms = row.event_time_ms;
        changed = true;
    }
    if changed {
        state.ticker_epoch = state.ticker_epoch.wrapping_add(1);
    }
    changed
}

async fn fetch_initial_snapshot(
    picker: &Mutex<PickerSharedState>,
    valid: &HashSet<String>,
) -> Result<(), String> {
    let tickers: Vec<RestTicker24hr> = super::http::get_json(&binance::ticker_24hr_url()).await?;
    let rows = tickers.into_iter().filter_map(RestTicker24hr::into_row);
    apply_rows(&mut lock(picker), rows, valid);
    Ok(())
}

fn set_status(picker: &Mutex<PickerSharedState>, status: PickerStatus) {
    lock(picker).status = status;
}

/// Sleep for the next backoff step; false when shutdown fired meanwhile.
async fn backoff(shutdown: &Shutdown, attempt: u32) -> bool {
    let delay = Duration::from_millis(backoff_ms(attempt, jitter()));
    tokio::select! {
        _ = shutdown.wait() => false,
        _ = sleep(delay) => true,
    }
}

/// Runs until shutdown; every failure is retried with backoff.
pub async fn run_ticker_session(
    picker: Arc<Mutex<PickerSharedState>>,
    shutdown: Shutdown,
    on_data: Option<OnData>,
) {
    let mut wake = Wake::new(on_data);
    let mut attempt: u32 = 0;

    // Catalog: retried until it arrives (the picker is useless without it).
    let valid: HashSet<String> = loop {
        if shutdown.is_set() {
            return;
        }
        let result = tokio::select! {
            _ = shutdown.wait() => return,
            r = super::http::exchange_info(super::binance::Product::Usdm, "") => r,
        };
        match result {
            Ok(info) => {
                let catalog = catalog_from_info(&info);
                let valid = catalog.iter().map(|e| e.symbol.clone()).collect();
                lock(&picker).catalog = catalog;
                break valid;
            }
            Err(e) => {
                set_status(
                    &picker,
                    PickerStatus::Error(format!("Catalog fetch failed: {e}")),
                );
                attempt = attempt.saturating_add(1);
                if !backoff(&shutdown, attempt).await {
                    return;
                }
            }
        }
    };
    attempt = 0;

    tokio::select! {
        _ = shutdown.wait() => return,
        r = fetch_initial_snapshot(&picker, &valid) => {
            if let Err(e) = r {
                tracing::warn!("initial ticker snapshot failed: {e}");
            }
        }
    }
    wake.data();

    let url = binance::ticker_ws_url();
    loop {
        if shutdown.is_set() {
            return;
        }
        let connect = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(&url));
        let ws = tokio::select! {
            _ = shutdown.wait() => return,
            r = connect => match r {
                Ok(Ok((ws, _))) => Some(ws),
                Ok(Err(e)) => { tracing::warn!("ticker WS connect error: {e}"); None }
                Err(_) => { tracing::warn!("ticker WS connect timeout"); None }
            },
        };

        let mut live_for = None;
        if let Some(mut ws) = ws {
            set_status(&picker, PickerStatus::Live);
            let started = Instant::now();
            let mut last_frame = started;
            loop {
                tokio::select! {
                    _ = shutdown.wait() => return,
                    _ = sleep_until(last_frame + STALE_AFTER) => {
                        tracing::warn!("ticker WS stale, reconnecting");
                        break;
                    }
                    msg = ws.next() => match msg {
                        Some(Ok(Message::Text(text))) => {
                            last_frame = Instant::now();
                            let rows = binance::decode_ticker_frame(&text);
                            if !rows.is_empty() {
                                let mut st = lock(&picker);
                                if apply_rows(&mut st, rows, &valid) {
                                    st.status = PickerStatus::Live;
                                    drop(st);
                                    wake.data();
                                }
                            }
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => last_frame = Instant::now(),
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                        Some(Ok(_)) => {}
                    },
                }
            }
            live_for = Some(started.elapsed());
            set_status(&picker, PickerStatus::Stale);
        } else {
            set_status(&picker, PickerStatus::Reconnecting);
        }

        if live_for.is_some_and(|d| d >= HEALTHY_AFTER) {
            attempt = 0;
        }
        attempt = attempt.saturating_add(1);
        if !backoff(&shutdown, attempt).await {
            return;
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tickers_tests.rs"]
mod tests;
