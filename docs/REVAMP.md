# OpenBook revamp: critique and plan

Scope: `src/main.rs` (666 lines), `models.rs` (700), `micro.rs` (660), `workspace.rs` (476), `ui.rs` (3668), README, Cargo.toml.
Every claim below was checked against the code at the cited line. Claims I could not confirm were dropped or marked "verify".

Already done on this branch, not repeated here: the heatmap keeps compact `DepthColumnHistory` columns instead of 800 book copies, and Fill:Kill bursts keep 512 levels instead of cloning the book.

Resolved versions today (Cargo.lock): eframe 0.33.3, egui_tiles 0.14.1, reqwest 0.11.27, tokio-tungstenite 0.21.0, ordered-float 4.6.0.

---

## 1. Critique

### 1.1 Correctness and robustness (fix these first)

| # | Problem | Where |
|---|---------|-------|
| C1 | **No reconnect for connect or snapshot failures.** `ws_loop` sets `status_msg` and `return`s on WS connect error, snapshot fetch error and snapshot parse error. The thread exits, the UI shows "WebSocket error..." forever, and only the Connect button recovers. | `main.rs:336-343`, `421-433` |
| C2 | **A dropped or closed socket is never noticed.** The reader task `break`s on `Close`/`Err`, which drops `tx`. The main loop uses `while let Ok(..) = rx.try_recv()`, which treats `Disconnected` like `Empty`. The loop spins on a dead feed with `connected = true` and "Live" in the header. There is no stale-data watchdog either. | `main.rs:360-408`, `563`, `614` |
| C3 | **Reconnect logic lives in the UI and keys off a string.** On a gap the WS task sets `shutdown_flag = true`, sleeps 1 s and exits. The UI sees `status_msg.contains("Desynced")`, waits another 1 s and calls `reconnect()`. The state machine is a substring match across two threads. | `main.rs:598-609`, `ui.rs:738-751` |
| C4 | **Snapshot sync can stick forever.** The first event must satisfy `U <= lastUpdateId <= u`. The pre-sync drain and the main loop silently drop every non-bridging event. If the snapshot is older than the first buffered event (Binance's rule is to re-fetch the snapshot), nothing ever bridges and the state stays at "Syncing..." with no timeout or retry. The bridge and `pu` checks themselves match the futures rules (`can_bridge_snapshot`, `is_contiguous`). | `main.rs:274-280`, `524-554`, `563-592` |
| C5 | **Mixed clock domains.** Burst start and sample timestamps are exchange trade times. The flush check, rolling-window prune and cumulative sampling are fed local `SystemTime` (`current_time_ms_u64()`), with no `clock_offset` applied. A local clock that runs ahead flushes bursts immediately. One that runs behind never flushes them on age, because `saturating_sub` returns 0. `TradeHistory` uses local `received_at_ms`, while the heatmap overlay and TPS use exchange time. | `main.rs:642-657`, `micro.rs:237-257`, `364-372`, `models.rs:539-550` |
| C6 | **Depth and trades are processed out of event order.** Two channels are drained depth-first, then trades. Burst "pre-book" can already include the depth diff that consumed the liquidity, which skews fill:kill. | `main.rs:563-640`, `micro.rs:267-298` |
| C7 | **Order-book ladder bucketing is wrong for asks and float-fragile.** `(price / bucket).floor() * bucket` is used for both sides. With a 1.0 bin, an ask at 60000.6 lands in bucket 60000 beside a bid at 60000.5, so the book looks crossed. Asks should round up. Float division also misbins (0.3/0.1 = 2.9999999999999996). Use integer tick indexes (`price_to_tick_index` already exists in `micro.rs:597`). | `ui.rs:1630-1660` |
| C8 | **Window label is wrong.** The UI says "5m" in 7 places (`ui.rs:2132-2148`, `2355`, `2376`, `2416`) but `ROLLING_WINDOW_MS = 180_000` (3 min, `micro.rs:5`). | see left |
| C9 | **Ticker feed dies permanently if the catalog fetch fails once.** `ticker_ws_loop` returns, and the picker status is `Error` forever. After that the WS reconnect loop is fine (3 s retry), but with no backoff and no jitter. | `main.rs:158-163`, `177-260` |
| C10 | **Unvalidated symbol.** Connect takes free text, lowercases it and builds the URL. An unknown symbol produces a REST error JSON, then "Snapshot parse error", then a dead thread (C1). The catalog is already loaded and unused for validation. | `ui.rs:490-509`, `main.rs:327-333` |
| C11 | **No ping/pong or 24 h rotation handling.** The write half of the split socket is dropped (`_write`), and Binance futures streams are cut at 24 h. Verify whether tungstenite flushes pongs without a live write half. Either way, plan a proactive reconnect before the 24 h cut. | `main.rs:350`, `203` |
| C12 | **Bin-width input does not bin the heatmap.** `active_bin_width` only snaps the auto-center (`ui.rs:766`) and buckets the ladder. Heatmap rows are pixel rows, so there is no real tick aggregation and the label is misleading. The setting lives in the Order Book pane but affects the heatmap. | `ui.rs:1609-1618`, `2690-2775` |
| C13 | `unwrap()` on locks (22 in `main.rs`, 4 in `ui.rs`) and on `SystemTime::duration_since` (`main.rs:313-316`, `587-590`, `ui.rs:3539-3542`). One panic on the WS thread poisons the mutex, and the next UI frame panics too. | see left |
| C14 | **Single-symbol state is created by swapping `Arc<Mutex<SharedState>>`.** Old tasks keep writing to the orphaned state until their flag is polled. The `ws_running` field is write-only (`ui.rs:289`, `444`, `538`). | `ui.rs:490-539` |

### 1.2 Performance and smoothness

| # | Problem | Where |
|---|---------|-------|
| P1 | **The UI is repaint-polled, and the network never wakes it.** There is exactly one `request_repaint*` call, `request_repaint_after(66 ms)` idle or 16 ms for 200 ms after a wheel, drag or click (hover does not count). Data arrives every 100 ms (depth) and continuously (trades). Idle rendering is ~15 fps, and a new frame can be up to 66 ms stale. The WS task should call `ctx.request_repaint()` on new data, throttled to a frame budget. | `ui.rs:37-39`, `720-727`, `2802`, `2833`, `3222-3258` |
| P2 | **The heatmap scrolls in 250 ms steps.** The texture is rebuilt only when the key changes, and the key includes `depth_history_epoch`, which advances once per 250 ms column. The time axis has no sub-column offset, so it jumps instead of gliding. The image is also capped at 800x600 and drawn with `NEAREST`, so it is blocky on large windows. | `ui.rs:2932-2956`, `models.rs:11` |
| P3 | **Heatmap rebuild is a full CPU redraw.** Per rebuild it zeroes two `slices x img_h` f32 grids, re-bins every level of every column, converts to Color32 per pixel and uploads the whole texture. A pan or zoom rebuilds every frame. The "reusable" pixel buffer is `mem::take`n into the `ColorImage` and consumed, so it reallocates each time (~1.9 MB at 800x600). | `ui.rs:2690-2775`, `2748`, `2772` |
| P4 | **The UI snapshot is O(history) per frame under the shared lock.** `clone_snapshot` runs every frame (`ui.rs:733-736`). It iterates the whole trade deque for `rolling_tps` (`models.rs:569-582`), runs two `estimate_market_impact` walks even if the impact pane is hidden, and rebuilds `snapshot_trades` (every trade in the 180 s window, 32 B each) whenever `trade_epoch` changes, which is nearly every frame in a busy market. Bids and asks (up to 3000 levels each) are also re-collected on every depth tick. The WS thread is blocked for all of this. | `ui.rs:3538-3663` |
| P5 | **Fill:Kill series are re-cloned as a whole.** `fill_kill_series` and `cumulative_series` (up to 10k samples each) are copied on every epoch bump. `prune_rolling_window` also rewrites every cumulative sample each time anything is pruned. | `ui.rs:3604-3625`, `micro.rs:405-435` |
| P6 | **Per-frame trade-marker work.** The heatmap folds over all trades for `max_trade_qty` and then draws a `circle_filled` per visible trade every frame, with no decimation. The tape counts `rows_after_filter` over all trades every frame. | `ui.rs:3056-3090`, `1957-2003` |
| P7 | **The ladder allocates every frame.** It rebuilds two `BTreeMap`s from up to 3000 levels per side, then collects, per frame. | `ui.rs:1630-1660` |
| P8 | **WS thread: 5 ms poll loop that locks the mutex every iteration.** `sleep(5 ms)` plus `try_recv` replaces `select!`. Each pass takes the lock (`main.rs:641-657`) even with no data, ~200 lock acquisitions per second, which collide with the UI's snapshot. | `main.rs:557-661` |
| P9 | **Double JSON parse and per-level String allocs.** Every frame is parsed into `serde_json::Value`, then `from_value(data.clone())` into the typed struct (`main.rs:367-372`, `380`, and again for tickers at `210-213`). `bids`/`asks` are `Vec<[String; 2]>`, so each level allocates two Strings that are parsed again in `apply_update` and `apply_snapshot` (`models.rs:101-144`). | see left |
| P10 | **Perf overlay is on by default** and shows developer-only fields (EMA, snap delta, bins), plus a hint box that is always drawn. | `ui.rs:485`, `3095-3150` |
| P11 | **Auto-center EMA is per frame, not per second.** `alpha = 0.03` is tuned for "30 FPS" (`ui.rs:756`), but idle is ~15 fps, so the settle time depends on the repaint rate and visibly changes during interaction. | `ui.rs:753-768` |
| P12 | **Process overhead.** Each `spawn_ws_task` creates a std thread plus `Runtime::new()`, which is the multi-thread runtime with one worker per core, on every reconnect and symbol change. The ticker task adds another runtime. A `reqwest::Client` is also built per request (no connection reuse, TLS handshake each time). | `main.rs:48-62`, `142-153`, `77`, `105`, `413` |

### 1.3 Architecture and code quality

- **`OrderBookApp` is a god object**: 59 fields (`ui.rs:273-333`). They mix network handles, picker state, layout-profile state with four modal flags, heatmap view state, tape/impact/fill-kill UI settings, perf stats and string buffers for numeric inputs (`*_input`).
- **`update()` is ~860 lines** (`ui.rs:717-1577`) with a pile of `let mut trigger_*` flags to defer actions out of closures.
- **`ui.rs` is 3668 lines** holding rendering, layout profiles, picker, perf stats, snapshot cloning (`SharedState::clone_snapshot` at `ui.rs:3537` sits in the UI file), color ramps and helpers. Models and UI are coupled through `StateSnapshot`, which is defined in `ui.rs`.
- **One coarse `Arc<Mutex<SharedState>>`** shared by the WS thread and the UI. It carries eight epoch counters plus a parallel set of `snapshot_*` caches (`models.rs:585-612`). Epoch-plus-cache is a hand-rolled version of "publish immutable snapshots".
- **Stringly state**: connection state is `status_msg: String` plus `connected: bool`. The picker status is an enum, the book status is not.
- **Duplicated ticker code**: the REST snapshot and WS update both parse three strings and compute `change_pct` and update `LiveTicker` in two copies (`main.rs:99-138` vs `205-252`).
- **Dead or misleading code**: `_bucket_size` is threaded through `spawn_ws_task(bucket_size)` and `ws_loop(_bucket_size)` and never used (`main.rs:50`, `321`; passed from `ui.rs:420-425`, `532-537`). `ws_running` is write-only. `#[allow(dead_code)]` hides unused WS fields. The `impact_notional_input` is parsed twice (`ui.rs:729`, `1818`). `impact_side_is_buy` is a UI toggle although both sides are always computed.
- **Magic numbers and scattered color**: 64 `Color32::from_rgb/rgba` calls in `ui.rs`, mostly inline (the `13,17,23` background appears in at least 3 places: `357`, `2700`, plus panels). Constants such as `5000.0` (price range clamp, `805`, `2793`), `800`/`600` (image cap), `0.16` (live strip), `66/16/200` (repaint), `15` (`DEPTH_LEVELS`), and 3 s/1 s/300 ms/5 ms timing literals are scattered across files.
- **No logging**: 4 `eprintln!` calls total (`main.rs`). No levels, no timestamps, no in-app log.
- **Time handling by hand**: `format_hms_millis` (`ui.rs:264`) computes UTC time of day manually, with no date and no timezone choice.
- **Tests live in `tests/unit/*.rs` included via `#[path]`** (`main.rs:664`, `models.rs:698`, `ui.rs:3666`), so they reach private items. Moving files means updating these paths.
- **README is stale**: it still describes "EventDepthHistory", "checkpoint + delta model" and a ~600 MB memory issue that this branch fixed. The architecture diagram does not match the code.
- **Build hygiene**: no CI (`.github` absent), no `rust-toolchain.toml`, `edition = "2021"`, `tokio` `features = ["full"]`, `native-tls` for both HTTP and WS (OpenSSL dependency on Linux), no `codegen-units = 1` in release, package name `cli_ob` while the app is OpenBook.

### 1.4 UX

- Symbol picker is good, but Connect accepts any text (C10), and there is no feedback on failure other than the header string.
- No visible disconnect state: stale data looks live (C2). No retry countdown.
- Window titles and branding mismatch: "DEPTH HEATMAP" header, "Order Book Viewer" title, `cli_ob` crate.
- Heatmap: no price/time crosshair readout outside hover, no tick grouping control, no VWAP/volume profile, no time labels on the x-axis beyond the edges, no trade-size scaling control, a 800x600 blocky image, 250 ms stepping.
- Settings (tape rows, min notional, min qty, impact size, bin) are not persisted. Only the layout profiles are. The last symbol is not remembered (always `btcusdt`, `ui.rs:388`).
- Everything is dark-only and hard-coded; no keyboard shortcuts besides picker keys; no pane-level settings; no screenshots/export.
- Inputs are free-text `String` fields re-parsed each frame, with no validation feedback (red border) on a bad number.

---

## 2. Target architecture

### 2.1 Module layout

```
src/
  main.rs                 // wiring only: tracing init, runtime, eframe::run_native
  config.rs               // Settings (serde), defaults, load/save, schema version
  net/
    mod.rs                // Exchange trait, ExchangeEvent, ConnectionState
    binance.rs            // URLs, stream names, REST calls, DTOs, parsing to typed events
    http.rs               // one shared reqwest::Client + retry/backoff helper
    depth_sync.rs         // pure snapshot/diff state machine (no IO): fully unit-testable
    session.rs            // per-symbol task: connect, sync, run, reconnect state machine
    tickers.rs            // !miniTicker@arr + catalog (picker feed)
  book/
    mod.rs                // OrderBook (f64 keys or integer ticks), Level, apply/prune
    impact.rs             // market-impact estimator
    history.rs            // DepthColumnHistory, DepthSlice
    trades.rs             // Trade, TradeHistory (+ ring buffer)
  metrics/
    fill_kill.rs  cumulative.rs  cvd.rs  volume_profile.rs   // from micro.rs, plus new ones
  state.rs                // MarketSnapshot (immutable, Arc-shared), SnapshotPublisher
  ui/
    mod.rs  app.rs        // App: owns panes, layout, settings; thin update()
    theme.rs              // palette, spacing, Color32 constants, heatmap ramps
    header.rs  picker.rs  // top bar, symbol picker
    layout.rs             // workspace.rs content: profiles, tree, persistence
    panes/
      heatmap.rs  ladder.rs  tape.rs  impact.rs  fill_kill.rs  stats.rs
    widgets/              // number_input (parsed, validated), perf_overlay, toast
    util.rs               // format_price / format_volume / time formatting
```

Each pane is a struct `Pane { fn ui(&mut self, ui, &MarketSnapshot, &Theme) }` owning its own view state (heatmap center/zoom, tape filter, etc.), so `OrderBookApp`'s 59 fields shrink to roughly 10: `panes`, `layout`, `settings`, `session handle`, `picker`, `snapshot rx`, `theme`, `perf`.

### 2.2 Data flow

```
 one tokio runtime (owned by App, created once)
 ┌───────────────────────────────────────────────────────────────┐
 │ session task (per symbol, per exchange)                       │
 │   ws read ─► typed parse (single pass) ─► Event{Depth|Trade}  │
 │                       │                                       │
 │          depth_sync (pure) ─► BookEngine (owned, no lock)     │
 │          trades ─► metrics (fill:kill, CVD, profile)          │
 │                       │                                       │
 │      every ≤16 ms or on change:  publish Arc<MarketSnapshot>  │
 │      + ctx.request_repaint()                                  │
 └──────────────┬────────────────────────────────────────────────┘
                │ arc_swap::ArcSwap<MarketSnapshot>   (or watch channel)
                ▼
 UI thread: snapshot = swap.load_full()   // no lock, no copy
            panes read the Arc; never mutate market data
 UI → net: commands over mpsc (Connect(symbol), Stop, SetDepthSpeed)
```

Design rules:
- **Single owner of market state.** The session task owns `OrderBook`, histories and metrics. No shared `Mutex`. The UI only sees immutable snapshots.
- **Snapshot is cheap by construction.** Histories are persistent/append-only: `Arc<[Arc<DepthSlice>]>` chunks, trade ring buffers exposed as `Arc<TradeChunk>` segments that are never rewritten (new chunk each ~100 ms), and a small `TopOfBook` struct (best 50 levels per side) rather than 3000 levels. Heavy ranges are queried by the pane that needs them.
- **Impact, TPS, imbalance computed on the producer side** at publish time (once per 16-100 ms) or lazily by the pane that is visible.
- **One ordered event stream**: depth and trade frames go into one `enum Event` channel (or are decoded in one loop with `select!`), applied in exchange-time order (fixes C6).
- **Repaint on data**: the publisher holds a cloned `egui::Context` and calls `request_repaint()` after publishing, rate-limited. The UI keeps `request_repaint_after` only as a heartbeat for animations.
- **Time**: one `Clock` type that stores the measured offset and exposes `exchange_now_ms()`. All metrics use exchange time (fixes C5).

### 2.3 Connection state machine

```
        ┌─────────────┐ ok  ┌──────────┐ ok  ┌─────────┐ bridged ┌──────┐
 start ►│ Connecting  ├────►│ Snapshot ├────►│ Syncing ├────────►│ Live │
        └─────┬───────┘     └────┬─────┘     └────┬────┘         └──┬───┘
              │err               │err/timeout     │no bridge 3 s    │gap (pu mismatch)
              ▼                  ▼                ▼                 │stale > 5 s
        ┌───────────────────────────────────────────────────┐       │socket closed
        │ Backoff(n): 0.5 s · 2^n, cap 30 s, ±25 % jitter   │◄──────┘ 23 h age
        └───────────────────┬───────────────────────────────┘
                            └──► Connecting (state reset, status event emitted)
 User Stop/Switch ─► Stopped (drop task via CancellationToken; no flag polling)
```

- State is an enum `ConnectionState { Connecting, FetchingSnapshot, Syncing, Live{latency}, Reconnecting{attempt, retry_at}, Failed(reason), Stopped }` carried in the snapshot. The header renders it directly; no string matching.
- Re-fetch the snapshot when no event bridges (C4) or on `pu` mismatch. Reset books, history and metrics on every resync with a visible "resynced" marker on the heatmap.
- Watchdog: no frame for 5 s means treat as dead (C2). Send periodic pings and answer server pings (C11).
- Cancellation via `tokio_util::sync::CancellationToken` or `JoinHandle::abort`, replacing the polled `AtomicBool`.

### 2.4 Config and persistence

- `Settings` (serde, versioned): last symbol(s), heatmap (min qty, tick grouping, color ramp, time window), tape (rows, min notional), impact (size, side), perf overlay, theme, sound/alert thresholds. Store through eframe `Storage` as now. Layout profiles stay in their own key.
- Validated numeric inputs: a `NumberInput` widget holds a `f64`, edits through a buffer, and shows a red border on parse failure (replaces the 6 `*_input: String` fields).
- Optional `config.toml` in the platform config dir for things users edit by hand (alert thresholds, endpoints, exchange list). Keep eframe storage for UI state.
- Logging: `tracing` + `tracing-subscriber` (env filter, stderr); an optional in-app log panel in the health pane (see F10).

---

## 3. Feature backlog (ranked by value / effort)

Size: S = under a day, M = 2-5 days, L = 1-3 weeks.

| Rank | Feature | Size | Notes |
|------|---------|------|-------|
| 1 | Reconnect with backoff, stale watchdog, visible state | S | C1-C4; the most noticeable "feels broken" fix |
| 2 | Persist settings and last symbol | S | tape, impact, heatmap, perf toggle, last symbol |
| 3 | Tick grouping (price aggregation) for heatmap and ladder | S-M | integer-tick bins; presets x1/x2/x5/x10 of tick size; fixes C7/C12 |
| 4 | Smooth sub-column scrolling, higher-res heatmap | M | time-offset uniform in shader, or fractional x shift on the texture; lift the 800x600 cap |
| 5 | Latency / health panel | S | feed latency, msg rate, resync count, reconnects, queue depth, memory estimate, frame time. Absorbs the perf overlay |
| 6 | Keyboard shortcuts and command palette | S-M | switch symbol, toggle panes, zoom, reset, pause, screenshot |
| 7 | CVD and delta (per-bar and cumulative) | S-M | needs only the trade stream; line pane or heatmap sub-strip |
| 8 | Liquidation feed (`!forceOrder@arr` / `<symbol>@forceOrder`) | S-M | tape-style list plus markers on the heatmap |
| 9 | Funding rate, mark price, open interest | S-M | `markPrice@1s` stream plus `/fapi/v1/openInterest` poll; header chips |
| 10 | Big-trade alerts (sound, system notification) | M | threshold per symbol, debounce, mute; `rodio`/OS notification crate |
| 11 | Volume profile / VPVR (session and visible range) | M | price-bucketed traded volume with POC/VAH/VAL; right-edge overlay on the heatmap |
| 12 | Crosshair sync across panes | M | shared hover time/price in app state; line in heatmap, tape and Fill:Kill |
| 13 | DOM ladder: click-to-measure, size ladder, cumulative depth column | M | click two prices for distance, notional to level; cumulative bars |
| 14 | Themes (dark, light, high-contrast, colorblind-safe ramps) | M | needs `theme.rs` first; ramp as data |
| 15 | Settings panel | M | one modal over the persisted `Settings` |
| 16 | Screenshot / export (PNG, CSV of trades and fill:kill) | S-M | `ViewportCommand::Screenshot`; CSV is trivial |
| 17 | Multi-symbol: tabs, then split views | L | requires 2.2 (session per symbol). Tabs first, then a "pane bound to symbol" model in egui_tiles |
| 18 | Footprint / cluster chart | L | time-bucketed per-price bid/ask volume, imbalance coloring, candle aggregation |
| 19 | Replay / recording to disk and playback | L | append-only event log (length-prefixed bincode or zstd JSONL) plus a `Replay` implementing the same `Exchange` interface; speed control |
| 20 | GPU heatmap (wgpu paint callback or shader) | L | uploads columns once into a texture ring, shader maps price/time. Removes P2/P3 entirely |
| 21 | Multi-exchange behind `Exchange` trait (Bybit, OKX, Hyperliquid) | L | trait: `connect(symbol) -> Stream<Event>`, `catalog()`, `tick_size()`. Each adapter normalizes to the same `Event` and its own sync rules |
| 22 | WASM build | L | tokio/reqwest/tungstenite do not target wasm as-is; needs `ewebsock` + `gloo` style transport behind the trait and a CORS-friendly data path. Do last |
| 23 | Absorption / iceberg detection | M | refill-at-price heuristic from trades vs. depth; builds on Fill:Kill |
| 24 | Spoof / pull-rate indicator | M | track large-level add/cancel ratios per price |
| 25 | Order-book imbalance and microprice series | S | cheap chart; useful with CVD |
| 26 | Cross-venue basis / spread panel | M | after multi-exchange |
| 27 | Annotations and price alerts (horizontal lines) | M | persisted per symbol |
| 28 | Auto-update check and release builds via CI | S | GitHub Actions for macOS/Linux/Windows artifacts |

Recommended cut: ranks 1-9 are the "better, smoother" release.

---

## 4. Phased roadmap

### Phase 0: cleanup and dependency upgrades (about 2-3 days)

Tasks
1. Add CI (`cargo fmt --check`, `clippy -D warnings`, `cargo test`) and `rust-toolchain.toml`.
2. Remove dead code: `_bucket_size` plumbing, `ws_running`, unneeded `#[allow(dead_code)]`, duplicate impact-notional parse. Fix the "5m" labels (C8) to say 3m, or make the window a constant used by the labels.
3. Replace `eprintln!` with `tracing`.
4. Turn the perf overlay off by default (`ui.rs:485`).
5. Extract `theme.rs` (colors, repaint constants, magic numbers) and a `format` module. Mechanical, no behavior change.
6. Build one shared `reqwest::Client` and reuse it.
7. Fix C7 (ask rounding, integer tick bucketing).
8. Dependency upgrades, one at a time, each its own commit. Versions you named: eframe 0.37, egui_tiles 0.18, reqwest 0.13, tokio-tungstenite 0.30, ordered-float 5. I did not read the changelogs for these specific versions. Known or likely breaking points from earlier majors, to verify during the bump:
   - **tokio-tungstenite**: since tungstenite 0.26, `Message::Text` carries `Utf8Bytes` instead of `String` (use `.as_str()`/`.to_string()`); `Message::Binary` and ping/pong carry `Bytes`. TLS feature names changed (`native-tls`, `rustls-tls-native-roots`, `rustls-tls-webpki-roots`). `connect_async` takes `IntoClientRequest`. Expect more churn in `Error` variants.
   - **reqwest 0.11 to 0.13**: 0.12 moved to hyper 1 and http 1; some feature flags (`json`, TLS backend selection, `query`/`form` in later versions) and the default TLS backend changed. Decide native-tls vs rustls explicitly and drop OpenSSL if you pick rustls.
   - **egui/eframe 0.33 to 0.37**: egui breaks API every release. Typical items: renamed `Frame`/`Margin`/`CornerRadius` types and `f32` to `i8` sizes (already happened before 0.33), `App::update` and `ViewportCommand` details, `request_repaint` semantics, `Storage` helpers, text-edit and menu APIs. Fix by compiling and reading the egui CHANGELOG range 0.34 through 0.37.
   - **egui_tiles 0.18**: must match the egui version; `Behavior` trait methods and `Tree`/`Tiles` serialization have changed across releases, which can invalidate saved layout profiles. Keep `LAYOUT_SCHEMA_VERSION` and the sanitize/migrate path (`workspace.rs`) and add a test that a v2 profile still loads.
   - **ordered-float 5**: check MSRV and any trait impl changes; usage is just `OrderedFloat<f64>` map keys. Consider dropping it for integer tick keys in Phase 1.
   - Also move `edition` to 2024 only after the above builds, and drop `tokio` `full` for the used features (`rt-multi-thread`, `macros`, `time`, `sync`).
9. Coordinate with the test owner: the `#[path = "../tests/unit/..."]` includes in `main.rs`, `models.rs` and `ui.rs` must be updated when files move.
10. Refresh the README (architecture, data flow, memory note).

Done when: CI is green on all three platforms, `cargo clippy -D warnings` is clean with no `allow(dead_code)` on live types, `grep eprintln` returns nothing, there are no `Color32::from_rgb` literals outside `theme.rs` (or a short allow-list), the app runs on the new dependency versions with the saved layout profile still loading.

### Phase 1: architecture (about 1-2 weeks)

Tasks
1. Create `net/depth_sync.rs` as a pure state machine (`on_snapshot`, `on_event` returning `Apply | Skip | Gap | NeedResnapshot`). Cover the cases in C4 with unit tests. This module is where the futures `U/u/pu` rules live.
2. Create `net/session.rs`: one runtime in `App`, one `tokio::select!` loop over WS frames, command channel and a watchdog timer. Remove `try_recv` polling, the 5 ms sleep, per-reconnect `Runtime` and the polled `shutdown_flag`.
3. Typed single-pass decoding: `#[serde(deserialize_with)]` price/qty to `f64` (or `&str` with `Cow`), tagged enum on the `stream` name. No `Value`, no `clone`.
4. Implement the connection state machine (section 2.3) with backoff and jitter. Connection state is an enum in the snapshot. Apply the same pattern to the ticker feed (C9) and merge the two ticker parsers.
5. Introduce `MarketSnapshot` and a publisher (`ArcSwap` or `tokio::sync::watch`). Remove `SharedState`, the eight epoch fields and the `snapshot_*` caches. Move `clone_snapshot` logic into the producer. One clock (`exchange_now_ms`) for all metrics (C5). One ordered event stream (C6).
6. Split `ui.rs` along section 2.1. Panes own their state; `App` shrinks to about 10 fields; `update()` under 100 lines; action flags replaced by a `Vec<Action>` queue.
7. Add `config.rs` with versioned `Settings` and the validated `NumberInput`.
8. Validate symbols against the catalog and persist the last symbol.

Done when: no `Mutex<SharedState>` remains; `ui/` has no file over ~600 lines; `kill -STOP`/cable-pull on the network produces "Reconnecting (attempt n, retry in x s)" and then resumes automatically; the depth_sync tests cover bridge, gap, stale snapshot and duplicate events; `OrderBookApp` (or its successor) has under 15 fields.

### Phase 2: smoothness and performance (about 1 week)

Tasks
1. Repaint on data from the producer with a ~16 ms throttle (P1). Keep `request_repaint_after` only for animation.
2. Time-based auto-center smoothing: `alpha = 1 - exp(-dt/tau)` (P11).
3. Heatmap: sub-column x offset so the time axis scrolls continuously (P2). Raise the texture cap to the pane size (or render at 1x pane size and let egui scale with `LINEAR`). Reuse the pixel buffer correctly by keeping a persistent `ColorImage` and mutating in place (P3). Optionally render only the new right-hand columns and shift the rest ("scroll blit") when price view is unchanged.
4. Snapshot diet: top-of-book arrays of ~50 levels for the ladder and header, chunked trade segments instead of a full copy, and incremental `fill_kill`/`cumulative` series (P4, P5). Replace per-sample rewrite in `prune_rolling_window` with an offset applied at read time.
5. Ladder: keep `Vec` buffers between frames, integer tick bucketing (P7). Tape: draw with `ScrollArea::show_rows`. Trade markers: bucket per pixel column/row and cap draw count (P6).
6. Add a frame-time budget test: a synthetic feed at 10x normal rates must keep UI frame time under 8 ms p99 on your machine. Use the health panel numbers (F5) and `dhat` for allocation counts.
7. Decide on GPU heatmap (F20) based on measured rebuild cost after steps 1-5. If a 1920x1080 pane rebuild is under ~3 ms, defer.

Done when: idle frame rate follows data (about 60 fps while data is streaming, near 0 when still), heatmap scrolls without visible 250 ms steps, p99 frame time is under 8 ms at 2x pane size on the reference machine, steady-state allocations per frame are near zero in a `dhat` run, and the WS thread never waits on the UI.

### Phase 3: core feature release (about 2-3 weeks)

Backlog ranks 1-9: tick grouping, health panel, shortcuts, CVD/delta, liquidations, funding/OI/mark price, persisted settings, themes groundwork, settings panel. Ship as one version with a changelog.

Done when: each feature has a pane or header element, persists its settings, has at least one unit test on its pure logic, and appears in the README.

### Phase 4: analysis tools (about 3-4 weeks)

Volume profile, crosshair sync, DOM click-to-measure, big-trade alerts with sound, screenshot/export, absorption/iceberg detection, microprice and imbalance series.

Done when: all work on the same snapshot type with no new locks; alerts are rate-limited and mutable; exports verified against a recorded sample.

### Phase 5: multi-symbol and recording (about 3-4 weeks)

Multi-symbol tabs then split views (sessions per symbol, panes bound to a symbol id). Record/replay (event log plus `Replay` source behind the same interface). Footprint chart.

Done when: two symbols stream concurrently without UI slowdown beyond the Phase 2 budget, and a recorded 30-minute session replays identically (same heatmap hash) at 1x and 8x speed.

### Phase 6: platform and reach (open-ended)

`Exchange` trait with a second venue (Bybit first: similar depth/trade semantics), then OKX and Hyperliquid. GPU heatmap if Phase 2 measurements justify it. WASM last, since networking has to be abstracted first.

Done when: switching exchange is a dropdown, each adapter passes the shared `depth_sync` conformance tests, and (if pursued) the wasm build renders the heatmap from a live public feed.

---

## 5. Suggested first week

1. Day 1: Phase 0 items 1-7 (CI, dead code, tracing, perf overlay default, theme extraction, shared client, ladder fix).
2. Day 2: fix C1, C2 and C4 minimally in the current loop (retry wrapper with backoff, treat `Disconnected` as dead, re-snapshot when no bridge). This immediately stops the "frozen but says Live" failure and is thrown away or absorbed by Phase 1.
3. Day 3: C5 clock fix and C8 label fix, with tests.
4. Days 4-5: dependency upgrades, in the order tokio-tungstenite, reqwest, ordered-float, then eframe + egui_tiles together.
