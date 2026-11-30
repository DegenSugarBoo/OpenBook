//! Name lookups over DNS-over-HTTPS (Cloudflare, by IP), falling back to the
//! system resolver. Some ISPs answer exchange hostnames with a sinkhole
//! address (Binance on Indian networks); asking 1.1.1.1 over HTTPS gets the
//! real one. Used by the HTTP client and every WebSocket connect.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, handshake::client::Response};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const TTL: Duration = Duration::from_secs(300);

type Cache = Mutex<HashMap<String, (Instant, Vec<IpAddr>)>>;

fn cache() -> &'static Cache {
    static C: OnceLock<Cache> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// A plain client for the DoH query itself (it must not use this resolver).
fn doh_client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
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

async fn doh(host: &str) -> Vec<IpAddr> {
    let url = format!("https://1.1.1.1/dns-query?name={host}&type=A");
    let Ok(resp) = doh_client()
        .get(url)
        .header("accept", "application/dns-json")
        .send()
        .await
    else {
        return Vec::new();
    };
    parse_doh(&resp.text().await.unwrap_or_default())
}

/// Addresses for `host`: DoH first, then the system resolver.
pub async fn lookup(host: &str) -> Vec<IpAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return vec![ip];
    }
    if let Some((at, ips)) = cache().lock().unwrap().get(host) {
        if at.elapsed() < TTL {
            return ips.clone();
        }
    }
    let mut ips = doh(host).await;
    if ips.is_empty() {
        ips = tokio::net::lookup_host((host, 443))
            .await
            .map(|a| a.map(|s| s.ip()).collect())
            .unwrap_or_default();
    }
    if !ips.is_empty() {
        cache()
            .lock()
            .unwrap()
            .insert(host.to_string(), (Instant::now(), ips.clone()));
    }
    ips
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

/// `connect_async` with the host resolved by [`lookup`].
pub async fn ws_connect<R: IntoClientRequest + Unpin>(
    req: R,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), tungstenite::Error> {
    let request = req.into_client_request()?;
    let uri = request.uri();
    let host = uri.host().unwrap_or_default().to_string();
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("ws") {
        80
    } else {
        443
    });
    let mut last = None;
    for ip in lookup(&host).await {
        match TcpStream::connect(SocketAddr::new(ip, port)).await {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return tokio_tungstenite::client_async_tls(request, stream).await;
            }
            Err(e) => last = Some(e),
        }
    }
    Err(tungstenite::Error::Io(last.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("could not resolve {host}"),
        )
    })))
}
