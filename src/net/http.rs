//! One shared `reqwest::Client` and the REST calls built on it.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::de::DeserializeOwned;

use super::binance::{self, Product};
use crate::models::{ExchangeInfoResponse, RestDepthResponse, ServerTimeResponse};

static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static EXCHANGE_INFO: tokio::sync::OnceCell<Arc<ExchangeInfoResponse>> =
    tokio::sync::OnceCell::const_new();
static EXCHANGE_INFO_COINM: tokio::sync::OnceCell<Arc<ExchangeInfoResponse>> =
    tokio::sync::OnceCell::const_new();

/// The process-wide client: connection reuse, bounded connect and total time.
pub fn client() -> &'static reqwest::Client {
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(60))
            .user_agent("openbook")
            .dns_resolver(std::sync::Arc::new(super::dns::DohResolver))
            .build()
            .expect("failed to build HTTP client")
    })
}

/// Sends the request `build` makes. If it can't connect on system-DNS
/// addresses (an ISP sinkhole, say), the host moves to DNS-over-HTTPS and the
/// request is sent once more.
pub async fn send(
    build: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
) -> Result<reqwest::Response, String> {
    match build(client()).send().await {
        Err(e) if e.is_connect() || e.is_timeout() => {
            let host = e.url().and_then(|u| u.host_str()).map(str::to_owned);
            if host.is_some_and(|h| super::dns::distrust_system(&h)) {
                build(client()).send().await.map_err(|e| e.to_string())
            } else {
                Err(e.to_string())
            }
        }
        r => r.map_err(|e| e.to_string()),
    }
}

pub async fn get_json<T: DeserializeOwned>(url: &str) -> Result<T, String> {
    let resp = send(|c| c.get(url))
        .await?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    resp.json::<T>().await.map_err(|e| e.to_string())
}

/// GET `url` and return the body as text.
pub async fn get_text(url: &str) -> Result<String, String> {
    text(send(|c| c.get(url)).await?).await
}

/// POST a JSON `body` to `url` and return the response body as text.
pub async fn post_text(url: &str, body: String) -> Result<String, String> {
    let resp = send(|c| {
        c.post(url)
            .header("content-type", "application/json")
            .body(body.clone())
    })
    .await?;
    text(resp).await
}

async fn text(resp: reqwest::Response) -> Result<String, String> {
    let resp = resp.error_for_status().map_err(|e| e.to_string())?;
    resp.text().await.map_err(|e| e.to_string())
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub async fn fetch_depth_snapshot(
    product: Product,
    symbol_upper: &str,
) -> Result<RestDepthResponse, String> {
    get_json(&product.depth_snapshot_url(symbol_upper)).await
}

/// One Binance time round trip: `(local_before, local_after, server_time)`.
pub async fn fetch_time_sample(product: Product) -> Result<(i64, i64, i64), String> {
    let before = now_ms() as i64;
    let resp: ServerTimeResponse = get_json(&product.time_url()).await?;
    let after = now_ms() as i64;
    Ok((before, after, resp.server_time as i64))
}

/// `openInterest`: `(qty in venue units, exchange_time_ms)`.
pub async fn fetch_open_interest(
    product: Product,
    symbol_upper: &str,
) -> Result<(f64, u64), String> {
    let oi: binance::RestOpenInterest = get_json(&product.open_interest_url(symbol_upper)).await?;
    let qty = oi.qty().ok_or("bad openInterest value")?;
    Ok((qty, if oi.time > 0 { oi.time } else { now_ms() }))
}

/// Exchange info. Futures catalogs are fetched at most once per process
/// (concurrent callers share the one request); failures are not cached.
pub async fn exchange_info(
    product: Product,
    symbol_upper: &str,
) -> Result<Arc<ExchangeInfoResponse>, String> {
    let cell = match product {
        Product::Usdm => &EXCHANGE_INFO,
        Product::Coinm => &EXCHANGE_INFO_COINM,
        Product::Spot => {
            return get_json::<ExchangeInfoResponse>(&product.exchange_info_url(symbol_upper))
                .await
                .map(Arc::new)
        }
    };
    cell.get_or_try_init(|| async {
        get_json::<ExchangeInfoResponse>(&product.exchange_info_url(symbol_upper))
            .await
            .map(Arc::new)
    })
    .await
    .cloned()
}
