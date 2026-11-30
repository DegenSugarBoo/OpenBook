//! Open markets: one feed and one shared state per (venue, symbol).
//!
//! The workspace follows a primary market; any pane can be pinned to another
//! open market. A feed runs while something uses it: the primary market, a
//! pinned pane, or the `OPENBOOK_MARKETS` list (`btcusdt,ALL:BTC,HL:xyz:TSLA`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use crate::market::{MarketId, Venue};
use crate::models::SharedState;
use crate::net::{OnData, ShutdownHandle};

pub struct MarketFeed {
    pub shared: Arc<Mutex<SharedState>>,
    shutdown: Option<ShutdownHandle>,
}

impl Drop for MarketFeed {
    fn drop(&mut self) {
        if let Some(h) = &self.shutdown {
            h.trigger();
        }
    }
}

pub struct Markets {
    feeds: BTreeMap<MarketId, MarketFeed>,
    primary: MarketId,
    /// Markets kept open even when nothing shows them.
    keep: BTreeSet<MarketId>,
    /// Combined market → the source markets it reads.
    deps: BTreeMap<MarketId, Vec<MarketId>>,
    on_data: Option<OnData>,
    /// False in tests: feeds get state but no network task.
    spawn: bool,
}

impl Markets {
    pub fn new(primary: MarketId, on_data: Option<OnData>) -> Self {
        let mut m = Self {
            feeds: BTreeMap::new(),
            primary: primary.clone(),
            keep: BTreeSet::new(),
            deps: BTreeMap::new(),
            on_data,
            spawn: true,
        };
        m.open(&primary);
        m
    }

    /// Markets backed by the given state and no network.
    #[cfg(test)]
    pub fn offline(primary: MarketId, shared: Arc<Mutex<SharedState>>) -> Self {
        let mut feeds = BTreeMap::new();
        feeds.insert(
            primary.clone(),
            MarketFeed {
                shared,
                shutdown: None,
            },
        );
        Self {
            feeds,
            primary,
            keep: BTreeSet::new(),
            deps: BTreeMap::new(),
            on_data: None,
            spawn: false,
        }
    }

    /// Parses `OPENBOOK_MARKETS` (comma-separated USD-M symbols).
    pub fn from_env_list(raw: &str) -> Vec<MarketId> {
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                // `ALL:BTC`, `HL:xyz:TSLA`; no known prefix means USD-M.
                s.split_once(':')
                    .and_then(|(v, sym)| {
                        Venue::ALL
                            .into_iter()
                            .find(|x| x.short().eq_ignore_ascii_case(v))
                            .map(|v| MarketId::new(v, sym))
                    })
                    .unwrap_or_else(|| MarketId::new(Venue::BinanceUsdm, s))
            })
            .collect()
    }

    pub fn primary(&self) -> &MarketId {
        &self.primary
    }

    pub fn ids(&self) -> impl Iterator<Item = &MarketId> {
        self.feeds.keys()
    }

    pub fn shared(&self, id: &MarketId) -> Option<&Arc<Mutex<SharedState>>> {
        self.feeds.get(id).map(|f| &f.shared)
    }

    /// Starts a feed for `id` if none is running.
    pub fn open(&mut self, id: &MarketId) {
        if self.feeds.contains_key(id) {
            return;
        }
        let mut sources = Vec::new();
        if id.venue == Venue::Combined {
            for src in crate::net::combine::sources_for(&id.symbol) {
                self.open(&src);
                sources.push((src.clone(), Arc::clone(&self.feeds[&src].shared)));
            }
            self.deps
                .insert(id.clone(), sources.iter().map(|(s, _)| s.clone()).collect());
        }
        let shared = Arc::new(Mutex::new(SharedState::new()));
        let shutdown = if self.spawn {
            let (handle, shutdown) = ShutdownHandle::new();
            if id.venue == Venue::Combined {
                crate::net::spawn_combiner(
                    id,
                    sources,
                    Arc::clone(&shared),
                    shutdown,
                    self.on_data.clone(),
                );
            } else {
                crate::net::spawn_market_task(
                    id,
                    Arc::clone(&shared),
                    shutdown,
                    self.on_data.clone(),
                );
            }
            Some(handle)
        } else {
            None
        };
        self.feeds
            .insert(id.clone(), MarketFeed { shared, shutdown });
    }

    pub fn keep_open(&mut self, id: MarketId) {
        self.open(&id);
        self.keep.insert(id);
    }

    /// Makes `id` the primary market, starting it if needed.
    pub fn set_primary(&mut self, id: MarketId) {
        self.open(&id);
        self.primary = id;
    }

    /// Restarts the feed for `id` from empty state.
    pub fn restart(&mut self, id: &MarketId) {
        if self.spawn {
            self.feeds.remove(id);
        }
        self.open(id);
    }

    /// Stops every feed (app exit).
    pub fn close_all(&mut self) {
        self.feeds.clear();
    }

    /// Stops feeds nothing uses any more. `in_use` lists pinned markets.
    pub fn retain_used<'a>(&mut self, in_use: impl IntoIterator<Item = &'a MarketId>) {
        let mut used: BTreeSet<&MarketId> = in_use.into_iter().collect();
        used.insert(&self.primary);
        used.extend(self.keep.iter());
        let deps: Vec<&MarketId> = used
            .iter()
            .filter_map(|id| self.deps.get(*id))
            .flatten()
            .collect();
        used.extend(deps);
        let drop: Vec<MarketId> = self
            .feeds
            .keys()
            .filter(|k| !used.contains(k))
            .cloned()
            .collect();
        for id in drop {
            self.feeds.remove(&id);
            self.deps.remove(&id);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/markets_tests.rs"]
mod tests;
