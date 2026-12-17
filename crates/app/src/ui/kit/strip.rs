//! Thin colored notification strips (icon or spinner, message or title+detail,
//! and right-aligned action buttons).

use eframe::egui::{self, Color32, CornerRadius, Margin, Response, RichText, Stroke, Ui};

use super::layout::hint;
use super::theme::Palette;
use crate::ui::widgets::{self, Icon};

/// A thin colored strip with an icon and text; `add` puts buttons on the right.
/// Returns the text's response (hover it for the full text when truncated).
pub fn strip(
    ui: &mut Ui,
    pal: &Palette,
    color: Color32,
    icon: Icon,
    text: &str,
    add: impl FnOnce(&mut Ui),
) -> Response {
    strip_with(ui, pal, color, Some(icon), text, Extra::None, add)
}

/// Like [`strip`], using a live spinner on the left for in-progress states.
pub fn strip_loading(
    ui: &mut Ui,
    pal: &Palette,
    color: Color32,
    text: &str,
    add: impl FnOnce(&mut Ui),
) -> Response {
    strip_with(ui, pal, color, None, text, Extra::None, add)
}

/// A strip whose text shows `tip` on hover (in place of the full text that a
/// cut-off strip shows by itself). Don't add another tooltip to its response.
pub fn strip_tip(
    ui: &mut Ui,
    pal: &Palette,
    color: Color32,
    icon: Icon,
    text: &str,
    tip: &str,
    add: impl FnOnce(&mut Ui),
) -> Response {
    strip_with(ui, pal, color, Some(icon), text, Extra::Tip(tip), add)
}

/// A strip with a bold title and a wrapped explanation under it.
pub fn strip_detail(
    ui: &mut Ui,
    pal: &Palette,
    color: Color32,
    icon: Icon,
    title: &str,
    detail: &str,
    add: impl FnOnce(&mut Ui),
) -> Response {
    strip_with(ui, pal, color, Some(icon), title, Extra::Detail(detail), add)
}

/// What a strip shows besides its text.
enum Extra<'a> {
    None,
    /// A wrapped explanation under a bold title.
    Detail(&'a str),
    /// A tooltip in place of the full text a cut-off strip shows by itself.
    Tip(&'a str),
}

fn strip_with(
    ui: &mut Ui,
    pal: &Palette,
    color: Color32,
    icon: Option<Icon>,
    text: &str,
    extra: Extra,
    add: impl FnOnce(&mut Ui),
) -> Response {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.12))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.35)))
        .corner_radius(CornerRadius::same(pal.radius.min(12)))
        .inner_margin(Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                match icon {
                    Some(icon) => widgets::icon(ui, icon, 16.0, color),
                    None => widgets::spinner(ui, 15.0, color),
                };
                // Buttons first, so the text gets exactly what is left.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    add(ui);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        match extra {
                            // A cut-off label shows its full text on hover by itself;
                            // a custom tip replaces that (never both).
                            Extra::None | Extra::Tip(_) => {
                                let tip = match extra {
                                    Extra::Tip(t) => Some(t),
                                    _ => None,
                                };
                                let label = egui::Label::new(
                                    RichText::new(text).size(13.0).color(pal.text),
                                )
                                .truncate()
                                .show_tooltip_when_elided(tip.is_none());
                                let r = ui.add(label);
                                match tip {
                                    Some(t) => r.on_hover_text(t),
                                    None => r,
                                }
                            }
                            Extra::Detail(d) => {
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    let r = ui.add(
                                        egui::Label::new(
                                            RichText::new(text).size(13.0).strong().color(pal.text),
                                        )
                                        .wrap(),
                                    );
                                    hint(ui, pal, d);
                                    r
                                })
                                .inner
                            }
                        }
                    })
                    .inner
                })
                .inner
            })
            .inner
        })
        .inner
}
