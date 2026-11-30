//! Small painted venue badges: a brand-coloured chip with the venue's short
//! code. Drawn with shapes and text, so no image assets are bundled.

use eframe::egui;

use crate::market::Venue;

/// `(fill, text)` colours per venue family.
fn colours(venue: Venue) -> (egui::Color32, egui::Color32) {
    match venue {
        Venue::BinanceUsdm | Venue::BinanceCoinm | Venue::BinanceSpot => (
            egui::Color32::from_rgb(240, 185, 11),
            egui::Color32::from_rgb(24, 26, 32),
        ),
        Venue::BybitLinear | Venue::BybitInverse | Venue::BybitSpot => (
            egui::Color32::from_rgb(23, 24, 27),
            egui::Color32::from_rgb(247, 166, 0),
        ),
        Venue::Hyperliquid => (
            egui::Color32::from_rgb(151, 252, 228),
            egui::Color32::from_rgb(7, 39, 35),
        ),
        Venue::Combined => (
            egui::Color32::from_rgb(168, 120, 255),
            egui::Color32::from_rgb(20, 10, 40),
        ),
    }
}

/// The colour that stands for `venue` in stacked per-venue bars.
pub fn venue_colour(venue: Venue) -> egui::Color32 {
    match venue {
        Venue::BinanceUsdm => egui::Color32::from_rgb(240, 185, 11),
        Venue::BinanceSpot => egui::Color32::from_rgb(200, 150, 40),
        Venue::BinanceCoinm => egui::Color32::from_rgb(255, 214, 102),
        Venue::BybitLinear => egui::Color32::from_rgb(247, 120, 30),
        Venue::BybitSpot => egui::Color32::from_rgb(190, 100, 40),
        Venue::BybitInverse => egui::Color32::from_rgb(255, 160, 90),
        Venue::Hyperliquid => egui::Color32::from_rgb(110, 230, 200),
        Venue::Combined => egui::Color32::from_rgb(168, 120, 255),
    }
}

/// Paints the badge at the cursor, `height` points tall.
pub fn venue_badge(ui: &mut egui::Ui, venue: Venue, height: f32) -> egui::Response {
    let w = badge_width(ui.painter(), venue, height);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, height), egui::Sense::hover());
    paint_badge(ui.painter(), rect.left_center(), venue, height);
    resp.on_hover_text(venue.label())
}

pub fn badge_width(painter: &egui::Painter, venue: Venue, height: f32) -> f32 {
    let font = egui::FontId::monospace(height * 0.62);
    let galley = painter.layout_no_wrap(venue.short().to_string(), font, egui::Color32::WHITE);
    galley.size().x + height * 0.6
}

/// Paints the badge with its left edge centred on `left`; returns its width.
pub fn paint_badge(painter: &egui::Painter, left: egui::Pos2, venue: Venue, height: f32) -> f32 {
    let (fill, text) = colours(venue);
    let font = egui::FontId::monospace(height * 0.62);
    let galley = painter.layout_no_wrap(venue.short().to_string(), font, text);
    let size = egui::vec2(galley.size().x + height * 0.6, height);
    let rect = egui::Rect::from_min_size(egui::pos2(left.x, left.y - height / 2.0), size);
    painter.rect_filled(rect, height * 0.25, fill);
    if venue_is_dark(venue) {
        painter.rect_stroke(
            rect,
            height * 0.25,
            egui::Stroke::new(1.0, text.gamma_multiply(0.6)),
            egui::StrokeKind::Inside,
        );
    }
    painter.galley(rect.center() - galley.size() / 2.0, galley, text);
    size.x
}

fn venue_is_dark(venue: Venue) -> bool {
    matches!(
        venue,
        Venue::BybitLinear | Venue::BybitInverse | Venue::BybitSpot
    )
}
