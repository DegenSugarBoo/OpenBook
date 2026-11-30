//! Session for venues that push everything over one socket (Bybit,
//! Hyperliquid): subscribe, ping, watchdog, resubscribe on a gap, reconnect.
//!
//! Venue rules live in [`BybitBook`] and [`HlBook`]; [`Adapter`] dispatches.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::time::{interval_at, sleep, sleep_until, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;

use super::bybit::{self, BybitBook};
use super::http::{self, now_ms};
use super::hyperliquid::{self, HlBook};
use super::{backoff_ms, jitter, lock, OnData, Shutdown, Wake};
use crate::market::{FeedEvent, Instrument, Venue};
use crate::models::{ConnState, SharedState};

/// Bybit suggests a 20 s ping; Hyperliquid drops sockets idle for 60 s.
const PING_EVERY: Duration = Duration::from_secs(20);
/// Nothing at all received for this long: the socket is dead.
const WATCHDOG: Duration = Duration::from_secs(30);
/// Subscribed but no book snapshot for this long: reconnect.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const HOUSEKEEP_PERIOD: Duration = Duration::from_millis(50);
const TIME_PERIOD: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTHY_AFTER: Duration = Duration::from_secs(10);
const MAX_RESYNCS_PER_MINUTE: usize = 4;
/// Hyperliquid's `l2Book` socket channel pushes only every ~11 s (main dex and
/// HIP-3 alike), so depth comes from polling the REST book; `bbo` keeps the
/// top fresh in between. Fastest poll per market:
const HL_BOOK_POLL_MIN: Duration = Duration::from_millis(500);
/// Poll spacing per open HL market, so all of them together stay near
/// 5 requests/s: 600 of Hyperliquid's 1200 weight/min per IP (`l2Book` = 2).
const HL_BOOK_POLL_PER_MARKET: Duration = Duration::from_millis(200);
const HL_BOOK_POLL_MAX_BACKOFF: Duration = Duration::from_secs(15);
/// Open HL book pollers, for the shared rate budget.
static HL_POLLERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Interval for one HL book poller when `active` are running.
pub(super) fn hl_poll_interval(active: usize) -> Duration {
    HL_BOOK_POLL_MIN.max(HL_BOOK_POLL_PER_MARKET * active.max(1) as u32)
}

fn set_conn(shared: &Mutex<SharedState>, conn: ConnState, msg: impl Into<String>) {
    lock(shared).apply(FeedEvent::Status(conn, msg.into()));
}

async fn fetch_text(url: &str) -> Result<String, String> {
    http::send(|c| c.get(url))
        .await?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())
}

async fn post_text(url: &str, body: String) -> Result<String, String> {
    http::send(|c| {
        c.post(url)
            .header("content-type", "application/json")
            .body(body.clone())
    })
    .await?
    .error_for_status()
    .map_err(|e| e.to_string())?
    .text()
    .await
    .map_err(|e| e.to_string())
}

/// Looks the instrument up; `Ok(None)` means the venue does not list it.
async fn fetch_instrument(venue: Venue, symbol: &str) -> Result<Option<Instrument>, String> {
    match venue {
        Venue::Hyperliquid => {
            let dex = hyperliquid::dex_of(symbol);
            let body = post_text(hyperliquid::INFO_URL, hyperliquid::meta_request(dex)).await?;
            let assets = hyperliquid::parse_meta_and_ctxs(&body)?;
            Ok(hyperliquid::instrument(symbol, &assets))
        }
        _ => {
            let body = fetch_text(&bybit::instrument_url(venue, symbol)).await?;
            bybit::parse_instrument(venue, &body)
        }
    }
}

/// What a frame meant for the connection.
enum Outcome {
    Nothing,
    /// The book is (again) complete.
    Snapshot,
    /// Sequence broken: send these messages to get a new snapshot.
    Resubscribe(Vec<String>),
    Refused(String),
}

enum Adapter {
    Bybit(BybitBook, String),
    Hl(HlBook),
}

impl Adapter {
    fn new(venue: Venue, symbol: &str, inst: Instrument) -> Self {
        match venue {
            Venue::Hyperliquid => Self::Hl(HlBook::new()),
            _ => Self::Bybit(BybitBook::new(inst), symbol.to_string()),
        }
    }

