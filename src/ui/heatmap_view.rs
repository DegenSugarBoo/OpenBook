//! The heatmap pane: liquidity over time, trades, best bid/ask and the live book.
//!
//! Motion model, the reason this exists:
//! * The view has a *target* (where input puts it) and a *shown* state that eases
//!   toward it with frame-rate-independent exponential smoothing. Zoom is anchored
//!   at the cursor through the whole animation (center and range ease by the same
//!   factor, which keeps the anchor fixed).
//! * Time runs on an estimate of exchange "now", so the heatmap, trades and lines
//!   all scroll continuously at display refresh rate instead of stepping with each
//!   250 ms depth column.
//! * When you scroll back in time the view is pinned to absolute time: the data
//!   stops moving while new data keeps arriving to the right.
//! * The heatmap itself is drawn by [`HeatRing`]: no per-frame image rebuilds.

use super::{format_price, StateSnapshot};
use crate::heatmap_ring::{HeatRing, RING_COLS, RING_ROWS};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke};
use std::time::Instant;

/// Zoom / pan easing time constant (seconds).
const TAU_VIEW: f64 = 0.075;
/// Price-follow easing time constant (seconds).
const TAU_FOLLOW: f64 = 0.35;
/// Live book profile easing time constant (seconds).
const TAU_PROFILE: f32 = 0.09;
const MIN_WINDOW_MS: f64 = 2_000.0;
const MAX_WINDOW_MS: f64 = 180_000.0;
const DEFAULT_WINDOW_MS: f64 = 90_000.0;
/// Default visible price span, in basis points of mid.
const DEFAULT_RANGE_BPS: f64 = 24.0;
const AXIS_DRAG_ZOOM_GAIN: f32 = 1.5;
const Y_AXIS_W: f32 = 74.0;
const X_AXIS_H: f32 = 18.0;
const PROFILE_ROW_PX: f32 = 3.0;
const BUBBLE_REF_RADIUS: f32 = 6.5;
const BUBBLE_MAX_RADIUS: f32 = 26.0;
const BUBBLE_POP_MS: f64 = 160.0;
const MAX_BUBBLES: usize = 5_000;
/// Bubble fill opacity (small and big bubbles); outlines stay near-opaque.
const BUBBLE_FILL: f32 = 0.30;
const BUBBLE_FILL_BIG: f32 = 0.25;

const BUY: Color32 = Color32::from_rgb(64, 224, 128);
const SELL: Color32 = Color32::from_rgb(255, 82, 96);
const BID_LINE: Color32 = Color32::from_rgb(52, 211, 153);
const ASK_LINE: Color32 = Color32::from_rgb(251, 113, 133);
const ACCENT: Color32 = Color32::from_rgb(255, 196, 60);
const AXIS_TEXT: Color32 = Color32::from_rgb(140, 148, 160);
const PANEL: Color32 = Color32::from_rgb(9, 12, 16);

#[derive(Clone, Copy, Debug, PartialEq)]
struct View {
    center: f64,
    range: f64,
    /// How far the right edge sits behind "now", in ms. 0 = live.
    offset_ms: f64,
    window_ms: f64,
}

pub(super) struct HeatmapView {
    ring: HeatRing,
    shown: View,
    target: View,
    initialized: bool,
    follow_price: bool,
    clock_offset_ms: Option<f64>,
    last_newest_ts: u64,
    last_now: f64,
    last_frame: Option<Instant>,
    min_qty: f64,
    min_qty_input: String,
    contrast: f32,
    show_bubbles: bool,
    show_profile: bool,
    show_bbo: bool,
    show_impact: bool,
    profile: Vec<(f32, f32)>,
    profile_target: Vec<(f32, f32)>,
    profile_max: f32,
    scratch_notional: Vec<f64>,
    sprites: Option<egui::TextureHandle>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct HeatmapFrame {
    /// The view is moving (live scroll or an animation in flight): repaint next frame.
    pub animating: bool,
}

impl HeatmapView {
    pub fn new() -> Self {
        let max_side = RING_ROWS;
        let view = View {
            center: 0.0,
            range: 0.0,
            offset_ms: 0.0,
            window_ms: DEFAULT_WINDOW_MS,
        };
        Self {
            ring: HeatRing::new(RING_COLS, max_side),
            shown: view,
            target: view,
            initialized: false,
            follow_price: true,
            clock_offset_ms: None,
            last_newest_ts: 0,
            last_now: 0.0,
            last_frame: None,
            min_qty: 0.0,
            min_qty_input: "0".into(),
            contrast: 1.0,
            show_bubbles: true,
            show_profile: true,
            show_bbo: true,
            show_impact: true,
            profile: Vec::new(),
            profile_target: Vec::new(),
            profile_max: 0.0,
            scratch_notional: Vec::new(),
            sprites: None,
        }
    }

    /// Forget everything tied to the current symbol.
    pub fn reset(&mut self) {
        let keep = (self.min_qty, self.min_qty_input.clone(), self.contrast);
        let (bubbles, profile, bbo) = (self.show_bubbles, self.show_profile, self.show_bbo);
        *self = Self::new();
        (self.min_qty, self.min_qty_input, self.contrast) = keep;
        (self.show_bubbles, self.show_profile, self.show_bbo) = (bubbles, profile, bbo);
    }

    pub fn is_live(&self) -> bool {
        self.target.offset_ms <= 0.0
    }
    /// Smooth estimate of exchange time. Offset tracks the freshest arrivals
    /// (fast to catch up, slow to drift back), and the result never runs backwards.
    fn exchange_now(&mut self, state: &StateSnapshot) -> f64 {
        let local = unix_ms();
        let newest_col = state.depth_slices.last().map_or(0, |s| s.timestamp_ms);
        let newest_trade = state.trades.last().map_or(0, |t| t.0);
        let newest = newest_col.max(newest_trade);
        if newest != self.last_newest_ts && newest > 0 {
            self.last_newest_ts = newest;
            let sample = local - newest as f64;
            self.clock_offset_ms = Some(match self.clock_offset_ms {
                None => sample,
                Some(o) if sample < o => o + (sample - o) * 0.5,
                Some(o) => o + (sample - o) * 0.02,
            });
        }
        let now = local - self.clock_offset_ms.unwrap_or(0.0);
        let now = now.max(self.last_now).max(newest_col as f64);
        self.last_now = now;
        now
    }

    fn default_range(state: &StateSnapshot) -> f64 {
        let tick = state.tick_size.max(1e-12);
        (state.mid_price * DEFAULT_RANGE_BPS / 1e4).max(tick * 40.0)
    }

    fn min_range(state: &StateSnapshot) -> f64 {
        state.tick_size.max(1e-12) * 8.0
    }

    fn max_range(state: &StateSnapshot) -> f64 {
        (state.mid_price * 0.25).max(state.tick_size * 100.0)
    }

    fn go_live(&mut self, state: &StateSnapshot) {
        self.follow_price = true;
        self.target.offset_ms = 0.0;
        self.target.center = state.mid_price;
        self.target.range = Self::default_range(state);
        self.target.window_ms = DEFAULT_WINDOW_MS;
    }

