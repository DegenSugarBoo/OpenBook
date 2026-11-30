//! Incremental heatmap renderer.
//!
//! The old renderer rebuilt a full screen-sized image from every stored depth
//! column whenever a column arrived or the view moved (zoom, pan, resize), then
//! re-uploaded the whole texture. This one keeps a fixed price grid in a ring
//! texture:
//!
//! * **Columns are rendered once.** Each new depth column is bucketed into the
//!   grid and uploaded as a single 1-pixel-wide strip (`set_partial`).
//! * **Zoom and pan are free.** The view is a texture-coordinate window into the
//!   grid; nothing is rebuilt while the view stays inside it. The grid covers
//!   [`COVER`]× the visible price span, so a rebuild ("regrid") happens only
//!   when the view leaves it or the zoom level changes by ~2–3×.
//! * **Scrolling is continuous.** Every column is drawn as its own quad placed
//!   by its real timestamp, and the newest one extends to "now". The heatmap
//!   moves at display refresh rate, not in 250 ms column steps.
//!
//! Everything goes through egui's ordinary textured meshes, so it runs on any
//! backend egui supports. No custom shaders or GPU APIs.

use crate::models::DepthSlice;
use eframe::egui::{self, pos2, Color32, ColorImage, Mesh, Rect, TextureHandle, TextureOptions};
use std::collections::VecDeque;
use std::sync::Arc;

/// Ring width in columns. Must exceed the depth history's column count
/// (180 s / 250 ms = 720).
pub const RING_COLS: usize = 1024;
/// Price rows in the grid (clamped to the GPU's max texture side at runtime).
pub const RING_ROWS: usize = 2048;
/// The grid spans this many visible price spans, leaving room to pan and zoom
/// out before a regrid.
const COVER: f64 = 2.5;
/// Regrid when the ideal bucket size is this many times larger than the current one…
const COARSEN_AT: f64 = 2.0;
/// …or this many times smaller (only while buckets are coarser than one tick).
const REFINE_AT: f64 = 3.0;
/// Re-derive the color scale every this many ingested columns (16 × 250 ms = 4 s).
const RESCAN_EVERY: u32 = 16;
/// Recolor everything only when the smoothed scale is this far (fraction) from the applied one.
const RESCALE_TOLERANCE: f32 = 0.06;
/// Each rescan moves the smoothed scale this fraction of the way (geometric)
/// toward the visible window's percentiles, so the colours drift, not jump.
const SCALE_EMA: f32 = 0.4;
/// Cells at or above this percentile of non-empty cells render at full brightness.
const CEILING_PERCENTILE: f64 = 0.995;
/// Sample at most this many cells when estimating percentiles.
const PERCENTILE_SAMPLES: usize = 40_000;
const LUT_N: usize = 256;
/// Depth column spacing (ms), for including the column that is still on screen at the left edge.
const DEPTH_COLUMN_MS: f64 = crate::models::DEPTH_COLUMN_INTERVAL_MS as f64;

pub const HEATMAP_BG: Color32 = Color32::from_rgb(13, 17, 23);

#[derive(Clone, Copy, Debug, PartialEq)]
struct ColMeta {
    ts: u64,
    slot: usize,
}

pub struct HeatRing {
    cols: usize,
    rows: usize,
    tick: f64,
    /// Price span of one row.
    bucket: f64,
    /// Center price of row 0 (the top row). Row `r` is centered on `top - r * bucket`.
    top: f64,
    min_qty: f64,
    /// Signed bucket quantity, `slot * rows + row`: positive = bid-dominated, negative = ask.
    cells: Vec<f32>,
    /// Live columns, oldest first.
    meta: VecDeque<ColMeta>,
    next_slot: usize,
    /// Quantity that maps to full brightness (a high percentile, so one wall
    /// does not darken everything else).
    scale_max: f32,
    /// Median non-empty cell: the knee of the log curve. Dividing by it makes
    /// the curve independent of the symbol's quantity units.
    scale_ref: f32,
    /// Contrast exponent applied after the log mapping (1 = neutral, <1 brighter).
    gamma: f32,
    since_rescan: u32,
    lut: Vec<Color32>,
    texture: Option<TextureHandle>,
    full_dirty: bool,
    dirty_slots: Vec<usize>,
    scratch: Vec<(f32, f32)>,
    regrids: u64,
    /// Height of the drawn heatmap in pixels (0 = unknown). Used to keep the
    /// grid from being finer than the screen, which would alias under filtering.
    view_px_h: f32,
    /// Visible time window (ms); the color scale is derived from what is on screen.
    view_t: (f64, f64),
    /// Visible price window.
    view_p: (f64, f64),
    /// Smoothed `(reference, ceiling)`; the applied scale follows it in steps.
    ema: (f32, f32),
}