    fn url(&self, venue: Venue) -> String {
        match self {
            Self::Hl(_) => hyperliquid::WS_URL.to_string(),
            Self::Bybit(..) => bybit::ws_url(venue),
        }
    }

    fn subscribe(&self, venue: Venue, symbol: &str) -> Vec<String> {
        match self {
            Self::Hl(_) => hyperliquid::subscribe_msgs(symbol),
            Self::Bybit(..) => vec![bybit::subscribe_msg(
                "subscribe",
                &bybit::topics(venue, symbol),
            )],
        }
    }

    fn ping(&self) -> &'static str {
        match self {
            Self::Hl(_) => hyperliquid::PING_MSG,
            Self::Bybit(..) => bybit::PING_MSG,
        }
    }

    fn on_text(&mut self, text: &str, out: &mut Vec<FeedEvent>) -> Outcome {
        let recv = now_ms();
        match self {
            Self::Bybit(book, symbol) => {
                let Some(ev) = bybit::decode(text, recv) else {
                    return Outcome::Nothing;
                };
                if let bybit::BybitEvent::Reply { ok: false, msg } = &ev {
                    return Outcome::Refused(msg.clone());
                }
                match book.on_event(ev, out) {
                    bybit::Step::Snapshot => Outcome::Snapshot,
                    bybit::Step::Gap => {
                        let topic = vec![bybit::book_topic(symbol)];
                        Outcome::Resubscribe(vec![
                            bybit::subscribe_msg("unsubscribe", &topic),
                            bybit::subscribe_msg("subscribe", &topic),
                        ])
                    }
                    _ => Outcome::Nothing,
                }
            }
            Self::Hl(book) => {
                let Some(ev) = hyperliquid::decode(text, recv) else {
                    return Outcome::Nothing;
                };
                if let hyperliquid::HlEvent::Error(msg) = &ev {
                    return Outcome::Refused(msg.clone());
                }
                let was_live = book.is_live();
                book.on_event(ev, out);
                if !was_live && book.is_live() {
                    Outcome::Snapshot
                } else {
                    Outcome::Nothing
                }
            }
        }
    }

    /// Hyperliquid has no time endpoint; latency is then shown as N/A.
    fn has_clock(&self) -> bool {
        matches!(self, Self::Bybit(..))
    }
}

async fn fetch_time_sample() -> Result<FeedEvent, String> {
    let before = now_ms() as i64;
    let body = fetch_text(&bybit::time_url()).await?;
    let after = now_ms() as i64;
    let server = bybit::parse_time(&body).ok_or("bad time response")?;
    Ok(FeedEvent::ClockSample {
        local_before: before,
        local_after: after,
        server,
    })
}

enum End {
    Shutdown,
    Failed {
        reason: String,
        live_for: Option<Duration>,
    },
}

