//! Binance book rules (USD-M, COIN-M, spot) with no I/O: buffer diffs until a snapshot, bridge
//! it, apply diffs in sequence and flag gaps. Decoded frames go in; normalized
//! [`FeedEvent`]s come out. The session owns the sockets and timers, and replay
//! tests drive this directly from recorded traffic.

use super::binance::MarketEvent;
use super::depth_sync::{DepthSync, SeqRule, SyncAction, SyncPhase};
use crate::market::{FeedEvent, Instrument, Level};
use crate::models::{ConnState, RestDepthResponse, WsDepthUpdate};

/// Diffs kept while waiting for a snapshot; the oldest half is dropped past this.
pub const BUFFER_CAP: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Buffered,
    Skipped,
    Applied,
    /// Applied, and it was the first diff after the snapshot.
    WentLive,
    /// Sequence broken: the book was reset and the diff kept for the next snapshot.
    Gap,
}

pub struct BinanceBook {
    instrument: Instrument,
    sync: DepthSync,
    /// Raw diffs received while no snapshot is applied.
    buffer: Vec<WsDepthUpdate>,
}

impl BinanceBook {
    pub fn new(instrument: Instrument, rule: SeqRule) -> Self {
        Self {
            instrument,
            sync: DepthSync::with_rule(rule),
            buffer: Vec::new(),
        }
    }

    pub fn instrument(&self) -> &Instrument {
        &self.instrument
    }

    pub fn is_live(&self) -> bool {
        self.sync.is_live()
    }

    /// A snapshot is applied but no diff has bridged it yet.
    pub fn is_bridging(&self) -> bool {
        matches!(self.sync.phase(), SyncPhase::Bridging { .. })
    }

    /// Drops sync state and starts buffering again, keeping `trigger`.
    pub fn reset(&mut self, trigger: Option<WsDepthUpdate>) {
        self.sync.reset();
        self.buffer.clear();
        self.buffer.extend(trigger);
    }

    /// Applies a REST snapshot, then replays the buffered diffs. Returns true if
    /// the replay hit a gap (the book is reset and a new snapshot is needed).
    pub fn on_snapshot(&mut self, snapshot: &RestDepthResponse, out: &mut Vec<FeedEvent>) -> bool {
        out.push(FeedEvent::BookSnapshot {
            bids: self.levels(&snapshot.bids),
            asks: self.levels(&snapshot.asks),
        });
        out.push(FeedEvent::Status(ConnState::Syncing, "Syncing...".into()));
        self.sync.on_snapshot(snapshot.last_update_id);
        let mut gap = false;
        for update in std::mem::take(&mut self.buffer) {
            gap |= self.on_depth(update, out) == Step::Gap;
        }
        gap
    }

    pub fn on_depth(&mut self, update: WsDepthUpdate, out: &mut Vec<FeedEvent>) -> Step {
        let was_bridging = self.is_bridging();
        match self.sync.on_event(&update) {
            SyncAction::Buffered => {
                if self.buffer.len() >= BUFFER_CAP {
                    self.buffer.drain(..BUFFER_CAP / 2);
                }
                self.buffer.push(update);
                Step::Buffered
            }
            SyncAction::Skip => Step::Skipped,
            SyncAction::Gap => {
                self.reset(Some(update));
                Step::Gap
            }
            SyncAction::Apply => {
                out.push(FeedEvent::BookDelta {
                    event_ms: update.event_time,
                    bids: self.levels(&update.bids),
                    asks: self.levels(&update.asks),
                });
                if was_bridging {
                    out.push(FeedEvent::Status(ConnState::Live, "Live".into()));
                    Step::WentLive
                } else {
                    Step::Applied
                }
            }
        }
    }

    /// Normalizes a market-socket event (trade, liquidation, mark).
    pub fn market_event(&self, event: MarketEvent) -> Option<FeedEvent> {
        let inst = &self.instrument;
        Some(match event {
            MarketEvent::Trade(mut t) => {
                t.quantity = inst.base_qty(t.price, t.quantity);
                FeedEvent::Trade(t)
            }
            MarketEvent::Liquidation(mut l) => {
                l.qty = inst.base_qty(l.price, l.qty);
                FeedEvent::Liquidation(l)
            }
            MarketEvent::Mark(m) => FeedEvent::Mark(m),
            MarketEvent::Depth(_) => return None,
        })
    }

    fn levels(&self, raw: &[[String; 2]]) -> Vec<Level> {
        raw.iter()
            .filter_map(|[p, q]| {
                let p = p.parse::<f64>().ok().filter(|v| v.is_finite())?;
                let q = q.parse::<f64>().ok().filter(|v| v.is_finite())?;
                Some((p, self.instrument.base_qty(p, q)))
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/replay_tests.rs"]
mod tests;
