//! Binance USD-M futures endpoints and wire-format decoding.
//!
//! Combined-stream frames look like `{"stream":"btcusdt@aggTrade","data":{..}}`.
//! The envelope is parsed with `data` kept as a borrowed `RawValue`, then the
//! payload is deserialized straight into its typed struct: no `serde_json::Value`
//! tree and no `.clone()` per message.

use std::borrow::Cow;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::depth_sync::SeqRule;
use crate::market::{Instrument, InstrumentKind, MarketId, Venue};
use crate::models::{MarkInfo, Trade, WsDepthUpdate};

/// Depth streams are served from `/public`.
pub const WS_PUBLIC: &str = "wss://fstream.binance.com/public/stream";
/// aggTrade, forceOrder, markPrice and miniTicker are served from `/market`.
/// The legacy `/stream` path no longer delivers them.
pub const WS_MARKET: &str = "wss://fstream.binance.com/market/stream";
pub const REST_BASE: &str = "https://fapi.binance.com";

pub const MAX_PRICE_DECIMALS: usize = 8;
pub const DEFAULT_TICK_SIZE: f64 = 0.1;
pub const DEFAULT_PRICE_DECIMALS: usize = 1;

/// A Binance product line. All three share the wire format; URLs, sequencing
/// and size units differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Product {
    Usdm,
    Coinm,
    Spot,
}

impl Product {
    pub fn of(venue: Venue) -> Option<Self> {
        match venue {
            Venue::BinanceUsdm => Some(Self::Usdm),
            Venue::BinanceCoinm => Some(Self::Coinm),
            Venue::BinanceSpot => Some(Self::Spot),
            _ => None,
        }
    }

    pub fn venue(self) -> Venue {
        match self {
            Self::Usdm => Venue::BinanceUsdm,
            Self::Coinm => Venue::BinanceCoinm,
            Self::Spot => Venue::BinanceSpot,
        }
    }

    fn rest(self) -> &'static str {
        match self {
            Self::Usdm => "https://fapi.binance.com/fapi/v1",
            Self::Coinm => "https://dapi.binance.com/dapi/v1",
            Self::Spot => "https://api.binance.com/api/v3",
        }
    }

    pub fn seq_rule(self) -> SeqRule {
        match self {
            Self::Spot => SeqRule::Contiguous,
            _ => SeqRule::PrevId,
        }
    }

    pub fn has_open_interest(self) -> bool {
        self != Self::Spot
    }

    /// `symbol` must be lowercase.
    pub fn depth_ws_url(self, symbol: &str) -> String {
        match self {
            Self::Usdm => format!("{WS_PUBLIC}?streams={symbol}@depth@100ms"),
            Self::Coinm => {
                format!("wss://dstream.binance.com/stream?streams={symbol}@depth@100ms")
            }
            Self::Spot => {
                format!("wss://stream.binance.com:9443/stream?streams={symbol}@depth@100ms")
            }
        }
    }

    /// `symbol` must be lowercase.
    pub fn market_ws_url(self, symbol: &str) -> String {
        let futures = format!("{symbol}@aggTrade/{symbol}@forceOrder/{symbol}@markPrice@1s");
        match self {
            Self::Usdm => format!("{WS_MARKET}?streams={futures}"),
            Self::Coinm => format!("wss://dstream.binance.com/market/stream?streams={futures}"),
            Self::Spot => format!("wss://stream.binance.com:9443/stream?streams={symbol}@aggTrade"),
        }
    }

    pub fn depth_snapshot_url(self, symbol_upper: &str) -> String {
        format!("{}/depth?symbol={symbol_upper}&limit=1000", self.rest())
    }

    pub fn open_interest_url(self, symbol_upper: &str) -> String {
        format!("{}/openInterest?symbol={symbol_upper}", self.rest())
    }

    pub fn time_url(self) -> String {
        format!("{}/time", self.rest())
    }

    /// Futures: the full catalog (cached per process). Spot: one symbol, since
    /// the full spot catalog is several megabytes.
    pub fn exchange_info_url(self, symbol_upper: &str) -> String {
        match self {
            Self::Spot => format!("{}/exchangeInfo?symbol={symbol_upper}", self.rest()),
            _ => format!("{}/exchangeInfo", self.rest()),
        }
    }
}

pub fn ticker_ws_url() -> String {
    format!("{WS_MARKET}?streams=!miniTicker@arr")
}

pub fn ticker_24hr_url() -> String {
    format!("{REST_BASE}/fapi/v1/ticker/24hr")
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    stream: Cow<'a, str>,
    #[serde(borrow)]
    data: &'a RawValue,
}

pub use crate::market::Liquidation;

/// One decoded market-socket / depth-socket frame.
#[derive(Debug)]
pub enum MarketEvent {
    Depth(WsDepthUpdate),
    Trade(Trade),
    Liquidation(Liquidation),
    Mark(MarkInfo),
}

