//! Per-symbol market-data session.
//!
//! One tokio task owns both sockets (depth on `/public`, everything else on
//! `/market`) and drives them with a single `select!` together with the
//! shutdown signal, the stale-feed watchdog, the REST snapshot result and the
//! slow timers (open interest, clock sync, housekeeping). A failed connection
//! is retried forever with exponential backoff plus jitter.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{interval_at, sleep, sleep_until, Instant, MissedTickBehavior};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::binance::{self, MarketEvent, DEFAULT_PRICE_DECIMALS, DEFAULT_TICK_SIZE};
use super::depth_sync::{DepthSync, SyncAction};
use super::http::{self, now_ms};
use super::{backoff_ms, jitter, lock, OnData, Shutdown, Wake};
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
const BUFFER_CAP: usize = 20_000;

/// Write a connection transition into the shared state (also keeps the legacy
/// `connected` / `status_msg` fields in step).
fn write_conn(st: &mut SharedState, conn: ConnState, msg: String) {
    st.connected = conn == ConnState::Live;
    st.status_msg = msg;
    st.conn = conn;
    st.conn_epoch = st.conn_epoch.wrapping_add(1);
}

fn set_conn(shared: &Mutex<SharedState>, conn: ConnState, msg: impl Into<String>) {
    write_conn(&mut lock(shared), conn, msg.into());
}

pub(crate) fn apply_depth_update(state: &mut SharedState, update: &WsDepthUpdate) {
    let tick_size = state.tick_size;
    state.order_book.apply_update(update);
    state
        .order_book
        .prune_to_max_levels(ORDER_BOOK_MAX_LEVELS_PER_SIDE);
    state.depth_epoch = state.depth_epoch.wrapping_add(1);
    // Metrics hook: post-update book + exchange event time + local receive time.
    state
        .metrics
        .on_depth(&state.order_book, update.event_time, now_ms(), tick_size);
    state
        .micro_metrics
        .on_depth_epoch_advance(update.event_time, state.depth_epoch, tick_size);

    // Sample one compact heatmap column per DEPTH_COLUMN_INTERVAL_MS.
    let SharedState {
        depth_history,
        order_book,
        depth_history_epoch,
        ..
    } = state;
    if depth_history.on_book_update(update.event_time, order_book) {
        *depth_history_epoch = depth_history_epoch.wrapping_add(1);
    }
}

fn book_mid(book: &OrderBook) -> f64 {
    match (book.bids.keys().next_back(), book.asks.keys().next()) {
        (Some(b), Some(a)) => (b.0 + a.0) / 2.0,
        _ => 0.0,
    }
}

/// Feed one `/fapi/v1/time` sample into the metrics engine and mirror the
/// resulting best offset into the order book.
fn apply_time_sample(shared: &Mutex<SharedState>, sample: (i64, i64, i64)) {
    let mut st = lock(shared);
    st.metrics.add_offset_sample(sample.0, sample.1, sample.2);
    st.order_book.clock_offset = st.metrics.clock_offset().unwrap_or(0);
}

/// Persistent across reconnects within one session.
#[derive(Default)]
struct Aux {
    tick: Option<(f64, usize)>,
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
        if aux.tick.is_none() {
            tokio::select! {
                _ = shutdown.wait() => break,
                r = http::exchange_info() => match r {
                    Ok(info) => {
                        if info.symbols.iter().all(|s| s.symbol != upper) {
                            set_conn(&shared, ConnState::Stopped, format!("Unknown symbol {upper}"));
                            return;
                        }
                        aux.tick = Some(
                            binance::tick_for_symbol(&info, &upper)
                                .unwrap_or((DEFAULT_TICK_SIZE, DEFAULT_PRICE_DECIMALS)),
                        );
                    }
                    Err(e) => tracing::warn!("exchangeInfo failed: {e}"),
                },
            }
        }

