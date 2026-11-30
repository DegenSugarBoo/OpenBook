//! Name lookups: the system resolver first, DNS-over-HTTPS (Cloudflare, by
//! IP) when that fails. Some ISPs answer exchange hostnames with a sinkhole
//! (Binance on Indian networks); asking 1.1.1.1 over HTTPS gets the real
//! address. Used by the HTTP client and every WebSocket connect.
//!
//! `OPENBOOK_DOH` picks the policy:
//! - `auto` (default): system resolver; DoH if it returns nothing or only
//!   sinkhole-looking addresses, or once a connect to its addresses has
//!   failed (the host then stays on DoH for the session).
//! - `off`: system resolver only; nothing is sent to Cloudflare.
//! - `force`: DoH first, system resolver as a fallback.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, handshake::client::Response};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const TTL: Duration = Duration::from_secs(300);
/// How long a failed DoH query is remembered, so a network that blocks
/// 1.1.1.1 doesn't pay the DoH timeout on every reconnect.
const DOH_FAIL_TTL: Duration = Duration::from_secs(120);
const DOH_TIMEOUT: Duration = Duration::from_secs(3);
/// Per-address TCP connect limit, so one dead address can't use up the
/// caller's whole connect timeout.
const ADDR_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Policy {
    Auto,
    Off,
    Force,
}

impl Policy {
    pub fn parse(v: Option<&str>) -> Self {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("off" | "0" | "false" | "no") => Policy::Off,
            Some("force" | "on" | "1" | "true" | "yes") => Policy::Force,
            _ => Policy::Auto,
        }
    }
}

fn policy() -> Policy {
    static P: OnceLock<Policy> = OnceLock::new();
    *P.get_or_init(|| Policy::parse(std::env::var("OPENBOOK_DOH").ok().as_deref()))
}

#[derive(Default)]
struct State {
    /// host → (resolved at, addresses, came from DoH)
    cache: HashMap<String, (Instant, Vec<IpAddr>, bool)>,
    /// Hosts whose system answer failed to connect; they use DoH from now on.
    use_doh: HashSet<String>,
    /// System-resolved addresses that failed to connect. An ISP sinkhole
    /// answers every blocked host with the same address, so once one host
    /// has failed on it, others resolving to it skip straight to DoH.
    bad_ips: HashSet<IpAddr>,
    doh_failed_at: Option<Instant>,
}

fn state() -> std::sync::MutexGuard<'static, State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A plain client for the DoH query itself (it must not use this resolver).
fn doh_client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(DOH_TIMEOUT)
            .build()
            .expect("DoH client")
    })
}

/// A records from Cloudflare's JSON DoH answer.
pub fn parse_doh(body: &str) -> Vec<IpAddr> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    v.get("Answer")
        .and_then(|a| a.as_array())
        .into_iter()
        .flatten()
        .filter(|a| a.get("type").and_then(|t| t.as_u64()) == Some(1))
        .filter_map(|a| a.get("data")?.as_str()?.parse().ok())
        .collect()
}

