//! Combined markets: one asset summed across venues.
//!
//! A combiner task reads its source markets' shared states ten times a second.
//! It buckets every book onto a common tick (the coarsest source tick), sums
//! them into one book, forwards new trades and liquidations, and keeps each
//! venue's own bucketed book in [`SharedState::sources`]. The UI can then show
//! the cumulative book and each venue's share of it side by side.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::{interval, MissedTickBehavior};

use super::http::now_ms;
use super::{lock, OnData, Shutdown, Wake};
use crate::market::{FeedEvent, Instrument, InstrumentKind, Level, MarketId, Venue};
use crate::models::{ConnState, SharedState, SourceBook};

const PERIOD: Duration = Duration::from_millis(100);
/// Levels kept per side per source after bucketing.
pub const MAX_LEVELS: usize = 600;

/// Sources for a combined symbol: `BTC` is the perps on every venue, and
/// `BTC+SPOT` adds the spot books.
pub fn sources_for(symbol: &str) -> Vec<MarketId> {
    let upper = symbol.trim().to_uppercase();
    let (base, spot) = match upper.strip_suffix("+SPOT") {
        Some(b) => (b.to_string(), true),
        None => (upper, false),
    };
    let usdt = format!("{base}USDT");
    let mut v = vec![
        MarketId::new(Venue::BinanceUsdm, &usdt),
        MarketId::new(Venue::BybitLinear, &usdt),
        MarketId::new(Venue::Hyperliquid, &base),
    ];
    if spot {
        v.push(MarketId::new(Venue::BinanceSpot, &usdt));
        v.push(MarketId::new(Venue::BybitSpot, &usdt));
    }
    v
}

/// Bucket index of `price`: bids round down, asks up, so venues never cross
/// inside one bucket.
fn bucket_of(price: f64, tick: f64, ask: bool) -> i64 {
    let x = price / tick;
    // Absorb float noise so 60000.0 / 0.1 lands on its own bucket.
    let x = (x * 1e6).round() / 1e6;
    if ask {
        x.ceil() as i64
    } else {
        x.floor() as i64
    }
}

/// Buckets best-first levels onto `tick`, best first, at most `max` buckets.
pub fn bucket_levels(
    levels: impl Iterator<Item = Level>,
    tick: f64,
    ask: bool,
    max: usize,
) -> Vec<Level> {
    let mut out: Vec<(i64, f64)> = Vec::new();
    for (p, q) in levels {
        let b = bucket_of(p, tick, ask);
        match out.last_mut() {
            Some(last) if last.0 == b => last.1 += q,
            _ => {
                if out.len() == max {
                    break;
                }
                out.push((b, q));
            }
        }
    }
    out.into_iter().map(|(b, q)| (b as f64 * tick, q)).collect()
}

/// Sums source sides into one map keyed by bucket index.
fn sum_side<'a>(sides: impl Iterator<Item = &'a [Level]>, tick: f64) -> HashMap<i64, f64> {
    let mut m = HashMap::new();
    for side in sides {
        for &(p, q) in side {
            *m.entry((p / tick).round() as i64).or_insert(0.0) += q;
        }
    }
    m
}

/// Delta turning `prev` into `next` (sizes of 0 delete); `prev` becomes `next`.
fn diff(prev: &mut HashMap<i64, f64>, next: HashMap<i64, f64>, tick: f64) -> Vec<Level> {
    let mut out = Vec::new();
    for (&k, &q) in &next {
        if prev.get(&k).is_none_or(|&old| (old - q).abs() > 1e-12) {
            out.push((k as f64 * tick, q));
        }
    }
    for &k in prev.keys() {
        if !next.contains_key(&k) {
            out.push((k as f64 * tick, 0.0));
        }
    }
    *prev = next;
    out
}

struct Source {
    id: MarketId,
    shared: Arc<Mutex<SharedState>>,
    seen_trades: u64,
    seen_liqs: u64,
}

/// What one read of a source produced.
struct Read {
    live: bool,
    status: String,
    mid: f64,
    best_bid: f64,
    best_ask: f64,
    latency: Option<(f64, f64)>,
    tick: Option<f64>,
    bids: Vec<Level>,
    asks: Vec<Level>,
    trades: Vec<crate::models::Trade>,
    liqs: Vec<crate::market::Liquidation>,
    mark: Option<crate::models::MarkInfo>,
    oi_qty: f64,
    clock_offset: i64,
}