#[derive(Deserialize)]
struct AggTradeMsg<'a> {
    #[serde(rename = "p", borrow)]
    price: Cow<'a, str>,
    #[serde(rename = "q", borrow)]
    quantity: Cow<'a, str>,
    #[serde(rename = "T")]
    trade_time: u64,
    #[serde(rename = "m")]
    is_buyer_maker: bool,
    #[serde(rename = "f")]
    first_id: u64,
    #[serde(rename = "l")]
    last_id: u64,
}

#[derive(Deserialize)]
struct ForceOrderMsg<'a> {
    #[serde(borrow)]
    o: ForceOrderBody<'a>,
}

/// Fields of `o`: s, S, o, f, q, p, ap, X, l, z, T. Only those we use are read.
#[derive(Deserialize)]
struct ForceOrderBody<'a> {
    #[serde(rename = "S", borrow)]
    side: Cow<'a, str>,
    #[serde(rename = "q", borrow, default)]
    qty: Cow<'a, str>,
    #[serde(rename = "p", borrow, default)]
    price: Cow<'a, str>,
    #[serde(rename = "ap", borrow, default)]
    avg_price: Cow<'a, str>,
    #[serde(rename = "z", borrow, default)]
    filled_qty: Cow<'a, str>,
    #[serde(rename = "T")]
    trade_time: u64,
}

/// Fields: e, E, s, p, i, P, r, T.
#[derive(Deserialize)]
struct MarkPriceMsg<'a> {
    #[serde(rename = "E", default)]
    event_time: u64,
    #[serde(rename = "p", borrow)]
    mark: Cow<'a, str>,
    #[serde(rename = "i", borrow, default)]
    index: Cow<'a, str>,
    #[serde(rename = "r", borrow, default)]
    funding_rate: Cow<'a, str>,
    #[serde(rename = "T", default)]
    next_funding_ms: u64,
}

fn num(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

fn positive(s: &str) -> Option<f64> {
    num(s).filter(|v| *v > 0.0)
}

pub fn parse_agg_trade(raw: &str, received_at_ms: u64) -> Option<Trade> {
    let m: AggTradeMsg = serde_json::from_str(raw).ok()?;
    Some(Trade {
        timestamp_ms: m.trade_time,
        received_at_ms,
        price: num(&m.price)?,
        quantity: num(&m.quantity)?,
        is_buy: !m.is_buyer_maker,
        first_id: m.first_id,
        last_id: m.last_id,
    })
}

pub fn parse_force_order(raw: &str) -> Option<Liquidation> {
    let m: ForceOrderMsg = serde_json::from_str(raw).ok()?;
    let o = m.o;
    // Average fill price is 0 until something fills; fall back to the limit price.
    let price = positive(&o.avg_price).or_else(|| positive(&o.price))?;
    let qty = positive(&o.filled_qty).or_else(|| positive(&o.qty))?;
    Some(Liquidation {
        ts_ms: o.trade_time,
        side_is_sell: o.side.eq_ignore_ascii_case("SELL"),
        price,
        qty,
    })
}

pub fn parse_mark_price(raw: &str) -> Option<MarkInfo> {
    let m: MarkPriceMsg = serde_json::from_str(raw).ok()?;
    Some(MarkInfo {
        mark_price: num(&m.mark)?,
        index_price: num(&m.index).unwrap_or(0.0),
        funding_rate: num(&m.funding_rate).unwrap_or(0.0),
        next_funding_ms: m.next_funding_ms,
        ts_ms: m.event_time,
    })
}

/// Decode one combined-stream text frame from the depth or market socket.
/// Routes on the stream name; unknown streams and malformed frames give `None`.
pub fn decode_market_frame(text: &str, received_at_ms: u64) -> Option<MarketEvent> {
    let env: Envelope = serde_json::from_str(text).ok()?;
    let raw = env.data.get();
    let (_, kind) = env.stream.split_once('@')?;
    if kind.starts_with("depth") {
        serde_json::from_str(raw).ok().map(MarketEvent::Depth)
    } else if kind == "aggTrade" {
        parse_agg_trade(raw, received_at_ms).map(MarketEvent::Trade)
    } else if kind == "forceOrder" {
        parse_force_order(raw).map(MarketEvent::Liquidation)
    } else if kind.starts_with("markPrice") {
        parse_mark_price(raw).map(MarketEvent::Mark)
    } else {
        None
    }
}

/// One entry of `!miniTicker@arr` (borrowed fields).
#[derive(Deserialize)]
struct MiniTickerMsg<'a> {
    #[serde(rename = "E")]
    event_time: u64,
    #[serde(rename = "s", borrow)]
    symbol: Cow<'a, str>,
    #[serde(rename = "c", borrow)]
    close: Cow<'a, str>,
    #[serde(rename = "o", borrow)]
    open: Cow<'a, str>,
    #[serde(rename = "q", borrow)]
    quote_volume: Cow<'a, str>,
}

/// Normalized ticker row shared by the WS and REST feeds.
#[derive(Clone, Debug, PartialEq)]
pub struct TickerRow {
    pub symbol: String,
    pub last_price: f64,
    pub open_24h: f64,
    pub quote_volume_24h: f64,
    pub event_time_ms: u64,
}