impl HeatRing {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            tick: 0.0,
            bucket: 0.0,
            top: 0.0,
            min_qty: 0.0,
            cells: vec![0.0; cols * rows],
            meta: VecDeque::with_capacity(cols),
            next_slot: 0,
            scale_max: 0.0,
            scale_ref: 1.0,
            gamma: 1.0,
            since_rescan: 0,
            lut: (0..LUT_N)
                .map(|i| ramp(i as f32 / (LUT_N - 1) as f32))
                .collect(),
            texture: None,
            full_dirty: true,
            dirty_slots: Vec::new(),
            scratch: vec![(0.0, 0.0); rows],
            regrids: 0,
            view_px_h: 0.0,
            view_t: (0.0, f64::MAX),
            view_p: (f64::MIN, f64::MAX),
            ema: (0.0, 0.0),
        }
    }

    /// Tell the ring how tall the heatmap is on screen, in pixels. At regrid
    /// time the bucket is then chosen so one row covers at least one pixel:
    /// the texture is never minified, so thin walls cannot be skipped.
    pub fn set_view_height(&mut self, px: f32) {
        self.view_px_h = if px.is_finite() && px > 0.0 { px } else { 0.0 };
    }

    /// The time window on screen (ms); the color scale follows it.
    pub fn set_visible_time(&mut self, t0: f64, t1: f64) {
        if t1 > t0 {
            self.view_t = (t0, t1);
        }
    }

    /// Ideal bucket size for a view spanning `span` price units, before snapping.
    fn raw_bucket(&self, span: f64) -> f64 {
        let by_cover = span * COVER / self.rows as f64;
        if self.view_px_h > 0.0 {
            by_cover.max(span / self.view_px_h as f64)
        } else {
            by_cover
        }
    }

    #[cfg(test)]
    pub fn bucket(&self) -> f64 {
        self.bucket
    }
    #[cfg(test)]
    pub fn regrid_count(&self) -> u64 {
        self.regrids
    }
    #[cfg(test)]
    pub fn column_count(&self) -> usize {
        self.meta.len()
    }

    /// Price at the center of `row`.
    pub fn row_price(&self, row: usize) -> f64 {
        self.top - row as f64 * self.bucket
    }

    /// Row whose bucket contains `price`, if it is inside the grid.
    pub fn row_of(&self, price: f64) -> Option<usize> {
        if self.bucket <= 0.0 || !price.is_finite() {
            return None;
        }
        let r = ((self.top - price) / self.bucket).round();
        (r >= 0.0 && (r as usize) < self.rows).then_some(r as usize)
    }

    /// Fractional row coordinate (0 = top edge of row 0) for texture mapping.
    fn row_edge(&self, price: f64) -> f64 {
        (self.top - price) / self.bucket + 0.5
    }

    fn grid_bounds(&self) -> (f64, f64) {
        let half = self.bucket * 0.5;
        (
            self.top - (self.rows as f64 - 1.0) * self.bucket - half,
            self.top + half,
        )
    }

    fn needs_regrid(&self, price_min: f64, price_max: f64, tick: f64) -> bool {
        if self.bucket <= 0.0 || tick != self.tick {
            return true;
        }
        let raw = self.raw_bucket(price_max - price_min);
        if raw > self.bucket * COARSEN_AT {
            return true;
        }
        if self.bucket > tick * 1.000_1 && raw < self.bucket / REFINE_AT {
            return true;
        }
        let (lo, hi) = self.grid_bounds();
        price_min < lo || price_max > hi
    }

    /// Bring the grid up to date with `slices` (oldest first) for a view of
    /// `[price_min, price_max]`. Cheap when nothing changed: it only ingests
    /// columns newer than the last one seen.
    pub fn sync(
        &mut self,
        slices: &[Arc<DepthSlice>],
        price_min: f64,
        price_max: f64,
        tick: f64,
        min_qty: f64,
    ) {
        let tick = if tick.is_finite() && tick > 0.0 {
            tick
        } else {
            0.01
        };
        if !(price_min.is_finite() && price_max.is_finite() && price_max > price_min) {
            return;
        }
        self.view_p = (price_min, price_max);

        // Drop columns the history no longer holds (eviction, symbol switch).
        let oldest = slices.first().map_or(u64::MAX, |s| s.timestamp_ms);
        while self.meta.front().is_some_and(|m| m.ts < oldest) {
            self.meta.pop_front();
        }
        // History rewound (reset to a fresh book): start over.
        if let (Some(last_seen), Some(newest)) = (self.meta.back(), slices.last()) {
            if newest.timestamp_ms < last_seen.ts {
                self.meta.clear();
            }
        }

        if self.needs_regrid(price_min, price_max, tick) || min_qty != self.min_qty {
            self.regrid(slices, price_min, price_max, tick, min_qty);
            return;
        }

        let from = match self.meta.back() {
            Some(last) => slices.partition_point(|s| s.timestamp_ms <= last.ts),
            None => 0,
        };
        for slice in &slices[from..] {
            self.ingest(slice);
        }
    }

    fn regrid(
        &mut self,
        slices: &[Arc<DepthSlice>],
        price_min: f64,
        price_max: f64,
        tick: f64,
        min_qty: f64,
    ) {
        self.tick = tick;
        self.min_qty = min_qty;
        self.bucket = nice_bucket(self.raw_bucket(price_max - price_min), tick);
        let center = ((price_min + price_max) * 0.5 / self.bucket).round() * self.bucket;
        self.top = center + (self.rows / 2) as f64 * self.bucket;
        self.meta.clear();
        self.next_slot = 0;
        self.scale_max = 0.0;
        self.since_rescan = 0;
        self.full_dirty = true;
        self.dirty_slots.clear();
        self.regrids += 1;
        let skip = slices.len().saturating_sub(self.cols);
        let slices = &slices[skip..];
        let geo = self.geometry();
        let rows = self.rows;

        // Columns are independent: bucket them across cores.
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8)
            .min(slices.len().div_ceil(32).max(1));
        let per = slices.len().div_ceil(threads).max(1);
        let cells = &mut self.cells[..slices.len() * rows];
        std::thread::scope(|scope| {
            for (cell_chunk, slice_chunk) in cells.chunks_mut(per * rows).zip(slices.chunks(per)) {
                let geo = &geo;
                scope.spawn(move || {
                    let mut scratch = vec![(0.0_f32, 0.0_f32); rows];
                    for (col, slice) in cell_chunk.chunks_mut(rows).zip(slice_chunk) {
                        bucket_column(geo, slice, col, &mut scratch);
                    }
                });
            }
        });
        for (slot, slice) in slices.iter().enumerate() {
            self.meta.push_back(ColMeta {
                ts: slice.timestamp_ms,
                slot,
            });
        }
        self.next_slot = slices.len() % self.cols;
        self.rescale(true);
        self.full_dirty = true;
    }

    fn geometry(&self) -> Geometry {
        let (lo, hi) = self.grid_bounds();
        Geometry {
            top: self.top,
            inv_bucket: 1.0 / self.bucket,
            rows: self.rows,
            min_qty: self.min_qty,
            lo,
            hi,
        }
    }

    fn ingest(&mut self, slice: &DepthSlice) {
        if self.meta.len() == self.cols {
            self.meta.pop_front();
        }
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.cols;

        let geo = self.geometry();
        let base = slot * self.rows;
        let col_max = bucket_column(
            &geo,
            slice,
            &mut self.cells[base..base + self.rows],
            &mut self.scratch,
        );

        self.meta.push_back(ColMeta {
            ts: slice.timestamp_ms,
            slot,
        });
        if !self.full_dirty {
            self.dirty_slots.push(slot);
        }

        self.since_rescan += 1;
        // First data, or the scale is unset: set it now. Otherwise re-derive periodically.
        if self.scale_max <= 0.0 && col_max > 0.0 {
            self.rescale(true);
        } else if self.since_rescan >= RESCAN_EVERY {
            self.rescale(false);
        }
    }

    /// Re-derive the color scale from a percentile sample of the non-empty
    /// cells that are on screen (falls back to the whole grid if none are).
    /// The result feeds a geometric moving average; the applied scale (and
    /// with it a full recolor) only changes when the average has drifted
    /// past [`RESCALE_TOLERANCE`], or on `force`.
    fn rescale(&mut self, force: bool) {
        self.since_rescan = 0;
        let mut sample = self.sample_cells(true);
        if sample.is_empty() {
            sample = self.sample_cells(false);
        }
        let Some((reference, ceiling)) = percentiles(&mut sample) else {
            return;
        };
        let applied_unset = self.scale_max <= 0.0;
        if force || applied_unset || self.ema.1 <= 0.0 {
            self.ema = (reference, ceiling);
        } else {
            let step = |old: f32, new: f32| old * (new / old).powf(SCALE_EMA);
            self.ema = (step(self.ema.0, reference), step(self.ema.1, ceiling));
        }
        let moved =
            |old: f32, new: f32| old <= 0.0 || ((new - old) / old).abs() > RESCALE_TOLERANCE;
        if force || moved(self.scale_max, self.ema.1) || moved(self.scale_ref, self.ema.0) {
            self.scale_ref = self.ema.0;
            self.scale_max = self.ema.1.max(self.ema.0);
            self.full_dirty = true;
        }
    }

    /// Strided absolute quantities of non-empty cells, at most about
    /// [`PERCENTILE_SAMPLES`]. `visible` restricts to the on-screen window.
    fn sample_cells(&self, visible: bool) -> Vec<f32> {
        let (r0, r1) = if visible {
            let hi = self.row_edge(self.view_p.1).floor().max(0.0) as usize;
            let lo = (self.row_edge(self.view_p.0).ceil().max(0.0) as usize).min(self.rows);
            (hi.min(self.rows), lo)
        } else {
            (0, self.rows)
        };
        if r1 <= r0 {
            return Vec::new();
        }
        let t0 = self.view_t.0 - DEPTH_COLUMN_MS;
        let t1 = self.view_t.1;
        let on_screen = |m: &&ColMeta| !visible || (m.ts as f64 >= t0 && m.ts as f64 <= t1);
        let cols = self.meta.iter().filter(on_screen).count();
        let stride = (cols * (r1 - r0) / PERCENTILE_SAMPLES).max(1);
        let mut sample: Vec<f32> =
            Vec::with_capacity((cols * (r1 - r0)).min(PERCENTILE_SAMPLES) + 1);
        for m in self.meta.iter().filter(on_screen) {
            let col = &self.cells[m.slot * self.rows..(m.slot + 1) * self.rows];
            let mut i = r0 + (m.slot * 7) % stride;
            while i < r1 {
                let c = col[i].abs();
                if c > 0.0 {
                    sample.push(c);
                }
                i += stride;
            }
        }
        sample
    }

    /// Contrast control: `gamma < 1` lifts faint liquidity, `> 1` keeps only the big levels bright.
    pub fn set_gamma(&mut self, gamma: f32) {
        let gamma = gamma.clamp(0.2, 4.0);
        if (gamma - self.gamma).abs() > 1e-4 {
            self.gamma = gamma;
            self.full_dirty = true;
        }
    }

    /// `(reference, ceiling)` quantities of the current color scale.
    pub fn scale(&self) -> (f32, f32) {
        (self.scale_ref, self.scale_max)
    }

    fn color(&self, cell: f32, inv_log_max: f32) -> Color32 {
        if cell == 0.0 {
            return HEATMAP_BG;
        }
        let t = ((1.0 + cell.abs() / self.scale_ref).ln() * inv_log_max).clamp(0.0, 1.0);
        let t = if self.gamma == 1.0 {
            t
        } else {
            t.powf(self.gamma)
        };
        let i = (t * (LUT_N - 1) as f32) as usize;
        self.lut[i]
    }

    fn inv_log_max(&self) -> f32 {
        1.0 / (1.0 + self.scale_max / self.scale_ref).ln().max(1e-6)
    }

    /// Normalized brightness (0..1) for a quantity, matching the texture colors.
    pub fn intensity(&self, qty: f32) -> f32 {
        if qty <= 0.0 || self.scale_max <= 0.0 {
            return 0.0;
        }
        let t = ((1.0 + qty / self.scale_ref).ln() * self.inv_log_max()).clamp(0.0, 1.0);
        t.powf(self.gamma)
    }

    /// Color of `t` (0..1) on the liquidity ramp.
    pub fn ramp_color(&self, t: f32) -> Color32 {
        self.lut[(t.clamp(0.0, 1.0) * (LUT_N - 1) as f32) as usize]
    }

    #[cfg(test)]
    pub(crate) fn force_full_upload(&mut self) {
        self.full_dirty = true;
    }

    /// Push pending pixels to the texture: a full upload after a regrid or a
    /// color-scale change, otherwise one strip per new column.
    pub fn upload(&mut self, ctx: &egui::Context) {
        let inv = self.inv_log_max();
        if self.texture.is_none() || self.full_dirty {
            let mut pixels = vec![HEATMAP_BG; self.cols * self.rows];
            for m in &self.meta {
                let col = &self.cells[m.slot * self.rows..(m.slot + 1) * self.rows];
                for (row, &c) in col.iter().enumerate() {
                    if c != 0.0 {
                        pixels[row * self.cols + m.slot] = self.color(c, inv);
                    }
                }
            }
            let image = ColorImage::new([self.cols, self.rows], pixels);
            match self.texture.as_mut() {
                Some(t) => t.set(image, TextureOptions::LINEAR),
                None => {
                    self.texture =
                        Some(ctx.load_texture("heatmap_ring", image, TextureOptions::LINEAR))
                }
            }
            self.full_dirty = false;
            self.dirty_slots.clear();
            return;
        }
        let strips: Vec<(usize, Vec<Color32>)> = self
            .dirty_slots
            .iter()
            .map(|&slot| {
                let col = &self.cells[slot * self.rows..(slot + 1) * self.rows];
                (slot, col.iter().map(|&c| self.color(c, inv)).collect())
            })
            .collect();
        self.dirty_slots.clear();
        if let Some(tex) = self.texture.as_mut() {
            for (slot, pixels) in strips {
                tex.set_partial(
                    [slot, 0],
                    ColorImage::new([1, self.rows], pixels),
                    TextureOptions::LINEAR,
                );
            }
        }
    }

    /// Draw the window `[t0, t1] × [price_min, price_max]` into `rect`. The
    /// newest column extends to `live_end_ms`, so passing the current time
    /// makes the heatmap scroll continuously.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        t0: f64,
        t1: f64,
        live_end_ms: f64,
        price_min: f64,
        price_max: f64,
    ) {
        painter.rect_filled(rect, 0.0, HEATMAP_BG);
        let Some(tex) = self.texture.as_ref() else {
            return;
        };
        if self.bucket <= 0.0 || t1 <= t0 || price_max <= price_min {
            return;
        }
        let rows = self.rows as f64;
        let v0 = (self.row_edge(price_max) / rows) as f32;
        let v1 = (self.row_edge(price_min) / rows) as f32;
        let span = t1 - t0;
        let w = rect.width() as f64;
        let x_of = |t: f64| rect.left() + (((t - t0) / span) * w) as f32;

        let mut mesh = Mesh::with_texture(tex.id());
        for (i, m) in self.meta.iter().enumerate() {
            let start = m.ts as f64;
            let end = self
                .meta
                .get(i + 1)
                .map_or(live_end_ms.max(start), |n| n.ts as f64);
            if end <= t0 || start >= t1 {
                continue;
            }
            let x0 = x_of(start.max(t0));
            let x1 = x_of(end.min(t1));
            if x1 <= x0 {
                continue;
            }
            let u = ((m.slot as f64 + 0.5) / self.cols as f64) as f32;
            mesh.add_rect_with_uv(
                Rect::from_min_max(pos2(x0, rect.top()), pos2(x1, rect.bottom())),
                Rect::from_min_max(pos2(u, v0), pos2(u, v1)),
                Color32::WHITE,
            );
        }
        painter.add(egui::Shape::mesh(mesh));
    }

    /// Bucket at `(ts_ms, price)`: the column in effect at that time.
    /// Returns `(bucket center price, qty, is_bid)`.
    pub fn sample(&self, ts_ms: f64, price: f64) -> Option<(f64, f64, bool)> {
        let row = self.row_of(price)?;
        let idx = self
            .meta
            .partition_point(|m| (m.ts as f64) <= ts_ms)
            .checked_sub(1)?;
        let c = self.cells[self.meta[idx].slot * self.rows + row];
        (c != 0.0).then(|| (self.row_price(row), c.abs() as f64, c > 0.0))
    }
}

