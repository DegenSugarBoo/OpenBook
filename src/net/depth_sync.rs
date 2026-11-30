//! Pure state machine for the Binance USD-M futures diff-depth protocol.
//!
//! No IO and no clocks. The caller buffers raw events until a REST snapshot
//! arrives, then feeds every event through [`DepthSync::on_event`] and acts on
//! the returned [`SyncAction`].
//!
//! Rules (futures "How to manage a local order book correctly"):
//! 1. Buffer events while no snapshot is known.
//! 2. Drop any event with `u < lastUpdateId`.
//! 3. The first applied event must satisfy `U <= lastUpdateId` and
//!    `u >= lastUpdateId`. If `U > lastUpdateId` the snapshot is too old: gap.
//! 4. Every following event must have `pu == previous u`, otherwise gap.

use crate::models::WsDepthUpdate;

/// The three sequence numbers of a diff-depth event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DepthIds {
    /// `U`: first update id in the event.
    pub first: u64,
    /// `u`: final update id in the event.
    pub last: u64,
    /// `pu`: final update id of the previous event.
    pub prev: u64,
}

impl From<&WsDepthUpdate> for DepthIds {
    fn from(u: &WsDepthUpdate) -> Self {
        Self {
            first: u.first_update_id,
            last: u.final_update_id,
            prev: u.prev_final_update_id,
        }
    }
}

/// What the caller must do with an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncAction {
    /// Apply the event to the book.
    Apply,
    /// Ignore it (stale, duplicate or out of order).
    Skip,
    /// Sequence broken (or snapshot too old): fetch a new snapshot.
    Gap,
    /// No snapshot yet: keep the event in the buffer.
    Buffered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncPhase {
    AwaitSnapshot,
    /// Snapshot known, first bridging event not seen yet.
    Bridging {
        snapshot_id: u64,
    },
    Live {
        last_u: u64,
    },
}

/// How consecutive diffs chain together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeqRule {
    /// Futures: each diff's `pu` equals the previous diff's `u`.
    PrevId,
    /// Spot: each diff's `U` is the previous diff's `u + 1` (no `pu`).
    Contiguous,
}

#[derive(Clone, Debug)]
pub struct DepthSync {
    phase: SyncPhase,
    rule: SeqRule,
}

impl Default for DepthSync {
    fn default() -> Self {
        Self::new()
    }
}

impl DepthSync {
    pub fn new() -> Self {
        Self::with_rule(SeqRule::PrevId)
    }

    pub fn with_rule(rule: SeqRule) -> Self {
        Self {
            phase: SyncPhase::AwaitSnapshot,
            rule,
        }
    }

    #[allow(dead_code)]
    pub fn phase(&self) -> SyncPhase {
        self.phase
    }

    pub fn is_live(&self) -> bool {
        matches!(self.phase, SyncPhase::Live { .. })
    }

    #[allow(dead_code)]
    /// Final update id of the last applied event, once live.
    pub fn last_u(&self) -> Option<u64> {
        match self.phase {
            SyncPhase::Live { last_u } => Some(last_u),
            _ => None,
        }
    }

    /// Forget everything; events are buffered again until the next snapshot.
    pub fn reset(&mut self) {
        self.phase = SyncPhase::AwaitSnapshot;
    }

    /// A snapshot with this `lastUpdateId` was applied to the book. Valid from
    /// any phase (a snapshot taken while live restarts bridging).
    pub fn on_snapshot(&mut self, last_update_id: u64) {
        self.phase = SyncPhase::Bridging {
            snapshot_id: last_update_id,
        };
    }

    pub fn on_event(&mut self, update: &WsDepthUpdate) -> SyncAction {
        self.on_ids(DepthIds::from(update))
    }

    pub fn on_ids(&mut self, ids: DepthIds) -> SyncAction {
        match self.phase {
            SyncPhase::AwaitSnapshot => SyncAction::Buffered,
            SyncPhase::Bridging { snapshot_id } => {
                // Spot drops u <= id and bridges with U <= id + 1; futures drops
                // u < id and bridges with U <= id.
                let (stale, bridges) = match self.rule {
                    SeqRule::PrevId => (ids.last < snapshot_id, ids.first <= snapshot_id),
                    SeqRule::Contiguous => (ids.last <= snapshot_id, ids.first <= snapshot_id + 1),
                };
                if stale {
                    SyncAction::Skip
                } else if bridges {
                    self.phase = SyncPhase::Live { last_u: ids.last };
                    SyncAction::Apply
                } else {
                    // U > lastUpdateId: events between snapshot and this one
                    // are missing, so the snapshot is too old.
                    SyncAction::Gap
                }
            }
            SyncPhase::Live { last_u } => {
                if ids.last <= last_u {
                    SyncAction::Skip
                } else if match self.rule {
                    SeqRule::PrevId => ids.prev == last_u,
                    SeqRule::Contiguous => ids.first == last_u + 1,
                } {
                    self.phase = SyncPhase::Live { last_u: ids.last };
                    SyncAction::Apply
                } else {
                    SyncAction::Gap
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/depth_sync_tests.rs"]
mod tests;
