# Order-flow / order-book visualization survey, and what OpenBook should steal

Scope: tools traders use to read the order book and tape, with a focus on what can be rebuilt from Binance USDT-M **public** data only: `<sym>@depth@100ms` (diff, aggregated per 100 ms, no order IDs), `aggTrade`, `forceOrder`, `markPrice@1s`, REST `openInterest` and the `/futures/data/*` history endpoints.

Evidence levels: **[doc]** = read on the vendor or project page this session; **[3rd]** = third-party or search-snippet only, treat as unverified; **[mem]** = my background knowledge, not re-checked here. Vendor pricing changes often; every price below needs a re-check.

Binance constraints that shape everything below (from Binance's public futures docs, [mem]):
- Depth is L2 only: price level and total quantity. There is no market-by-order (MBO) data, so true iceberg and spoof identification as done on CME MBO feeds (Bookmap) is impossible; only statistical proxies.
- The 100 ms diff stream nets adds and cancels inside a batch (see `docs/METRICS_AUDIT.md`, section 0), so sub-100 ms cancel/replace is invisible.
- `forceOrder` pushes at most one (the latest) liquidation order per symbol per 1000 ms, so liquidation volume is a lower bound in cascades.
- `aggTrade` merges fills of one taker order at one price; `m` gives aggressor side.
- `/futures/data/openInterestHist`, `globalLongShortAccountRatio`, `topLongShortPositionRatio`, `takerlongshortRatio` exist at 5 m minimum granularity with about 30 days of history.

---

## 1. Summary table

| Tool | Platform / price | Standout ideas | Source |
|---|---|---|---|
| Bookmap | Windows/Mac/Linux desktop; free "Digital" tier with real-time crypto, paid Global/Global+/Premium tiers (MBO bundle, add-ons) | Liquidity heatmap, volume bubbles sized by trade size, built-in DOM, CVD, tick-by-tick recording and replay, Stops and Icebergs tracker (MBO only), Market Pulse (sweeps, large trades), add-on API | [features](https://bookmap.com/features) [doc]; [icebergs](https://bookmap.com/addons/icebergsonchart) [doc snippet] |
| Exocharts | Desktop app, analysis only; roughly $28-49/mo [3rd, check] | Footprint (bid/ask, delta, volume), delta ladder, imbalances, volume profile with POC/VA, TPO, liquidation data, trade-size filters; Binance, Bybit, BitMEX | [site](https://exocharts.com/features.html); [review](https://tradingtoolshub.com/review/exocharts/) [3rd] |
| TensorCharts | Web; price not confirmed | Orderbook heatmap with 2 colormaps, "trades heatmap" (footprint style), delta mode, order-book aggregation that scales with zoom | [docs](https://docs.tensorcharts.com/docs/orderbook_heatmap) [doc]; [trades heatmap](https://docs.tensorcharts.com/docs/trades_heatmap) |
| aggr.trade | Free, open source (Vue.js), web | Aggregates trades from many exchanges into one tape/chart, same-timestamp trade aggregation, rolling sums, liquidations, CVD, buy/sell counters | [GitHub](https://www.github.com/Tucsky/aggr) [doc snippet]; [NexusFi](https://nexusfi.com/d/platforms/aggrtrade/) [3rd] |
| Velo Data | Web terminal and API, API paid | Derivatives dashboards: OI-weighted funding across venues, OI, liquidations, basis, liquidation heatmap | [market page](https://velodata.gitbook.io/velo-data/market-page); [profile](https://cryptoslate.com/companies/velo-data/) [3rd] |
| Coinglass | Web, free + paid API | (a) Liquidity (order-book) heatmap, (b) modelled Liquidation Heatmap/Map from OI by leverage tier, multiple timeframes 12 h to 1 y, 3 model variants | [liqmap](https://coinglass.com/learn/how-to-use-liqmap-to-assist-trading-en), [liquidity heatmap](https://www.coinglass.com/learn/liquidity-heatmap-en) |
| ATAS | Windows desktop, subscription/lifetime | Smart Tape (consolidated prints, large-trade highlighting), Big Trades, Cluster Search (user-defined conditions on volume/delta/trade count), DOM Levels heatmap, iceberg reveal of real total volume | [site](https://atas.net/features/indicators/); [futures](https://atas.net/futures-trading-software/) |
| Sierra Chart | Windows desktop, subscription | Market Depth Historical Graph (last/highest/average qty per depth level per column, colour by percent of max depth), DOM, records depth locally; very configurable, heavy CPU at 500 levels | [NexusFi thread](https://nexusfi.com/sierra-chart/40835-market-depth-historical-graph-5.html) [3rd]; support board threads |
| Quantower DOM Surface | Desktop (Windows); free tier + paid | Heatmap with Monochrome/Bichrome/Heatmap colouring and volume threshold for brightest colour; Size, Cumulative Size and Order Book Imbalance histograms; execution circles; max-size filters; auto-centering; trade from the panel | [DOM Surface](https://www.quantower.com/dom-surface); [help](https://help.quantower.com/analytics-panels/dom-surface) |
| Jigsaw (daytradr) | Windows; about $579 one-off [3rd] | Depth & Sales ladder; **Reconstructed Tape** that re-joins a single taker order split across prints; iceberg/block/large-trade alerts | [recon tape](https://daytradr.jigsawtrading.com/recon.html); [lesson](https://www.jigsawtrading.com/?p=2808) |
| Hyblock Capital | Web; subscription | Liquidation levels (modelled), cumulative liquidation delta, bid/ask delta and ratio oscillator `(B-A)/(B+A)`, whale vs retail delta from top-trader vs global ratios | [features](https://hyblockcapital.com/features); [academy](https://academy.hyblockcapital.com/tools/liquidation-levels) |
| Kiyotaka | Web; free + paid | 1-second candles, 1-second orderbook heatmaps, footprints with session profiles, **aggregated** volume footprint across up to 14 spot/perp exchanges, aggregated CVD spot vs perp ("spot-led or perp-led") | [footprint blog](https://kiyotaka.ai/blog/agg-volume-footprint-launch); [1s heatmap](https://kiyotaka.ai/blog/second-candlesticks-and-orderbook-heatmaps) |
| Insilico Terminal | Desktop trading terminal, free-ish (execution product) | Not an analytics tool: TWAP, limit chase, scale orders, ladder click-trading, CLI; pairs with Bookmap/GoCharting | [docs](https://docs.insilicoterminal.com); [Kraken page](https://www.kraken.com/pro/insilico-terminal) |
| TradingLite | Web; about $15-25/mo [3rd, stale?] | Real-time liquidity heatmap in browser, 500+ community indicators, LitScript scripting, footprint, TPO, volume profile | [NexusFi](https://nexusfi.com/d/platforms/tradinglite/) [3rd]; [GetBlock listing](https://getblock.io/marketplace/projects/trading-lite) |
| GoCharting | Web/desktop; free + paid tiers | Footprint with 21+ per-bar metrics, volume profile (candle and tick-based), imbalance, absorption, DOM ladder, Lipi scripting. No native heatmap found | [features](https://gocharting.com/features); [orderflow](https://gocharting.com/features/orderflow) |
| **flowsurface** | Free, open source (GPL-3.0 app, Apache-2.0 indicator engine, MIT exchange adapters), Rust + iced, macOS/Linux/Windows | Heatmap, DOM ladder, footprint candles, TPO/volume profile, Time & Sales (merge tickers), Big Trades study, 5 exchanges, historical backfill, sound effects, multi-window, themes, scriptable `.ind` indicators with a catalog | [repo](https://github.com/flowsurface-rs/flowsurface) [doc] |
| Elenchev/order-book-heatmap | Open source JS, BSD-2 | Minimal live Binance book heatmap; author warns it works best in calm markets | [repo](https://repos.ecosyste.ms/hosts/GitHub/repositories/Elenchev%2Forder-book-heatmap) [3rd snippet] |
| FlowMap (nazmiefearmutcu) | Open source, newer; language not confirmed | Liquidity heatmap, DOM ladder, time & sales, overlays on live Binance BTCUSDT | [repo](https://github.com/nazmiefearmutcu/flowmap) [3rd snippet] |

### 1.1 Competitor deep dive: flowsurface

What the repo page confirms [doc, [source](https://github.com/flowsurface-rs/flowsurface)]: pane types are Time & Sales (can merge trades across tickers), DOM/Ladder ("recent trade volumes on grouped price levels"), Heatmap ("historical DOM built from live trades and orderbook data, with customizable price grouping and timeframes"), Candlestick (footprints, profiles, scriptable indicators, custom tick-based intervals), and studies for footprint, volume and TPO profiles and a Big Trades study. Exchanges: Binance, Bybit, Hyperliquid, OKX, MEXC. Optional historical trade backfill (Off, Exchange (Binance only), or a server `trades.arrow` endpoint), open interest via REST. Real-time sound effects from trade streams, persistent layouts and presets, editable theme palettes, multi-window on macOS and Linux (Windows excluded because of a winit redraw issue), prebuilt installers, no telemetry. No roadmap or replay mentioned.

Where it is ahead of OpenBook: multi-exchange, footprint/TPO/profiles, backfill, indicator scripting, sounds, multi-window, installers. Where OpenBook can stay ahead: (1) analytics that are not just chart types (market impact in-chart, Fill:Kill), (2) a CPU-friendly egui build with no GPU requirement (iced normally renders through wgpu; I did not verify its renderer choice here), (3) a single-purpose, cohesive microstructure workflow rather than "a general charting suite". Not verified: heatmap contrast/normalization controls, whether it shows liquidation markers, and how it handles resync. A 30-minute hands-on session with a release build is worth doing before locking the roadmap.

---

## 2. Concrete ideas worth stealing

Difficulty: S under a day, M 2-5 days, L 1-3 weeks. "Data" lists what Binance feed is needed. Items already in `docs/REVAMP.md` backlog are tagged (REVAMP #n) so effort is not double-counted; the point here is how the surveyed tools do it and what to copy.

### 2.1 Heatmap rendering and readability

**H1. Colour normalization and contrast controls (the single biggest heatmap quality lever).**
- What: Bookmap-style heatmaps let the user control how raw size maps to colour: a contrast/threshold control and a ceiling so one huge wall does not wash out everything else. Quantower exposes this explicitly: three colour modes (Monochrome, Bichrome, Heatmap) and a volume threshold at/above which the brightest colour is used ([Quantower](https://www.quantower.com/dom-surface)). Sierra Chart colours by a configurable value type such as "percentage of maximum depth" ([support thread](https://nexusfi.com/sierra-chart/40835-market-depth-historical-graph-5.html)). TensorCharts offers two colormaps ([docs](https://docs.tensorcharts.com/docs/orderbook_heatmap)). I did not find a first-party description of Bookmap's exact contrast control, so the Bookmap bit is [mem].
- Why: Liquidity sizes are heavy-tailed. A linear map to max size makes everything but the top wall black. Traders tune this constantly.
- How in OpenBook: map `q` through `c = clamp((f(q) - lo) / (hi - lo))`, with `f` = linear, sqrt or log; `hi` = user threshold or a rolling percentile (p95-p99) of visible cells, `lo` = noise floor (hide small orders). Expose sliders: floor, ceiling/percentile, gamma/curve, plus colour ramp presets (viridis-like, "hot", mono, colourblind-safe). Normalise per visible price window (not global) and optionally per-side. Pure CPU colour LUT of 256 entries, so cheap in egui. Data: depth only.
- Difficulty: S.

**H2. Adaptive normalisation tied to the visible price range and zoom.**
- What: Sierra and TensorCharts aggregate levels as you zoom out (TensorCharts: "zoomed out, levels are counted together" [3rd/doc snippet]). Flowsurface offers price grouping. 
- Why: Absolute size at a 0.1 tick is meaningless when viewing a $500 range; summed buckets are.
- How: when bucketing ticks (REVAMP #3), sum per bucket, then normalise per bucket-size so colour meaning stays stable across zoom. Keep an "absolute vs relative to visible max" toggle. Data: depth. Difficulty: S-M (depends on REVAMP #3).

**H3. Last / max / average qty per cell when downsampling time.**
- What: Sierra's study lets each chart column show the last, highest or average quantity per level per column ([thread](https://nexusfi.com/sierra-chart/40835-market-depth-historical-graph-5.html)).
- Why: With 100 ms data and e.g. 1 s columns, "last" hides flickering spoof-like orders, "max" shows them, "avg" shows persistence.
- How: `DepthColumnHistory` aggregation mode enum (Last, Max, TimeWeightedAvg). Time-weighted average is the best default for "persistent liquidity"; Max is the "show me everything that flashed" mode. Data: depth. Difficulty: S.

**H4. Right-edge DOM histogram attached to the heatmap (Size, Cumulative Size, Imbalance).**
- What: Quantower DOM Surface has three histograms next to the surface: Size, Cumulative Size and Order Book Imbalance ([help](https://help.quantower.com/analytics-panels/dom-surface)). Bookmap shows its DOM beside the heatmap; Sierra overlays volume-by-price.
- Why: Aligns the "now" book with the history on one price axis, so a trader sees the live wall against its formation history.
- How: reuse ladder data; draw bars in a right gutter of the heatmap sharing the y axis; add a cumulative-depth line and a per-level imbalance sign. Data: depth. Difficulty: S-M. (OpenBook has a separate ladder; this removes eye travel.)

**H5. Volume-bubble sizing and delta mode.**
- What: Bookmap volume dots can show total volume or volume delta (buy aggressors minus sell aggressors), coloured and sized by trade size ([Bookmap add-on text](https://bookmap.com/addons/icebergsonchart)). Quantower draws executions as circles.
- Why: Bubble area proportional to volume (not radius) and a delta mode make sweeps readable; linear-radius scales are misleading.
- How: bucket aggTrades per (time column, price bucket); area ∝ notional with a log/sqrt compression and a user max radius; mode toggle: total / delta (colour by sign) / buy only / sell only; a minimum-notional filter; cap draw count. This also fixes the current dot-size issue noted in METRICS_AUDIT 3.4. Data: aggTrade. Difficulty: S.

**H6. Large-order / "wall" persistence highlighting.**
- What: ATAS's DOM heatmap and Smart DOM highlight liquidity changes and unusual activity ([ATAS](https://atas.net/futures-trading-software/)). 
- Why: The tradable information is "this level has held 20 s and just got bigger", not raw brightness.
- How: per price level, track age (time since qty exceeded a threshold X x local median) and draw an outline or a thin age-coloured edge on persistent walls; label top N walls with size and age. Data: depth. Difficulty: M.

**H7. Finer time resolution and zoom of the time axis.**
- What: Bookmap markets "nanosecond zoom" plotting every update ([features](https://bookmap.com/features)); Kiyotaka added 1-second heatmaps ([blog](https://kiyotaka.ai/blog/second-candlesticks-and-orderbook-heatmaps)).
- Why: Sweeps and pulls happen at sub-second scales.
- How: store the 100 ms columns compactly (already done), allow zoom levels 100 ms / 250 ms / 1 s / 5 s per pixel column using the aggregation modes in H3; time-axis scroll with sub-column offset (REVAMP #4). Data: depth. Difficulty: M.

### 2.2 Trade-flow reading

**T1. Reconstructed Tape.**
- What: Jigsaw's tape rejoins prints that belong to one aggressive order ([recon](https://daytradr.jigsawtrading.com/recon.html)), so a 1000-lot that arrived as many prints reads as one institutional order rather than many small ones ([lesson](https://www.jigsawtrading.com/?p=2808)).
- Why: Raw tapes mislead; one sweep through 8 levels produces 8 prints.
- How: aggTrade already merges fills at one price. Group consecutive same-side aggTrades with gap below ~50-100 ms into a "sweep" row: total notional, VWAP, levels crossed, duration, and slippage walked. OpenBook's Fill:Kill burst grouping already does most of this; surface it as the tape's default row type. Data: aggTrade. Difficulty: S.

**T2. Big Trades / Large-lot tracker with adaptive thresholds.**
- What: ATAS Big Trades and an Adaptive variant highlight only large aggressive trades ([ATAS](https://atas.net/futures-trading-software/)); flowsurface has a Big Trades study [doc]; Bookmap Market Pulse tracks large trades, sweeps and momentum ([features](https://bookmap.com/features)).
- Why: A fixed $10 k threshold is huge on a thin alt and noise on BTC.
- How: threshold = max(user floor, k x rolling p95 of sweep notional over the last N minutes) per symbol; mark on the heatmap with a ring and a persistent label ("$2.4M buy sweep, 11 lvls"); tape filter chips: all / > p90 / > p99 / liquidations only. Data: aggTrade. Difficulty: S-M.

**T3. Time & sales filters and highlighting.**
- What: Flowsurface Time & Sales; Jigsaw filtered tape; aggr.trade collapses same-timestamp trades and keeps rolling sums ([aggr](https://www.github.com/Tucsky/aggr)).
- How: min-notional (exists), side filter, merge-by-sweep (T1), colour intensity by percentile, sound/flash on top-percentile only, sticky "largest in last 5 min" row. Data: aggTrade. Difficulty: S.

**T4. CVD and delta with proper context (REVAMP #7).**
- What: CVD is in aggr.trade, Exocharts, Kiyotaka (aggregated across spot and perp), and Bookmap's FAQ pairs it with the heatmap to spot exhaustion and absorption ([Bookmap](https://bookmap.com/features), [Kiyotaka](https://kiyotaka.ai/blog/agg-volume-footprint-launch)).
- How: sub-strip under the heatmap with the same time axis: per-column delta histogram + cumulative line with session reset. Divergence marker: price makes new high in window while CVD does not (simple rolling max compare). Optional second line for spot CVD from `btcusdt@aggTrade` on the spot stream (public, same format) for spot-led vs perp-led as Kiyotaka markets it. Data: aggTrade (+ spot aggTrade). Difficulty: S (perp), M (spot overlay).

**T5. Footprint / cluster candles (REVAMP #18).**
- What: The core of Exocharts, GoCharting (21+ metrics per bar), Kiyotaka, flowsurface, ATAS: per price per candle bid x ask volume, delta, imbalance (e.g. 300 % diagonal), stacked imbalances, POC.
- How: time-bucketed `BTreeMap<tick, (bid_vol, ask_vol)>`; render cells as text-in-rect (egui handles this fine on CPU if you cull to visible bars). Highlight stacked imbalances and unfinished auctions. Data: aggTrade. Difficulty: L. Given flowsurface and Exocharts already do this, it is a parity item, not a differentiator.

**T6. Volume profile / session POC/VAH/VAL (REVAMP #11).**
- What: Exocharts, GoCharting (candle and tick-based, anchored/session/fixed range, [docs](https://procharting.in/docs/orderflow/volume-profile-charts)), flowsurface.
- How: price-bucketed traded volume over the heatmap window, drawn as right-edge histogram; POC line; VA 70 %. Add "delta profile". Data: aggTrade. Difficulty: M.

### 2.3 Hidden-liquidity and intent heuristics (L2-only)

Context: Bookmap's Stops & Icebergs add-on relies on **CME MBO** data and works "only in non-aggregated mode" ([Bookmap](https://bookmap.com/addons/icebergsonchart)); its markers use D/T/E/C letters (detection, trade against, full execution, cancellation) [doc snippet]. Binance gives no MBO, so everything here is a statistical proxy and should be labelled "inferred".

**I1. Iceberg / refill detector (inferred).**
- What: ATAS says Cluster Search can reveal an iceberg's real total volume and how many trades it took ([ATAS](https://atas.net/futures-trading-software/)).
- Why: A level that keeps getting hit but its displayed size does not shrink, or keeps replenishing at a constant clip, is hidden size (or a market maker re-quoting).
- How: per price level on the hit side, track `traded_at_level` (from aggTrade at exactly that price) vs `displayed_drop` (qty change between consecutive depth snapshots, which already include the trade). If cumulative `traded_at_level` over a window is > k x peak displayed size and the displayed size is still >= 50 % of its peak, flag "refill ratio" = `traded / peak_displayed`. Draw a marker on the heatmap at the level (like Bookmap's D/T/E/C trail: detect, trade, exhaust, cancel). Show confidence, never certainty. Caveats: 100 ms batching; a level can also be refilled by new orders from different participants. Data: depth + aggTrade. Difficulty: M.

**I2. Absorption indicator.**
- What: Heatmap level trades heavily while price barely moves; Bookmap/ATAS describe it as price stalling at a bright level with trades hitting it ([NexusFi/ATAS context](https://nexusfi.com/a/market-structure/order-flow-heatmaps-liquidity-visualization) [3rd]); GoCharting lists absorption as a footprint feature [3rd].
- How: for a rolling window (e.g. 5-30 s), compute `aggressive_notional_into_level` and `price_progress_ticks`; absorption score = notional / (progress + 1) normalised by volatility, optionally gated by "level held >= X % of its size". Mark with a shield glyph on the side that absorbed. Extends Fill:Kill naturally (high fill, low consumed levels, low kill). Data: depth + aggTrade. Difficulty: M.

**I3. Pull / spoof indicator (pull-rate).**
- What: Spoof detection typically = large resting size appearing and disappearing without trading, especially while price approaches it.
- Why: Tells you which walls are real. A 500 BTC bid that vanished as price touched is information.
- How: on each depth diff, for levels with qty above p95: track add events and removals; "pulled" = size removed with no matching trade qty (use aggTrade at that price in the same +-150 ms window) and price within N ticks. Keep per-level `pull_ratio` and a session heat of "pulled liquidity" (a second, faint colour on the heatmap, e.g. hatched or desaturated for vanished walls, like a "ghost" trace). This is also the right way to fix the "kill" definition in METRICS_AUDIT 3.2. Caveat: 100 ms netting hides fast flash orders. Data: depth + aggTrade. Difficulty: M.

**I4. Stop-run / sweep detection.**
- What: Bookmap markets stop detection (MBO). Proxy on Binance: a burst that walks multiple levels at high velocity right after price breaks a prior swing/wall, often with a liquidation burst.
- How: sweep (T1) + liquidation prints (L1) + break of N-minute high/low = "stop run" tag on the heatmap. Data: aggTrade + forceOrder. Difficulty: M.

**I5. Order book imbalance and microprice series (REVAMP #25).**
- What: Hyblock's bid ask ratio `(B-A)/(B+A)` oscillator ([Hyblock academy](https://academy.hyblockcapital.com/tools/liquidation-levels)); Quantower imbalance histogram.
- How: compute at several depths (touch, 10 bps, 50 bps) and plot as a thin strip; microprice = `(ask*bidQty + bid*askQty)/(bidQty+askQty)`; show the tilt as a small marker against mid. Data: depth. Difficulty: S.

### 2.4 Liquidations, funding, OI, positioning

**L1. Liquidation markers on the heatmap and a liquidation tape (REVAMP #8).**
- What: aggr.trade tracks liquidations in its worker stats ([aggr](https://www.github.com/Tucsky/aggr)); Exocharts shows liquidation data; Velo/Coinglass show aggregated liquidations.
- How: subscribe `<sym>@forceOrder`; draw as distinct triangle/diamond (long liq = sell order, red down; short liq = buy order, green up) sized by notional at the average price `ap`; tape rows with a "LIQ" tag; header chip for 1 m / 5 m liq totals. Note the one-per-second rate limit in Binance's stream, so label totals "observed". Data: forceOrder. Difficulty: S-M.

**L2. Modelled liquidation heatmap (Coinglass/Hyblock style) on public data only.**
- What: Coinglass derives estimated liquidation levels from OI broken down by leverage tier, with 3 model variants and multiple timeframes ([Coinglass](https://coinglass.com/learn/how-to-use-liqmap-to-assist-trading-en)); the output is an estimate, not observed ([3rd summary](https://www.dextools.io/tutorials/how-to-read-liquidation-maps-in-crypto-guide-2026)). Hyblock offers liquidation levels and a cumulative delta of them ([Hyblock](https://academy.hyblockcapital.com/tools/liquidation-levels)).
- How (honest version): build a **price-level pressure estimate** from what you can observe: when OI rises during a window (openInterest REST poll or `openInterestHist`) and the net aggressor side was buy, assume new longs opened at that VWAP; for leverage tiers (e.g. 10x, 25x, 50x, 100x) project liq prices `entry*(1 -/+ 1/L + mmr)` and accumulate weight at those price buckets; decay and remove weights when price traverses the level (consumed) or when OI falls. Draw as a faint background layer behind the order-book heatmap or a right-edge histogram. Must be labelled "estimate" and the assumptions shown. Caveat: no per-account data; use only as a context layer. Data: aggTrade + openInterest (+ forceOrder to calibrate and clear). Difficulty: L.

**L3. Funding / mark price / OI header chips and OI delta overlay (REVAMP #9).**
- What: Velo computes OI-weighted funding ([Velo](https://velodata.gitbook.io/velo-data/market-page)); every derivatives dashboard shows OI change.
- How: `markPrice@1s` gives mark, index, funding rate and next funding time: chips plus a countdown; premium = mark vs index in bps. OI poll every 5-10 s (REST `openInterest`), plot OI delta strip under the heatmap and mark "OI up + price up = new longs" quadrant colouring. Data: markPrice, openInterest. Difficulty: S-M.

**L4. Positioning ratios (Hyblock's whale vs retail).**
- What: Hyblock's whale-retail delta compares top-trader and global long percentages ([Hyblock](https://hyblockcapital.com/features), [3rd snippet]).
- How: poll `topLongShortPositionRatio` and `globalLongShortAccountRatio` every 5 min; chart a tiny sparkline in the header or a side pane. Low frequency, so it is a context chip only. Data: public REST. Difficulty: S.

### 2.5 Multi-venue and context

**M1. Aggregated depth/trade across exchanges.**
- What: aggr.trade, Kiyotaka (up to 14 spot and perp venues, [blog](https://kiyotaka.ai/blog/agg-volume-footprint-launch)), flowsurface (5 venues).
- Why: Binance perp is the biggest venue but not the whole market; spot-led vs perp-led matters.
- How: only trades and top-of-book are cheap. Add Bybit/OKX trade streams for aggregated CVD and a venue-coloured tape before attempting merged depth (merged depth needs tick-size alignment and per-venue resync). Data: other venues' public streams (outside the Binance-only brief). Difficulty: L (REVAMP #21).

**M2. Spot vs perp basis and cross-venue spread strip.** Mark vs index from `markPrice` is free; spot mid from `btcusdt@bookTicker` gives a basis line. Difficulty: S-M.

### 2.6 Workflow, UX and persistence

**W1. Replay / recording.**
- What: Bookmap records sessions for tick-by-tick replay and backtesting ([features](https://bookmap.com/features)); Sierra stores depth locally and can download historical depth ([threads](https://nexusfi.com/sierra-chart/40835-market-depth-historical-graph-5.html)).
- Why: Traders review "what happened at the 14:32 flush". Also ideal for regression-testing Fill:Kill.
- How: length-prefixed event log (zstd) of raw WS frames with local receive time; `Replay` source implementing the same event interface with 0.25x-16x speed and a scrub bar; "bookmark" hotkey during live to mark a moment. Data: all. Difficulty: L (REVAMP #19). Flowsurface and TensorCharts do not advertise replay, so this is a differentiator.

**W2. Keyboard-driven workflow.**
- What: Quantower supports trading hotkeys and auto-centering ([help](https://help.quantower.com/analytics-panels/dom-surface)); flowsurface has persistent layouts; Jigsaw and Insilico are keyboard/ladder-centric ([Insilico](https://docs.insilicoterminal.com)).
- How: command palette (Cmd/Ctrl-K) for symbol switch; single-key toggles: `L` liquidations, `B` bubbles, `D` delta, `C` cumulative; `[` `]` tick grouping, `+` `-` zoom, `Space` pause/resume (freeze view while data keeps buffering, then catch up), `Home` re-centre; `1-5` colour presets; `F` freeze crosshair. Data: none. Difficulty: S-M (REVAMP #6).

**W3. Crosshair readout and cross-pane sync.** Show price, time, historical resting qty at that cell, trade volume in the cell, distance from mid in bps and ticks, and cumulative notional to that price (like the impact calculator). Sync crosshair time to Fill:Kill and CVD strips (REVAMP #12). Difficulty: M.

**W4. Alerts: sound and notifications.** flowsurface has trade-stream sound effects [doc]; ATAS and Jigsaw have iceberg/large-trade alerts ([Jigsaw](https://daytradr.jigsawtrading.com/recon.html)). Implement rules: sweep > $X, liquidation > $Y, wall appears > Z at < N bps, absorption score > S, price within M bps of a tracked wall. Debounce and per-rule mute. Difficulty: M (REVAMP #10).

**W5. Themes and colour-blind-safe ramps (REVAMP #14).** Flowsurface ships editable palettes [doc]. Make heatmap ramps data-driven (see H1).

**W6. Screenshot/export with metadata overlay** (symbol, time, settings) and CSV export of sweeps, liquidations and walls (REVAMP #16). Difficulty: S.

**W7. Scriptable/user indicators.** TradingLite (LitScript, 500+ community indicators), flowsurface (`.ind` files and catalog), GoCharting (Lipi). Not worth it before the core is polished; if done, a tiny declarative TOML/Rhai config for threshold rules is much cheaper than a language. Difficulty: L.

---

## 3. What OpenBook does that few or no tools do

Caveat: "few/no tools" is based on the pages read for this survey; I did not find an in-chart equivalent for either feature on these sites, but proprietary tools may have hidden equivalents.

### 3.1 Market impact in-chart

What exists elsewhere: slippage calculators live on exchange order tickets or separate pages; heatmap tools show cumulative size (Quantower "Cumulative Size" histogram [help](https://help.quantower.com/analytics-panels/dom-surface)) but I found none that answers "what does $X cost me right now, in bps, drawn on the book". METRICS_AUDIT section 2 already lists fixes (cost vs touch and vs mid, fees, partial-fill clarity). Make it better:

1. **Draw it on the price axis.** For the typed notional, draw a band on the heatmap/ladder from touch to worst fill with avg-fill line and a label "$2M buy: 3.1 bps, avg 67,210". Also show the sell side mirrored. This is the "in-chart" part and it is cheap (range already computed).
2. **Impact curve strip.** Plot slippage-bps vs notional (e.g. $10k ... $10M, log x) for both sides as a small chart. Reveals cliffs (where depth thins out) at a glance; update at 4 Hz.
3. **Impact history.** Time series of "cost to trade $1M" over the heatmap window (aligned with the heatmap x axis). This is a liquidity-quality indicator few tools plot; spikes precede volatility. Use `DepthColumnHistory` so no extra storage.
4. **Fee-inclusive and tier-aware:** taker fee preset (VIP level) plus funding-time awareness; show net cost and "break-even move".
5. **Dynamic thresholds:** colour by percentile of the symbol's own 1 h impact history, not fixed 5/20 bps.
6. **Sweep-aware warning:** if the quoted size exceeds, say, 40 % of visible cumulative depth, warn that real fills would include queue loss and adverse selection; if a pull-rate indicator exists (I3), discount fragile (high pull-ratio) levels to give a "conservative" and "optimistic" band.
7. **TWAP suggestion:** "splitting into 5 slices across 30 s cuts expected impact from X to Y bps, using recent refill rate" is a speculative v2.

### 3.2 Fill:Kill

What exists elsewhere: Bookmap's Stops & Icebergs is the closest conceptual neighbour (detect, trade, exhaust, cancel) but works from MBO, which Binance does not provide. The notion of a "burst fill vs liquidity pulled" ratio is, as far as I can tell, not a standard indicator.

Per METRICS_AUDIT 3.2-3.7 the current "kill" is largely the unfilled remainder at the worst level plus batching noise. Make it great:

1. **Redefine kill as observed pull**: `pulled = Σ_levels max(0, pre_q - post_q - filled_at_level)` using the first depth batch after the burst, over walked ticks and N ticks beyond the touch. Add a "replenished" term: `added = max(0, post_q - (pre_q - filled))`. Show three numbers: Filled, Pulled, Refilled.
2. **Scale-free output**: use notional or fraction of walked; chart `pulled / (pulled + filled)` in 0-1, not a log ratio with an epsilon. Dot size by notional with log compression.
3. **Label the regimes** (each maps to a reader's action): *Absorbed* (fill high, price progress low, refill high) -> I2; *Vacuum / thin* (pulled high, price jumps) -> liquidity withdrawal; *Clean sweep* (fill ~ walked, pulled ~ 0). Show as tiny tags on the burst dot.
4. **Per-level attribution on the heatmap**: when a burst hits, paint the walked levels with a short-lived fill/kill split bar, instead of a separate chart, so users read it where the action is.
5. **Confidence from time alignment**: align trades to depth batches by exchange time `T`, and show a dimmed marker if the burst straddled batches.
6. **Rolling baseline**: compare each burst to the rolling median of pulled share for the same notional bucket, and flag outliers ("2.5x the usual pulling for this size").
7. **Backtest harness** via recorded sessions (W1), keeping golden tests so the metric stays stable.

### 3.3 Other differentiators to lean into

- CPU-only, any-machine rendering with low resource use (flowsurface needs a graphics stack through iced and excludes Windows multi-window; Sierra and ATAS are Windows-centric and heavy, per user reports [3rd: G2 review via search snippet; Sierra support thread]).
- Open and auditable metric definitions (a "How this is computed" popover for each number). Hyblock and Coinglass models are black boxes ([Coinglass caveat](https://www.dextools.io/tutorials/how-to-read-liquidation-maps-in-crypto-guide-2026)); OpenBook can win trust by exposing formulas and raw counters (overfill, resync count).
- Health/latency transparency (REVAMP #5): few retail tools show feed latency and resync events on screen.

---

## 4. Prioritised top-15 recommendations

Ranking weighs trader value, differentiation versus flowsurface/Bookmap, feasibility on Binance public data, and effort. Items that reduce wrongness (correctness) come first because the product's credibility rests on its numbers.

| # | Item | Why now | Diff. | Refs |
|---|---|---|---|---|
| 1 | Fix and redefine Fill:Kill (observed pulled, refilled, scale-free share, time-aligned) | The unique feature must be right before more is built on it | M | 3.2, METRICS_AUDIT 3 |
| 2 | Heatmap colour normalization controls (floor, percentile ceiling, curve, ramps) + per-window normalisation | Largest visible quality gain per effort; every competitor has it | S | H1, H2 |
| 3 | Tick grouping with summed buckets and stable colour meaning | Prerequisite for zoom, bubbles, walls (REVAMP #3) | S-M | H2 |
| 4 | Liquidation markers + liquidation tape + header totals | Cheap, high-signal, differentiating for crypto | S-M | L1 |
| 5 | Trade bubbles v2: area scaling, delta/total modes, per-cell aggregation, filters | Core of the Bookmap reading style | S | H5 |
| 6 | Sweep-grouped tape (reconstructed tape) with adaptive big-trade threshold | Makes the tape readable; reuses burst code | S-M | T1, T2 |
| 7 | Market impact drawn on the price axis + impact curve + impact history | Turns a unique feature into the signature of the app | M | 3.1 |
| 8 | CVD / delta strip with divergence marker | Expected by every order-flow trader; low cost (REVAMP #7) | S | T4 |
| 9 | Funding, mark, premium and OI chips plus OI-delta strip | Public data, little effort, completes the derivatives context | S-M | L3 |
| 10 | Absorption indicator (builds on corrected Fill:Kill) | High-value signal, aligned with the product's identity | M | I2 |
| 11 | Refill/iceberg inference with "inferred" labelling, plus pull-rate ghost traces | Competes with Bookmap's best-known feature honestly on L2 data | M | I1, I3 |
| 12 | Persistent-wall highlighting (age, growth) and heatmap right-edge size/cumulative/imbalance histograms | Aligns live book with history; strengthens the heatmap | M | H4, H6 |
| 13 | Keyboard shortcuts, command palette, pause/freeze, crosshair readout with sync | Workflow speed is the daily-driver factor (REVAMP #6, #12) | S-M | W2, W3 |
| 14 | Recording and replay (with bookmarks), also used as test fixtures | Few competitors in the open-source space offer it; protects metric quality | L | W1 |
| 15 | Alerts (sweep, liquidation, wall appears/pulled, absorption) with debounce and mute | Turns the app from a screen into a monitor; flowsurface only does sounds | M | W4 |

Deliberately deferred: footprint candles (parity item, L, flowsurface/Exocharts already strong), modelled liquidation heatmap (L2: big effort and honest-model caveats, revisit after OI plumbing), multi-exchange merged depth (REVAMP #21), scripting language (W7), WASM.

---

## 5. Open questions and verification to do

- Hands-on check of flowsurface's heatmap controls (contrast, aggregation modes), refresh behaviour and resource usage; the repo page does not document them.
- Confirm Bookmap's crypto data-source specifics (e.g. which Binance streams, and whether depth is aggregated) and its colour/contrast settings from its learning centre; the pages read here did not describe them.
- Confirm Binance rate/semantics for `forceOrder` (1 per second per symbol), `openInterestHist` limits and `markPrice` fields against current Binance docs before wiring (I relied on background knowledge).
- Pricing for Exocharts, TradingLite, TensorCharts, Hyblock, Kiyotaka was not confirmed from first-party pages.
- Several search results were promotional or affiliate-style; claims tagged [3rd] should not be quoted in public docs without checking the vendor page.
