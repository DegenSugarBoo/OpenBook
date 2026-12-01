//! Hyperliquid public data: endpoints, decoding, instruments and book rules.
//! No I/O; the session owns the socket.
//!
//! `l2Book` pushes the top 20 levels per side as a full snapshot each time.
//! [`HlBook`] diffs consecutive snapshots into deltas, so the heatmap keeps its
//! history and metrics see ordinary book changes.
//!
//! The `l2Book` socket channel is throttled (measured: one push every ~11 s,
//! main dex and HIP-3 alike), while `bbo` streams every block. So the session
//! polls the REST `l2Book` for depth and folds `bbo` into the top of the book
//! between polls. Builder-deployed dexes (such
//! as trade.xyz) use the same API with `dex:COIN` names.

use std::collections::HashMap;

use ordered_float::OrderedFloat;
use serde::Deserialize;

use super::num;

use crate::market::{FeedEvent, Instrument, InstrumentKind, Level, MarketId, Venue};
use crate::models::{ConnState, MarkInfo, Trade};

pub const WS_URL: &str = "wss://api.hyperliquid.xyz/ws";
pub const INFO_URL: &str = "https://api.hyperliquid.xyz/info";
pub const PING_MSG: &str = r#"{"method":"ping"}"#;
/// Hyperliquid prices carry at most this many significant figures.
const MAX_SIG_FIGS: i32 = 5;
/// Perp prices carry at most `MAX_PERP_DECIMALS - szDecimals` decimals.
const MAX_PERP_DECIMALS: i32 = 6;

/// `xyz:TSLA` → `Some("xyz")`; main-dex coins have no prefix.
pub fn dex_of(coin: &str) -> Option<&str> {
    coin.split_once(':').map(|(d, _)| d)
}

pub fn subscribe_msgs(coin: &str) -> Vec<String> {
    ["l2Book", "bbo", "trades", "activeAssetCtx"]
        .iter()
        .map(|t| {
            serde_json::json!({
                "method": "subscribe",
                "subscription": { "type": t, "coin": coin }
            })
            .to_string()
        })
        .collect()
}

/// Body for `metaAndAssetCtxs` on the coin's dex.
pub fn meta_request(dex: Option<&str>) -> String {
    match dex {
        Some(d) => serde_json::json!({ "type": "metaAndAssetCtxs", "dex": d }).to_string(),
        None => r#"{"type":"metaAndAssetCtxs"}"#.to_string(),
    }
}

pub const PERP_DEXS_REQUEST: &str = r#"{"type":"perpDexs"}"#;

/// Price tick at `price`: five significant figures, capped by the
/// `6 - szDecimals` decimal limit.
pub fn tick_at(price: f64, sz_decimals: u32) -> (f64, usize) {
    let max_dec = (MAX_PERP_DECIMALS - sz_decimals as i32).max(0);
    let sig_dec = if price > 0.0 {
        MAX_SIG_FIGS - 1 - price.log10().floor() as i32
    } else {
        max_dec
    };
    let dec = sig_dec.clamp(i32::MIN, max_dec);
    (10f64.powi(-dec), dec.max(0) as usize)
}

// ---------------------------------------------------------------- REST

#[derive(Deserialize)]
pub struct Meta {
    pub universe: Vec<AssetMeta>,
}

#[derive(Deserialize)]
pub struct AssetMeta {
    pub name: String,
    #[serde(rename = "szDecimals")]
    pub sz_decimals: u32,
    #[serde(rename = "isDelisted", default)]
    pub delisted: bool,
}

#[derive(Deserialize, Default)]
pub struct AssetCtx {
    #[serde(rename = "markPx", default)]
    pub mark: Option<String>,
    #[serde(rename = "oraclePx", default)]
    pub oracle: Option<String>,
    #[serde(rename = "prevDayPx", default)]
    pub prev_day: Option<String>,
    #[serde(rename = "dayNtlVlm", default)]
    pub day_volume: Option<String>,
    #[serde(default)]
    pub funding: Option<String>,
    #[serde(rename = "openInterest", default)]
    pub open_interest: Option<String>,
}