    fn zoom_price(&mut self, delta: f32, anchor_frac: Option<f32>, state: &StateSnapshot) {
        let factor = wheel_zoom_factor(delta);
        let new_range =
            (self.target.range * factor).clamp(Self::min_range(state), Self::max_range(state));
        match anchor_frac {
            // While following, zoom around the followed price so the two don't fight.
            Some(f) if !self.follow_price => {
                let f = f as f64;
                let anchor = self.shown.center + self.shown.range * (0.5 - f);
                // Re-base the target on the shown view so the anchor holds mid-animation.
                self.target.center = anchor - new_range * (0.5 - f);
            }
            _ => {}
        }
        self.target.range = new_range;
    }

    fn zoom_time(&mut self, delta: f32, anchor_frac: Option<f32>, span_ms: f64) {
        let factor = wheel_zoom_factor(delta);
        let max_window = span_ms.clamp(MIN_WINDOW_MS, MAX_WINDOW_MS);
        let new_window = (self.target.window_ms * factor).clamp(MIN_WINDOW_MS, max_window);
        if let (Some(f), false) = (anchor_frac, self.is_live()) {
            let right = 1.0 - f as f64;
            // Time under the cursor, as an offset from now.
            let anchor = self.shown.offset_ms + right * self.shown.window_ms;
            self.target.offset_ms = (anchor - right * new_window).max(1.0);
        }
        self.target.window_ms = new_window;
    }

    fn ease(&mut self, dt: f64, state: &StateSnapshot) -> bool {
        if self.follow_price && state.mid_price > 0.0 {
            self.target.center = state.mid_price;
        }
        // Pinned to absolute time: both offsets age with the clock.
        if !self.is_live() {
            self.target.offset_ms += dt * 1e3;
            self.shown.offset_ms += dt * 1e3;
        }
        let k = 1.0 - (-dt / TAU_VIEW).exp();
        let kc = if self.follow_price {
            1.0 - (-dt / TAU_FOLLOW).exp()
        } else {
            k
        };
        let before = self.shown;
        self.shown.center += (self.target.center - self.shown.center) * kc;
        self.shown.range += (self.target.range - self.shown.range) * k;
        self.shown.offset_ms += (self.target.offset_ms - self.shown.offset_ms) * k;
        self.shown.window_ms += (self.target.window_ms - self.shown.window_ms) * k;
        // Settle exactly once the remaining motion is invisible.
        let tick = state.tick_size.max(1e-12);
        if (self.target.center - self.shown.center).abs() < tick * 0.02 {
            self.shown.center = self.target.center;
        }
        if (self.target.range - self.shown.range).abs() < tick * 0.02 {
            self.shown.range = self.target.range;
        }
        if (self.target.offset_ms - self.shown.offset_ms).abs() < 0.5 {
            self.shown.offset_ms = self.target.offset_ms;
        }
        if (self.target.window_ms - self.shown.window_ms).abs() < 0.5 {
            self.shown.window_ms = self.target.window_ms;
        }
        before != self.shown
    }

    pub fn show(&mut self, ui: &mut egui::Ui, state: &StateSnapshot) -> HeatmapFrame {
        let frame_now = Instant::now();
        let dt = self
            .last_frame
            .map_or(0.016, |t| frame_now.duration_since(t).as_secs_f64())
            .clamp(0.0, 0.1);
        self.last_frame = Some(frame_now);

        self.toolbar(ui);
        ui.add_space(2.0);

        if state.depth_slices.is_empty() || state.mid_price <= 0.0 {
            ui.centered_and_justified(|ui| {
                ui.label(
                    egui::RichText::new("Collecting depth data for heatmap…")
                        .color(Color32::GRAY)
                        .italics(),
                );
            });
            return HeatmapFrame { animating: false };
        }

        if !self.initialized {
            self.initialized = true;
            self.target.center = state.mid_price;
            self.target.range = Self::default_range(state);
            self.shown = self.target;
        }

        let now = self.exchange_now(state);
        let oldest = state
            .depth_slices
            .first()
            .map_or(now, |s| s.timestamp_ms as f64);
        let span_ms = (now - oldest).max(MIN_WINDOW_MS);
        let moved = self.ease(dt, state);

        // Keep some data in view when pinned far back.
        let max_offset = (span_ms - MIN_WINDOW_MS * 0.5).max(0.0);
        if self.target.offset_ms > max_offset {
            self.target.offset_ms = max_offset;
        }
        let window = self.shown.window_ms.min(span_ms).max(MIN_WINDOW_MS);
        let t1 = now - self.shown.offset_ms;
        let t0 = t1 - window;
        // Other time charts (the sweeps chart) follow this window.
        publish_time_axis(ui.ctx(), state, t0, t1);
        let pmax = self.shown.center + self.shown.range * 0.5;
        let pmin = self.shown.center - self.shown.range * 0.5;

        // Layout.
        let avail = ui.available_size();
        let (outer, _) = ui.allocate_exact_size(avail, Sense::hover());
        let plot = Rect::from_min_max(
            outer.min,
            pos2(outer.right() - Y_AXIS_W, outer.bottom() - X_AXIS_H),
        );
        if plot.width() < 40.0 || plot.height() < 40.0 {
            return HeatmapFrame { animating: false };
        }
        let strip_w = if self.show_profile {
            (plot.width() * 0.14).clamp(36.0, 120.0)
        } else {
            0.0
        };
        let data = Rect::from_min_max(plot.min, pos2(plot.right() - strip_w, plot.bottom()));
        let strip = Rect::from_min_max(pos2(data.right(), plot.top()), plot.max);
        let y_axis = Rect::from_min_max(
            pos2(plot.right(), plot.top()),
            pos2(outer.right(), plot.bottom()),
        );
        let x_axis = Rect::from_min_max(
            pos2(plot.left(), plot.bottom()),
            pos2(data.right(), outer.bottom()),
        );

        let painter = ui.painter_at(outer);
        let map = Mapping {
            data,
            t0,
            t1,
            pmin,
            pmax,
        };

        // Heatmap body.
        self.ring.set_gamma(self.contrast);
        self.ring.set_visible_time(t0, t1);
        self.ring
            .set_view_height(data.height() * ui.ctx().pixels_per_point());
        self.ring.sync(
            &state.depth_slices,
            pmin,
            pmax,
            state.tick_size,
            self.min_qty,
        );
        self.ring.upload(ui.ctx());
        let data_painter = painter.with_clip_rect(data);
        self.ring
            .paint(&data_painter, data, t0, t1, now, pmin, pmax);

        let price_step = nice_price_step(
            self.shown.range / (plot.height() as f64 / 56.0).max(1.0),
            state.tick_size,
        );
        let time_step = nice_time_step(window / (data.width() as f64 / 110.0).max(1.0));
        draw_grid(&data_painter, &map, price_step, time_step);

        if self.show_bbo {
            draw_bbo(&data_painter, &map, state, now);
        }
        if self.show_bubbles {
            self.draw_bubbles(&data_painter, &map, state, now);
            draw_liquidations(&data_painter, &map, state);
        }
        self.draw_legend(&data_painter, data);

        // Live book profile strip.
        painter.rect_filled(strip, 0.0, PANEL);
        let profile_moving = if self.show_profile {
            self.draw_profile(
                &painter.with_clip_rect(strip),
                strip,
                &map,
                state,
                dt as f32,
            )
        } else {
            false
        };
        painter.line_segment(
            [data.right_top(), data.right_bottom()],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 28)),
        );

