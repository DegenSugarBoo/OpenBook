# Metrics Audit

## Status (metrics layer implemented)

Implemented (pure logic, exchange-time based, unit tested):

- `src/metrics.rs` `MetricsEngine` (`SharedState.metrics`): touch stats + microprice (3.a), depth within 5/10/25 bps with notional imbalance, OFI 10 s/60 s raw and normalized, CVD (qty + notional, 250 ms series over 180 s), trade flow 1 s/10 s/60 s on 100 ms ring buckets with real trade counts (`l-f+1`), liquidation aggregator API (`on_liquidation`, 60 s/5 min, recent list), latency median/p95/stale flag with `set_clock_offset` / `add_offset_sample` (min-RTT re-sync hook) and `tick`, and `snapshot() -> MetricsSnapshot`.
- `src/micro.rs` `SweepEngine` / `SweepSample` / `SweepAgg` / `SweepWindow` / `SweepRegime`: Fill:Kill replacement (pulled / refilled vs pre/post book aligned by exchange time, `fill_share`, regime, 180 s window with subtract-on-evict incl. cap eviction). Old FillKill types are untouched until the UI is migrated.
- `src/models.rs`: `Trade.first_id/last_id`, `Trade::trade_count()`. `src/main.rs`: aggTrade `f`/`l` parsed; hooks in `apply_depth_update`, trade loop, periodic prune loop, offset at connect, `reset` at sync.
- Not done: network wiring of `forceOrder`, periodic `/fapi/v1/time` re-sync calls, UI migration, impact-estimator/heatmap/ladder fixes (sections 2, 5, 6).

Read-only audit of every number the app shows. Line numbers refer to the source tree at audit time
(`src/main.rs`, `src/models.rs`, `src/micro.rs`, `src/ui.rs`) and will drift as other agents edit.

Verdict key: KEEP / FIX / REDESIGN / DROP.

## 0. Data path and clocks

| Item | Code | Note |
|---|---|---|
| Streams | main.rs:331 `@depth@100ms` + `@aggTrade` | Diff depth is a 100 ms batch of net level changes. Adds and cancels inside one batch are invisible. aggTrade is real time, so trade messages generally arrive before the depth batch that reflects them. |
| Depth time | main.rs:591, models.rs `last_event_time` | Uses `E` (event/send time). `T` (transaction time of the last change in the batch) is parsed but unused. `E` is what latency and heatmap columns use. |
| Trade time | main.rs:387 | `timestamp_ms = T` (exchange), `received_at_ms` = local clock. `is_buy = !m` (main.rs:391) is correct: `m=true` means the buyer was the maker, so the taker sold. |
| Clock offset | main.rs:445-463 | A single `/fapi/v1/time` call at connect. Offset = local midpoint minus server time, so it assumes symmetric RTT (error up to RTT/2, typically 10-100 ms). Never re-measured. Drift is not tracked. |
| Mixed clocks | main.rs:642-655, models.rs:539-566, micro.rs:405-441 | Prune and flush use local `now_ms`. Samples, bursts and columns carry exchange timestamps. Details in the Fill:Kill section. |
| Book | main.rs:494, models.rs:163 | REST snapshot is `limit=1000`, then diffs, pruned to 3000 per side by distance from touch. Pruned far levels are never restored when price moves back. |

## 1. Header