fn opt_num(s: &Option<String>) -> Option<f64> {
    s.as_deref().and_then(num)
}

impl AssetCtx {
    pub fn mark(&self) -> Option<f64> {
        opt_num(&self.mark)
    }
    pub fn prev_day(&self) -> Option<f64> {
        opt_num(&self.prev_day)
    }
    pub fn day_volume(&self) -> Option<f64> {
        opt_num(&self.day_volume)
    }
}

/// Parses `metaAndAssetCtxs` into `(asset, ctx)` pairs.
pub fn parse_meta_and_ctxs(body: &str) -> Result<Vec<(AssetMeta, AssetCtx)>, String> {
    let (meta, ctxs): (Meta, Vec<AssetCtx>) =
        serde_json::from_str(body).map_err(|e| e.to_string())?;
    let mut ctxs = ctxs.into_iter();
    Ok(meta
        .universe
        .into_iter()
        .map(|a| (a, ctxs.next().unwrap_or_default()))
        .collect())
}

/// Builder dex names from `perpDexs` (the first entry, the main dex, is null).
pub fn parse_perp_dexs(body: &str) -> Vec<String> {
    #[derive(Deserialize)]
    struct Dex {
        name: String,
    }
    serde_json::from_str::<Vec<Option<Dex>>>(body)
        .map(|v| v.into_iter().flatten().map(|d| d.name).collect())
        .unwrap_or_default()
}

/// Builds the instrument for `coin` from its dex's `metaAndAssetCtxs`.
pub fn instrument(coin: &str, assets: &[(AssetMeta, AssetCtx)]) -> Option<Instrument> {
    let (meta, ctx) = assets.iter().find(|(a, _)| a.name == coin && !a.delisted)?;
    let px = ctx.mark().unwrap_or(0.0);
    let (tick_size, price_decimals) = tick_at(px, meta.sz_decimals);
    let bare = coin.split_once(':').map(|(_, c)| c).unwrap_or(coin);
    Some(Instrument {
        id: MarketId::new(Venue::Hyperliquid, coin),
        base: bare.to_string(),
        quote: "USD".into(),
        kind: InstrumentKind::LinearPerp,
        tick_size,
        price_decimals,
        lot_size: 10f64.powi(-(meta.sz_decimals as i32)),
        contract_size: 1.0,
    })
}

// ---------------------------------------------------------------- WS frames

#[derive(Deserialize)]
struct Frame<'a> {
    channel: &'a str,
    #[serde(borrow)]
    data: Option<&'a serde_json::value::RawValue>,
}

#[derive(Deserialize)]
struct WsLevel<'a> {
    px: &'a str,
    sz: &'a str,
}

#[derive(Deserialize)]
struct WsBook<'a> {
    time: u64,
    #[serde(borrow)]
    levels: [Vec<WsLevel<'a>>; 2],
}

#[derive(Deserialize)]
struct WsBbo<'a> {
    time: u64,
    #[serde(borrow)]
    bbo: [Option<WsLevel<'a>>; 2],
}

#[derive(Deserialize)]
struct WsTrade<'a> {
    side: &'a str,
    px: &'a str,
    sz: &'a str,
    time: u64,
    #[serde(default)]
    tid: u64,
}

#[derive(Deserialize)]
struct WsCtx {
    ctx: AssetCtx,
}

pub enum HlEvent {
    Book {
        ts_ms: u64,
        bids: Vec<Level>,
        asks: Vec<Level>,
    },
    /// Best bid and ask, pushed every block.
    Bbo {
        ts_ms: u64,
        bid: Option<Level>,
        ask: Option<Level>,
    },
    Trades(Vec<Trade>),
    Ctx(AssetCtx),
    Pong,
    /// Subscription acknowledged or rejected (`error` channel).
    Error(String),
}