        // Last trade price line across the strip + badge.
        let last_price = state.trades.last().map(|t| t.1);
        if let Some(p) = last_price {
            let y = map.y(p);
            if (plot.top()..=plot.bottom()).contains(&y) {
                dashed_hline(
                    &painter,
                    data.left(),
                    plot.right(),
                    y,
                    Color32::from_rgba_unmultiplied(255, 196, 60, 90),
                );
            }
        }

        // Interaction.
        let plot_id = ui.make_persistent_id("heatmap_plot");
        let resp = ui.interact(plot, plot_id, Sense::click_and_drag());
        let y_resp = ui
            .interact(y_axis, plot_id.with("y"), Sense::drag())
            .on_hover_cursor(egui::CursorIcon::ResizeVertical);
        let x_resp = ui
            .interact(x_axis, plot_id.with("x"), Sense::drag())
            .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
        let (scroll, modifier, pointer, space) = ui.input(|i| {
            (
                i.smooth_scroll_delta,
                i.modifiers.command || i.modifiers.shift,
                i.pointer.hover_pos(),
                i.key_pressed(egui::Key::Space),
            )
        });
        let wheel = if scroll.y != 0.0 { scroll.y } else { scroll.x };
        let frac_y = |p: Pos2| ((p.y - plot.top()) / plot.height()).clamp(0.0, 1.0);
        let frac_x = |p: Pos2| ((p.x - data.left()) / data.width()).clamp(0.0, 1.0);

        if wheel != 0.0 {
            if ui.rect_contains_pointer(plot) {
                if modifier {
                    self.zoom_price(wheel, pointer.map(frac_y), state);
                } else {
                    self.zoom_time(wheel, pointer.map(frac_x), span_ms);
                }
            } else if ui.rect_contains_pointer(y_axis) {
                self.zoom_price(wheel, pointer.map(frac_y), state);
            } else if ui.rect_contains_pointer(x_axis) {
                self.zoom_time(wheel, pointer.map(frac_x), span_ms);
            }
        }
        if y_resp.dragged() {
            let dy = y_resp.drag_delta().y;
            if dy != 0.0 {
                self.zoom_price(-dy * AXIS_DRAG_ZOOM_GAIN, None, state);
            }
        }
        if x_resp.dragged() {
            let dx = x_resp.drag_delta().x;
            if dx != 0.0 {
                self.zoom_time(dx * AXIS_DRAG_ZOOM_GAIN, None, span_ms);
            }
        }
        if resp.dragged() {
            let d = resp.drag_delta();
            // Drag moves the view directly (no easing lag under the hand).
            if d.y != 0.0 {
                let dp = d.y as f64 * self.shown.range / plot.height() as f64;
                self.follow_price = false;
                self.target.center += dp;
                self.shown.center += dp;
            }
            if d.x != 0.0 {
                let dt_ms = d.x as f64 * window / data.width() as f64;
                let offset = (self.target.offset_ms + dt_ms).clamp(0.0, max_offset);
                // Dragging back to the right edge snaps to live.
                let offset = if offset < window * 0.01 { 0.0 } else { offset };
                self.shown.offset_ms += offset - self.target.offset_ms;
                self.target.offset_ms = offset;
            }
        }
        if resp.double_clicked() {
            self.go_live(state);
        }
        // Keyboard shortcuts while the pointer is over the heatmap and no text
        // field has focus.
        let typing = ui.ctx().memory(|m| m.focused().is_some());
        if !typing && ui.rect_contains_pointer(outer) {
            let keys = ui.input(|i| {
                use egui::Key;
                [
                    Key::L,
                    Key::T,
                    Key::B,
                    Key::I,
                    Key::K,
                    Key::Equals,
                    Key::Minus,
                    Key::OpenBracket,
                    Key::CloseBracket,
                ]
                .map(|k| i.key_pressed(k))
            });
            let [live, trades, bbo, impact, book, zoom_in, zoom_out, softer, harder] = keys;
            if live {
                self.go_live(state);
            }
            self.show_bubbles ^= trades;
            self.show_bbo ^= bbo;
            self.show_impact ^= impact;
            self.show_profile ^= book;
            if zoom_in || zoom_out {
                self.zoom_time(if zoom_in { 56.0 } else { -56.0 }, None, span_ms);
                // ~1.25x per press
            }
            if softer || harder {
                let c = (self.contrast.log2() + if harder { 0.25 } else { -0.25 }).clamp(-1.5, 1.5);
                self.contrast = 2f32.powf(c);
            }
        }
        if space && (resp.hovered() || ui.rect_contains_pointer(plot)) {
            if self.is_live() {
                self.target.offset_ms = 1.0;
                self.shown.offset_ms = 1.0;
            } else {
                self.target.offset_ms = 0.0;
            }
        }

        // Axes.
        painter.rect_filled(y_axis, 0.0, PANEL);
        painter.rect_filled(x_axis, 0.0, PANEL);
        draw_price_axis(&painter, y_axis, &map, price_step, state.price_decimals);
        draw_time_axis(&painter, x_axis, &map, time_step);
        if self.show_impact {
            draw_impact(&painter, y_axis, &map, state);
        }
        if let Some(p) = last_price {
            let y = map.y(p);
            if (plot.top()..=plot.bottom()).contains(&y) {
                badge(
                    &painter,
                    pos2(y_axis.left() + 2.0, y),
                    &format_price(p, state.price_decimals),
                    ACCENT,
                    Color32::BLACK,
                );
            }
        }

        // Crosshair + readout.
        if let Some(p) = pointer.filter(|p| plot.contains(*p)) {
            self.draw_crosshair(&painter, p, &map, plot, y_axis, x_axis, strip, state);
        }

        // Status chips.
        self.draw_status(ui, &painter, data, state);

