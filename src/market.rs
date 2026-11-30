//! Venue-neutral market model.
//!
//! Every venue adapter turns its own wire format and sync rules into the same
//! [`FeedEvent`]s, already normalized: prices in quote currency, sizes in base
//! asset units. [`SharedState::apply`] is the only place feed data reaches the
//! shared state, so the book, history, metrics and UI never see venue details.

use std::fmt;

use crate::models::{ConnState, MarkInfo, SharedState, Trade, ORDER_BOOK_MAX_LEVELS_PER_SIDE};
use crate::net::http::now_ms;

/// A trading venue (exchange plus product line).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Venue {
    BinanceUsdm,
    BinanceCoinm,
    BinanceSpot,
    BybitLinear,
    BybitInverse,
    BybitSpot,
    /// Hyperliquid perps, including builder-deployed dexes (`xyz:TSLA`).
    Hyperliquid,
    /// One asset summed across venues; the symbol is the base (`BTC`).
    Combined,
}

impl Venue {
    pub const ALL: [Venue; 8] = [
        Venue::Combined,
        Venue::BinanceUsdm,
        Venue::BinanceCoinm,
        Venue::BinanceSpot,
        Venue::BybitLinear,
        Venue::BybitInverse,
        Venue::BybitSpot,
        Venue::Hyperliquid,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Venue::BinanceUsdm => "Binance USDⓈ-M",
            Venue::BinanceCoinm => "Binance COIN-M",
            Venue::BinanceSpot => "Binance Spot",
            Venue::BybitLinear => "Bybit USDT perp",
            Venue::BybitInverse => "Bybit inverse",
            Venue::BybitSpot => "Bybit Spot",
            Venue::Hyperliquid => "Hyperliquid",
            Venue::Combined => "Combined (all venues)",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            Venue::BinanceUsdm => "BN-F",
            Venue::BinanceCoinm => "BN-C",
            Venue::BinanceSpot => "BN-S",
            Venue::BybitLinear => "BY-F",
            Venue::BybitInverse => "BY-I",
            Venue::BybitSpot => "BY-S",
            Venue::Hyperliquid => "HL",
            Venue::Combined => "ALL",
        }
    }

    /// The market opened when none is given.
    pub fn default_symbol(self) -> &'static str {
        match self {
            Venue::BinanceCoinm => "BTCUSD_PERP",
            Venue::BybitInverse => "BTCUSD",
            Venue::Hyperliquid | Venue::Combined => "BTC",
            _ => "BTCUSDT",
        }
    }

    /// An example symbol, shown as a hint.
    pub fn example_symbol(self) -> &'static str {
        match self {
            Venue::BinanceCoinm => "BTCUSD_PERP",
            Venue::BybitInverse => "BTCUSD",
            Venue::Hyperliquid => "BTC or xyz:TSLA",
            Venue::Combined => "BTC, or BTC+SPOT",
            _ => "BTCUSDT",
        }
    }

    /// Spot markets have no liquidations, funding or open interest.
    pub fn is_spot(self) -> bool {
        matches!(self, Venue::BinanceSpot | Venue::BybitSpot)
    }
}

impl fmt::Display for Venue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// How a venue's quantity field maps to base-asset units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstrumentKind {
    /// Size is base units.
    Spot,
    /// Size is contracts of `contract_size` base units each.
    LinearPerp,
    /// Size is contracts worth `contract_size` quote units each.
    InversePerp,
}

/// Identifies one market: a symbol on a venue.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MarketId {
    pub venue: Venue,
    /// The venue's own symbol, upper case (`BTCUSDT`).
    pub symbol: String,
}

impl MarketId {
    /// Normalizes the symbol the way the venue spells it: upper case, except
    /// Hyperliquid, whose coin names are case-sensitive (`kPEPE`, `xyz:TSLA`).
    pub fn new(venue: Venue, symbol: &str) -> Self {
        let symbol = symbol.trim();
        Self {
            venue,
            symbol: match venue {
                Venue::Hyperliquid => symbol.to_string(),
                _ => symbol.to_uppercase(),
            },
        }
    }
}

