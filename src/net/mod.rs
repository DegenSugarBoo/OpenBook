//! Network layer: Binance USD-M futures market data.
//!
//! * `binance`    URLs, wire decoding (typed, single pass) and instruments
//! * `binance_book` Binance book rules over decoded frames, no I/O
//! * `bybit`      Bybit v5 decoding, instruments and book rules, no I/O
//! * `hyperliquid` Hyperliquid decoding, instruments and book rules, no I/O
//! * `push_session` socket task for single-socket venues (Bybit, Hyperliquid)
//! * `depth_sync` pure snapshot/diff state machine
//! * `http`       shared `reqwest::Client` and REST calls
//! * `session`    per-symbol task: connect, sync, run, reconnect with backoff
//! * `tickers`    picker feed (`!miniTicker@arr` plus catalog)
//!
//! All sessions run as tasks on one process-wide tokio runtime.

pub mod binance;
pub mod binance_book;
pub mod bybit;
pub mod catalogs;
pub mod combine;
pub mod depth_sync;
pub mod dns;
pub mod http;
pub mod hyperliquid;
pub mod push_session;
pub mod session;
pub mod tickers;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::market::{FeedEvent, MarketId};
use crate::models::{ConnState, PickerSharedState, SharedState};

/// Callback invoked (throttled) when new data was applied, so the UI can
/// repaint on data instead of on a timer.
pub type OnData = Arc<dyn Fn() + Send + Sync>;

/// Minimum spacing between `OnData` calls.
pub const WAKE_MIN_INTERVAL: Duration = Duration::from_millis(8);

/// Reconnect delay bounds.
pub const BACKOFF_MIN_MS: u64 = 500;
pub const BACKOFF_MAX_MS: u64 = 15_000;

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// The shared networking runtime (created on first use).
pub fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("openbook-net")
            .enable_all()
            .build()
            .expect("failed to create tokio runtime")
    })
}

/// Cooperative shutdown signal. Either a watch channel (preferred; wakes the
/// session immediately) or a legacy `AtomicBool` that is checked every 100 ms.
#[derive(Clone)]
pub struct Shutdown(ShutdownInner);

#[derive(Clone)]
enum ShutdownInner {
    Watch(tokio::sync::watch::Receiver<bool>),
    Flag(Arc<AtomicBool>),
}

/// Owner side of a [`Shutdown`] watch signal. Dropping it also shuts down.
#[allow(dead_code)]
pub struct ShutdownHandle(tokio::sync::watch::Sender<bool>);

#[allow(dead_code)]
impl ShutdownHandle {
    pub fn new() -> (Self, Shutdown) {
        let (tx, rx) = tokio::sync::watch::channel(false);
        (Self(tx), Shutdown(ShutdownInner::Watch(rx)))
    }

    pub fn trigger(&self) {
        let _ = self.0.send(true);
    }

    pub fn subscribe(&self) -> Shutdown {
        Shutdown(ShutdownInner::Watch(self.0.subscribe()))
    }
}

impl From<Arc<AtomicBool>> for Shutdown {
    fn from(flag: Arc<AtomicBool>) -> Self {
        Shutdown(ShutdownInner::Flag(flag))
    }
}

impl Shutdown {
    pub fn is_set(&self) -> bool {
        match &self.0 {
            ShutdownInner::Watch(rx) => *rx.borrow(),
            ShutdownInner::Flag(f) => f.load(Ordering::Relaxed),
        }
    }