/// Grid geometry needed to bucket a column, copied out so worker threads can use it.
struct Geometry {
    top: f64,
    inv_bucket: f64,
    rows: usize,
    min_qty: f64,
    lo: f64,
    hi: f64,
}

/// Bucket one depth column into `out` (signed: + bid-dominated, − ask). Returns the column max.
fn bucket_column(
    geo: &Geometry,
    slice: &DepthSlice,
    out: &mut [f32],
    scratch: &mut [(f32, f32)],
) -> f32 {
    scratch.fill((0.0, 0.0));
    for (price, qty, is_bid) in slice.levels_in_range(geo.lo, geo.hi) {
        if qty < geo.min_qty {
            continue;
        }
        let r = ((geo.top - price) * geo.inv_bucket).round();
        if r < 0.0 || r as usize >= geo.rows {
            continue;
        }
        let acc = &mut scratch[r as usize];
        if is_bid {
            acc.0 += qty as f32;
        } else {
            acc.1 += qty as f32;
        }
    }
    let mut col_max = 0.0_f32;
    for (cell, &(bid, ask)) in out.iter_mut().zip(scratch.iter()) {
        let total = bid + ask;
        col_max = col_max.max(total);
        *cell = if bid >= ask { total } else { -total };
    }
    col_max
}