impl fmt::Display for MarketId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.venue.short(), self.symbol)
    }
}

/// Static description of a market, from the venue's catalog.
#[derive(Clone, Debug, PartialEq)]
pub struct Instrument {
    pub id: MarketId,
    pub base: String,
    pub quote: String,
    pub kind: InstrumentKind,
    pub tick_size: f64,
    pub price_decimals: usize,
    /// Smallest size step, in venue units.
    pub lot_size: f64,
    /// Base units (linear) or quote units (inverse) per contract; 1 for spot.
    pub contract_size: f64,
}

impl Instrument {
    /// Converts a venue-native size at `price` into base-asset units.
    pub fn base_qty(&self, price: f64, native_qty: f64) -> f64 {
        match self.kind {
            InstrumentKind::Spot => native_qty,
            InstrumentKind::LinearPerp => native_qty * self.contract_size,
            InstrumentKind::InversePerp => {
                if price > 0.0 {
                    native_qty * self.contract_size / price
                } else {
                    0.0
                }
            }
        }
    }

    /// True when the quote currency is a dollar or a dollar stablecoin, so
    /// quote notional can be read as USD.
    pub fn quote_is_usd(&self) -> bool {
        matches!(
            self.quote.as_str(),
            "USD" | "USDT" | "USDC" | "FDUSD" | "BUSD" | "TUSD" | "DAI" | "USDE"
        )
    }

    /// Notional of `base_qty` at `price` in USD, if the quote is dollar-like.
    pub fn usd_notional(&self, price: f64, base_qty: f64) -> Option<f64> {
        self.quote_is_usd().then_some(price * base_qty)
    }
}

/// One price level: `(price, base qty)`. A qty of 0 deletes the level in a delta.
pub type Level = (f64, f64);

/// Forced liquidation order.
#[derive(Clone, Debug, PartialEq)]
pub struct Liquidation {
    pub ts_ms: u64,
    /// Order side is SELL (a long was liquidated).
    pub side_is_sell: bool,
    pub price: f64,
    /// Base units.
    pub qty: f64,
}

/// A normalized market-data event. Adapters emit these in the order the venue's
/// sync rules allow them to be applied.
#[derive(Clone, Debug, PartialEq)]
pub enum FeedEvent {
    /// Static instrument data (tick size, decimals). Sent before the first book.
    Instrument(Instrument),
    /// Replace the whole book. Resets depth history and metrics.
    BookSnapshot {
        bids: Vec<Level>,
        asks: Vec<Level>,
    },
    /// Incremental book change at exchange time `event_ms`.
    BookDelta {
        event_ms: u64,
        bids: Vec<Level>,
        asks: Vec<Level>,
    },
    Trade(Trade),
    Liquidation(Liquidation),
    Mark(MarkInfo),
    /// Open interest in base units at exchange time `ts_ms`.
    OpenInterest {
        ts_ms: u64,
        base_qty: f64,
    },
    /// One clock round trip: local send, local receive, server time (ms).
    ClockSample {
        local_before: i64,
        local_after: i64,
        server: i64,
    },
    /// Periodic pruning and metric windows; ignored until the book is live.
    Tick {
        now_ms: u64,
    },
    Status(ConnState, String),
}