pub fn decode(text: &str, received_at_ms: u64) -> Option<HlEvent> {
    let f: Frame = serde_json::from_str(text).ok()?;
    let raw = || f.data.map(|d| d.get());
    match f.channel {
        "l2Book" => {
            let b: WsBook = serde_json::from_str(raw()?).ok()?;
            let side = |v: &[WsLevel]| -> Vec<Level> {
                v.iter()
                    .filter_map(|l| Some((num(l.px)?, num(l.sz)?)))
                    .collect()
            };
            Some(HlEvent::Book {
                ts_ms: b.time,
                bids: side(&b.levels[0]),
                asks: side(&b.levels[1]),
            })
        }
        "bbo" => {
            let b: WsBbo = serde_json::from_str(raw()?).ok()?;
            let lvl = |l: &Option<WsLevel>| l.as_ref().and_then(|l| Some((num(l.px)?, num(l.sz)?)));
            Some(HlEvent::Bbo {
                ts_ms: b.time,
                bid: lvl(&b.bbo[0]),
                ask: lvl(&b.bbo[1]),
            })
        }
        "trades" => {
            let t: Vec<WsTrade> = serde_json::from_str(raw()?).ok()?;
            Some(HlEvent::Trades(
                t.into_iter()
                    .filter_map(|t| {
                        Some(Trade {
                            timestamp_ms: t.time,
                            received_at_ms,
                            price: num(t.px)?,
                            quantity: num(t.sz)?,
                            // `side` is the aggressor: B buys, A sells.
                            is_buy: t.side == "B",
                            first_id: t.tid,
                            last_id: t.tid,
                        })
                    })
                    .collect(),
            ))
        }
        "activeAssetCtx" => {
            let c: WsCtx = serde_json::from_str(raw()?).ok()?;
            Some(HlEvent::Ctx(c.ctx))
        }
        "pong" => Some(HlEvent::Pong),
        "error" => Some(HlEvent::Error(raw().unwrap_or("").to_string())),
        _ => None,
    }
}

// ---------------------------------------------------------------- book rules

const OI_EVERY_MS: u64 = 10_000;
const HOUR_MS: u64 = 3_600_000;

type Side = HashMap<OrderedFloat<f64>, f64>;

/// Sizes are already base units, so no instrument conversion is needed.
#[derive(Default)]
pub struct HlBook {
    bids: Side,
    asks: Side,
    live: bool,
    last_ts: u64,
    last_oi_ms: u64,
    /// Latest `bbo`, re-applied over a book snapshot older than it.
    last_bbo: Option<(u64, Option<Level>, Option<Level>)>,
}