        let animating = moved || profile_moving || self.is_live() || resp.dragged();
        HeatmapFrame { animating }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(egui::RichText::new("Min size").color(AXIS_TEXT));
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.min_qty_input)
                    .desired_width(56.0)
                    .font(egui::TextStyle::Monospace),
            );
            if r.changed() {
                if let Ok(v) = self.min_qty_input.trim().parse::<f64>() {
                    self.min_qty = v.max(0.0);
                }
            }
            ui.separator();
            ui.label(egui::RichText::new("Contrast").color(AXIS_TEXT));
            // Slider right = more contrast (gamma > 1 keeps only big levels bright).
            let mut c = self.contrast.log2();
            if ui
                .add(egui::Slider::new(&mut c, -1.5..=1.5).show_value(false))
                .on_hover_text("Left: reveal thin liquidity · Right: only the big walls")
                .changed()
            {
                self.contrast = 2f32.powf(c);
            }
            ui.separator();
            ui.toggle_value(&mut self.show_bubbles, "Trades");
            ui.toggle_value(&mut self.show_bbo, "BBO");
            ui.toggle_value(&mut self.show_impact, "Impact")
                .on_hover_text(
                "Mark on the price axis where a market order of the Market Impact size would fill",
            );
            ui.toggle_value(&mut self.show_profile, "Book");
            ui.label("ⓘ").on_hover_text(
                "Wheel: time zoom · ⌘/⇧+Wheel or wheel on price axis: price zoom\n\
                 Drag: pan · Drag axes: stretch · Double-click: back to live\n\
                 Space: pause / resume · L: live · = / −: time zoom · [ / ]: contrast\n\
                 T: trades · B: BBO · I: impact · K: book profile",
            );
        });
    }

    /// Compact vertical color scale in the top-left corner of the plot (the
    /// oldest data, away from the price axis and the live edge). Labels use the
    /// quantity units of the book: the full-brightness ceiling and the knee of
    /// the log curve (median level).
    fn draw_legend(&self, painter: &egui::Painter, data: Rect) {
        let (reference, ceiling) = self.ring.scale();
        if ceiling <= 0.0 || data.height() < 120.0 || data.width() < 160.0 {
            return;
        }
        let h = (data.height() * 0.3).clamp(64.0, 140.0);
        let bar = Rect::from_min_size(data.left_top() + vec2(8.0, 8.0), vec2(8.0, h));
        let font = FontId::monospace(9.0);
        let text = Color32::from_rgb(190, 198, 210);
        let top = format!("{}+", compact_qty(ceiling as f64));
        let knee = compact_qty(reference as f64);
        let label_w = 7.0 * top.len().max(knee.len()) as f32;
        let back = Rect::from_min_max(
            bar.left_top() - vec2(3.0, 3.0),
            pos2(bar.right() + 6.0 + label_w, bar.bottom() + 3.0),
        );
        painter.rect_filled(back, 3.0, Color32::from_rgba_unmultiplied(9, 12, 16, 170));
        const STEPS: usize = 24;
        let mut mesh = egui::Mesh::default();
        for i in 0..=STEPS {
            let t = i as f32 / STEPS as f32;
            let y = bar.bottom() - t * h;
            let c = self.ring.ramp_color(t);
            mesh.colored_vertex(pos2(bar.left(), y), c);
            mesh.colored_vertex(pos2(bar.right(), y), c);
            if i > 0 {
                let k = (2 * i) as u32;
                mesh.add_triangle(k - 2, k - 1, k);
                mesh.add_triangle(k - 1, k + 1, k);
            }
        }
        painter.add(egui::Shape::mesh(mesh));
        let tx = bar.right() + 4.0;
        painter.text(
            pos2(tx, bar.top()),
            Align2::LEFT_TOP,
            top,
            font.clone(),
            text,
        );
        let t_knee = self.ring.intensity(reference);
        if (0.1..0.85).contains(&t_knee) {
            let y = bar.bottom() - t_knee * h;
            painter.line_segment(
                [pos2(bar.left() - 2.0, y), pos2(bar.right() + 2.0, y)],
                Stroke::new(1.0_f32, Color32::from_rgb(9, 12, 16)),
            );
            painter.text(pos2(tx, y), Align2::LEFT_CENTER, knee, font, text);
        }
    }

    fn draw_bubbles(
        &mut self,
        painter: &egui::Painter,
        map: &Mapping,
        state: &StateSnapshot,
        now: f64,
    ) {
        let trades = state.trades.as_ref();
        let start = trades.partition_point(|t| (t.0 as f64) < map.t0 - 500.0);
        let visible = &trades[start..];
        if visible.is_empty() {
            return;
        }
        // Reference size: 90th percentile notional of what's on screen, so one whale
        // doesn't shrink everything else (area ∝ notional).
        self.scratch_notional.clear();
        self.scratch_notional.extend(
            visible
                .iter()
                .filter(|t| t.1 >= map.pmin && t.1 <= map.pmax)
                .map(|t| t.1 * t.2),
        );
        if self.scratch_notional.is_empty() {
            return;
        }
        let k = (self.scratch_notional.len() - 1) * 9 / 10;
        let reference = *self
            .scratch_notional
            .select_nth_unstable_by(k, f64::total_cmp)
            .1;
        let reference = reference.max(1.0);

        // Bubbles are sprites: one textured quad for the disc and one for the
        // outline, cut from a small pre-rendered atlas. Tessellating real circles
        // cost hundreds of vertices per bubble every frame.
        let tex = self
            .sprites
            .get_or_insert_with(|| {
                painter.ctx().load_texture(
                    "bubble_sprites",
                    sprite_atlas(),
                    egui::TextureOptions::LINEAR
                        .with_mipmap_mode(Some(egui::TextureFilter::Linear)),
                )
            })
            .id();
        let mut mesh = egui::Mesh::with_texture(tex);
        let mut labels: Vec<(Pos2, f64, f32)> = Vec::new();

        // Merge consecutive same-side prints that land on the same spot.
        let mut drawn = 0;
        let mut acc: Option<(Pos2, f64, bool, f64)> = None; // pos, notional, is_buy, newest ts
        let mut flush = |acc: Option<(Pos2, f64, bool, f64)>, drawn: &mut usize| {
            let Some((pos, notional, is_buy, ts)) = acc else {
                return;
            };
            if *drawn >= MAX_BUBBLES {
                return;
            }
            *drawn += 1;
            let mut r = (BUBBLE_REF_RADIUS * ((notional / reference).sqrt() as f32))
                .clamp(1.6, BUBBLE_MAX_RADIUS);
            let age = now - ts;
            if age < BUBBLE_POP_MS {
                let s = (age.max(0.0) / BUBBLE_POP_MS) as f32;
                r *= 0.35 + 0.65 * ease_out_back(s);
            }
            let base = if is_buy { BUY } else { SELL };
            // Light fill, strong outline: the liquidity underneath stays readable.
            let fill = base.gamma_multiply(if r > 10.0 {
                BUBBLE_FILL_BIG
            } else {
                BUBBLE_FILL
            });
            let rect = Rect::from_center_size(pos, vec2(2.0 * r, 2.0 * r));
            mesh.add_rect_with_uv(rect, sprite_uv(SPRITE_DISC), fill);
            if r > 3.5 {
                mesh.add_rect_with_uv(rect, sprite_uv(ring_cell(r)), base.gamma_multiply(0.9));
            }
            if r >= 14.0 {
                labels.push((pos, notional, r));
            }
        };
        for &(ts, price, qty, is_buy) in visible {
            if price < map.pmin || price > map.pmax {
                continue;
            }
            let pos = pos2(map.x(ts as f64), map.y(price));
            let notional = price * qty;
            match acc.as_mut() {
                Some((p, n, b, t))
                    if *b == is_buy && (p.x - pos.x).abs() < 2.0 && (p.y - pos.y).abs() < 1.5 =>
                {
                    *n += notional;
                    *t = ts as f64;
                }
                _ => {
                    flush(acc.take(), &mut drawn);
                    acc = Some((pos, notional, is_buy, ts as f64));
                }
            }
        }
        flush(acc, &mut drawn);
        painter.add(egui::Shape::mesh(mesh));
        // Biggest first; a label that would overlap one already placed is
        // skipped, so clustered prints stay readable.
        labels.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut placed: Vec<Rect> = Vec::with_capacity(labels.len());
        for (pos, notional, r) in labels {
            let galley = painter.layout_no_wrap(
                compact_notional(notional),
                FontId::monospace(9.0),
                Color32::from_rgb(240, 244, 248),
            );
            if galley.size().x >= r * 1.9 {
                continue;
            }
            let rect = Rect::from_center_size(pos, galley.size()).expand(1.0);
            if placed.iter().any(|p| p.intersects(rect)) {
                continue;
            }
            placed.push(rect);
            painter.galley(rect.min + vec2(1.0, 1.0), galley, Color32::WHITE);
        }
    }

    /// Current book as horizontal bars beside the live edge. Bars ease toward the
    /// latest book so updates read as motion, not flicker.
    fn draw_profile(
        &mut self,
        painter: &egui::Painter,
        strip: Rect,
        map: &Mapping,
        state: &StateSnapshot,
        dt: f32,
    ) -> bool {
        let rows = ((strip.height() / PROFILE_ROW_PX).floor() as usize).max(1);
        if self.profile.len() != rows {
            self.profile = vec![(0.0, 0.0); rows];
            self.profile_target = vec![(0.0, 0.0); rows];
        }
        self.profile_target.fill((0.0, 0.0));
        let span = map.pmax - map.pmin;
        let row_of = |p: f64| -> Option<usize> {
            if p < map.pmin || p > map.pmax {
                return None;
            }
            Some((((map.pmax - p) / span) * rows as f64).min(rows as f64 - 1.0) as usize)
        };
        for &(p, q) in state.bids.iter() {
            if p < map.pmin {
                break;
            }
            if let Some(r) = row_of(p) {
                self.profile_target[r].0 += q as f32;
            }
        }
        for &(p, q) in state.asks.iter() {
            if p > map.pmax {
                break;
            }
            if let Some(r) = row_of(p) {
                self.profile_target[r].1 += q as f32;
            }
        }
        // Each venue's size per row on a combined market.
        let n_src = state.sources.len();
        let mut shares = vec![0.0_f32; if n_src > 0 { rows * n_src } else { 0 }];
        for (j, src) in state.sources.iter().enumerate() {
            for &(p, q) in src.bids.iter().take_while(|l| l.0 >= map.pmin) {
                if let Some(r) = row_of(p) {
                    shares[r * n_src + j] += q as f32;
                }
            }
            for &(p, q) in src.asks.iter().take_while(|l| l.0 <= map.pmax) {
                if let Some(r) = row_of(p) {
                    shares[r * n_src + j] += q as f32;
                }
            }
        }
        let k = 1.0 - (-dt / TAU_PROFILE).exp();
        let mut moving = false;
        let mut max_now = 0.0_f32;
        for (cur, tgt) in self.profile.iter_mut().zip(&self.profile_target) {
            let nb = cur.0 + (tgt.0 - cur.0) * k;
            let na = cur.1 + (tgt.1 - cur.1) * k;
            moving |= (nb - cur.0).abs() > 1e-4 * (1.0 + tgt.0)
                || (na - cur.1).abs() > 1e-4 * (1.0 + tgt.1);
            *cur = (nb, na);
            max_now = max_now.max(tgt.0.max(tgt.1));
        }
        self.profile_max += (max_now - self.profile_max) * k;
        let max = self.profile_max.max(1e-9);
        let w = strip.width() - 4.0;
        let row_h = strip.height() / rows as f32;
        // Every bar goes into one untextured mesh: hundreds of rows as one
        // shape, with no per-rect anti-aliasing feather to tessellate.
        let mut mesh = egui::Mesh::default();
        for (i, &(b, a)) in self.profile.iter().enumerate() {
            let q = b.max(a);
            if q <= max * 0.004 {
                continue;
            }
            let len = (q / max).sqrt().min(1.0) * w;
            let y0 = strip.top() + i as f32 * row_h;
            if n_src > 0 {
                let row = &shares[i * n_src..(i + 1) * n_src];
                let sum: f32 = row.iter().sum();
                if sum > 0.0 {
                    let mut x = strip.left() + 1.0;
                    for (src, &sq) in state.sources.iter().zip(row) {
                        let seg = sq / sum * len;
                        if seg > 0.0 {
                            mesh.add_colored_rect(
                                Rect::from_min_max(pos2(x, y0), pos2(x + seg, y0 + row_h - 0.6)),
                                super::venue_badge::venue_colour(src.id.venue).gamma_multiply(0.8),
                            );
                        }
                        x += seg;
                    }
                    continue;
                }
            }
            let t = self.ring.intensity(q).max(0.35);
            let color = self.ring.ramp_color(t);
            mesh.add_colored_rect(
                Rect::from_min_max(
                    pos2(strip.left() + 1.0, y0),
                    pos2(strip.left() + 1.0 + len, y0 + row_h - 0.6),
                ),
                color,
            );
        }
        if !mesh.is_empty() {
            painter.add(egui::Shape::mesh(mesh));
        }
        moving
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_crosshair(
        &self,
        painter: &egui::Painter,
        p: Pos2,
        map: &Mapping,
        plot: Rect,
        y_axis: Rect,
        x_axis: Rect,
        strip: Rect,
        state: &StateSnapshot,
    ) {
        let line = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(220, 230, 240, 70));
        painter.line_segment([pos2(plot.left(), p.y), pos2(plot.right(), p.y)], line);
        let price = map.price(p.y);
        badge(
            painter,
            pos2(y_axis.left() + 2.0, p.y),
            &format_price(price, state.price_decimals),
            Color32::from_rgb(60, 68, 82),
            Color32::WHITE,
        );
        let mut lines: Vec<String> = Vec::with_capacity(4);
        if map.data.contains(p) {
            painter.line_segment([pos2(p.x, plot.top()), pos2(p.x, plot.bottom())], line);
            let t = map.time(p.x);
            let label = format_time(t, 0.0);
            let galley = painter.layout_no_wrap(label, FontId::monospace(10.0), Color32::WHITE);
            let w = galley.size().x + 8.0;
            let r = Rect::from_center_size(
                pos2(
                    p.x.clamp(x_axis.left() + w / 2.0, x_axis.right() - w / 2.0),
                    x_axis.center().y,
                ),
                vec2(w, X_AXIS_H - 2.0),
            );
            painter.rect_filled(r, 3.0, Color32::from_rgb(60, 68, 82));
            painter.galley(
                r.min + vec2(4.0, (r.height() - galley.size().y) / 2.0),
                galley,
                Color32::WHITE,
            );
            if let Some((bucket_price, qty, is_bid)) = self.ring.sample(t, price) {
                lines.push(format!(
                    "{} {}",
                    if is_bid { "Bid" } else { "Ask" },
                    format_price(bucket_price, state.price_decimals)
                ));
                lines.push(format!("Size  {}", compact_qty(qty)));
                lines.push(format!("Value {}", compact_notional(qty * bucket_price)));
            }
            lines.push(format_time(t, 1.0));
        } else if strip.contains(p) {
            let (lo, hi) = (
                price - self.shown.range / 400.0,
                price + self.shown.range / 400.0,
            );
            let bid: f64 = state
                .bids
                .iter()
                .take_while(|l| l.0 >= lo)
                .filter(|l| l.0 <= hi)
                .map(|l| l.1)
                .sum();
            let ask: f64 = state
                .asks
                .iter()
                .take_while(|l| l.0 <= hi)
                .filter(|l| l.0 >= lo)
                .map(|l| l.1)
                .sum();
            lines.push("Live book".into());
            if bid > 0.0 {
                lines.push(format!(
                    "Bid {}  {}",
                    compact_qty(bid),
                    compact_notional(bid * price)
                ));
            }
            if ask > 0.0 {
                lines.push(format!(
                    "Ask {}  {}",
                    compact_qty(ask),
                    compact_notional(ask * price)
                ));
            }
        }
        if lines.is_empty() {
            return;
        }
        let text = lines.join("\n");
        let galley = painter.layout_no_wrap(
            text,
            FontId::monospace(10.5),
            Color32::from_rgb(225, 230, 236),
        );
        let size = galley.size() + vec2(12.0, 10.0);
        let mut origin = p + vec2(14.0, 14.0);
        if origin.x + size.x > plot.right() {
            origin.x = p.x - 14.0 - size.x;
        }
        if origin.y + size.y > plot.bottom() {
            origin.y = p.y - 14.0 - size.y;
        }
        let r = Rect::from_min_size(origin, size);
        painter.rect_filled(r, 5.0, Color32::from_rgba_unmultiplied(14, 18, 24, 235));
        painter.rect_stroke(
            r,
            5.0,
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 30)),
            egui::StrokeKind::Inside,
        );
        painter.galley(r.min + vec2(6.0, 5.0), galley, Color32::WHITE);
    }

    fn draw_status(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        data: Rect,
        state: &StateSnapshot,
    ) {
        let mut x = data.right() - 8.0;
        let y = data.top() + 8.0;
        let chip = |ui: &mut egui::Ui, x: &mut f32, text: &str, fg: Color32, id: &str| -> bool {
            let galley = painter.layout_no_wrap(text.to_string(), FontId::proportional(11.0), fg);
            let size = galley.size() + vec2(14.0, 6.0);
            let r = Rect::from_min_size(pos2(*x - size.x, y), size);
            *x -= size.x + 6.0;
            let resp = ui.interact(r, ui.make_persistent_id(id), Sense::click());
            let bg = if resp.hovered() { 210 } else { 175 };
            painter.rect_filled(r, 9.0, Color32::from_rgba_unmultiplied(16, 20, 28, bg));
            painter.rect_stroke(
                r,
                9.0,
                Stroke::new(1.0_f32, fg.gamma_multiply(0.45)),
                egui::StrokeKind::Inside,
            );
            painter.galley(r.min + vec2(7.0, 3.0), galley, fg);
            resp.clicked()
        };
        if self.is_live() {
            let pulse = ((unix_ms() / 1000.0 * std::f64::consts::PI).sin() * 0.25 + 0.75) as f32;
            chip(
                ui,
                &mut x,
                "● LIVE",
                Color32::from_rgb(74, 222, 128).gamma_multiply(pulse.max(0.6)),
                "chip_live",
            );
        } else {
            let behind = self.target.offset_ms / 1000.0;
            if chip(
                ui,
                &mut x,
                &format!("⏸ −{behind:.1}s · Go live"),
                ACCENT,
                "chip_paused",
            ) {
                self.target.offset_ms = 0.0;
            }
        }
        // A min size hides thinner levels: say so, with a one-click clear.
        if self.min_qty > 0.0
            && chip(
                ui,
                &mut x,
                &format!("Filter ≥ {} · Clear", self.min_qty_input.trim()),
                Color32::from_rgb(251, 191, 36),
                "chip_filter",
            )
        {
            self.min_qty = 0.0;
            self.min_qty_input = "0".into();
        }
        if !self.follow_price && chip(ui, &mut x, "⌖ Re-center", ACCENT, "chip_center") {
            self.follow_price = true;
            self.target.center = state.mid_price;
        }
    }
}