#[cfg(test)]
impl TickerRow {
    pub fn change_pct_24h(&self) -> f64 {
        if self.open_24h > 0.0 {
            (self.last_price - self.open_24h) / self.open_24h * 100.0
        } else {
            0.0
        }
    }
}

/// Decode a `!miniTicker@arr` combined-stream frame.
pub fn decode_ticker_frame(text: &str) -> Vec<TickerRow> {
    let Ok(env) = serde_json::from_str::<Envelope>(text) else {
        return Vec::new();
    };
    if !env.stream.contains("miniTicker") {
        return Vec::new();
    }
    let Ok(rows) = serde_json::from_str::<Vec<MiniTickerMsg>>(env.data.get()) else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|r| {
            Some(TickerRow {
                last_price: num(&r.close)?,
                open_24h: num(&r.open)?,
                quote_volume_24h: num(&r.quote_volume)?,
                event_time_ms: r.event_time,
                symbol: r.symbol.into_owned(),
            })
        })
        .collect()
}

/// `GET /fapi/v1/ticker/24hr` entry.
#[derive(Debug, Deserialize)]
pub struct RestTicker24hr {
    pub symbol: String,
    #[serde(rename = "lastPrice")]
    pub last_price: String,
    #[serde(rename = "openPrice")]
    pub open_price: String,
    #[serde(rename = "quoteVolume")]
    pub quote_volume: String,
    #[serde(rename = "closeTime", default)]
    pub close_time: u64,
}

impl RestTicker24hr {
    pub fn into_row(self) -> Option<TickerRow> {
        Some(TickerRow {
            last_price: num(&self.last_price)?,
            open_24h: num(&self.open_price)?,
            quote_volume_24h: num(&self.quote_volume)?,
            event_time_ms: self.close_time,
            symbol: self.symbol,
        })
    }
}

/// `GET /fapi/v1/openInterest`.
#[derive(Debug, Deserialize)]
pub struct RestOpenInterest {
    #[serde(rename = "openInterest")]
    pub open_interest: String,
    #[serde(default)]
    pub time: u64,
}

impl RestOpenInterest {
    pub fn qty(&self) -> Option<f64> {
        num(&self.open_interest).filter(|v| *v >= 0.0)
    }
}

pub fn derive_price_decimals(tick_size_raw: &str) -> usize {
    let trimmed = tick_size_raw.trim();
    let decimals = trimmed
        .split_once('.')
        .map(|(_, fractional)| fractional.trim_end_matches('0').len())
        .unwrap_or(0);
    decimals.min(MAX_PRICE_DECIMALS)
}

pub fn parse_tick_size_and_decimals(tick_size_raw: &str) -> Option<(f64, usize)> {
    let tick_size = tick_size_raw.trim().parse::<f64>().ok()?;
    if tick_size <= 0.0 {
        return None;
    }
    Some((tick_size, derive_price_decimals(tick_size_raw)))
}

fn filter_str<'a>(
    sym: &'a crate::models::ExchangeSymbolInfo,
    kind: &str,
    key: &str,
) -> Option<&'a str> {
    sym.filters.iter().find_map(|f| {
        (f.get("filterType").and_then(|v| v.as_str()) == Some(kind))
            .then(|| f.get(key).and_then(|v| v.as_str()))
            .flatten()
    })
}

/// The instrument for `symbol_upper`, if listed. USD-M contracts are one unit
/// of the base asset; COIN-M contracts are `contractSize` USD (inverse).
pub fn instrument(
    product: Product,
    info: &crate::models::ExchangeInfoResponse,
    symbol_upper: &str,
) -> Option<Instrument> {
    let sym = info.symbols.iter().find(|s| s.symbol == symbol_upper)?;
    let (tick_size, price_decimals) = filter_str(sym, "PRICE_FILTER", "tickSize")
        .and_then(parse_tick_size_and_decimals)
        .unwrap_or((DEFAULT_TICK_SIZE, DEFAULT_PRICE_DECIMALS));
    let lot_size = filter_str(sym, "LOT_SIZE", "stepSize")
        .and_then(num)
        .filter(|v| *v > 0.0)
        .unwrap_or(0.0);
    Some(Instrument {
        id: MarketId::new(product.venue(), symbol_upper),
        base: sym.base_asset.clone(),
        quote: if sym.quote_asset.is_empty() {
            "USDT".to_string()
        } else {
            sym.quote_asset.clone()
        },
        kind: match product {
            Product::Usdm => InstrumentKind::LinearPerp,
            Product::Coinm => InstrumentKind::InversePerp,
            Product::Spot => InstrumentKind::Spot,
        },
        tick_size,
        price_decimals,
        lot_size,
        contract_size: match product {
            Product::Coinm if sym.contract_size > 0.0 => sym.contract_size,
            Product::Coinm => 100.0,
            _ => 1.0,
        },
    })
}

#[cfg(test)]
#[path = "../../tests/unit/binance_tests.rs"]
mod tests;
