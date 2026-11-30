use super::*;
use crate::models::{ConnState, OiInfo};
use std::sync::atomic::AtomicUsize;

#[test]
fn backoff_grows_and_is_capped() {
    assert_eq!(backoff_ms(0, 0.0), 500);
    assert_eq!(backoff_ms(1, 0.0), 500);
    assert_eq!(backoff_ms(2, 0.0), 1000);
    assert_eq!(backoff_ms(3, 0.0), 2000);
    assert_eq!(backoff_ms(5, 0.0), 8000);
    assert_eq!(backoff_ms(6, 0.0), 15_000);
    assert_eq!(backoff_ms(1000, 1.0), 15_000);
}

#[test]
fn backoff_jitter_stays_within_bounds() {
    for attempt in 1..40 {
        for j in [0.0, 0.3, 0.999, 1.0, 5.0, -1.0] {
            let d = backoff_ms(attempt, j);
            assert!(
                (500..=15_000).contains(&d),
                "attempt {attempt} jitter {j}: {d}"
            );
        }
    }
    assert!(backoff_ms(2, 1.0) > backoff_ms(2, 0.0));
}

#[test]
fn jitter_is_in_unit_interval() {
    for _ in 0..1000 {
        let j = jitter();
        assert!((0.0..1.0).contains(&j));
    }
}

#[test]
fn wake_is_throttled_and_flushed() {
    let count = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&count);
    let cb: OnData = Arc::new(move || {
        c.fetch_add(1, Ordering::Relaxed);
    });
    let mut wake = Wake::new(Some(cb));
    let t0 = Instant::now();

    assert!(!wake.fire_at(t0), "nothing pending yet");
    wake.dirty = true;
    assert!(wake.fire_at(t0));
    assert_eq!(count.load(Ordering::Relaxed), 1);

    // within 8 ms: held back, still pending
    wake.dirty = true;
    assert!(!wake.fire_at(t0 + Duration::from_millis(3)));
    assert!(wake.dirty);
    assert_eq!(count.load(Ordering::Relaxed), 1);

    // after the interval the pending wake is delivered once
    assert!(wake.fire_at(t0 + Duration::from_millis(9)));
    assert!(!wake.fire_at(t0 + Duration::from_millis(30)));
    assert_eq!(count.load(Ordering::Relaxed), 2);
}

#[test]
fn wake_without_callback_is_harmless() {
    let mut wake = Wake::new(None);
    wake.data();
    wake.flush();
}

#[tokio::test]
async fn shutdown_handle_wakes_waiters() {
    let (handle, shutdown) = ShutdownHandle::new();
    assert!(!shutdown.is_set());
    let waiter = {
        let s = shutdown.clone();
        tokio::spawn(async move { s.wait().await })
    };
    handle.trigger();
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("wait() should resolve")
        .unwrap();
    assert!(shutdown.is_set());
}

#[tokio::test]
async fn shutdown_resolves_when_handle_dropped() {
    let (handle, shutdown) = ShutdownHandle::new();
    drop(handle);
    tokio::time::timeout(Duration::from_secs(1), shutdown.wait())
        .await
        .expect("dropped sender counts as shutdown");
}

#[tokio::test]
async fn shutdown_from_legacy_flag() {
    let flag = Arc::new(AtomicBool::new(false));
    let shutdown: Shutdown = Arc::clone(&flag).into();
    assert!(!shutdown.is_set());
    flag.store(true, Ordering::Relaxed);
    assert!(shutdown.is_set());
    tokio::time::timeout(Duration::from_secs(1), shutdown.wait())
        .await
        .expect("flag shutdown resolves");
}

#[test]
fn depth_epoch_increments_when_depth_update_applied() {
    let mut state = SharedState::new();
    state.tick_size = 1.0;
    state
        .order_book
        .bids
        .insert(ordered_float::OrderedFloat(100.0), 1.0);
    state
        .order_book
        .asks
        .insert(ordered_float::OrderedFloat(101.0), 1.0);

    state.apply_book_delta(10, &[(100.0, 0.0)], &[]);

    assert_eq!(state.depth_epoch, 1);
}

#[test]
fn conn_state_defaults_and_legacy_fields() {
    let st = SharedState::new();
    assert_eq!(st.conn, ConnState::Connecting);
    assert!(!st.connected);
    assert_eq!(st.conn_epoch, 0);
}