        let outcome =
            run_connection(&symbol, &upper, &shared, &shutdown, &mut wake, &mut aux).await;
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

async fn run_connection(
    symbol: &str,
    upper: &str,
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
            r = http::fetch_time_sample() => match r {
                Ok(sample) => {
                    aux.last_time = Some(Instant::now());
                    apply_time_sample(shared, sample);
                }
                Err(e) => tracing::warn!("time sync failed: {e}"),
            },
        }
    }

    let depth_url = binance::depth_ws_url(symbol);
    let market_url = binance::market_ws_url(symbol);
    let connect = async {
        tokio::time::timeout(CONNECT_TIMEOUT, async {
            tokio::try_join!(connect_async(&depth_url), connect_async(&market_url))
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
        upper,
        shared,
        wake,
        aux,
        sync: DepthSync::new(),
        buffer: Vec::new(),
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
                        if let Err(e) = c.on_depth(update) {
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
                        c.on_market(ev);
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
                if let Err(e) = c.begin_resync(None) {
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
    upper: &'a str,
    shared: &'a Arc<Mutex<SharedState>>,
    wake: &'a mut Wake,
    aux: &'a mut Aux,
    sync: DepthSync,
    /// Raw diffs received while no snapshot is applied.
    buffer: Vec<WsDepthUpdate>,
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

    fn request_snapshot(&mut self, delay: Duration) {
        let (tx, rx) = oneshot::channel();
        self.pending_snapshot = Some(rx);
        let upper = self.upper.to_string();
        self.tasks.spawn(async move {
            if !delay.is_zero() {
                sleep(delay).await;
            }
            let _ = tx.send(http::fetch_depth_snapshot(&upper).await);
        });
    }

    /// Drop sync state, keep recent events, fetch a new snapshot.
    fn begin_resync(&mut self, trigger: Option<WsDepthUpdate>) -> Result<(), String> {
        self.sync.reset();
        self.bridge_deadline = None;
        self.buffer.clear();
        self.buffer.extend(trigger);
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
        {
            let mut st = lock(self.shared);
            let msg = "Resyncing order book...".to_string();
            write_conn(&mut st, ConnState::Syncing, msg);
        }
        self.request_snapshot(delay);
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
        let id = snapshot.last_update_id;
        let (tick_size, price_decimals) = self
            .aux
            .tick
            .unwrap_or((DEFAULT_TICK_SIZE, DEFAULT_PRICE_DECIMALS));
        {
            let mut st = lock(self.shared);
            let offset = st.metrics.clock_offset();
            st.order_book.apply_snapshot(&snapshot);
            st.order_book.clock_offset = offset.unwrap_or(0);
            if offset.is_none() {
                st.latency_ms = -1;
            }
            st.tick_size = tick_size;
            st.price_decimals = price_decimals;
            st.depth_epoch = st.depth_epoch.wrapping_add(1);
            st.depth_history_epoch = st.depth_history_epoch.wrapping_add(1);
            st.trade_epoch = st.trade_epoch.wrapping_add(1);
            {
                // Column timestamps are exchange event times: seed on that clock.
                let now = (now_ms() as i64 - offset.unwrap_or(0)).max(0) as u64;
                let SharedState {
                    depth_history,
                    order_book,
                    ..
                } = &mut *st;
                depth_history.reset_from_book(order_book, now);
            }
            st.metrics.reset();
            st.micro_metrics.reset_fill_kill();
            st.sync_micro_epochs();
            write_conn(&mut st, ConnState::Syncing, "Syncing...".to_string());
        }
        self.sync.on_snapshot(id);
        self.bridge_deadline = Some(Instant::now() + BRIDGE_TIMEOUT);
        // Replay everything buffered meanwhile through the state machine.
        for update in std::mem::take(&mut self.buffer) {
            self.on_depth(update)?;
        }
        self.wake.data();
        Ok(())
    }

    fn on_depth(&mut self, update: WsDepthUpdate) -> Result<(), String> {
        match self.sync.on_event(&update) {
            SyncAction::Buffered => {
                if self.buffer.len() >= BUFFER_CAP {
                    self.buffer.drain(..BUFFER_CAP / 2);
                }
                self.buffer.push(update);
            }
            SyncAction::Skip => {}
            SyncAction::Gap => {
                tracing::warn!("{}: depth sequence gap, resyncing", self.upper);
                self.begin_resync(Some(update))?;
            }
            SyncAction::Apply => {
                let first = self.bridge_deadline.is_some();
                self.bridge_deadline = None;
                self.first_live.get_or_insert_with(Instant::now);
                {
                    let mut st = lock(self.shared);
                    let offset = st.metrics.clock_offset();
                    apply_depth_update(&mut st, &update);
                    st.latency_ms = offset
                        .map(|o| (now_ms() as i64 - update.event_time as i64 - o).max(0))
                        .unwrap_or(-1);
                    if first {
                        let msg = if offset.is_some() {
                            "Live"
                        } else {
                            "Live (latency N/A)"
                        };
                        write_conn(&mut st, ConnState::Live, msg.to_string());
                    }
                }
                self.wake.data();
            }
        }
        Ok(())
    }

    fn on_market(&mut self, event: MarketEvent) {
        match event {
            MarketEvent::Trade(trade) => {
                let live = self.sync.is_live();
                {
                    let mut st = lock(self.shared);
                    let depth_epoch = st.depth_epoch;
                    let tick_size = st.tick_size;
                    let SharedState {
                        order_book,
                        trade_history,
                        trade_epoch,
                        fill_kill_epoch,
                        cumulative_epoch,
                        micro_metrics,
                        metrics,
                        ..
                    } = &mut *st;
                    if live {
                        metrics.on_trade(&trade);
                        micro_metrics.on_trade(&trade, depth_epoch, tick_size, order_book);
                    }
                    trade_history.add_trade(trade);
                    *trade_epoch = trade_epoch.wrapping_add(1);
                    *fill_kill_epoch = micro_metrics.fill_kill_epoch;
                    *cumulative_epoch = micro_metrics.cumulative_epoch;
                }
                self.wake.data();
            }
            MarketEvent::Liquidation(l) => {
                lock(self.shared)
                    .metrics
                    .on_liquidation(l.ts_ms, l.side_is_sell, l.price, l.qty);
            }
            MarketEvent::Mark(m) => {
                lock(self.shared).mark = m;
            }
            MarketEvent::Depth(_) => {}
        }
    }

    /// Periodic prune/flush work (replaces the old 5 ms poll loop).
    fn housekeeping(&mut self) {
        if self.sync.is_live() {
            let now_ms = now_ms();
            let mut st = lock(self.shared);
            if st.trade_history.prune_now(now_ms) > 0 {
                st.trade_epoch = st.trade_epoch.wrapping_add(1);
            }
            st.metrics.tick(now_ms);
            let depth_epoch = st.depth_epoch;
            let tick_size = st.tick_size;
            st.micro_metrics
                .flush_fill_kill_if_needed(now_ms, depth_epoch, tick_size);
            st.micro_metrics.prune_rolling_window(now_ms);
            st.micro_metrics.sample_cumulative(now_ms);
            st.sync_micro_epochs();
        }
        self.wake.flush();
    }

    fn spawn_open_interest(&mut self) {
        self.aux.last_oi = Some(Instant::now());
        let shared = Arc::clone(self.shared);
        let upper = self.upper.to_string();
        self.tasks.spawn(async move {
            match http::fetch_open_interest(&upper).await {
                Ok((qty, ts)) => {
                    let mut st = lock(&shared);
                    let px = if st.mark.mark_price > 0.0 {
                        st.mark.mark_price
                    } else {
                        book_mid(&st.order_book)
                    };
                    st.oi.push(ts, qty, px);
                }
                Err(e) => tracing::debug!("{upper}: open interest failed: {e}"),
            }
        });
    }

    fn spawn_time_sync(&mut self) {
        self.aux.last_time = Some(Instant::now());
        let shared = Arc::clone(self.shared);
        self.tasks.spawn(async move {
            match http::fetch_time_sample().await {
                Ok(sample) => apply_time_sample(&shared, sample),
                Err(e) => tracing::debug!("time sync failed: {e}"),
            }
        });
    }
}
