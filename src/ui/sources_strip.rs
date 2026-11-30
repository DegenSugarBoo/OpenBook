//! For a combined market: the venue markets that make up the book, each with
//! its feed state, price basis against the combined mid and share of nearby
//! depth.

use eframe::egui::{self, vec2, Color32, FontId, Sense, Stroke};

use super::venue_badge::{venue_badge, venue_colour};
use super::{format_price, StateSnapshot};

const LABEL: Color32 = Color32::from_rgb(110, 118, 132);
const VALUE: Color32 = Color32::from_rgb(226, 232, 240);
const UP: Color32 = Color32::from_rgb(52, 211, 153);
const DOWN: Color32 = Color32::from_rgb(251, 113, 133);
const WAIT: Color32 = Color32::from_rgb(251, 191, 36);
const CHIP_BG: Color32 = Color32::from_rgb(17, 22, 30);
/// Depth within this distance of mid counts towards a venue's share.
pub const SHARE_BPS: f64 = 25.0;

/// Each source's depth within `SHARE_BPS` of `mid`, as fractions summing to 1.
pub fn depth_shares(state: &StateSnapshot, mid: f64) -> Vec<f64> {
    let lo = mid * (1.0 - SHARE_BPS / 1e4);
    let hi = mid * (1.0 + SHARE_BPS / 1e4);
    let near: Vec<f64> = state
        .sources
        .iter()
        .map(|s| {
            let b: f64 = s.bids.iter().take_while(|l| l.0 >= lo).map(|l| l.1).sum();
            let a: f64 = s.asks.iter().take_while(|l| l.0 <= hi).map(|l| l.1).sum();
            a + b
        })
        .collect();
    let total: f64 = near.iter().sum();
    near.iter()
        .map(|q| if total > 0.0 { q / total } else { 0.0 })
        .collect()
}

pub fn show(ui: &mut egui::Ui, state: &StateSnapshot) {
    let mid = state.mid_price;
    let shares = depth_shares(state, mid);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
        ui.label(
            egui::RichText::new("COMBINED FROM")
                .color(LABEL)
                .size(9.5)
                .strong(),
        )
        .on_hover_text(format!(
            "This book is the sum of the venue books below, bucketed onto the coarsest tick.\n\
             Share = each venue's depth within ±{SHARE_BPS:.0} bps of mid.\n\
             Basis = venue mid against the combined mid."
        ));
        for (i, src) in state.sources.iter().enumerate() {
            let share = shares.get(i).copied().unwrap_or(0.0);
            let resp = egui::Frame::new()
                .fill(CHIP_BG)
                .corner_radius(6.0)
                .stroke(Stroke::new(
                    1.0_f32,
                    venue_colour(src.id.venue).gamma_multiply(0.35),
                ))
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        let (dot, _) = ui.allocate_exact_size(vec2(7.0, 7.0), Sense::hover());
                        let c = if src.live { UP } else { WAIT };
                        ui.painter().circle_filled(dot.center(), 3.0, c);
                        venue_badge(ui, src.id.venue, 15.0);
                        ui.label(
                            egui::RichText::new(&src.id.symbol)
                                .font(FontId::monospace(11.5))
                                .color(if src.live { VALUE } else { LABEL }),
                        );
                        if src.live {
                            // Fixed-width fields so the strip never reflows.
                            ui.label(
                                egui::RichText::new(format!("{:>3.0}%", share * 100.0))
                                    .font(FontId::monospace(11.5))
                                    .color(venue_colour(src.id.venue)),
                            );
                            let basis = if mid > 0.0 && src.mid > 0.0 {
                                (src.mid / mid - 1.0) * 1e4
                            } else {
                                0.0
                            };
                            ui.label(
                                egui::RichText::new(format!("{basis:+6.1}bp"))
                                    .font(FontId::monospace(10.5))
                                    .color(if basis.abs() < 1.0 {
                                        LABEL
                                    } else if basis > 0.0 {
                                        UP
                                    } else {
                                        DOWN
                                    }),
                            );
                        } else {
                            ui.label(
                                egui::RichText::new("waiting")
                                    .font(FontId::monospace(10.5))
                                    .color(WAIT),
                            );
                        }
                    });
                })
                .response;
            resp.interact(Sense::hover()).on_hover_ui(|ui| {
                ui.label(egui::RichText::new(src.id.to_string()).strong());
                ui.label(format!("Feed: {}", src.status));
                if src.mid > 0.0 {
                    ui.label(format!(
                        "Mid {}  ·  {} bid / {} ask buckets",
                        format_price(src.mid, state.price_decimals.max(2)),
                        src.bids.len(),
                        src.asks.len()
                    ));
                }
                ui.label(format!(
                    "{:.1}% of depth within ±{SHARE_BPS:.0} bps",
                    share * 100.0
                ));
            });
        }
        if state.sources.is_empty() {
            ui.label(
                egui::RichText::new("connecting venues…")
                    .color(WAIT)
                    .small(),
            );
        }
    });
}