/// The heatmap's visible time window for a market, shared with other charts.
#[derive(Clone)]
pub struct TimeAxis {
    pub market: String,
    pub t0: f64,
    pub t1: f64,
}

fn axis_id() -> egui::Id {
    egui::Id::unique("heatmap_time_axis")
}

/// Key that tells two snapshots of the same market apart from others.
pub fn market_key(state: &StateSnapshot) -> String {
    format!(
        "{}|{}|{}",
        state.base_asset,
        state.tick_size,
        state.sources.len()
    )
}

fn publish_time_axis(ctx: &egui::Context, state: &StateSnapshot, t0: f64, t1: f64) {
    let axis = TimeAxis {
        market: market_key(state),
        t0,
        t1,
    };
    ctx.data_mut(|d| d.insert_temp(axis_id(), axis));
}

/// The heatmap's time window if it shows the same market as `state`.
pub fn time_axis_for(ctx: &egui::Context, state: &StateSnapshot) -> Option<(f64, f64)> {
    let axis: TimeAxis = ctx.data(|d| d.get_temp(axis_id()))?;
    (axis.market == market_key(state)).then_some((axis.t0, axis.t1))
}

struct Mapping {
    data: Rect,
    t0: f64,
    t1: f64,
    pmin: f64,
    pmax: f64,
}

