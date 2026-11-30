//! Bybit v5 public streams: endpoints, decoding, instruments and book rules.
//! No I/O; the session owns the socket.
//!
//! One socket per category (`linear`, `inverse`, `spot`) carries every topic.
//! The order book arrives as a WebSocket snapshot followed by deltas whose `u`
//! increases by one; `u == 1` or a new snapshot restarts the book.

use std::borrow::Cow;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::binance::derive_price_decimals;
use crate::market::{FeedEvent, Instrument, InstrumentKind, Level, Liquidation, MarketId, Venue};
use crate::models::{ConnState, MarkInfo, Trade};

pub const REST_BASE: &str = "https://api.bybit.com";
/// Book depth subscribed on every category (200 levels, 100 ms on linear).
pub const BOOK_DEPTH: u32 = 200;

pub fn category(venue: Venue) -> &'static str {
    match venue {
        Venue::BybitInverse => "inverse",
        Venue::BybitSpot => "spot",
        _ => "linear",
    }
}

pub fn ws_url(venue: Venue) -> String {
    format!("wss://stream.bybit.com/v5/public/{}", category(venue))
}

pub fn instrument_url(venue: Venue, symbol_upper: &str) -> String {
    format!(
        "{REST_BASE}/v5/market/instruments-info?category={}&symbol={symbol_upper}",
        category(venue)
    )
}

pub fn time_url() -> String {
    format!("{REST_BASE}/v5/market/time")
}

pub fn book_topic(symbol_upper: &str) -> String {
    format!("orderbook.{BOOK_DEPTH}.{symbol_upper}")
}

/// Topics for one market. Spot has no tickers with mark/funding, nor liquidations.
pub fn topics(venue: Venue, symbol_upper: &str) -> Vec<String> {
    let mut t = vec![
        book_topic(symbol_upper),
        format!("publicTrade.{symbol_upper}"),
    ];
    if !venue.is_spot() {
        t.push(format!("tickers.{symbol_upper}"));
        t.push(format!("allLiquidation.{symbol_upper}"));
    }
    t
}

pub fn subscribe_msg(op: &str, topics: &[String]) -> String {
    serde_json::json!({ "op": op, "args": topics }).to_string()
}

pub const PING_MSG: &str = r#"{"op":"ping"}"#;

// ---------------------------------------------------------------- REST

#[derive(Deserialize)]
struct RestEnvelope<T> {
    #[serde(rename = "retCode")]
    ret_code: i64,
    #[serde(rename = "retMsg", default)]
    ret_msg: String,
    result: Option<T>,
    #[serde(default)]
    time: u64,
}

#[derive(Deserialize)]
struct InstrumentList {
    list: Vec<RestInstrument>,
}

#[derive(Deserialize)]
struct RestInstrument {
    symbol: String,
    #[serde(rename = "baseCoin")]
    base: String,
    #[serde(rename = "quoteCoin")]
    quote: String,
    #[serde(rename = "priceFilter")]
    price_filter: PriceFilter,
    #[serde(rename = "lotSizeFilter")]
    lot: LotFilter,
}

#[derive(Deserialize)]
struct PriceFilter {
    #[serde(rename = "tickSize")]
    tick_size: String,
}

#[derive(Deserialize)]
struct LotFilter {
    #[serde(rename = "qtyStep", default)]
    qty_step: Option<String>,
    #[serde(rename = "basePrecision", default)]
    base_precision: Option<String>,
}

/// Parses `instruments-info` into an instrument; `None` if not listed.
pub fn parse_instrument(venue: Venue, body: &str) -> Result<Option<Instrument>, String> {
    let env: RestEnvelope<InstrumentList> =
        serde_json::from_str(body).map_err(|e| e.to_string())?;
    if env.ret_code != 0 {
        // Unknown symbols come back as an empty list, other errors as codes.
        return Err(format!("bybit {}: {}", env.ret_code, env.ret_msg));
    }
    let Some(r) = env.result.and_then(|r| r.list.into_iter().next()) else {
        return Ok(None);
    };
    let tick_size = num(&r.price_filter.tick_size)
        .filter(|v| *v > 0.0)
        .unwrap_or(0.01);
    let lot = r
        .lot
        .qty_step
        .or(r.lot.base_precision)
        .and_then(|s| num(&s))
        .unwrap_or(0.0);
    Ok(Some(Instrument {
        id: MarketId::new(venue, &r.symbol),
        base: r.base,
        quote: r.quote,
        kind: match venue {
            Venue::BybitInverse => InstrumentKind::InversePerp,
            Venue::BybitSpot => InstrumentKind::Spot,
            _ => InstrumentKind::LinearPerp,
        },
        tick_size,
        price_decimals: derive_price_decimals(&r.price_filter.tick_size),
        lot_size: lot,
        // Inverse contracts are 1 USD each; linear sizes are base units.
        contract_size: 1.0,
    }))
}