/// Items pushed since `seen` (a running total), oldest first; `seen` catches up.
fn fresh<T: Clone>(items: &VecDeque<T>, total: u64, seen: &mut u64) -> Vec<T> {
    let new = (total.saturating_sub(*seen) as usize).min(items.len());
    *seen = total;
    items.iter().skip(items.len() - new).cloned().collect()
}

/// Per-venue books for the UI; `levels: false` publishes status only.
fn source_books(sources: &[Source], reads: &[Read], levels: bool) -> Vec<SourceBook> {
    let side = |l: &Vec<Level>| {
        if levels {
            Arc::new(l.clone())
        } else {
            Arc::default()
        }
    };
    sources
        .iter()
        .zip(reads)
        .map(|(s, r)| SourceBook {
            id: s.id.clone(),
            live: r.live,
            status: r.status.clone(),
            mid: r.mid,
            best_bid: r.best_bid,
            best_ask: r.best_ask,
            latency: r.latency,
            bids: side(&r.bids),
            asks: side(&r.asks),
        })
        .collect()
}

pub struct Combiner {
    id: MarketId,
    sources: Vec<Source>,
    tick: f64,
    bids: HashMap<i64, f64>,
    asks: HashMap<i64, f64>,
    live: bool,
    last_oi_ms: u64,
}

impl Combiner {
    pub fn new(id: MarketId, sources: Vec<(MarketId, Arc<Mutex<SharedState>>)>) -> Self {
        Self {
            id,
            sources: sources
                .into_iter()
                .map(|(id, shared)| Source {
                    id,
                    shared,
                    seen_trades: 0,
                    seen_liqs: 0,
                })
                .collect(),
            tick: 0.0,
            bids: HashMap::new(),
            asks: HashMap::new(),
            live: false,
            last_oi_ms: 0,
        }
    }

