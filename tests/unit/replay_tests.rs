//! Replays recorded Binance USD-M traffic through the adapter and the sink.
//!
//! The fixture is JSON lines `{"src","recv","text"}` where `src` is `depth`,
//! `market`, `snapshot` (the bridging snapshot) or `snapshot_end` (a second
//! snapshot taken near the end, used to check the rebuilt book). Re-record with
//! `cargo test --release record_binance_usdm -- --ignored --nocapture`.

use super::*;
use crate::market::{FeedEvent, MarketId, Venue};
use crate::models::SharedState;
use crate::net::binance::{self, decode_market_frame};
use crate::net::depth_sync::SeqRule;
use serde::{Deserialize, Serialize};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/binance_usdm_ethusdt.jsonl"
);
const RECORD_SYMBOL: &str = "ethusdt";

#[derive(Serialize, Deserialize)]
struct Frame {
    src: String,
    recv: u64,
    text: String,
}

fn load() -> Vec<Frame> {
    std::fs::read_to_string(FIXTURE)
        .expect("fixture present")
        .lines()
        .map(|l| serde_json::from_str(l).expect("fixture line"))
        .collect()
}

fn instrument() -> Instrument {
    Instrument {
        id: MarketId::new(Venue::BinanceUsdm, RECORD_SYMBOL),
        base: "ETH".into(),
        quote: "USDT".into(),
        kind: crate::market::InstrumentKind::LinearPerp,
        tick_size: 0.01,
        price_decimals: 2,
        lot_size: 0.001,
        contract_size: 1.0,
    }
}

fn depth(f: &Frame) -> Option<WsDepthUpdate> {
    match decode_market_frame(&f.text, f.recv)? {
        MarketEvent::Depth(u) => Some(u),
        _ => None,
    }
}

/// Top `n` levels of each side, as `(price, qty)` rounded to avoid float noise.
fn top(levels: impl Iterator<Item = (f64, f64)>, n: usize) -> Vec<(i64, i64)> {
    levels
        .take(n)
        .map(|(p, q)| ((p * 1e4).round() as i64, (q * 1e6).round() as i64))
        .collect()
}

struct Replay {
    book: BinanceBook,
    st: SharedState,
    out: Vec<FeedEvent>,
    steps: Vec<Step>,
}

impl Replay {
    fn new() -> Self {
        let mut st = SharedState::new();
        st.apply(FeedEvent::Instrument(instrument()));
        Self {
            book: BinanceBook::new(instrument(), SeqRule::PrevId),
            st,
            out: Vec::new(),
            steps: Vec::new(),
        }
    }

    fn flush(&mut self) {
        for ev in self.out.drain(..) {
            self.st.apply(ev);
        }
    }

    fn depth(&mut self, u: WsDepthUpdate) -> Step {
        let step = self.book.on_depth(u, &mut self.out);
        self.steps.push(step);
        self.flush();
        if self.book.is_live() {
            let (b, a) = (self.st.order_book.best_bid(), self.st.order_book.best_ask());
            if let (Some((b, _)), Some((a, _))) = (b, a) {
                assert!(b < a, "book crossed: bid {b} >= ask {a}");
            }
        }
        step
    }

    fn snapshot(&mut self, text: &str) -> bool {
        let snap: RestDepthResponse = serde_json::from_str(text).expect("snapshot json");
        let gap = self.book.on_snapshot(&snap, &mut self.out);
        self.flush();
        gap
    }

    fn market(&mut self, f: &Frame) {
        if let Some(ev) = decode_market_frame(&f.text, f.recv) {
            if let Some(ev) = self.book.market_event(ev) {
                self.out.push(ev);
                self.flush();
            }
        }
    }
}

#[test]
fn replay_reaches_live_without_gaps() {
    let frames = load();
    let mut r = Replay::new();
    for f in &frames {
        match f.src.as_str() {
            "depth" => {
                if let Some(u) = depth(f) {
                    r.depth(u);
                }
            }
            "market" => r.market(f),
            "snapshot" => assert!(!r.snapshot(&f.text), "gap while bridging"),
            _ => {}
        }
    }
    assert!(r.book.is_live(), "never went live");
    // Going live usually happens inside the snapshot's buffer replay.
    assert!(r.steps.iter().filter(|s| **s == Step::WentLive).count() <= 1);
    assert!(!r.steps.contains(&Step::Gap), "sequence gap in recording");
    let applied = r.steps.iter().filter(|s| **s == Step::Applied).count();
    assert!(applied > 20, "only {applied} diffs applied");
    assert_eq!(r.st.conn, ConnState::Live);
    assert!(!r.st.trade_history.trades.is_empty(), "no trades replayed");
    assert!(r.st.mark.mark_price > 0.0, "no mark price replayed");
    assert!(!r.st.depth_history.columns.is_empty());
}