/// `/v5/market/time` server time in ms.
pub fn parse_time(body: &str) -> Option<i64> {
    let env: RestEnvelope<serde_json::Value> = serde_json::from_str(body).ok()?;
    (env.ret_code == 0 && env.time > 0).then_some(env.time as i64)
}

// ---------------------------------------------------------------- WS frames

#[derive(Deserialize)]
struct Frame<'a> {
    #[serde(borrow, default)]
    topic: Option<Cow<'a, str>>,
    #[serde(rename = "type", borrow, default)]
    kind: Option<Cow<'a, str>>,
    #[serde(default)]
    ts: u64,
    #[serde(borrow, default)]
    data: Option<&'a RawValue>,
    #[serde(borrow, default)]
    op: Option<Cow<'a, str>>,
    #[serde(default)]
    success: Option<bool>,
    #[serde(borrow, default)]
    ret_msg: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
pub struct BookData {
    #[serde(rename = "b")]
    pub bids: Vec<[String; 2]>,
    #[serde(rename = "a")]
    pub asks: Vec<[String; 2]>,
    pub u: u64,
}

#[derive(Deserialize)]
struct TradeMsg<'a> {
    #[serde(rename = "T")]
    ts: u64,
    #[serde(rename = "S", borrow)]
    side: Cow<'a, str>,
    #[serde(rename = "v", borrow)]
    size: Cow<'a, str>,
    #[serde(rename = "p", borrow)]
    price: Cow<'a, str>,
}

#[derive(Deserialize)]
struct LiqMsg<'a> {
    #[serde(rename = "T")]
    ts: u64,
    #[serde(rename = "S", borrow)]
    side: Cow<'a, str>,
    #[serde(rename = "v", borrow)]
    size: Cow<'a, str>,
    #[serde(rename = "p", borrow)]
    price: Cow<'a, str>,
}

/// Ticker fields; deltas carry only what changed.
#[derive(Deserialize, Default)]
struct TickerMsg {
    #[serde(rename = "markPrice", default)]
    mark: Option<String>,
    #[serde(rename = "indexPrice", default)]
    index: Option<String>,
    #[serde(rename = "fundingRate", default)]
    funding: Option<String>,
    #[serde(rename = "nextFundingTime", default)]
    next_funding: Option<String>,
    #[serde(rename = "openInterest", default)]
    open_interest: Option<String>,
}

/// One decoded frame.
pub enum BybitEvent {
    Book {
        snapshot: bool,
        ts_ms: u64,
        data: BookData,
    },
    Trades(Vec<Trade>),
    Liquidations(Vec<Liquidation>),
    Ticker {
        ts_ms: u64,
        mark: Option<f64>,
        index: Option<f64>,
        funding: Option<f64>,
        next_funding_ms: Option<u64>,
        open_interest: Option<f64>,
    },
    /// Reply to an `op` (subscribe, ping). `ok == false` carries the message.
    Reply {
        ok: bool,
        msg: String,
    },
}