impl Mapping {
    fn x(&self, t: f64) -> f32 {
        self.data.left() + (((t - self.t0) / (self.t1 - self.t0)) * self.data.width() as f64) as f32
    }
    fn y(&self, p: f64) -> f32 {
        self.data.top()
            + (((self.pmax - p) / (self.pmax - self.pmin)) * self.data.height() as f64) as f32
    }
    fn price(&self, y: f32) -> f64 {
        self.pmax - ((y - self.data.top()) / self.data.height()) as f64 * (self.pmax - self.pmin)
    }
    fn time(&self, x: f32) -> f64 {
        self.t0 + ((x - self.data.left()) / self.data.width()) as f64 * (self.t1 - self.t0)
    }
}

fn draw_grid(painter: &egui::Painter, map: &Mapping, price_step: f64, time_step: f64) {
    let stroke = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 9));
    let mut p = (map.pmin / price_step).ceil() * price_step;
    while p <= map.pmax {
        let y = map.y(p).round() + 0.5;
        painter.line_segment(
            [pos2(map.data.left(), y), pos2(map.data.right(), y)],
            stroke,
        );
        p += price_step;
    }
    let mut t = (map.t0 / time_step).ceil() * time_step;
    while t <= map.t1 {
        let x = map.x(t);
        painter.line_segment(
            [pos2(x, map.data.top()), pos2(x, map.data.bottom())],
            stroke,
        );
        t += time_step;
    }
}