    fn read(src: &mut Source, tick: f64) -> Read {
        let st = lock(&src.shared);
        let live = st.conn == ConnState::Live;
        let book = &st.order_book;
        let (bids, asks) = if live && tick > 0.0 {
            (
                bucket_levels(
                    book.bids.iter().rev().map(|(p, q)| (p.0, *q)),
                    tick,
                    false,
                    MAX_LEVELS,
                ),
                bucket_levels(
                    book.asks.iter().map(|(p, q)| (p.0, *q)),
                    tick,
                    true,
                    MAX_LEVELS,
                ),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        let trades = fresh(
            &st.trade_history.trades,
            st.trade_history.total,
            &mut src.seen_trades,
        );
        let liqs = fresh(&st.liquidations, st.liquidation_total, &mut src.seen_liqs);
        let best_bid = book.best_bid().map_or(0.0, |(p, _)| p);
        let best_ask = book.best_ask().map_or(0.0, |(p, _)| p);
        let mid = if best_bid > 0.0 && best_ask > 0.0 {
            (best_bid + best_ask) / 2.0
        } else {
            0.0
        };
        let lat = st.metrics.latency();
        let latency = (lat.valid && !lat.stale).then_some((lat.median_ms, lat.p95_ms));
        Read {
            live,
            status: st.status_msg.clone(),
            mid,
            best_bid,
            best_ask,
            latency,
            tick: st.instrument.as_ref().map(|i| i.tick_size),
            bids,
            asks,
            trades,
            liqs,
            mark: (st.mark.mark_price > 0.0).then(|| st.mark.clone()),
            oi_qty: st.oi.oi_qty,
            clock_offset: book.clock_offset,
        }
    }

    /// New trades (time-ordered across venues) and liquidations.
    fn forward_flow(reads: &[Read], out: &mut Vec<FeedEvent>) {
        let mut trades: Vec<_> = reads
            .iter()
            .flat_map(|r| r.trades.iter().cloned())
            .collect();
        trades.sort_by_key(|t| t.timestamp_ms);
        out.extend(trades.into_iter().map(FeedEvent::Trade));
        out.extend(
            reads
                .iter()
                .flat_map(|r| r.liqs.iter().cloned())
                .map(FeedEvent::Liquidation),
        );
    }

    /// One pass: read every source and emit the combined events.
    pub fn step(&mut self, out: &mut Vec<FeedEvent>) -> Vec<SourceBook> {
        let tick = self.tick;
        let reads: Vec<Read> = self
            .sources
            .iter_mut()
            .map(|s| Self::read(s, tick))
            .collect();

        // Common tick: the coarsest tick of the sources that reported one.
        let new_tick = reads.iter().filter_map(|r| r.tick).fold(0.0_f64, f64::max);
        if new_tick > 0.0 && (new_tick - self.tick).abs() > f64::EPSILON {
            self.tick = new_tick;
            self.live = false;
            let base = self.id.symbol.split('+').next().unwrap_or("").to_string();
            out.push(FeedEvent::Instrument(Instrument {
                id: self.id.clone(),
                base,
                quote: "USD".into(),
                kind: InstrumentKind::LinearPerp,
                tick_size: new_tick,
                price_decimals: crate::net::binance::derive_price_decimals(&format!("{new_tick}")),
                lot_size: 0.0,
                contract_size: 1.0,
            }));
            // Books were bucketed on the old tick; take them again next pass,
            // but publish who is connected so the UI can list the venues. The
            // trades read this pass are already consumed: forward them now.
            Self::forward_flow(&reads, out);
            return source_books(&self.sources, &reads, false);
        }

        let n_live = reads.iter().filter(|r| r.live).count();
        let books = source_books(&self.sources, &reads, true);
        let offset = reads
            .iter()
            .find(|r| r.live)
            .map(|r| r.clock_offset)
            .unwrap_or(0);
        let event_ms = (now_ms() as i64 - offset).max(0) as u64;
        if self.tick > 0.0 && n_live > 0 {
            let bids = sum_side(reads.iter().map(|r| r.bids.as_slice()), self.tick);
            let asks = sum_side(reads.iter().map(|r| r.asks.as_slice()), self.tick);
            if !self.live {
                self.live = true;
                let to_vec = |m: &HashMap<i64, f64>| -> Vec<Level> {
                    m.iter().map(|(&k, &q)| (k as f64 * self.tick, q)).collect()
                };
                out.push(FeedEvent::BookSnapshot {
                    bids: to_vec(&bids),
                    asks: to_vec(&asks),
                });
                self.bids = bids;
                self.asks = asks;
            } else {
                let db = diff(&mut self.bids, bids, self.tick);
                let da = diff(&mut self.asks, asks, self.tick);
                if !db.is_empty() || !da.is_empty() {
                    out.push(FeedEvent::BookDelta {
                        event_ms,
                        bids: db,
                        asks: da,
                    });
                }
            }
        }
        Self::forward_flow(&reads, out);
        // Reference mark: the first live venue that has one, so a venue that
        // dropped can't freeze it at its last value.
        if let Some(m) = reads.iter().filter(|r| r.live).find_map(|r| r.mark.clone()) {
            out.push(FeedEvent::Mark(m));
        }
        // Open interest is sampled on the exchange clock, not on the mark's
        // timestamp, so a stale mark can't stall its history.
        let oi: f64 = reads.iter().map(|r| r.oi_qty).sum();
        if n_live > 0 && oi > 0.0 && event_ms >= self.last_oi_ms + 10_000 {
            self.last_oi_ms = event_ms;
            out.push(FeedEvent::OpenInterest {
                ts_ms: event_ms,
                base_qty: oi,
            });
        }
        let status = if n_live > 0 && self.live {
            (
                ConnState::Live,
                format!("Live · {n_live}/{} venues", self.sources.len()),
            )
        } else {
            (
                ConnState::Syncing,
                format!("Waiting for venues ({n_live}/{})", self.sources.len()),
            )
        };
        out.push(FeedEvent::Status(status.0, status.1));
        books
    }
}

/// Runs the combiner until shutdown.
pub async fn run_combiner(
    mut combiner: Combiner,
    shared: Arc<Mutex<SharedState>>,
    shutdown: Shutdown,
    on_data: Option<OnData>,
) {
    let mut wake = Wake::new(on_data);
    let mut iv = interval(PERIOD);
    iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut out = Vec::new();
    loop {
        tokio::select! {
            _ = shutdown.wait() => break,
            _ = iv.tick() => {}
        }
        let books = combiner.step(&mut out);
        let mut changed = false;
        {
            let mut st = lock(&shared);
            let prev = (st.conn.clone(), st.status_msg.clone());
            for ev in out.drain(..) {
                if let FeedEvent::Status(c, m) = &ev {
                    if (c, m) == (&prev.0, &prev.1) {
                        continue;
                    }
                }
                changed |= st.apply(ev);
            }
            if !books.is_empty() {
                st.sources = Arc::new(books);
                changed = true;
            }
            st.apply(FeedEvent::Tick { now_ms: now_ms() });
        }
        if changed {
            wake.data();
        } else {
            wake.flush();
        }
    }
    lock(&shared).apply(FeedEvent::Status(ConnState::Stopped, "Stopped".into()));
}

#[cfg(test)]
#[path = "../../tests/unit/combine_tests.rs"]
mod tests;
