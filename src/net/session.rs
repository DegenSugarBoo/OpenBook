//! Binance market-data session (USD-M, COIN-M, spot): sockets, timers, reconnects.
//!
//! One tokio task owns both sockets (depth on `/public`, everything else on
//! `/market`) and drives them with a single `select!` together with the
//! shutdown signal, the stale-feed watchdog, the REST snapshot result and the
//! slow timers (open interest, clock sync, housekeeping). A failed connection
//! is retried forever with exponential backoff plus jitter.
//!
//! Book rules live in [`BinanceBook`]; everything reaches the shared state as
//! normalized [`FeedEvent`]s through [`SharedState::apply`].

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{interval_at, sleep, sleep_until, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;

use super::binance::{self, MarketEvent, Product};
use super::binance_book::{BinanceBook, Step};
use super::http::{self, now_ms};
use super::{backoff_ms, jitter, lock, OnData, Shutdown, Wake};
use crate::market::{FeedEvent, Instrument};
use crate::models::*;

/// No depth frame for this long: probe with a ping.
const WATCHDOG: Duration = Duration::from_secs(5);
/// Extra time for the pong before the connection is declared dead.
const PING_GRACE: Duration = Duration::from_secs(5);
/// Snapshot applied but no bridging event for this long: take a new snapshot.
const BRIDGE_TIMEOUT: Duration = Duration::from_secs(3);
const OI_PERIOD: Duration = Duration::from_secs(10);
const TIME_PERIOD: Duration = Duration::from_secs(60);
const HOUSEKEEP_PERIOD: Duration = Duration::from_millis(50);
/// Binance cuts futures sockets after 24 h; rotate before that.
const ROTATE_AFTER: Duration = Duration::from_secs(23 * 3600 + 30 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection that stayed up this long resets the backoff attempt counter.
const HEALTHY_AFTER: Duration = Duration::from_secs(10);
const MAX_RESYNCS_PER_MINUTE: usize = 4;
const MAX_SNAPSHOT_FAILURES: u32 = 3;

fn set_conn(shared: &Mutex<SharedState>, conn: ConnState, msg: impl Into<String>) {
    lock(shared).apply(FeedEvent::Status(conn, msg.into()));
}

fn clock_event((local_before, local_after, server): (i64, i64, i64)) -> FeedEvent {
    FeedEvent::ClockSample {
        local_before,
        local_after,
        server,
    }
}

/// Persistent across reconnects within one session.
#[derive(Default)]
struct Aux {
    instrument: Option<Instrument>,
    last_oi: Option<Instant>,
    last_time: Option<Instant>,
}

enum ConnEnd {
    Shutdown,
    /// Planned rotation: reconnect immediately.
    Rotate,
    Failed {
        reason: String,
        live_for: Option<Duration>,
    },
}

/// Runs until shutdown. Never returns on network errors.
pub async fn run_session(
    product: Product,
    symbol: String,
    shared: Arc<Mutex<SharedState>>,
    shutdown: Shutdown,
    on_data: Option<OnData>,
) {
    let symbol = symbol.trim().to_lowercase();
    let upper = symbol.to_uppercase();
    let mut wake = Wake::new(on_data);
    let mut aux = Aux::default();
    let mut attempt: u32 = 0;

    set_conn(
        &shared,
        ConnState::Connecting,
        format!("Connecting to {upper}..."),
    );

    loop {
        if shutdown.is_set() {
            break;
        }

        // exchangeInfo: once per process; retried here until it succeeds.
        if aux.instrument.is_none() {
            tokio::select! {
                _ = shutdown.wait() => break,
                r = http::exchange_info(product, &upper) => match r {
                    Ok(info) => match binance::instrument(product, &info, &upper) {
                        Some(inst) => {
                            lock(&shared).apply(FeedEvent::Instrument(inst.clone()));
                            aux.instrument = Some(inst);
                        }
                        None => {
                            set_conn(&shared, ConnState::Stopped, format!("Unknown symbol {upper}"));
                            return;
                        }
                    },
                    Err(e) => tracing::warn!("exchangeInfo failed: {e}"),
                },
            }
        }

        let Some(instrument) = aux.instrument.clone() else {
            continue;
        };
        let outcome = run_connection(
            product, &symbol, &upper, instrument, &shared, &shutdown, &mut wake, &mut aux,
        )
        .await;
        match outcome {
            ConnEnd::Shutdown => break,
            ConnEnd::Rotate => {
                attempt = 0;
                continue;
            }
            ConnEnd::Failed { reason, live_for } => {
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

fn due_in(last: Option<Instant>, period: Duration) -> Duration {
    match last {
        Some(t) => (t + period).saturating_duration_since(Instant::now()),
        None => Duration::ZERO,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_connection(
    product: Product,
    symbol: &str,
    upper: &str,
    instrument: Instrument,
    shared: &Arc<Mutex<SharedState>>,
    shutdown: &Shutdown,
    wake: &mut Wake,
    aux: &mut Aux,
) -> ConnEnd {
    set_conn(
        shared,
        ConnState::Connecting,
        format!("Connecting to {upper}..."),
    );

    // Clock offset before anything is stamped with exchange time.
    if due_in(aux.last_time, TIME_PERIOD).is_zero() {
        tokio::select! {
            _ = shutdown.wait() => return ConnEnd::Shutdown,
            r = http::fetch_time_sample(product) => match r {
                Ok(sample) => {
                    aux.last_time = Some(Instant::now());
                    lock(shared).apply(clock_event(sample));
                }
                Err(e) => tracing::warn!("time sync failed: {e}"),
            },
        }
    }

    let depth_url = product.depth_ws_url(symbol);
    let market_url = product.market_ws_url(symbol);
    let connect = async {
        tokio::time::timeout(CONNECT_TIMEOUT, async {
            tokio::try_join!(
                super::dns::ws_connect(depth_url.as_str()),
                super::dns::ws_connect(market_url.as_str())
            )
        })
        .await
    };
    let (mut depth_ws, mut market_ws) = tokio::select! {
        _ = shutdown.wait() => return ConnEnd::Shutdown,
        r = connect => match r {
            Ok(Ok(((d, _), (m, _)))) => (d, m),
            Ok(Err(e)) => return ConnEnd::Failed { reason: format!("WebSocket error: {e}"), live_for: None },
            Err(_) => return ConnEnd::Failed { reason: "WebSocket connect timeout".into(), live_for: None },
        },
    };

    set_conn(
        shared,
        ConnState::Syncing,
        "Connected. Fetching snapshot...",
    );

    let mut c = Conn {
        product,
        upper,
        shared,
        wake,
        aux,
        book: BinanceBook::new(instrument, product.seq_rule()),
        out: Vec::new(),
        resyncs: VecDeque::new(),
        snap_failures: 0,
        pending_snapshot: None,
        tasks: JoinSet::new(),
        bridge_deadline: None,
        first_live: None,
    };
    c.request_snapshot(Duration::ZERO);

    let now = Instant::now();
    let mut housekeeping = interval_at(now + HOUSEKEEP_PERIOD, HOUSEKEEP_PERIOD);
    housekeeping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Open interest: never before 2 s in (book and mark are empty until then).
    let mut oi_iv = interval_at(
        now + due_in(c.aux.last_oi, OI_PERIOD).max(Duration::from_secs(2)),
        OI_PERIOD,
    );
    oi_iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut time_iv = interval_at(now + due_in(c.aux.last_time, TIME_PERIOD), TIME_PERIOD);
    time_iv.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let rotate_at = now + ROTATE_AFTER;
    let mut last_depth_frame = now;
    let mut pinged = false;

    let outcome = loop {
        let watchdog_at = last_depth_frame
            + if pinged {
                WATCHDOG + PING_GRACE
            } else {
                WATCHDOG
            };
        let bridge_at = c.bridge_deadline;

        tokio::select! {
            _ = shutdown.wait() => break ConnEnd::Shutdown,
            _ = sleep_until(rotate_at) => break ConnEnd::Rotate,
            _ = sleep_until(watchdog_at) => {
                if pinged {
                    break c.failed("no depth data for 10 s");
                }
                pinged = true;
                if depth_ws.send(Message::Ping(Default::default())).await.is_err() {
                    break c.failed("depth socket write failed");
                }
            }
            msg = depth_ws.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    last_depth_frame = Instant::now();
                    pinged = false;
                    if let Some(MarketEvent::Depth(update)) = binance::decode_market_frame(&text, now_ms()) {
                        let step = c.book.on_depth(update, &mut c.out);
                        if let Err(e) = c.after_depth(step == Step::Gap) {
                            break c.failed(&e);
                        }
                    }
                }
                Some(Ok(Message::Pong(_) | Message::Ping(_))) => {
                    last_depth_frame = Instant::now();
                    pinged = false;
                }
                Some(Ok(Message::Close(_))) | None => break c.failed("depth socket closed"),
                Some(Err(e)) => break c.failed(&format!("depth socket error: {e}")),
                Some(Ok(_)) => {}
            },
            msg = market_ws.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    if let Some(ev) = binance::decode_market_frame(&text, now_ms()) {
                        if let Some(ev) = c.book.market_event(ev) {
                            c.out.push(ev);
                            c.commit();
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => break c.failed("market socket closed"),
                Some(Err(e)) => break c.failed(&format!("market socket error: {e}")),
                Some(Ok(_)) => {}
            },
            res = async {
                match c.pending_snapshot.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            } => {
                c.pending_snapshot = None;
                let result = res.unwrap_or_else(|_| Err("snapshot task aborted".to_string()));
                if let Err(e) = c.on_snapshot_result(result) {
                    break c.failed(&e);
                }
            }
            _ = async {
                match bridge_at {
                    Some(t) => sleep_until(t).await,
                    None => std::future::pending().await,
                }
            } => {
                tracing::warn!("{upper}: no bridging event within {BRIDGE_TIMEOUT:?}, re-snapshotting");
                c.book.reset(None);
                if let Err(e) = c.begin_resync() {
                    break c.failed(&e);
                }
            }
            _ = housekeeping.tick() => c.housekeeping(),
            _ = oi_iv.tick() => c.spawn_open_interest(),
            _ = time_iv.tick() => c.spawn_time_sync(),
        }
    };

    if matches!(outcome, ConnEnd::Shutdown) {
        set_conn(shared, ConnState::Stopped, "Stopped");
    }
    outcome
}

/// State of the live connection.
struct Conn<'a> {
    product: Product,
    upper: &'a str,
    shared: &'a Arc<Mutex<SharedState>>,
    wake: &'a mut Wake,
    aux: &'a mut Aux,
    book: BinanceBook,
    /// Events produced by `book`, applied under one lock by `commit`.
    out: Vec<FeedEvent>,
    resyncs: VecDeque<Instant>,
    snap_failures: u32,
    pending_snapshot: Option<oneshot::Receiver<Result<RestDepthResponse, String>>>,
    /// Detached REST work (snapshot, OI, time). Dropped with the connection.
    tasks: JoinSet<()>,
    bridge_deadline: Option<Instant>,
    first_live: Option<Instant>,
}

impl Conn<'_> {
    fn failed(&self, reason: &str) -> ConnEnd {
        ConnEnd::Failed {
            reason: reason.to_string(),
            live_for: self.first_live.map(|t| t.elapsed()),
        }
    }

    /// Applies pending events under one lock and wakes the UI if needed.
    fn commit(&mut self) {
        if self.out.is_empty() {
            return;
        }
        let mut changed = false;
        {
            let mut st = lock(self.shared);
            for ev in self.out.drain(..) {
                changed |= st.apply(ev);
            }
        }
        if changed {
            self.wake.data();
        }
    }

    fn request_snapshot(&mut self, delay: Duration) {
        let (tx, rx) = oneshot::channel();
        self.pending_snapshot = Some(rx);
        let upper = self.upper.to_string();
        let product = self.product;
        self.tasks.spawn(async move {
            if !delay.is_zero() {
                sleep(delay).await;
            }
            let _ = tx.send(http::fetch_depth_snapshot(product, &upper).await);
        });
    }

    /// The book was reset: fetch a new snapshot, within the resync budget.
    fn begin_resync(&mut self) -> Result<(), String> {
        self.commit();
        self.bridge_deadline = None;
        let now = Instant::now();
        self.resyncs
            .retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        if self.resyncs.len() >= MAX_RESYNCS_PER_MINUTE {
            return Err("too many resyncs".to_string());
        }
        let delay = if self.resyncs.is_empty() {
            Duration::ZERO
        } else {
            Duration::from_secs(1)
        };
        self.resyncs.push_back(now);
        set_conn(self.shared, ConnState::Syncing, "Resyncing order book...");
        self.request_snapshot(delay);
        Ok(())
    }

    /// Bookkeeping after the book consumed diffs.
    fn after_depth(&mut self, gap: bool) -> Result<(), String> {
        if !self.book.is_bridging() {
            self.bridge_deadline = None;
        }
        if self.book.is_live() {
            self.first_live.get_or_insert_with(Instant::now);
        }
        if gap {
            tracing::warn!("{}: depth sequence gap, resyncing", self.upper);
            return self.begin_resync();
        }
        self.commit();
        Ok(())
    }

    fn on_snapshot_result(
        &mut self,
        result: Result<RestDepthResponse, String>,
    ) -> Result<(), String> {
        let snapshot = match result {
            Ok(s) => s,
            Err(e) => {
                self.snap_failures += 1;
                if self.snap_failures >= MAX_SNAPSHOT_FAILURES {
                    return Err(format!("snapshot failed: {e}"));
                }
                tracing::warn!("{}: snapshot failed: {e}", self.upper);
                self.request_snapshot(Duration::from_secs(self.snap_failures as u64));
                return Ok(());
            }
        };
        self.snap_failures = 0;
        self.bridge_deadline = Some(Instant::now() + BRIDGE_TIMEOUT);
        let gap = self.book.on_snapshot(&snapshot, &mut self.out);
        self.after_depth(gap)?;
        self.wake.data();
        Ok(())
    }

    /// Periodic prune/flush work (replaces the old 5 ms poll loop).
    fn housekeeping(&mut self) {
        self.out.push(FeedEvent::Tick { now_ms: now_ms() });
        self.commit();
        self.wake.flush();
    }

    fn spawn_open_interest(&mut self) {
        self.aux.last_oi = Some(Instant::now());
        if !self.product.has_open_interest() {
            return;
        }
        let product = self.product;
        let shared = Arc::clone(self.shared);
        let upper = self.upper.to_string();
        let inst = self.book.instrument().clone();
        self.tasks.spawn(async move {
            match http::fetch_open_interest(product, &upper).await {
                Ok((qty, ts)) => {
                    let mut st = lock(&shared);
                    let px = st.mark.mark_price;
                    st.apply(FeedEvent::OpenInterest {
                        ts_ms: ts,
                        base_qty: inst.base_qty(px, qty),
                    });
                }
                Err(e) => tracing::debug!("{upper}: open interest failed: {e}"),
            }
        });
    }

    fn spawn_time_sync(&mut self) {
        self.aux.last_time = Some(Instant::now());
        let shared = Arc::clone(self.shared);
        let product = self.product;
        self.tasks.spawn(async move {
            match http::fetch_time_sample(product).await {
                Ok(sample) => {
                    lock(&shared).apply(clock_event(sample));
                }
                Err(e) => tracing::debug!("time sync failed: {e}"),
            }
        });
    }
}