/// Best bid / best ask over time as step lines, extended live to "now".
/// Forced liquidations as triangles: a liquidated long (forced sell) points
/// down, a liquidated short points up. Area grows with notional.
/// Sprite atlas: cell 0 is an anti-aliased disc, cells 1.. are rings of
/// decreasing relative thickness (so outlines stay ~1 pt at any radius).
const SPRITE_CELL: usize = 128;
const SPRITE_DISC: usize = 0;
const RING_FRACTIONS: [f32; 4] = [0.22, 0.13, 0.08, 0.05];

fn sprite_atlas() -> egui::ColorImage {
    let cells = 1 + RING_FRACTIONS.len();
    let (w, h) = (SPRITE_CELL * cells, SPRITE_CELL);
    let mut px = vec![Color32::TRANSPARENT; w * h];
    let c = SPRITE_CELL as f32 / 2.0;
    let radius = c - 1.0;
    for cell in 0..cells {
        for y in 0..h {
            for x in 0..SPRITE_CELL {
                let d = ((x as f32 + 0.5 - c).powi(2) + (y as f32 + 0.5 - c).powi(2)).sqrt();
                // Coverage of a 1.5 px anti-aliased edge.
                let outer = ((radius - d) / 1.5 + 0.5).clamp(0.0, 1.0);
                let a = if cell == 0 {
                    outer
                } else {
                    let inner_r = radius * (1.0 - RING_FRACTIONS[cell - 1]);
                    outer * ((d - inner_r) / 1.5 + 0.5).clamp(0.0, 1.0)
                };
                let v = (a * 255.0).round() as u8;
                px[y * w + cell * SPRITE_CELL + x] = Color32::from_rgba_premultiplied(v, v, v, v);
            }
        }
    }
    egui::ColorImage::new([w, h], px)
}

fn sprite_uv(cell: usize) -> Rect {
    let cells = (1 + RING_FRACTIONS.len()) as f32;
    Rect::from_min_max(
        pos2(cell as f32 / cells, 0.0),
        pos2((cell + 1) as f32 / cells, 1.0),
    )
}

/// Ring cell whose stroke is closest to 1 pt at radius `r`.
pub(super) fn ring_cell(r: f32) -> usize {
    let want = 1.0 / r.max(1.0);
    1 + RING_FRACTIONS
        .iter()
        .enumerate()
        .min_by(|a, b| (a.1 - want).abs().total_cmp(&(b.1 - want).abs()))
        .map_or(0, |(i, _)| i)
}

fn draw_liquidations(painter: &egui::Painter, map: &Mapping, state: &StateSnapshot) {
    const LONG_LIQ: Color32 = Color32::from_rgb(232, 121, 249);
    const SHORT_LIQ: Color32 = Color32::from_rgb(56, 189, 248);
    for l in state.metrics.liquidations.iter() {
        let t = l.ts_ms as f64;
        if t < map.t0 || t > map.t1 || l.price < map.pmin || l.price > map.pmax {
            continue;
        }
        let (x, y) = (map.x(t), map.y(l.price));
        let r = (3.5 + (l.notional / 2_000.0).sqrt() as f32 * 0.6).min(16.0);
        let (c, dir) = if l.is_long_liq {
            (LONG_LIQ, 1.0)
        } else {
            (SHORT_LIQ, -1.0)
        };
        let pts = vec![
            pos2(x - r, y - dir * r * 0.6),
            pos2(x + r, y - dir * r * 0.6),
            pos2(x, y + dir * r * 0.9),
        ];
        painter.add(egui::Shape::convex_polygon(
            pts,
            c.gamma_multiply(0.75),
            Stroke::new(1.2, Color32::from_rgb(250, 250, 250).gamma_multiply(0.8)),
        ));
    }
}

fn draw_bbo(painter: &egui::Painter, map: &Mapping, state: &StateSnapshot, now: f64) {
    let slices = state.depth_slices.as_ref();
    let start = slices
        .partition_point(|s| (s.timestamp_ms as f64) < map.t0)
        .saturating_sub(1);
    let mut bid_pts: Vec<Pos2> = Vec::with_capacity((slices.len() - start) * 2 + 2);
    let mut ask_pts: Vec<Pos2> = Vec::with_capacity((slices.len() - start) * 2 + 2);
    // A step line: consecutive columns at the same price extend one segment
    // instead of adding two points each (most 100 ms columns don't move the
    // touch), which keeps the path short for the tessellator.
    let emit = |pts: &mut Vec<Pos2>, x0: f32, x1: f32, price: Option<f64>| {
        if let Some(p) = price {
            let y = map.y(p);
            if let [.., a, b] = pts.as_mut_slice() {
                if a.y == y && b.y == y && (b.x - x0).abs() < 0.5 {
                    b.x = x1;
                    return;
                }
            }
            pts.push(pos2(x0, y));
            pts.push(pos2(x1, y));
        }
    };
    for (i, s) in slices[start..].iter().enumerate() {
        let ts = s.timestamp_ms as f64;
        if ts > map.t1 {
            break;
        }
        let end = slices
            .get(start + i + 1)
            .map_or(now, |n| n.timestamp_ms as f64);
        let (b, a) = s.best_bid_ask();
        let x0 = map.x(ts.max(map.t0));
        let x1 = map.x(end.min(map.t1));
        emit(&mut bid_pts, x0, x1, b);
        emit(&mut ask_pts, x0, x1, a);
    }
    // The newest stretch follows the live book rather than the last column.
    if map.t1 >= now - 1.0 {
        if let Some(last) = slices.last() {
            let x0 = map.x((last.timestamp_ms as f64).max(map.t0));
            let x1 = map.x(now.min(map.t1));
            // Pull the last stretch back to where the newest column starts;
            // the live book's touch is drawn from there.
            for pts in [&mut bid_pts, &mut ask_pts] {
                if let [.., a, b] = pts.as_mut_slice() {
                    if a.x < x0 - 0.5 {
                        b.x = x0;
                    } else {
                        let n = pts.len();
                        pts.truncate(n - 2);
                    }
                }
            }
            emit(&mut bid_pts, x0, x1, state.bids.first().map(|l| l.0));
            emit(&mut ask_pts, x0, x1, state.asks.first().map(|l| l.0));
        }
    }
    painter.add(egui::Shape::line(
        bid_pts,
        Stroke::new(1.2_f32, BID_LINE.gamma_multiply(0.85)),
    ));
    painter.add(egui::Shape::line(
        ask_pts,
        Stroke::new(1.2_f32, ASK_LINE.gamma_multiply(0.85)),
    ));
}