/// Runs until shutdown. Never returns on network errors.
pub async fn run_session(
    venue: Venue,
    symbol: String,
    shared: Arc<Mutex<SharedState>>,
    shutdown: Shutdown,
    on_data: Option<OnData>,
) {
    let upper = crate::market::MarketId::new(venue, &symbol).symbol;
    let mut wake = Wake::new(on_data);
    let mut attempt: u32 = 0;
    let mut instrument: Option<Instrument> = None;
    set_conn(
        &shared,
        ConnState::Connecting,
        format!("Connecting to {upper}..."),
    );

    loop {
        if shutdown.is_set() {
            break;
        }
        let inst = match &instrument {
            Some(i) => i.clone(),
            None => {
                let res = tokio::select! {
                    _ = shutdown.wait() => break,
                    r = fetch_instrument(venue, &upper) => r,
                };
                match res {
                    Ok(Some(i)) => {
                        lock(&shared).apply(FeedEvent::Instrument(i.clone()));
                        instrument = Some(i.clone());
                        i
                    }
                    Ok(None) => {
                        set_conn(
                            &shared,
                            ConnState::Stopped,
                            format!("Unknown symbol {upper}"),
                        );
                        return;
                    }
                    Err(e) => {
                        tracing::warn!("{upper}: instrument lookup failed: {e}");
                        attempt = attempt.saturating_add(1);
                        tokio::select! {
                            _ = shutdown.wait() => break,
                            _ = sleep(Duration::from_millis(backoff_ms(attempt, jitter()))) => {}
                        }
                        continue;
                    }
                }
            }
        };

        match run_connection(venue, &upper, inst, &shared, &shutdown, &mut wake).await {
            End::Shutdown => break,
            End::Failed { reason, live_for } => {
                if live_for.is_some_and(|d| d >= HEALTHY_AFTER) {
                    attempt = 0;
                }
                attempt = attempt.saturating_add(1);
                let delay = backoff_ms(attempt, jitter());
                tracing::warn!("{upper}: {reason}; retry #{attempt} in {delay} ms");
                set_conn(
                    &shared,
                    ConnState::Reconnecting {
                        attempt,
                        retry_at_ms: now_ms() + delay,
                    },
                    format!(
                        "Reconnecting in {:.1}s (attempt {attempt}): {reason}",
                        delay as f64 / 1000.0
                    ),
                );
                tokio::select! {
                    _ = shutdown.wait() => break,
                    _ = sleep(Duration::from_millis(delay)) => {}
                }
            }
        }
    }
    set_conn(&shared, ConnState::Stopped, "Stopped");
}