#[test]
fn oi_series_is_capped_to_one_hour() {
    let mut oi = OiInfo::default();
    for i in 0..400u64 {
        oi.push(i * 10_000, 100.0 + i as f64, 2.0);
    }
    let newest = 399 * 10_000;
    assert!(oi.series.front().unwrap().0 >= newest - 3_600_000);
    assert!(oi.series.len() <= 361);
    assert_eq!(oi.oi_qty, 499.0);
    assert_eq!(oi.oi_notional, 998.0);
    // out-of-order sample does not enter the series
    let len = oi.series.len();
    oi.push(5_000, 1.0, 2.0);
    assert_eq!(oi.series.len(), len);
}

#[test]
fn oi_delta_5m() {
    let mut oi = OiInfo::default();
    assert_eq!(oi.oi_delta_5m(), None);
    for i in 0..=30u64 {
        // one sample per 10 s, +1 contract per sample
        oi.push(1_000_000 + i * 10_000, 100.0 + i as f64, 1.0);
    }
    // newest = 130 at t=1_300_000; 5 min earlier is t=1_000_000 -> 100
    assert_eq!(oi.oi_delta_5m(), Some(30.0));

    let mut short = OiInfo::default();
    short.push(1_000_000, 10.0, 1.0);
    short.push(1_100_000, 12.0, 1.0);
    assert_eq!(short.oi_delta_5m(), None, "series does not span 5 minutes");
}

/// Live smoke test: `cargo test --release -- --ignored live_`.
/// Connects to both endpoints for ~5 s and expects depth and aggTrade frames.
#[tokio::test]
#[ignore]
async fn live_depth_and_trades_arrive() {
    use futures_util::StreamExt;
    use tokio_tungstenite::{connect_async, tungstenite::Message};

    let (mut depth, _) = connect_async(&binance::Product::Usdm.depth_ws_url("btcusdt"))
        .await
        .expect("depth connect");
    let (mut market, _) = connect_async(&binance::Product::Usdm.market_ws_url("btcusdt"))
        .await
        .expect("market connect");

    let (mut depth_n, mut trade_n) = (0u32, 0u32);
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            Some(Ok(Message::Text(t))) = depth.next() => {
                if matches!(binance::decode_market_frame(&t, 0), Some(binance::MarketEvent::Depth(_))) {
                    depth_n += 1;
                }
            }
            Some(Ok(Message::Text(t))) = market.next() => {
                if matches!(binance::decode_market_frame(&t, 0), Some(binance::MarketEvent::Trade(_))) {
                    trade_n += 1;
                }
            }
        }
    }
    assert!(depth_n > 0, "no depth messages in 5 s");
    assert!(trade_n > 0, "no aggTrade messages in 5 s");
}

/// Full session against the live exchange: must reach `Live`, receive mark
/// price and an OI sample, then stop on shutdown.
#[tokio::test]
#[ignore]
async fn live_session_reaches_live_state() {
    let shared = Arc::new(Mutex::new(SharedState::new()));
    let (handle, shutdown) = ShutdownHandle::new();
    let task = tokio::spawn(session::run_session(
        binance::Product::Usdm,
        "btcusdt".into(),
        Arc::clone(&shared),
        shutdown,
        None,
    ));
    tokio::time::sleep(Duration::from_secs(14)).await;
    {
        let st = lock(&shared);
        assert_eq!(st.conn, ConnState::Live, "status: {}", st.status_msg);
        assert!(st.connected);
        assert!(st.depth_epoch > 0);
        assert!(st.mark.mark_price > 0.0);
        assert!(st.oi.oi_qty > 0.0 && st.oi.oi_notional > 0.0);
        assert!(st.metrics.clock_offset().is_some());
    }
    handle.trigger();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("session stops on shutdown")
        .unwrap();
    assert_eq!(lock(&shared).conn, ConnState::Stopped);
}

/// Prints the first frames of a WebSocket: `PROBE_URL`, optional `PROBE_SEND`,
/// `PROBE_N` (default 5). A development aid for new venues.
#[test]
#[ignore]
fn probe_ws() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};
    let url = std::env::var("PROBE_URL").expect("PROBE_URL");
    let n: usize = std::env::var("PROBE_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let (mut ws, _) = connect_async(url.as_str()).await.expect("connect");
        if let Some(msg) = std::env::var("PROBE_SEND").ok().filter(|m| !m.is_empty()) {
            ws.send(Message::Text(msg.into())).await.unwrap();
        }
        let mut seen = 0;
        while seen < n {
            match tokio::time::timeout(Duration::from_secs(8), ws.next()).await {
                Ok(Some(Ok(Message::Text(t)))) => {
                    let t = t.to_string();
                    println!("FRAME {}", &t[..t.len().min(700)]);
                    seen += 1;
                }
                Ok(Some(Ok(_))) => {}
                other => {
                    println!("END {other:?}");
                    break;
                }
            }
        }
    });
}