impl SharedState {
    /// Applies one normalized event. Returns true when it changed something the
    /// UI draws (the caller then wakes the UI).
    pub fn apply(&mut self, event: FeedEvent) -> bool {
        match event {
            FeedEvent::Instrument(inst) => {
                self.tick_size = inst.tick_size;
                self.price_decimals = inst.price_decimals;
                self.instrument = Some(inst);
                false
            }
            FeedEvent::BookSnapshot { bids, asks } => {
                let offset = self.metrics.clock_offset();
                self.order_book.replace(&bids, &asks);
                self.order_book.clock_offset = offset.unwrap_or(0);
                if offset.is_none() {
                    self.latency_ms = -1;
                }
                self.depth_epoch = self.depth_epoch.wrapping_add(1);
                self.depth_history_epoch = self.depth_history_epoch.wrapping_add(1);
                self.trade_epoch = self.trade_epoch.wrapping_add(1);
                // Column timestamps are exchange event times: seed on that clock.
                let now = (now_ms() as i64 - offset.unwrap_or(0)).max(0) as u64;
                self.depth_history.reset_from_book(&self.order_book, now);
                self.metrics.reset();
                true
            }
            FeedEvent::BookDelta {
                event_ms,
                bids,
                asks,
            } => {
                self.apply_book_delta(event_ms, &bids, &asks);
                true
            }
            FeedEvent::Trade(trade) => {
                if self.conn == ConnState::Live {
                    self.metrics.on_trade(&trade);
                }
                self.trade_history.add_trade(trade);
                self.trade_epoch = self.trade_epoch.wrapping_add(1);
                true
            }
            FeedEvent::Liquidation(l) => {
                self.metrics
                    .on_liquidation(l.ts_ms, l.side_is_sell, l.price, l.qty);
                if self.liquidations.len() >= crate::models::LIQUIDATIONS_KEPT {
                    self.liquidations.pop_front();
                }
                self.liquidations.push_back(l);
                self.liquidation_total += 1;
                false
            }
            FeedEvent::Mark(m) => {
                self.mark = m;
                false
            }
            FeedEvent::OpenInterest { ts_ms, base_qty } => {
                let px = if self.mark.mark_price > 0.0 {
                    self.mark.mark_price
                } else {
                    self.order_book.mid().unwrap_or(0.0)
                };
                self.oi.push(ts_ms, base_qty, px);
                false
            }
            FeedEvent::ClockSample {
                local_before,
                local_after,
                server,
            } => {
                self.metrics
                    .add_offset_sample(local_before, local_after, server);
                self.order_book.clock_offset = self.metrics.clock_offset().unwrap_or(0);
                false
            }
            FeedEvent::Tick { now_ms } => {
                if self.conn == ConnState::Live {
                    if self.trade_history.prune_now(now_ms) > 0 {
                        self.trade_epoch = self.trade_epoch.wrapping_add(1);
                    }
                    self.metrics.tick(now_ms);
                }
                false
            }
            FeedEvent::Status(conn, mut msg) => {
                if conn == ConnState::Live && self.metrics.clock_offset().is_none() {
                    msg.push_str(" (latency N/A)");
                }
                self.connected = conn == ConnState::Live;
                self.status_msg = msg;
                self.conn = conn;
                self.conn_epoch = self.conn_epoch.wrapping_add(1);
                false
            }
        }
    }

    /// Applies a book delta: book, pruning, latency, metrics and heatmap column.
    pub fn apply_book_delta(&mut self, event_ms: u64, bids: &[Level], asks: &[Level]) {
        let tick_size = self.tick_size;
        self.order_book.apply_levels(bids, asks, event_ms);
        self.order_book
            .prune_to_max_levels(ORDER_BOOK_MAX_LEVELS_PER_SIDE);
        self.depth_epoch = self.depth_epoch.wrapping_add(1);
        let recv = now_ms();
        let offset = self.metrics.clock_offset();
        self.latency_ms = offset
            .map(|o| (recv as i64 - event_ms as i64 - o).max(0))
            .unwrap_or(-1);
        self.metrics
            .on_depth(&self.order_book, event_ms, recv, tick_size);
        if self
            .depth_history
            .on_book_update(event_ms, &self.order_book)
        {
            self.depth_history_epoch = self.depth_history_epoch.wrapping_add(1);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/market_tests.rs"]
mod tests;