/// Median and [`CEILING_PERCENTILE`] of `sample` (reordered in place).
fn percentiles(sample: &mut [f32]) -> Option<(f32, f32)> {
    if sample.is_empty() {
        return None;
    }
    let n = sample.len();
    let hi = ((n as f64 - 1.0) * CEILING_PERCENTILE).round() as usize;
    let ceiling = *sample.select_nth_unstable_by(hi, f32::total_cmp).1;
    let mid = (n - 1) / 2;
    let reference = *sample[..=hi]
        .select_nth_unstable_by(mid.min(hi), f32::total_cmp)
        .1;
    Some((reference.max(f32::MIN_POSITIVE), ceiling.max(reference)))
}

/// Smallest `tick × {1, 2, 5} × 10^k` that is at least `raw` (never below one tick).
pub fn nice_bucket(raw: f64, tick: f64) -> f64 {
    let m = raw / tick;
    if !m.is_finite() || m <= 1.0 {
        return tick;
    }
    let p = 10f64.powf(m.log10().floor());
    let f = m / p;
    let step = if f <= 1.0 {
        1.0
    } else if f <= 2.0 {
        2.0
    } else if f <= 5.0 {
        5.0
    } else {
        10.0
    };
    tick * step * p
}

/// One side-neutral liquidity ramp: navy just above the background, blue,
/// cyan, green, yellow, white. Luminance rises monotonically, so brightness
/// alone says "how much", and blue-to-yellow stays legible for the common
/// red/green colour-vision deficiencies. Green and red stay free for trades
/// and the BBO lines; which side a level is on is read from the BBO.
const RAMP_STOPS: [(f32, [u8; 3]); 6] = [
    (0.0, [16, 26, 58]),
    (0.22, [26, 64, 160]),
    (0.45, [24, 150, 210]),
    (0.62, [90, 205, 140]),
    (0.82, [250, 215, 70]),
    (1.0, [255, 255, 240]),
];

fn ramp(t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    for pair in RAMP_STOPS.windows(2) {
        let (t0, a) = pair[0];
        let (t1, b) = pair[1];
        if t <= t1 {
            let s = (t - t0) / (t1 - t0);
            let mix = |i: usize| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * s).round() as u8;
            return Color32::from_rgb(mix(0), mix(1), mix(2));
        }
    }
    Color32::from_rgb(255, 255, 240)
}

#[cfg(test)]
#[path = "../tests/unit/heatmap_ring_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/heatmap_bench.rs"]
mod bench;