/// Addresses no public exchange endpoint resolves to: what DNS sinkholes
/// answer with (unspecified, loopback, private, link-local, CGNAT).
pub fn is_sinkhole(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || (o[0] == 100 && (64..128).contains(&o[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_unspecified() || v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

async fn doh(host: &str) -> Vec<IpAddr> {
    if state()
        .doh_failed_at
        .is_some_and(|t| t.elapsed() < DOH_FAIL_TTL)
    {
        return Vec::new();
    }
    let url = format!("https://1.1.1.1/dns-query?name={host}&type=A");
    let ips = match doh_client()
        .get(url)
        .header("accept", "application/dns-json")
        .send()
        .await
    {
        Ok(resp) => parse_doh(&resp.text().await.unwrap_or_default()),
        Err(e) => {
            tracing::debug!("DoH lookup for {host} failed: {e}");
            state().doh_failed_at = Some(Instant::now());
            Vec::new()
        }
    };
    ips
}

async fn system(host: &str) -> Vec<IpAddr> {
    tokio::net::lookup_host((host, 443))
        .await
        .map(|a| a.map(|s| s.ip()).collect())
        .unwrap_or_default()
}

/// Addresses for `host` under the current policy, and whether they came
/// from DoH.
async fn resolve(host: &str) -> (Vec<IpAddr>, bool) {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return (vec![ip], false);
    }
    let (sticky, bad) = {
        let st = state();
        if let Some((at, ips, via)) = st.cache.get(host) {
            if at.elapsed() < TTL {
                return (ips.clone(), *via);
            }
        }
        (st.use_doh.contains(host), st.bad_ips.clone())
    };
    let (ips, via_doh) = match policy() {
        Policy::Off => (system(host).await, false),
        Policy::Force => first_of(doh(host).await, true, || system(host)).await,
        Policy::Auto if sticky => first_of(doh(host).await, true, || system(host)).await,
        Policy::Auto => {
            let sys = system(host).await;
            if sys.iter().any(|ip| !is_sinkhole(ip) && !bad.contains(ip)) {
                (sys, false)
            } else {
                let d = doh(host).await;
                if d.is_empty() {
                    (sys, false)
                } else {
                    tracing::info!("{host}: system DNS gave {sys:?}, using DNS-over-HTTPS");
                    (d, true)
                }
            }
        }
    };
    if !ips.is_empty() {
        state()
            .cache
            .insert(host.to_string(), (Instant::now(), ips.clone(), via_doh));
    }
    (ips, via_doh)
}

async fn first_of<F, Fut>(
    primary: Vec<IpAddr>,
    primary_doh: bool,
    fallback: F,
) -> (Vec<IpAddr>, bool)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Vec<IpAddr>>,
{
    if primary.is_empty() {
        (fallback().await, !primary_doh)
    } else {
        (primary, primary_doh)
    }
}

/// Addresses for `host` under the current policy.
pub async fn lookup(host: &str) -> Vec<IpAddr> {
    resolve(host).await.0
}

/// Moves `host` to DoH after its system-resolved addresses failed (`auto`
/// only). Returns true if that changes anything, i.e. a retry is worth it.
pub fn distrust_system(host: &str) -> bool {
    if policy() != Policy::Auto || host.parse::<IpAddr>().is_ok() {
        return false;
    }
    let mut st = state();
    if !st.use_doh.insert(host.to_string()) {
        return false;
    }
    if let Some((_, ips, false)) = st.cache.remove(host) {
        st.bad_ips.extend(ips);
    }
    tracing::info!("{host}: connect failed on system DNS addresses, retrying via DNS-over-HTTPS");
    true
}

/// reqwest resolver backed by [`lookup`].
pub struct DohResolver;

impl reqwest::dns::Resolve for DohResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let ips = lookup(name.as_str()).await;
            if ips.is_empty() {
                return Err(format!("could not resolve {}", name.as_str()).into());
            }
            let addrs: reqwest::dns::Addrs =
                Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addrs)
        })
    }
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn ws_try(
    request: &tungstenite::handshake::client::Request,
    ips: &[IpAddr],
    port: u16,
) -> Result<(Ws, Response), tungstenite::Error> {
    let mut last = None;
    for &ip in ips {
        let stream = match tokio::time::timeout(
            ADDR_CONNECT_TIMEOUT,
            TcpStream::connect(SocketAddr::new(ip, port)),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                last = Some(tungstenite::Error::Io(e));
                continue;
            }
            Err(_) => {
                last = Some(tungstenite::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("connect to {ip} timed out"),
                )));
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        match tokio_tungstenite::client_async_tls(request.clone(), stream).await {
            Ok(ok) => return Ok(ok),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no addresses",
        ))
    }))
}

/// `connect_async` with the host resolved by [`lookup`]. Under `auto`, a
/// connect or TLS failure on system-resolved addresses retries once via DoH.
pub async fn ws_connect<R: IntoClientRequest + Unpin>(
    req: R,
) -> Result<(Ws, Response), tungstenite::Error> {
    let request = req.into_client_request()?;
    let uri = request.uri();
    let host = uri.host().unwrap_or_default().to_string();
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("ws") {
        80
    } else {
        443
    });
    let (ips, via_doh) = resolve(&host).await;
    if ips.is_empty() {
        return Err(tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("could not resolve {host}"),
        )));
    }
    match ws_try(&request, &ips, port).await {
        // A rejected upgrade is the server talking: DNS was fine.
        Err(e)
            if !via_doh && !matches!(e, tungstenite::Error::Http(_)) && distrust_system(&host) =>
        {
            let (retry, _) = resolve(&host).await;
            if retry.is_empty() || retry == ips {
                return Err(e);
            }
            ws_try(&request, &retry, port).await
        }
        r => r,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/dns_tests.rs"]
mod tests;