async fn run_connection(
    venue: Venue,
    upper: &str,
    instrument: Instrument,
    shared: &Arc<Mutex<SharedState>>,
    shutdown: &Shutdown,
    wake: &mut Wake,
) -> End {
    set_conn(
        shared,
        ConnState::Connecting,
        format!("Connecting to {upper}..."),
    );
    let failed = |reason: String, live: Option<Instant>| End::Failed {
        reason,
        live_for: live.map(|t| t.elapsed()),
    };

    let mut book = Adapter::new(venue, upper, instrument);
    if book.has_clock() {
        if let Ok(ev) = fetch_time_sample().await {
            lock(shared).apply(ev);
        }
    }

    let url = book.url(venue);
    let mut ws = tokio::select! {
        _ = shutdown.wait() => return End::Shutdown,
        r = tokio::time::timeout(CONNECT_TIMEOUT, super::dns::ws_connect(url.as_str())) => match r {
            Ok(Ok((ws, _))) => ws,
            Ok(Err(e)) => return failed(format!("WebSocket error: {e}"), None),
            Err(_) => return failed("WebSocket connect timeout".into(), None),
        },
    };
    for msg in book.subscribe(venue, upper) {
        if ws.send(Message::Text(msg.into())).await.is_err() {
            return failed("subscribe failed".into(), None);
        }
    }
    set_conn(
        shared,
        ConnState::Syncing,
        "Subscribed. Waiting for book...",
    );

    let mut out: Vec<FeedEvent> = Vec::new();
    let mut first_live: Option<Instant> = None;
    let mut snapshot_deadline = Some(Instant::now() + SNAPSHOT_TIMEOUT);
    let mut last_frame = Instant::now();
    let mut resyncs: Vec<Instant> = Vec::new();

    let now = Instant::now();
    let mut ping = interval_at(now + PING_EVERY, PING_EVERY);
    let mut housekeeping = interval_at(now + HOUSEKEEP_PERIOD, HOUSEKEEP_PERIOD);
    housekeeping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut time_iv = interval_at(now + TIME_PERIOD, TIME_PERIOD);
    let (time_tx, mut time_rx) = tokio::sync::mpsc::channel::<FeedEvent>(1);
    let (poll_tx, mut poll_rx) = tokio::sync::mpsc::channel::<String>(2);
    let poller = (venue == Venue::Hyperliquid).then(|| {
        let body = serde_json::json!({ "type": "l2Book", "coin": upper }).to_string();
        tokio::spawn(async move {
            use std::sync::atomic::Ordering;
            struct Slot;
            impl Drop for Slot {
                fn drop(&mut self) {
                    HL_POLLERS.fetch_sub(1, Ordering::Relaxed);
                }
            }
            HL_POLLERS.fetch_add(1, Ordering::Relaxed);
            let _slot = Slot;
            let mut backoff = Duration::ZERO;
            loop {
                let wait = hl_poll_interval(HL_POLLERS.load(Ordering::Relaxed)).max(backoff);
                sleep(wait).await;
                match post_text(hyperliquid::INFO_URL, body.clone()).await {
                    Ok(data) => {
                        backoff = Duration::ZERO;
                        // Same shape as the socket's `l2Book` data.
                        let frame = format!(r#"{{"channel":"l2Book","data":{data}}}"#);
                        if poll_tx.send(frame).await.is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        // 429s and outages: back off, doubling, capped.
                        backoff = (backoff * 2)
                            .max(Duration::from_secs(1))
                            .min(HL_BOOK_POLL_MAX_BACKOFF);
                        tracing::debug!("HL book poll failed ({e}); next in {backoff:?}");
                    }
                }
            }
        })
    });

    let end = loop {
        tokio::select! {
            _ = shutdown.wait() => break End::Shutdown,
            _ = sleep_until(last_frame + WATCHDOG) => {
                break failed("no data for 30 s".into(), first_live);
            }
            _ = async {
                match snapshot_deadline {
                    Some(t) => sleep_until(t).await,
                    None => std::future::pending().await,
                }
            } => break failed("no book snapshot".into(), first_live),
            _ = ping.tick() => {
                if ws.send(Message::Text(book.ping().into())).await.is_err() {
                    break failed("socket write failed".into(), first_live);
                }
            }
            _ = housekeeping.tick() => {
                out.push(FeedEvent::Tick { now_ms: now_ms() });
            }
            _ = time_iv.tick(), if book.has_clock() => {
                let tx = time_tx.clone();
                tokio::spawn(async move {
                    if let Ok(ev) = fetch_time_sample().await {
                        let _ = tx.send(ev).await;
                    }
                });
            }
            Some(ev) = time_rx.recv() => out.push(ev),
            // Stale polls (older than the last book) are dropped by `HlBook`.
            Some(frame) = poll_rx.recv() => {
                if matches!(book.on_text(&frame, &mut out), Outcome::Snapshot) {
                    snapshot_deadline = None;
                    first_live.get_or_insert_with(Instant::now);
                }
            }
            msg = ws.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    last_frame = Instant::now();
                    match book.on_text(&text, &mut out) {
                        Outcome::Snapshot => {
                            snapshot_deadline = None;
                            first_live.get_or_insert_with(Instant::now);
                        }
                        Outcome::Resubscribe(msgs) => {
                            let now = Instant::now();
                            resyncs.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
                            if resyncs.len() >= MAX_RESYNCS_PER_MINUTE {
                                break failed("too many resyncs".into(), first_live);
                            }
                            resyncs.push(now);
                            tracing::warn!("{upper}: book sequence gap, resubscribing");
                            let mut ok = true;
                            for m in msgs {
                                ok &= ws.send(Message::Text(m.into())).await.is_ok();
                            }
                            if !ok {
                                break failed("socket write failed".into(), first_live);
                            }
                            out.push(FeedEvent::Status(ConnState::Syncing, "Resyncing order book...".into()));
                            snapshot_deadline = Some(now + SNAPSHOT_TIMEOUT);
                        }
                        Outcome::Refused(msg) => break failed(format!("refused: {msg}"), first_live),
                        Outcome::Nothing => {}
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => last_frame = Instant::now(),
                Some(Ok(Message::Close(_))) | None => break failed("socket closed".into(), first_live),
                Some(Err(e)) => break failed(format!("socket error: {e}"), first_live),
                Some(Ok(_)) => {}
            },
        }
        if !out.is_empty() {
            let mut changed = false;
            {
                let mut st = lock(shared);
                for ev in out.drain(..) {
                    changed |= st.apply(ev);
                }
            }
            if changed {
                wake.data();
            } else {
                wake.flush();
            }
        }
    };
    if let Some(p) = poller {
        p.abort();
    }
    if matches!(end, End::Shutdown) {
        set_conn(shared, ConnState::Stopped, "Stopped");
    }
    end
}