impl HlBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_live(&self) -> bool {
        self.live
    }

    /// Delta that turns `prev` into `next`; `prev` becomes `next`.
    fn diff(prev: &mut Side, next: &[Level]) -> Vec<Level> {
        let mut out = Vec::with_capacity(next.len() + 4);
        let mut fresh = Side::with_capacity(next.len());
        for &(p, q) in next {
            if prev.get(&OrderedFloat(p)) != Some(&q) {
                out.push((p, q));
            }
            fresh.insert(OrderedFloat(p), q);
        }
        for p in prev.keys() {
            if !fresh.contains_key(p) {
                out.push((p.0, 0.0));
            }
        }
        *prev = fresh;
        out
    }

    /// Puts `bid`/`ask` on top of the book: levels through them are removed
    /// and their own size set. Returns the per-side changes.
    fn apply_bbo(&mut self, bid: Option<Level>, ask: Option<Level>) -> (Vec<Level>, Vec<Level>) {
        fn top(
            side: &mut Side,
            best: Option<Level>,
            through: impl Fn(f64, f64) -> bool,
        ) -> Vec<Level> {
            let Some((bp, bq)) = best else {
                return Vec::new();
            };
            let mut out: Vec<Level> = side
                .keys()
                .filter(|p| through(p.0, bp))
                .map(|p| (p.0, 0.0))
                .collect();
            for (p, _) in &out {
                side.remove(&OrderedFloat(*p));
            }
            if side.get(&OrderedFloat(bp)) != Some(&bq) {
                side.insert(OrderedFloat(bp), bq);
                out.push((bp, bq));
            }
            out
        }
        (
            top(&mut self.bids, bid, |p, best| p > best),
            top(&mut self.asks, ask, |p, best| p < best),
        )
    }

    pub fn on_event(&mut self, ev: HlEvent, out: &mut Vec<FeedEvent>) {
        fn push_delta(out: &mut Vec<FeedEvent>, event_ms: u64, bids: Vec<Level>, asks: Vec<Level>) {
            if !bids.is_empty() || !asks.is_empty() {
                out.push(FeedEvent::BookDelta {
                    event_ms,
                    bids,
                    asks,
                });
            }
        }
        match ev {
            HlEvent::Bbo { ts_ms, bid, ask } => {
                if !self.live || ts_ms < self.last_ts {
                    self.last_bbo = Some((ts_ms, bid, ask));
                    return;
                }
                if self.last_bbo.is_some_and(|(t, _, _)| ts_ms < t) {
                    return;
                }
                self.last_bbo = Some((ts_ms, bid, ask));
                let (bids, asks) = self.apply_bbo(bid, ask);
                push_delta(out, ts_ms, bids, asks);
            }
            HlEvent::Book { ts_ms, bids, asks } => {
                // Equal times are the same book (socket and poll overlap).
                if ts_ms <= self.last_ts {
                    return;
                }
                self.last_ts = ts_ms;
                if !self.live {
                    self.live = true;
                    self.bids = bids.iter().map(|&(p, q)| (OrderedFloat(p), q)).collect();
                    self.asks = asks.iter().map(|&(p, q)| (OrderedFloat(p), q)).collect();
                    // A `bbo` buffered before going live may be newer than
                    // this snapshot: open on it, not on the older top.
                    let newer = self.last_bbo.filter(|&(t, _, _)| t > ts_ms);
                    let (bids, asks) = match newer {
                        Some((_, b, a)) => {
                            self.apply_bbo(b, a);
                            (
                                self.bids.iter().map(|(p, q)| (p.0, *q)).collect(),
                                self.asks.iter().map(|(p, q)| (p.0, *q)).collect(),
                            )
                        }
                        None => (bids, asks),
                    };
                    out.push(FeedEvent::BookSnapshot { bids, asks });
                    out.push(FeedEvent::Status(ConnState::Live, "Live".into()));
                    return;
                }
                let mut bids = Self::diff(&mut self.bids, &bids);
                let mut asks = Self::diff(&mut self.asks, &asks);
                // A newer `bbo` already moved the top past this snapshot.
                if let Some((t, b, a)) = self.last_bbo {
                    if t > ts_ms {
                        let (bb, aa) = self.apply_bbo(b, a);
                        bids.extend(bb);
                        asks.extend(aa);
                    }
                }
                push_delta(out, ts_ms, bids, asks);
            }
            HlEvent::Trades(trades) => out.extend(trades.into_iter().map(FeedEvent::Trade)),
            HlEvent::Ctx(c) => {
                let n = opt_num;
                let Some(mark) = c.mark() else { return };
                let ts = self.last_ts;
                out.push(FeedEvent::Mark(MarkInfo {
                    mark_price: mark,
                    index_price: n(&c.oracle).unwrap_or(0.0),
                    funding_rate: n(&c.funding).unwrap_or(0.0),
                    // Funding settles every hour, on the hour.
                    next_funding_ms: (ts / HOUR_MS + 1) * HOUR_MS,
                    ts_ms: ts,
                }));
                if let Some(oi) = n(&c.open_interest) {
                    if ts >= self.last_oi_ms + OI_EVERY_MS {
                        self.last_oi_ms = ts;
                        out.push(FeedEvent::OpenInterest {
                            ts_ms: ts,
                            base_qty: oi,
                        });
                    }
                }
            }
            HlEvent::Pong | HlEvent::Error(_) => {}
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/hyperliquid_tests.rs"]
mod tests;