/// Market impact on the price axis: for each side, a bar from the touch to the
/// worst fill of a market order of the configured size, with a tick at the
/// average fill. Long bars mean thin books.
fn draw_impact(painter: &egui::Painter, axis: Rect, map: &Mapping, state: &StateSnapshot) {
    const BUY: Color32 = Color32::from_rgb(52, 211, 153);
    const SELL: Color32 = Color32::from_rgb(251, 113, 133);
    let sides = [
        (
            &state.buy_impact,
            state.asks.first().map(|l| l.0),
            BUY,
            0.0_f32,
        ),
        (
            &state.sell_impact,
            state.bids.first().map(|l| l.0),
            SELL,
            5.0_f32,
        ),
    ];
    for (imp, touch, color, dx) in sides {
        let Some(touch) = touch else { continue };
        if imp.total_qty_filled <= 0.0 {
            continue;
        }
        let x = axis.left() + 2.0 + dx;
        let (y0, y1) = (map.y(touch), map.y(imp.worst_fill_price));
        let (top, bot) = (y0.min(y1).max(axis.top()), y0.max(y1).min(axis.bottom()));
        if top < bot {
            painter.line_segment(
                [pos2(x, top), pos2(x, bot)],
                Stroke::new(3.0, color.gamma_multiply(0.55)),
            );
        }
        let ya = map.y(imp.avg_fill_price);
        if (axis.top()..=axis.bottom()).contains(&ya) {
            painter.line_segment(
                [pos2(x - 2.0, ya), pos2(x + 7.0, ya)],
                Stroke::new(1.5, color),
            );
        }
        if !imp.fully_filled && (axis.top()..=axis.bottom()).contains(&y1) {
            // The visible book ran out before the order was filled.
            painter.circle_filled(pos2(x, y1), 2.5, Color32::from_rgb(251, 191, 36));
        }
    }
}

fn draw_price_axis(painter: &egui::Painter, axis: Rect, map: &Mapping, step: f64, decimals: usize) {
    let mut p = (map.pmin / step).ceil() * step;
    let tick = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 40));
    while p <= map.pmax {
        let y = map.y(p);
        if y > axis.top() + 6.0 && y < axis.bottom() - 6.0 {
            painter.line_segment([pos2(axis.left(), y), pos2(axis.left() + 4.0, y)], tick);
            painter.text(
                pos2(axis.left() + 7.0, y),
                Align2::LEFT_CENTER,
                format_price(p, decimals),
                FontId::monospace(10.0),
                AXIS_TEXT,
            );
        }
        p += step;
    }
}

fn draw_time_axis(painter: &egui::Painter, axis: Rect, map: &Mapping, step: f64) {
    let mut t = (map.t0 / step).ceil() * step;
    let tick = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 40));
    while t <= map.t1 {
        let x = map.x(t);
        if x > axis.left() + 24.0 && x < axis.right() - 24.0 {
            painter.line_segment([pos2(x, axis.top()), pos2(x, axis.top() + 3.0)], tick);
            painter.text(
                pos2(x, axis.top() + 3.0),
                Align2::CENTER_TOP,
                format_time(t, step),
                FontId::monospace(10.0),
                AXIS_TEXT,
            );
        }
        t += step;
    }
}

fn badge(painter: &egui::Painter, left_center: Pos2, text: &str, bg: Color32, fg: Color32) {
    let galley = painter.layout_no_wrap(text.to_string(), FontId::monospace(10.0), fg);
    let size = galley.size() + vec2(8.0, 4.0);
    let r = Rect::from_min_size(pos2(left_center.x, left_center.y - size.y / 2.0), size);
    painter.rect_filled(r, 3.0, bg);
    painter.galley(r.min + vec2(4.0, 2.0), galley, fg);
}

fn dashed_hline(painter: &egui::Painter, x0: f32, x1: f32, y: f32, color: Color32) {
    let stroke = Stroke::new(1.0_f32, color);
    let mut x = x0;
    while x < x1 {
        painter.line_segment([pos2(x, y), pos2((x + 5.0).min(x1), y)], stroke);
        x += 9.0;
    }
}

/// Zoom multiplier for a wheel delta; proportional, so smooth-scroll deltas
/// summed over frames equal one big step.
pub(super) fn wheel_zoom_factor(delta: f32) -> f64 {
    (-(delta as f64) * 0.004).exp().clamp(0.5, 2.0)
}

/// Smallest `tick × {1, 2, 2.5, 5} × 10^k` ≥ `raw`.
pub(super) fn nice_price_step(raw: f64, tick: f64) -> f64 {
    let tick = if tick > 0.0 { tick } else { 0.01 };
    let m = (raw / tick).max(1.0);
    let p = 10f64.powf(m.log10().floor());
    let f = m / p;
    let step = [1.0, 2.0, 2.5, 5.0, 10.0]
        .into_iter()
        .find(|&s| f <= s)
        .unwrap_or(10.0);
    tick * step * p
}

pub(super) fn nice_time_step(raw_ms: f64) -> f64 {
    const STEPS: [f64; 13] = [
        100.0, 250.0, 500.0, 1_000.0, 2_000.0, 5_000.0, 10_000.0, 15_000.0, 30_000.0, 60_000.0,
        120_000.0, 300_000.0, 600_000.0,
    ];
    STEPS
        .into_iter()
        .find(|&s| s >= raw_ms)
        .unwrap_or(600_000.0)
}

/// `HH:MM:SS`, with milliseconds when the step is under a second.
fn format_time(t_ms: f64, step_ms: f64) -> String {
    let total_ms = t_ms.max(0.0) as u64;
    let s = total_ms / 1000;
    let base = format!("{:02}:{:02}:{:02}", (s / 3600) % 24, (s / 60) % 60, s % 60);
    if step_ms < 1_000.0 {
        format!("{base}.{:03}", total_ms % 1000)
    } else {
        base
    }
}

pub(super) fn compact_notional(v: f64) -> String {
    let a = v.abs();
    if a >= 1e9 {
        format!("${:.2}B", v / 1e9)
    } else if a >= 1e6 {
        format!("${:.2}M", v / 1e6)
    } else if a >= 1e3 {
        format!("${:.1}K", v / 1e3)
    } else {
        format!("${v:.0}")
    }
}

pub(super) fn compact_qty(v: f64) -> String {
    let a = v.abs();
    if a >= 1e6 {
        format!("{:.2}M", v / 1e6)
    } else if a >= 1e3 {
        format!("{:.2}K", v / 1e3)
    } else if a >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.3}")
    }
}

fn ease_out_back(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0) - 1.0;
    let c = 1.70158;
    1.0 + (c + 1.0) * t * t * t + c * t * t
}

fn unix_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1e3)
}

#[cfg(test)]
#[path = "../../tests/unit/heatmap_view_tests.rs"]
mod tests;