| Metric | Claims | Computes (file:line) | Issues | Verdict |
|---|---|---|---|---|
| Latency | Network + processing delay of market data | main.rs:587-599: `now_local - E - clock_offset`, `.max(0)`, stored on every contiguous depth update. Display ui.rs:1027. | (1) One-shot offset with an RTT/2 error of unknown sign; the number can be systematically off by tens of ms. (2) `.max(0)` hides negative values, which are the proof the offset is wrong. (3) Stale when the stream stalls: the last value stays on screen with no age indicator. (4) Last sample only, with no smoothing, and `E` is the server send time, so this measures one-way delay plus the 5 ms poll loop. (5) The `-1`/"N/A" path only occurs if the time call failed. | FIX: re-measure the offset every ~30-60 s (take the min-RTT sample of several), show a rolling median/p95, show a stale marker if no depth for >1 s, do not clamp silently. Low trader value either way; keep it small as a feed-health light. |
| TPS | Trades per second | models.rs:569-583: count of `aggTrade` records with `T >= now_exch - 10 s`, divided by 10. now_exch from `clock_offset` (ui.rs:3570). | (1) Counts aggTrade records, not trades. Each aggTrade merges fills of one taker order at one price. `l - f + 1` (fields `f`,`l` are parsed and unused) gives the real trade count. TPS undercounts by a variable factor that is largest in sweeps. (2) The 10 s window is fixed and hidden; the label says only "TPS". (3) Offset error of N ms shifts the window by N ms (minor at 10 s). (4) Divides by 10 s even right after connect, so the first 10 s read low. | FIX: use `sum(l-f+1)` for real trades/s and label the window ("10s"); optionally also show aggTrade/s. Moderate value as an activity gauge. |
| Mid | Mid price | ui.rs:3577: `(best_bid + best_ask)/2`, with 0.0 substituted for an empty side. | If one side is empty the mid becomes half of the other side. Rare, since the book is 3000 deep. | KEEP (guard the empty side). |
| Spread | Touch spread, absolute and % of mid | ui.rs:3579 `ask - bid`; ui.rs:1528 `/mid*100`, shown `{:.4}%`. | Correct. A bps figure is more natural for traders (`spread/mid*1e4`). Empty-side case returns 0.0 and shows "0.0000%". Spread in ticks is the most useful on liquid perps (1 tick = locked). | FIX (cosmetic): show ticks and bps. |
| Imbalance | Order-book pressure | ui.rs:3601-3623: `(Σbid_qty - Σask_qty)/(Σbid+Σask)*100` over the first `DEPTH_LEVELS = 15` price levels of the raw book (not buckets). | (1) Level-count window, not price distance. 15 ticks is $1.5 on BTC (0.2 bp) but can be 100+ bps on a thin alt, so the same number means different things per symbol and per regime. (2) Base-qty weighted, so a single resting order at the touch dominates; it is trivially spoofable and flickers every 100 ms. (3) Shown as a signed percent with no horizon. (4) Static snapshot, no sign of persistence. Directional edge of top-of-book imbalance is real but short-lived (sub-second). | REDESIGN: depth within ±X bps (e.g. 5/10/25 bps of mid) per side, imbalance = `(B-A)/(B+A)` on those; add microprice and OFI (section 8). |
| Bids / Asks counts | Book size | models: `book_bid_count = order_book.bids.len()` (ui.rs:3677) | The number is a function of the 3000 prune and the 1000-level snapshot, not of the market. It is nearly always 3000 or a constant. Zero trading information. | DROP (or move to a debug line). |
| History | Heatmap history span | ui.rs:1018-1025: last column timestamp minus first, min with 180 s, integer seconds. | Correct for what it is. It is the span of the heatmap, a diagnostic, not a market metric. Clamped by `HISTORY_MAX_AGE_MS` so it tops out at 180. | KEEP as diagnostic, but demote. |

## 2. Market impact estimator

`OrderBook::estimate_market_impact` (models.rs:180-292), called per snapshot for both sides (ui.rs:3580-3583), displayed ui.rs:1837-1957.

| Output | Computation | Issues |
|---|---|---|
| Avg fill | `total_notional / total_qty_filled` walking asks (buy) or bids (sell) from the touch. Partial last level uses `remaining / price` (models.rs:215-222). | Correct arithmetic. Operates on the local book, which holds up to 3000 levels per side, but starts as a 1000-level snapshot. |
| Worst fill | Price of the last level touched (models.rs:208). | Set even when the order is only partially filled (it is the last book level). Fine because the status says partial. |
| Slippage % / bps | `|avg_fill - mid| / mid`, `bps = pct*100` (models.rs:264-276) | (1) Measured against mid, so it includes half the spread (the unavoidable cost), which is not slippage in the usual sense. Many traders expect slippage vs touch (best ask/bid) or vs arrival mid; showing both "cost vs mid" and "impact vs touch" would be clearer. (2) `.abs()` hides adverse versus favourable (only adverse is possible here). (3) Partial fills compute slippage over the filled portion only, which understates cost of the full order. (4) Ignores taker fees (about 4-5 bps on Binance futures) so the real cost is understated. |
| Levels consumed | Count of non-empty levels touched | Raw tick levels, not meaningful on its own; fine as secondary. |
| Fully filled | `fully_filled` flag, status line shows "Partial fill (x of y)" (ui.rs:1943-1953) | Honest: it prints partial when the book (max 3000 levels, or the 1000-level snapshot until diffs fill it in) runs out. But: the book beyond the 1000-level snapshot is incomplete until diffs add levels, and pruned levels are lost for good, so "partial" may be an artefact. On thin alts the 3000 levels can be 20%+ deep, which is fine; on BTC 3000 ticks is about $300 (0.4%), so notionals above roughly $50-100 M show partial; reasonable. |
| Colour | slippage < 5 bps green, <= 20 amber, else red (ui.rs:1891) | Fixed thresholds are arbitrary across symbols. |