    /// Resolves once shutdown was requested (cancel-safe).
    pub async fn wait(&self) {
        match &self.0 {
            ShutdownInner::Watch(rx) => {
                let mut rx = rx.clone();
                // Err means the sender was dropped: treat as shutdown.
                let _ = rx.wait_for(|v| *v).await;
            }
            ShutdownInner::Flag(f) => {
                while !f.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
}

/// Throttled UI wake-up: at most one `OnData` call per `WAKE_MIN_INTERVAL`.
/// Calls dropped by the throttle are remembered and delivered by `flush`.
pub struct Wake {
    cb: Option<OnData>,
    last: Option<Instant>,
    dirty: bool,
}

impl Wake {
    pub fn new(cb: Option<OnData>) -> Self {
        Self {
            cb,
            last: None,
            dirty: false,
        }
    }

    /// New data was applied.
    pub fn data(&mut self) {
        self.dirty = true;
        self.fire_at(Instant::now());
    }

    /// Deliver a throttled-away wake-up (call from a periodic tick).
    pub fn flush(&mut self) {
        if self.dirty {
            self.fire_at(Instant::now());
        }
    }

    /// Returns true when the callback ran.
    pub fn fire_at(&mut self, now: Instant) -> bool {
        if !self.dirty {
            return false;
        }
        if let Some(last) = self.last {
            if now.saturating_duration_since(last) < WAKE_MIN_INTERVAL {
                return false;
            }
        }
        self.dirty = false;
        self.last = Some(now);
        if let Some(cb) = &self.cb {
            cb();
        }
        true
    }
}

/// Reconnect delay for the given attempt (1-based). Exponential from 0.5 s,
/// capped at 15 s. `jitter` in `[0,1]` adds up to 25% before the cap.
pub fn backoff_ms(attempt: u32, jitter: f64) -> u64 {
    let exp = attempt.saturating_sub(1).min(16);
    let base = BACKOFF_MIN_MS.saturating_mul(1u64 << exp);
    let jittered = (base as f64 * (1.0 + 0.25 * jitter.clamp(0.0, 1.0))) as u64;
    jittered.clamp(BACKOFF_MIN_MS, BACKOFF_MAX_MS)
}

/// Cheap xorshift jitter in `[0,1)`; no `rand` dependency needed.
pub fn jitter() -> f64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut x = STATE.load(Ordering::Relaxed);
    if x == 0 {
        x = http::now_ms().wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    STATE.store(x, Ordering::Relaxed);
    (x >> 11) as f64 / (1u64 << 53) as f64
}

/// A finite number from a venue's decimal string.
fn num(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Poison-tolerant lock: a panic on another thread must not take the UI down.
pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A connection that stayed up this long resets the backoff attempt counter.
const HEALTHY_AFTER: Duration = Duration::from_secs(10);

fn set_conn(shared: &Mutex<SharedState>, conn: ConnState, msg: impl Into<String>) {
    lock(shared).apply(FeedEvent::Status(conn, msg.into()));
}

/// How a market-data connection ended.
enum ConnEnd {
    Shutdown,
    /// Planned rotation: reconnect immediately.
    Rotate,
    Failed {
        reason: String,
        live_for: Option<Duration>,
    },
}

/// Handles the end of a connection. A failure counts as an attempt (reset
/// after a healthy run), shows the countdown and waits out the backoff.
/// Returns false when the session should stop.
async fn reconnect(
    end: ConnEnd,
    shared: &Mutex<SharedState>,
    shutdown: &Shutdown,
    attempt: &mut u32,
    upper: &str,
) -> bool {
    let (reason, live_for) = match end {
        ConnEnd::Shutdown => return false,
        ConnEnd::Rotate => {
            *attempt = 0;
            return true;
        }
        ConnEnd::Failed { reason, live_for } => (reason, live_for),
    };
    if live_for.is_some_and(|d| d >= HEALTHY_AFTER) {
        *attempt = 0;
    }
    *attempt = attempt.saturating_add(1);
    let attempt = *attempt;
    let delay = backoff_ms(attempt, jitter());
    tracing::warn!("{upper}: {reason}; retry #{attempt} in {delay} ms");
    set_conn(
        shared,
        ConnState::Reconnecting {
            attempt,
            retry_at_ms: http::now_ms() + delay,
        },
        format!(
            "Reconnecting in {:.1}s (attempt {attempt}): {reason}",
            delay as f64 / 1000.0
        ),
    );
    tokio::select! {
        _ = shutdown.wait() => false,
        _ = tokio::time::sleep(Duration::from_millis(delay)) => true,
    }
}

/// Spawn the market-data session for `id` on the shared runtime. It runs
/// (reconnecting forever) until `shutdown` fires. `on_data` is invoked,
/// throttled, whenever depth or trade data was applied.
pub fn spawn_market_task(
    id: &MarketId,
    shared: Arc<Mutex<SharedState>>,
    shutdown: impl Into<Shutdown>,
    on_data: Option<OnData>,
) {
    let shutdown = shutdown.into();
    let symbol = id.symbol.to_lowercase();
    if let Some(product) = binance::Product::of(id.venue) {
        runtime().spawn(session::run_session(
            product, symbol, shared, shutdown, on_data,
        ));
    } else {
        runtime().spawn(push_session::run_session(
            id.venue,
            id.symbol.clone(),
            shared,
            shutdown,
            on_data,
        ));
    }
}

/// Spawn the combiner for a combined market over `sources`.
pub fn spawn_combiner(
    id: &MarketId,
    sources: Vec<(MarketId, Arc<Mutex<SharedState>>)>,
    shared: Arc<Mutex<SharedState>>,
    shutdown: impl Into<Shutdown>,
    on_data: Option<OnData>,
) {
    let combiner = combine::Combiner::new(id.clone(), sources);
    runtime().spawn(combine::run_combiner(
        combiner,
        shared,
        shutdown.into(),
        on_data,
    ));
}

/// Spawn the symbol-picker catalog for `venue` on the shared runtime.
pub fn spawn_catalog_task(
    venue: crate::market::Venue,
    picker_state: Arc<Mutex<PickerSharedState>>,
    shutdown: impl Into<Shutdown>,
    on_data: Option<OnData>,
) {
    let shutdown = shutdown.into();
    if venue == crate::market::Venue::BinanceUsdm {
        runtime().spawn(tickers::run_ticker_session(picker_state, shutdown, on_data));
    } else {
        runtime().spawn(catalogs::run_catalog(
            venue,
            picker_state,
            shutdown,
            on_data,
        ));
    }
}

/// Spawn the symbol-picker ticker feed on the shared runtime.
pub fn spawn_ticker_task(
    picker_state: Arc<Mutex<PickerSharedState>>,
    shutdown: impl Into<Shutdown>,
    on_data: Option<OnData>,
) {
    let shutdown = shutdown.into();
    runtime().spawn(tickers::run_ticker_session(picker_state, shutdown, on_data));
}

#[cfg(test)]
#[path = "../../tests/unit/net_tests.rs"]
mod tests;