/// The book rebuilt from snapshot + diffs must match a later REST snapshot at
/// its own update id (levels touched by the diff that straddles it excluded).
#[test]
fn replayed_book_matches_later_snapshot() {
    let frames = load();
    let end: RestDepthResponse = frames
        .iter()
        .find(|f| f.src == "snapshot_end")
        .map(|f| serde_json::from_str(&f.text).unwrap())
        .expect("end snapshot in fixture");
    let x = end.last_update_id;
    let mut r = Replay::new();
    let mut compared = false;
    for f in &frames {
        match f.src.as_str() {
            "snapshot" => {
                r.snapshot(&f.text);
            }
            "depth" => {
                let Some(u) = depth(f) else { continue };
                if !compared && r.book.is_live() && u.final_update_id > x {
                    let skip: Vec<i64> = if u.first_update_id <= x {
                        u.bids
                            .iter()
                            .chain(&u.asks)
                            .map(|[p, _]| (p.parse::<f64>().unwrap() * 1e4).round() as i64)
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let keep = |v: Vec<(i64, i64)>| -> Vec<(i64, i64)> {
                        v.into_iter().filter(|(p, _)| !skip.contains(p)).collect()
                    };
                    let mut want = BinanceBook::new(instrument(), SeqRule::PrevId);
                    let mut ev = Vec::new();
                    want.on_snapshot(&end, &mut ev);
                    let mut want_st = SharedState::new();
                    for e in ev {
                        want_st.apply(e);
                    }
                    let book = &r.st.order_book;
                    let wb = &want_st.order_book;
                    let n = 50;
                    let bids = keep(top(book.bids.iter().rev().map(|(p, q)| (p.0, *q)), n));
                    let asks = keep(top(book.asks.iter().map(|(p, q)| (p.0, *q)), n));
                    assert!(
                        bids.len() > n / 2 && asks.len() > n / 2,
                        "too few levels compared"
                    );
                    assert_eq!(
                        bids,
                        keep(top(wb.bids.iter().rev().map(|(p, q)| (p.0, *q)), n)),
                        "bids differ at update {x}"
                    );
                    assert_eq!(
                        asks,
                        keep(top(wb.asks.iter().map(|(p, q)| (p.0, *q)), n)),
                        "asks differ at update {x}"
                    );
                    compared = true;
                }
                r.depth(u);
            }
            _ => {}
        }
    }
    assert!(compared, "recording does not cover the end snapshot");
}

/// Dropping one diff must be caught as a gap, and the next snapshot recovers.
#[test]
fn dropped_diff_is_a_gap_and_resync_recovers() {
    let frames = load();
    let mut r = Replay::new();
    let mut dropped = false;
    let mut gap_at = None;
    for (i, f) in frames.iter().enumerate() {
        match f.src.as_str() {
            "snapshot" => {
                r.snapshot(&f.text);
            }
            "depth" => {
                let Some(u) = depth(f) else { continue };
                if r.book.is_live() && !dropped && r.steps.len() > 10 {
                    dropped = true;
                    continue;
                }
                if r.depth(u) == Step::Gap {
                    gap_at = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let gap_at = gap_at.expect("dropped diff not detected");
    assert!(!r.book.is_live());
    // Everything after the gap is buffered; the end snapshot bridges it.
    let mut end_seen = false;
    for f in &frames[gap_at + 1..] {
        match f.src.as_str() {
            "depth" => {
                if let Some(u) = depth(f) {
                    r.depth(u);
                }
            }
            "snapshot_end" => {
                end_seen = true;
                assert!(!r.snapshot(&f.text));
            }
            _ => {}
        }
    }
    assert!(end_seen, "end snapshot came before the gap");
    assert!(r.book.is_live(), "did not recover after resync");
}

/// Records a fresh fixture from the live feed (weight: two depth snapshots).
#[test]
#[ignore]
fn record_binance_usdm() {
    use futures_util::StreamExt;
    use tokio_tungstenite::{connect_async, tungstenite::Message};

    let rt = tokio::runtime::Runtime::new().unwrap();
    let frames = rt.block_on(async {
        let (mut d, _) = connect_async(binance::Product::Usdm.depth_ws_url(RECORD_SYMBOL))
            .await
            .unwrap();
        let (mut m, _) = connect_async(binance::Product::Usdm.market_ws_url(RECORD_SYMBOL))
            .await
            .unwrap();
        let upper = RECORD_SYMBOL.to_uppercase();
        let start = tokio::time::Instant::now();
        let mut frames = Vec::new();
        let mut snap = None;
        let mut snap_end = None;
        let fetch = |u: String| async move {
            let url = binance::Product::Usdm.depth_snapshot_url(&u);
            crate::net::http::client()
                .get(url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        };
        loop {
            let t = start.elapsed().as_millis();
            if snap.is_none() && t > 1_000 {
                snap = Some(tokio::spawn(fetch(upper.clone())));
            }
            if snap_end.is_none() && t > 5_000 {
                snap_end = Some(tokio::spawn(fetch(upper.clone())));
            }
            if t > 7_000 {
                break;
            }
            for (src, h) in [("snapshot", &mut snap), ("snapshot_end", &mut snap_end)] {
                if let Some(j) = h.as_mut() {
                    if j.is_finished() {
                        let text = j.await.unwrap();
                        frames.push(Frame {
                            src: src.into(),
                            recv: crate::net::http::now_ms(),
                            text,
                        });
                        // Keep the slot non-empty so it is not fetched again.
                        *h = Some(tokio::spawn(std::future::pending::<String>()));
                    }
                }
            }
            let tick = tokio::time::sleep(std::time::Duration::from_millis(10));
            tokio::select! {
                Some(Ok(Message::Text(t))) = d.next() => frames.push(Frame {
                    src: "depth".into(), recv: crate::net::http::now_ms(), text: t.to_string() }),
                Some(Ok(Message::Text(t))) = m.next() => frames.push(Frame {
                    src: "market".into(), recv: crate::net::http::now_ms(), text: t.to_string() }),
                _ = tick => {}
            }
        }
        frames
    });
    let body: String = frames
        .iter()
        .map(|f| serde_json::to_string(f).unwrap() + "\n")
        .collect();
    std::fs::write(FIXTURE, body).unwrap();
    println!("wrote {} frames to {FIXTURE}", frames.len());
}
