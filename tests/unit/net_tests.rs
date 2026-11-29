use super::*;
use crate::micro::{BurstDirection, FillKillSample, RatioValue};
use crate::models::{ConnState, OiInfo, WsDepthUpdate};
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

fn make_depth_update(first: u64, last: u64, prev: u64) -> WsDepthUpdate {
    WsDepthUpdate {
        event_type: "depthUpdate".to_string(),
        event_time: 10,
        transaction_time: 0,
        symbol: "TESTUSDT".to_string(),
        first_update_id: first,
        final_update_id: last,
        prev_final_update_id: prev,
        bids: Vec::new(),
        asks: Vec::new(),
    }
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

    let mut update = make_depth_update(1, 2, 0);
    update.bids = vec![["100.0".to_string(), "0.0".to_string()]];

    session::apply_depth_update(&mut state, &update);

    assert_eq!(state.depth_epoch, 1);
}

#[test]
fn reset_fill_kill_clears_event_and_cumulative_histories() {
    let mut state = SharedState::new();
    let sample = FillKillSample {
        timestamp_ms: 1_000,
        fill_qty: 2.0,
        kill_qty: 1.0,
        pre_resting_walked_qty: 3.0,
        levels_moved: 1,
        ratio: RatioValue::Finite(2.0),
        direction: BurstDirection::Buy,
        signed_log_ratio: Some(0.3),
        overfill: true,
    };

    state
        .micro_metrics
        .fill_kill_history
        .samples
        .push_back(sample.clone());
    state.micro_metrics.on_fill_kill_sample(&sample);
    state.micro_metrics.reset_fill_kill();

    assert!(state.micro_metrics.fill_kill_history.samples.is_empty());
    assert!(state.micro_metrics.cumulative_history.samples.is_empty());
    assert_eq!(state.micro_metrics.cum_event_count, 0);
    assert_eq!(state.micro_metrics.cum_overfill_count, 0);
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

    let (mut depth, _) = connect_async(&binance::depth_ws_url("btcusdt"))
        .await
        .expect("depth connect");
    let (mut market, _) = connect_async(&binance::market_ws_url("btcusdt"))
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
