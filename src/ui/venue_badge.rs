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
    let (fill, text) = colours(venue);
    let font = egui::FontId::monospace(height * 0.62);
    let galley = ui
        .painter()
        .layout_no_wrap(venue.short().to_string(), font, text);
    let size = egui::vec2(galley.size().x + height * 0.6, height);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, height * 0.25, fill);
    if venue_is_dark(venue) {
        p.rect_stroke(
            rect,
            height * 0.25,
            egui::Stroke::new(1.0, text.gamma_multiply(0.6)),
            egui::StrokeKind::Inside,
        );
    }
    p.galley(rect.center() - galley.size() / 2.0, galley, text);
    resp.on_hover_text(venue.label())
}

fn venue_is_dark(venue: Venue) -> bool {
    matches!(
        venue,
        Venue::BybitLinear | Venue::BybitInverse | Venue::BybitSpot
    )
}