fn num(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

pub fn decode(text: &str, received_at_ms: u64) -> Option<BybitEvent> {
    let f: Frame = serde_json::from_str(text).ok()?;
    if let Some(op) = f.op {
        return Some(BybitEvent::Reply {
            ok: f.success.unwrap_or(true),
            msg: format!("{op}: {}", f.ret_msg.as_deref().unwrap_or("")),
        });
    }
    let topic = f.topic?;
    let raw = f.data?.get();
    let (kind, _) = topic.split_once('.')?;
    match kind {
        "orderbook" => Some(BybitEvent::Book {
            snapshot: f.kind.as_deref() == Some("snapshot"),
            ts_ms: f.ts,
            data: serde_json::from_str(raw).ok()?,
        }),
        "publicTrade" => {
            let msgs: Vec<TradeMsg> = serde_json::from_str(raw).ok()?;
            let trades = msgs
                .into_iter()
                .filter_map(|m| {
                    Some(Trade {
                        timestamp_ms: m.ts,
                        received_at_ms,
                        price: num(&m.price)?,
                        quantity: num(&m.size)?,
                        is_buy: m.side.eq_ignore_ascii_case("Buy"),
                        first_id: 0,
                        last_id: 0,
                    })
                })
                .collect();
            Some(BybitEvent::Trades(trades))
        }
        "allLiquidation" => {
            let msgs: Vec<LiqMsg> = serde_json::from_str(raw).ok()?;
            let liqs = msgs
                .into_iter()
                .filter_map(|m| {
                    Some(Liquidation {
                        ts_ms: m.ts,
                        // `S` is the liquidated position's side: a long (Buy)
                        // is closed by a forced sell.
                        side_is_sell: m.side.eq_ignore_ascii_case("Buy"),
                        price: num(&m.price)?,
                        qty: num(&m.size)?,
                    })
                })
                .collect();
            Some(BybitEvent::Liquidations(liqs))
        }
        "tickers" => {
            let t: TickerMsg = serde_json::from_str(raw).ok()?;
            let n = |s: &Option<String>| s.as_deref().and_then(num);
            Some(BybitEvent::Ticker {
                ts_ms: f.ts,
                mark: n(&t.mark),
                index: n(&t.index),
                funding: n(&t.funding),
                next_funding_ms: t.next_funding.as_deref().and_then(|s| s.parse().ok()),
                open_interest: n(&t.open_interest),
            })
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- book rules

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Snapshot applied; the book is live.
    Snapshot,
    Applied,
    /// Delta before any snapshot, or a stale `u`.
    Skipped,
    /// `u` jumped: resubscribe to get a new snapshot.
    Gap,
}

/// Open interest is published on every ticker delta; sample it this often.
const OI_EVERY_MS: u64 = 10_000;

pub struct BybitBook {
    instrument: Instrument,
    last_u: Option<u64>,
    mark: MarkInfo,
    last_oi_ms: u64,
}

impl BybitBook {
    pub fn new(instrument: Instrument) -> Self {
        Self {
            instrument,
            last_u: None,
            mark: MarkInfo::default(),
            last_oi_ms: 0,
        }
    }

    pub fn is_live(&self) -> bool {
        self.last_u.is_some()
    }

    pub fn reset(&mut self) {
        self.last_u = None;
    }

    fn levels(&self, raw: &[[String; 2]]) -> Vec<Level> {
        raw.iter()
            .filter_map(|[p, q]| {
                let p = num(p)?;
                Some((p, self.instrument.base_qty(p, num(q)?)))
            })
            .collect()
    }

    pub fn on_event(&mut self, ev: BybitEvent, out: &mut Vec<FeedEvent>) -> Step {
        match ev {
            BybitEvent::Book {
                snapshot,
                ts_ms,
                data,
            } => {
                if snapshot || data.u == 1 {
                    let was_live = self.is_live();
                    self.last_u = Some(data.u);
                    out.push(FeedEvent::BookSnapshot {
                        bids: self.levels(&data.bids),
                        asks: self.levels(&data.asks),
                    });
                    if !was_live {
                        out.push(FeedEvent::Status(ConnState::Live, "Live".into()));
                    }
                    return Step::Snapshot;
                }
                match self.last_u {
                    None => Step::Skipped,
                    Some(last) if data.u <= last => Step::Skipped,
                    Some(last) if data.u != last + 1 => {
                        self.reset();
                        Step::Gap
                    }
                    Some(_) => {
                        self.last_u = Some(data.u);
                        out.push(FeedEvent::BookDelta {
                            event_ms: ts_ms,
                            bids: self.levels(&data.bids),
                            asks: self.levels(&data.asks),
                        });
                        Step::Applied
                    }
                }
            }
            BybitEvent::Trades(trades) => {
                for mut t in trades {
                    t.quantity = self.instrument.base_qty(t.price, t.quantity);
                    out.push(FeedEvent::Trade(t));
                }
                Step::Applied
            }
            BybitEvent::Liquidations(liqs) => {
                for mut l in liqs {
                    l.qty = self.instrument.base_qty(l.price, l.qty);
                    out.push(FeedEvent::Liquidation(l));
                }
                Step::Applied
            }
            BybitEvent::Ticker {
                ts_ms,
                mark,
                index,
                funding,
                next_funding_ms,
                open_interest,
            } => {
                let m = &mut self.mark;
                let before = m.clone();
                if let Some(v) = mark {
                    m.mark_price = v;
                }
                if let Some(v) = index {
                    m.index_price = v;
                }
                if let Some(v) = funding {
                    m.funding_rate = v;
                }
                if let Some(v) = next_funding_ms {
                    m.next_funding_ms = v;
                }
                if *m != before {
                    m.ts_ms = ts_ms;
                    out.push(FeedEvent::Mark(m.clone()));
                }
                if let Some(oi) = open_interest {
                    if ts_ms >= self.last_oi_ms + OI_EVERY_MS && self.mark.mark_price > 0.0 {
                        self.last_oi_ms = ts_ms;
                        out.push(FeedEvent::OpenInterest {
                            ts_ms,
                            base_qty: self.instrument.base_qty(self.mark.mark_price, oi),
                        });
                    }
                }
                Step::Applied
            }
            BybitEvent::Reply { .. } => Step::Skipped,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/bybit_tests.rs"]
mod tests;