/// Every venue reaches Live with a two-sided book. Network; run with
/// `cargo test --release live_all_venues -- --ignored --nocapture`.
#[test]
#[ignore]
fn live_all_venues() {
    use crate::market::{MarketId, Venue};
    let cases = [
        (Venue::BinanceUsdm, "btcusdt"),
        (Venue::BinanceCoinm, "btcusd_perp"),
        (Venue::BinanceSpot, "btcusdt"),
        (Venue::BybitLinear, "BTCUSDT"),
        (Venue::BybitInverse, "BTCUSD"),
        (Venue::BybitSpot, "BTCUSDT"),
        (Venue::Hyperliquid, "BTC"),
        (Venue::Hyperliquid, "xyz:TSLA"),
    ];
    let mut handles = Vec::new();
    for (venue, sym) in cases {
        let id = MarketId::new(venue, sym);
        let shared = Arc::new(Mutex::new(SharedState::new()));
        let (h, shutdown) = ShutdownHandle::new();
        spawn_market_task(&id, Arc::clone(&shared), shutdown, None);
        handles.push((id, shared, h));
    }
    std::thread::sleep(Duration::from_secs(20));
    let mut failed = Vec::new();
    for (id, shared, h) in &handles {
        let st = lock(shared);
        let (b, a) = (st.order_book.best_bid(), st.order_book.best_ask());
        let inst = st
            .instrument
            .as_ref()
            .map(|i| (i.tick_size, i.contract_size, i.kind));
        println!(
            "{id:<22} {:?} bids={} asks={} bb={b:?} ba={a:?} trades={} mark={:.2} oi={:.0} inst={inst:?} msg={}",
            st.conn,
            st.order_book.bids.len(),
            st.order_book.asks.len(),
            st.trade_history.trades.len(),
            st.mark.mark_price,
            st.oi.oi_notional,
            st.status_msg
        );
        let ok =
            st.conn == ConnState::Live && matches!((b, a), (Some((b, _)), Some((a, _))) if b < a);
        if !ok {
            failed.push(id.to_string());
        }
        h.trigger();
    }
    assert!(failed.is_empty(), "not live: {failed:?}");
}

/// Combined BTC across BN-F, BY-F and HL reaches Live with every venue's
/// share. Network; `cargo test --release live_combined -- --ignored --nocapture`.
#[test]
#[ignore]
fn live_combined() {
    use crate::market::{MarketId, Venue};
    let id = MarketId::new(Venue::Combined, "BTC");
    let (h, shutdown) = ShutdownHandle::new();
    let sources: Vec<_> = combine::sources_for("BTC")
        .into_iter()
        .map(|sid| {
            let s = Arc::new(Mutex::new(SharedState::new()));
            spawn_market_task(&sid, Arc::clone(&s), shutdown.clone(), None);
            (sid, s)
        })
        .collect();
    let shared = Arc::new(Mutex::new(SharedState::new()));
    spawn_combiner(&id, sources, Arc::clone(&shared), shutdown, None);
    std::thread::sleep(Duration::from_secs(20));
    let st = lock(&shared);
    println!(
        "{:?} {} tick={} bb={:?} ba={:?} trades={} oi={:.0}",
        st.conn,
        st.status_msg,
        st.tick_size,
        st.order_book.best_bid(),
        st.order_book.best_ask(),
        st.trade_history.trades.len(),
        st.oi.oi_notional
    );
    for s in st.sources.iter() {
        println!(
            "  {} live={} bids={} asks={} bb={:?}",
            s.id,
            s.live,
            s.bids.len(),
            s.asks.len(),
            s.bids.first()
        );
    }
    assert_eq!(st.conn, ConnState::Live);
    assert!(st.sources.iter().all(|s| s.live && !s.bids.is_empty()));
    let (b, a) = (
        st.order_book.best_bid().unwrap().0,
        st.order_book.best_ask().unwrap().0,
    );
    // Venues may disagree by a few bps; anything wide means a bucketing bug.
    assert!(
        (b - a) / a < 0.002,
        "combined book crossed too far: {b} {a}"
    );
    h.trigger();
}

#[test]
fn hl_book_poll_shares_a_rate_budget() {
    use super::push_session::hl_poll_interval;
    use std::time::Duration;
    assert_eq!(hl_poll_interval(0), Duration::from_millis(500));
    assert_eq!(hl_poll_interval(1), Duration::from_millis(500));
    // Ten markets: each at 2 s, all of them together at 5 requests/s.
    assert_eq!(hl_poll_interval(10), Duration::from_secs(2));
}