Other notes: the book is the last applied diff, up to 100 ms stale, which is fine for a static estimate. Input is USD notional; the maths is right for USDT-M (qty is base asset).

Verdict: KEEP, FIX. Report cost vs touch and vs mid separately, add fee-inclusive total, show partial slippage clearly, and show "book exhausted at N bps". High trader value.

## 3. Fill:Kill (micro.rs)

### 3.1 What the model does

For each burst of same-direction aggTrades it takes the hit side of the local book at the moment the first trade is processed (top 512 levels, micro.rs:267-302), sums all resting quantity from the pre-book touch tick to the worst traded tick inclusive (`pre_resting_walked_qty`, micro.rs:517-522), and defines `kill = max(0, walked - fill)` (micro.rs:524). Ratio is `fill/kill` (Infinity when kill is 0), signed log ratio is `log10((fill+0.01)/(kill+0.01))` clamped to ±3 (micro.rs:639-656), overfill is `fill > 1.02 * walked` (micro.rs:527).

| Part | Code | Verdict |
|---|---|---|
| Burst grouping | micro.rs:608-624: new burst if direction changes, depth epoch changed, timestamp goes backwards, gap > 80 ms, or age > 100 ms. Open burst also flushed by `flush_if_needed` (micro.rs:237-257) and `on_depth_epoch_advance` (micro.rs:228). | See 3.2, 3.5. |
| Pre-book | micro.rs:276-292, top 512 levels of the hit side at first-trade time. | See 3.3. |
| Walked range | micro.rs:513-523: tick index by `round(price/tick)`, range `[min(touch,worst), max(...)]` inclusive. Side is right (asks for buys, bids for sells; sells' pre_levels are bids descending, touch is `pre_levels.first()`), bounds are right as an inclusive tick range. | Mechanically correct, semantically flawed (3.2). |
| Kill | micro.rs:524 | Does not measure cancels (3.2). |
| Ratio / log ratio | micro.rs:626-656 | See 3.4. |
| Overfill | micro.rs:527, KPI ui.rs:2178, `overfill_pct` micro.rs:445 | A data-quality counter, not a market signal (3.5). |
| Cumulative series | micro.rs:474-497, carry-forward every 500 ms (micro.rs:384-403) | See 3.6. |
| Rolling window and KPIs | micro.rs:405-441, 443-460, UI labels "5m" ui.rs:2161-2177, 2384, 2445, 2589 | See 3.6. |

### 3.2 `kill` is not measured cancellation

1. The residual of the worst-priced level is always counted as kill. Concrete case: touch ask has 50 lots, a buy aggTrade for 1 lot hits it. `touch_idx == worst_idx`, so `walked = 50`, `fill = 1`, `kill = 49`, ratio 0.02, log ratio about -1.7. Nothing was cancelled; 49 lots simply remain resting. Every burst that does not exactly clear its last level reports the unfilled remainder of that level as "killed". Since a sweep rarely clears its last level exactly, the typical sample is dominated by this artefact. This is the main flaw of the metric.
2. The code never looks at the post-trade book. `kill` is derived solely from the pre-book and the trade tape (`build_fill_kill_sample` takes only `BurstState`). To measure real pulls you would need to compare the pre-book with the book after the matching depth batch, per level, after subtracting the filled quantity.
3. Even with a post-book, the 100 ms diff aggregation hides add/cancel pairs within the batch; any cancel replaced by a new order at the same level nets to zero. Iceberg or reserve orders refill the touch and make `fill > walked` (counted as overfill), but they also hide real cancels. New limit orders arriving inside the walked range reduce kill (or flip it to overfill), and iceberg refills do the same.
4. Levels between touch and worst that are empty in the pre-book contribute nothing; correct. But if the touch moved after the pre-book was taken (price runs up before the burst starts), the touch tick of the stale book can sit inside or below the real market, inflating walked.
5. Taker-side semantics are right (`!m`), and aggTrade merges fills at one price, so `fill` is the executed quantity. Good.

Verdict (kill): REDESIGN or DROP as named. If kept, define `pulled_qty = Σ_levels max(0, pre_q[level] - post_q[level] - filled_at_level)` over the walked ticks plus levels within N ticks beyond the touch, using the book before and after the covering depth batch, and label it "net removed (incl. cancels, 100 ms resolution)". Do not call it kill.

### 3.3 Pre-book timing (can it already include the consumption?)

- Order in the main loop: all depth updates are drained and applied first (main.rs:563-610), then all queued trades (main.rs:613-639). Trades are stamped with `depth_epoch` at processing time, and the book passed in is the post-depth book (main.rs:632).
- aggTrade usually arrives before the depth batch that contains its effect, so in steady state the pre-book is the previous batch D(n-1), which is what the design wants. But when both a trade and the depth batch that already contains its consumption sit in the channels during the same 5 ms iteration, depth is applied first, so the pre-book already lacks the consumed liquidity. Then `walked < fill`, `kill = 0`, `overfill = true`. These cases are mis-ordering artefacts, not market behaviour.
- Nothing aligns trades to depth by exchange time (`T` vs `E`/`T` of the batch). Epoch increments are local processing events, not exchange time boundaries, so a burst can be assigned to the wrong 100 ms batch whenever network jitter reorders streams (they are independent frames on one socket but generated by different engines).
- Epoch flush (micro.rs:249, 614, main.rs:273) forces a flush at every depth update, so a long sweep straddling a batch boundary is cut in two, and the second half uses a post-first-half pre-book. The 100 ms age limit (micro.rs:9) is almost redundant with the 100 ms epoch.
- 512-level cap (micro.rs:17): matters only when a single burst walks more than 512 populated levels from the touch. On BTC (about $51 of price) it is vanishingly rare; on tight-tick, illiquid symbols or in flash crashes it can truncate the pre-book, making walked too small, which produces false overfill. When the trade price lies beyond the 512th level, no warning or flag is raised.

### 3.4 Ratio and signed log ratio

| Item | Issue |
|---|---|
| `ratio = fill/kill` | Infinite whenever kill <= 1e-9, which occurs on every overfill and every exactly-cleared level. Ratio swings from 0 to infinity with very small input changes. Not a statistic you can average. |
| `signed_log_ratio` (micro.rs:650) | The additive epsilon `1e-2` is in base-asset units. For BTC 0.01 BTC is about $1000, so small bursts are crushed toward 0; for a coin quoted in millions of units 0.01 is nothing. The metric is not scale free. `kill <= eps && fill > eps` returns `None`, so those points are drawn only as "∞" markers on top (ui.rs:2610-2645) and dropped from the y-series; the pane label prints the formula `log10((fill+1e-2)/(kill+1e-2))` as-is. Clamping at ±3 is fine. |
| Dot size | `2 + fill/max_fill*4` (ui.rs:2656): linear in qty relative to the largest burst in the window; one whale burst shrinks the rest. |

Verdict: FIX the scale (use notional or a fraction of walked: `fill/walked` in 0-1+), otherwise DROP the chart.

### 3.5 Overfill flag

`fill > 1.02 * walked`. It signals that the pre-book was wrong or incomplete: new liquidity arrived at the levels (limit orders added between book snapshot and match), iceberg refills, a pre-book that already contained the consumption (3.3), or the 512 cap. Showing `Overfill %` as a KPI is useful only as a data-quality gauge for this metric. It tells a trader nothing about the market. DROP from the main KPI row; keep for internal diagnostics.

### 3.6 Cumulative series, rolling window, KPIs

| Issue | Where | Detail |
|---|---|---|
| Label says 5m, window is 3m | `ROLLING_WINDOW_MS = 180_000` (micro.rs:5); labels "5m Fill/Kill/F:K/Net", "Rolling 5m", "5m ago", "Collecting 5m series..." (ui.rs:2161-2177, 2384, 2405, 2445, 2589) | Plainly wrong labels. Either change the constant to 300_000 (note `HISTORY_MAX_AGE_MS`, 180 s, bounds trade history, so the heatmap and tape also need review) or change the labels to "3m". |
| History rewrite | micro.rs:419-425 | When old events leave the window, the pruned fill/kill totals are subtracted from every stored cumulative sample, then ratio and net are recomputed. This re-bases the whole curve every time an event expires, so previously displayed points move. The result equals "cumulative since window start", not a true rolling sum at each point in time. It also compounds float error (clamped to 0 at 1e-9). Cleaner: store per-event deltas and compute a prefix sum at draw time, or keep immutable samples and subtract the first sample as baseline. |
| Event cap evicts without subtracting | `push_sample` pops front when `> FILL_KILL_MAX_SAMPLES (10_000)` (micro.rs:304-309) | The evicted sample's quantities are not removed from `cum_fill_qty`, `cum_kill_qty`, event counts. If bursts exceed about 55/s sustained (reachable in volatile majors), cumulative KPIs include events no longer in the list and never leave the window. |
| Local vs exchange time | micro.rs:405-441 (`prune_rolling_window(now_ms local)`), main.rs:642; samples stamped with exchange trade time (micro.rs:530) | Cutoff compares local time to exchange timestamps. An offset error of N ms shifts the 180 s window by N ms. Minor for pruning, larger for flush: `flush_if_needed(now_local, ...)` (main.rs:651) compares `now_local - burst.start_exchange_ts > 100 ms`. If the local clock is ahead of exchange by more than 100 ms (offset `clock_offset` is positive), every burst is flushed on the very next loop (about 5 ms), splitting bursts into single trades. If the local clock is behind, `saturating_sub` returns 0 and time-based flush never fires; only the epoch flush (about 100 ms) remains. |
| Ratio on cumulative | `cum_fill/cum_kill` (micro.rs:626) | Inherits all the artefacts above. Net = fill - kill is dominated by the leftover-at-worst-level effect, so it is structurally negative. |
| Carry-forward samples | micro.rs:384-403 | Adds a sample every 500 ms that repeats the totals; harmless, only for line continuity. |

### 3.7 Fill:Kill verdict

REDESIGN. As implemented, "kill" is mostly the unfilled remainder of the last level walked plus 100 ms-resolution noise, and the ratio and log ratio inherit that. A trader would read it as "liquidity pulled in front of my order", which it does not show. Do not trade on it. If a cancel/pull signal is wanted, replace it with the depth-delta-based metric in 3.2 and with OFI (section 8). The fill side alone (executed aggressor volume per burst) is valid and duplicates CVD/tape.

## 4. Trades tape

| Item | Code | Verdict |
|---|---|---|
| Side | main.rs:391 `is_buy = !m`. Correct aggressor side. | KEEP |
| Notional | ui.rs:241 `price * qty` in USDT (`USDT-M`: qty is base asset, so correct). | KEEP |
| Min-notional filter | ui.rs:224-249: rows with `notional < min` skipped, applied at display only; `row_cap` applies after filtering. Enabled by checkbox, default 10 000. | KEEP. Note the rows are aggTrades (merged fills of one taker order at one price), not individual executions, and one sweep across prices appears as several rows. |
| Time | exchange `T`, history windowed by local `received_at_ms` (models.rs:539-566) | Mixed clocks again, but only for the 180 s retention. Fine. |
| Quantity precision | f64 parse of strings | Fine. |

## 5. Heatmap

| Aspect | Code | Issues | Verdict |
|---|---|---|---|
| Columns | models.rs:429-441: one `DepthSlice` of the full book per >= 250 ms of exchange `E`, sampled at the first diff after the interval | Point samples of the book, not max/avg over the 250 ms, so quotes that exist < 250 ms are dropped (and everything inside a 100 ms diff is invisible anyway). Spoofed and flickering liquidity is under-represented. | KEEP; disclose "250 ms sampling". |
| Slice storage | models.rs:317-345 `f32` offsets from the mid at that time | f32 offset is exact to about 1e-4 at offsets around 1000, fine for tick-quantised prices. |  |
| Intensity | ui.rs:2781-2796 `ln(1+q)/ln(1+max_q)` where `q` is the sum of bid+ask qty in a pixel cell and `max_q` is the maximum cell value over all visible columns and rows | (1) `1 +` is in base units, so the curve is not scale free: for BTC (levels of 0.1-50) ln(1+q) is near linear at small q; for a symbol quoting qty in the millions it is purely log. (2) Max over the visible region means one wall rescales everything, and colours change when the view pans or zooms. (3) A pixel row sums every price level inside it, so zooming out raises apparent intensity without any extra resting size. (4) Base-qty rather than notional means cross-price comparisons at wide ranges are skewed slightly. | FIX: normalise to a fixed percentile (e.g. 99th) or to notional, document it. |
| Colour | ui.rs:2796 `heatmap_color(intensity, bid >= ask)`, side by larger of bid vs ask qty in the cell | Bids lie strictly below asks in one slice, so in practice a cell is one side except at the touch row; ties go to bid. Correct enough. But colour hue = side only, so the same hue means "bid" at all times, even for stale levels as price moves (the bid of a prior column can sit above the later mid); reading it as "support/resistance" needs the mid line. | KEEP. |
| Min-qty filter | ui.rs:2755 `if qty < heatmap_min_qty { continue }` per level, before row aggregation | Filter is on a single level, so many sub-threshold levels that together form a large cell are hidden. Filter is in base qty, not notional; fine, but needs a unit label. | KEEP |
| Trade markers | ui.rs:3085-3090: `radius = 2 + qty/max_trade_qty * 5` where `max_trade_qty` is the max over the whole 180 s tape (not the visible window). Markers outside `[view_time_start, view_time_end]` are skipped (ui.rs:3074). | (1) Linear scaling vs the largest print makes everything else a 2-3 px dot after one whale; sqrt or log would show size better. (2) The view's right edge is the timestamp of the last depth *column* (up to 250 ms plus the batch delay behind real time), so trades newer than the last column are culled and the pointer is clamped to the edge (ui.rs:3021-3024). Most recent trades therefore vanish for up to about 350 ms. | FIX: sqrt/log size, scale to visible trades, allow markers up to "now". |
| Last-trade pointer | ui.rs:2865-2870, 3017-3031 | Uses the max-timestamp trade; fine. Only shown in live-follow (within 1 ms of the last column). Horizontal position is clamped to 0..1 so it sits on the edge. Draws the *last trade price*, which is an aggressor price and can be on either side of mid; good as a "last" marker. | KEEP |
| Price auto-range | ui.rs:812-834: range = 1.5 x the span of the top-15 levels per side, clamped to 5000, at least 20 ticks | The 15-level span again is count-based; on a tight BTC book it opens to about $5, then the user zooms. | FIX (use bps of mid) |
| Time axis | `view_time_*` derived from the exchange `E` of columns, markers use `T` | Same clock, consistent. | OK |

## 6. Order-book ladder bucketing

`render_order_book_vertical` (ui.rs:1659-1700): `bucket = floor(price / bucket_size) * bucket_size`, applied to both bids and asks, then the first 15 buckets per side.

| Issue | Detail |
|---|---|
| Floating-point floor | `0.3/0.1 = 2.9999999999999996` so `floor` gives 2 and the level lands in the bucket below its true bucket; likewise sums such as `3 * 0.1 = 0.30000000000000004` become distinct `OrderedFloat` keys from `0.3`, which can split a bucket in two. Fix: integer ticks (`(price/tick).round() as i64`, then `i64.div_euclid(n)`), convert back to price only for display. |
| Asks use floor | An ask at 100.05 with bucket 0.1 is shown in the "100.0" row, which is below the true price of every ask in that bucket and can equal the best-bid bucket (bid 100.04 -> "100.0"), i.e. the ladder appears locked/crossed. Asks should be bucketed with `ceil`, bids with `floor`. |
| Unaligned touch bucket | The first (closest) bucket includes only the ticks from the touch to the bucket edge, so it is under-filled compared to the rest and the bar-length scale is non-uniform. |
| Scale | Bar lengths use `qty / max_qty` over displayed buckets (both sides), fine. |
| Cost | Rebuilds buckets from up to 3000 levels per side per frame; perf only. |

Verdict: FIX (integer-tick bucketing, ceil for asks).

## 7. Summary table

| Metric | Verdict |
|---|---|
| Latency | FIX (re-sync offset, stale flag, no silent clamp) |
| TPS | FIX (real trade count from `l-f+1`, label window) |
| Mid | KEEP |
| Spread | FIX (ticks/bps) |
| Imbalance (top 15) | REDESIGN (bps window) |
| Bid/Ask level counts | DROP |
| History span | KEEP (diagnostic) |
| Market impact | KEEP + FIX (vs touch, fees, partial) |
| Fill:Kill (all variants) | REDESIGN (kill is the leftover at the worst level) |
| Overfill % | DROP (diagnostic only) |
| 5m labels | FIX (window is 180 s) |
| Tape | KEEP |
| Heatmap | KEEP + FIX (percentile scale, marker size, edge culling) |
| Ladder bucketing | FIX |

## 8. Recommended metric set

Keep: Mid, spread (in ticks and bps), trade tape with min-notional, heatmap, impact estimator, ladder.

Fix: latency (rolling median, periodic offset re-sync), TPS (real trades), impact (add cost vs touch, fee, partial detail), labels (3m vs 5m), ladder bucketing, heatmap scaling and marker culling.

Drop: Bid/Ask counts, Overfill %, the Fill:Kill ratio and log-ratio charts in their current form.

Add:

| Metric | Formula | Why |
|---|---|---|
| CVD (cumulative volume delta) | `CVD_t = Σ (qty if !m else -qty)` over aggTrades in a rolling window (also in notional); plot with price | Direct aggressor-flow trend. Cheap, robust, and what Fill "net" tried to be. Use per-trade `qty` from aggTrade; the same data already feeds the tape. |
| Real trade count | `Σ (l - f + 1)` per window | Correct TPS and average trade size `= volume / count`. |
| OFI (order-flow imbalance at the touch) | Per depth update with best bid/ask `(Pb,Qb)`, `(Pa,Qa)`: `e_b = Qb_t*1[Pb_t>=Pb_{t-1}] - Qb_{t-1}*1[Pb_t<=Pb_{t-1}]`, `e_a = Qa_t*1[Pa_t<=Pa_{t-1}] - Qa_{t-1}*1[Pa_t>=Pa_{t-1}]`, `OFI = e_b - e_a`, summed over a window (Cont, Kukanov, Stoikov) | The proper way to capture adds and cancels at the touch; much better short-horizon predictor than the static imbalance. 100 ms diff resolution limits it but it is the standard form. |
| Microprice | `(Pa*Qb + Pb*Qa) / (Qb + Qa)` at the touch (or over top-k) | A size-weighted fair price; the difference to mid is a quick pressure read. |
| Depth within ±X bps | `D_bid(X) = Σ q*p for bids with p >= mid*(1-X/1e4)`, `D_ask(X)` likewise; imbalance `= (D_bid-D_ask)/(D_bid+D_ask)`; X in {5, 10, 25} | Replaces the count-based top-15 imbalance with a price-distance window that means the same on every symbol. |
| Liquidation flow | Subscribe `<symbol>@forceOrder` (or `!forceOrder@arr`); the payload carries `o.S`, `o.q`, `o.ap`; sum signed notional over a rolling window (liquidated longs are SELL orders) | Liquidation cascades are the main non-organic flow on perps and explain sudden sweeps; absent from the current feed set. |
| Optional: depth change, not "kill" | Per level, `Δq = q_post - q_pre + filled_at_level` across a depth batch, aggregated over the walked ticks | A defensible replacement for kill, labelled with its 100 ms resolution. |
