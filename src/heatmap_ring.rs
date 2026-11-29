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
/// Raise the color scale when a column exceeds it by this factor.
const SCALE_UP_AT: f32 = 1.25;
/// Lower the color scale when the grid max falls below it by this factor.
const SCALE_DOWN_AT: f32 = 1.6;
/// Recompute the exact grid max every this many ingested columns.
const RESCAN_EVERY: u32 = 64;
const LUT_N: usize = 256;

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
    scale_max: f32,
    since_rescan: u32,
    lut_bid: Vec<Color32>,
    lut_ask: Vec<Color32>,
    texture: Option<TextureHandle>,
    full_dirty: bool,
    dirty_slots: Vec<usize>,
    scratch: Vec<(f32, f32)>,
    regrids: u64,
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
            since_rescan: 0,
            lut_bid: (0..LUT_N).map(|i| ramp(i as f32 / (LUT_N - 1) as f32, true)).collect(),
            lut_ask: (0..LUT_N).map(|i| ramp(i as f32 / (LUT_N - 1) as f32, false)).collect(),
            texture: None,
            full_dirty: true,
            dirty_slots: Vec::new(),
            scratch: vec![(0.0, 0.0); rows],
            regrids: 0,
        }
    }

    pub fn rows(&self) -> usize {
        self.rows
    }
    pub fn bucket(&self) -> f64 {
        self.bucket
    }
    pub fn regrid_count(&self) -> u64 {
        self.regrids
    }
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
        (self.top - (self.rows as f64 - 1.0) * self.bucket - half, self.top + half)
    }

    fn needs_regrid(&self, price_min: f64, price_max: f64, tick: f64) -> bool {
        if self.bucket <= 0.0 || tick != self.tick {
            return true;
        }
        let raw = (price_max - price_min) * COVER / self.rows as f64;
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
        let tick = if tick.is_finite() && tick > 0.0 { tick } else { 0.01 };
        if !(price_min.is_finite() && price_max.is_finite() && price_max > price_min) {
            return;
        }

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
        self.bucket = nice_bucket((price_max - price_min) * COVER / self.rows as f64, tick);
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
        for slice in &slices[skip..] {
            self.ingest(slice);
        }
        self.scale_max = self.exact_max();
        self.full_dirty = true;
    }

    fn ingest(&mut self, slice: &DepthSlice) {
        if self.meta.len() == self.cols {
            self.meta.pop_front();
        }
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.cols;

        self.scratch.fill((0.0, 0.0));
        let (lo, hi) = self.grid_bounds();
        for (price, qty, is_bid) in slice.levels_in_range(lo, hi) {
            if qty < self.min_qty {
                continue;
            }
            if let Some(row) = self.row_of(price) {
                let acc = &mut self.scratch[row];
                if is_bid {
                    acc.0 += qty as f32;
                } else {
                    acc.1 += qty as f32;
                }
            }
        }
        let base = slot * self.rows;
        let mut col_max = 0.0_f32;
        for (cell, &(bid, ask)) in self.cells[base..base + self.rows].iter_mut().zip(&self.scratch) {
            let total = bid + ask;
            col_max = col_max.max(total);
            *cell = if bid >= ask { total } else { -total };
        }

        self.meta.push_back(ColMeta {
            ts: slice.timestamp_ms,
            slot,
        });
        if !self.full_dirty {
            self.dirty_slots.push(slot);
        }

        if col_max > self.scale_max * SCALE_UP_AT {
            self.scale_max = col_max;
            self.full_dirty = true;
        }
        self.since_rescan += 1;
        if self.since_rescan >= RESCAN_EVERY {
            self.since_rescan = 0;
            let m = self.exact_max();
            if m > 0.0 && m * SCALE_DOWN_AT < self.scale_max {
                self.scale_max = m;
                self.full_dirty = true;
            }
        }
    }

    fn exact_max(&self) -> f32 {
        self.meta
            .iter()
            .flat_map(|m| &self.cells[m.slot * self.rows..(m.slot + 1) * self.rows])
            .fold(0.0_f32, |acc, &c| acc.max(c.abs()))
    }

    fn color(&self, cell: f32, inv_log_max: f32) -> Color32 {
        if cell == 0.0 {
            return HEATMAP_BG;
        }
        let t = ((1.0 + cell.abs()).ln() * inv_log_max).clamp(0.0, 1.0);
        let i = (t * (LUT_N - 1) as f32) as usize;
        if cell > 0.0 {
            self.lut_bid[i]
        } else {
            self.lut_ask[i]
        }
    }

    fn inv_log_max(&self) -> f32 {
        1.0 / (1.0 + self.scale_max).ln().max(1e-6)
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
                Some(t) => t.set(image, TextureOptions::NEAREST),
                None => {
                    self.texture = Some(ctx.load_texture("heatmap_ring", image, TextureOptions::NEAREST))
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
                    TextureOptions::NEAREST,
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
            let end = self.meta.get(i + 1).map_or(live_end_ms.max(start), |n| n.ts as f64);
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
        let idx = self.meta.partition_point(|m| (m.ts as f64) <= ts_ms).checked_sub(1)?;
        let c = self.cells[self.meta[idx].slot * self.rows + row];
        (c != 0.0).then(|| (self.row_price(row), c.abs() as f64, c > 0.0))
    }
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

/// Bid: dark → green → cyan → lime → white. Ask: dark → red → magenta → amber → white.
fn ramp(t: f32, is_bid: bool) -> Color32 {
    let stops: [(f32, [u8; 3]); 5] = if is_bid {
        [
            (0.0, [5, 10, 5]),
            (0.2, [0, 60, 30]),
            (0.5, [0, 180, 120]),
            (0.8, [180, 230, 80]),
            (1.0, [255, 255, 220]),
        ]
    } else {
        [
            (0.0, [10, 5, 5]),
            (0.2, [60, 0, 20]),
            (0.5, [180, 30, 60]),
            (0.8, [230, 160, 50]),
            (1.0, [255, 255, 220]),
        ]
    };
    let t = t.clamp(0.0, 1.0);
    for pair in stops.windows(2) {
        let (t0, a) = pair[0];
        let (t1, b) = pair[1];
        if t <= t1 {
            let s = (t - t0) / (t1 - t0);
            let mix = |i: usize| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * s) as u8;
            return Color32::from_rgb(mix(0), mix(1), mix(2));
        }
    }
    Color32::from_rgb(255, 255, 220)
}

#[cfg(test)]
#[path = "../tests/unit/heatmap_ring_tests.rs"]
mod tests;
