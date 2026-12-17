//! Structural layout primitives: hairlines, headings, text helpers, rows,
//! loading states, and elevated floating card/pill frames.

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Margin, Response, RichText, Sense, Shadow, Stroke, Ui,
    pos2, vec2,
};

use super::theme::{Palette, shadow_alpha};
use crate::ui::widgets::{self, Icon};

/// A subtle horizontal hairline separating logical sections.
pub fn divider(ui: &mut Ui, pal: &Palette) {
    ui.add_space(6.0);
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
    ui.painter().hline(
        rect.left()..=rect.right(),
        rect.center().y,
        Stroke::new(1.0, pal.border.gamma_multiply(0.75)),
    );
    ui.add_space(6.0);
}

/// Small, spaced, dim heading over a group.
pub fn section(ui: &mut Ui, pal: &Palette, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .size(11.0)
            .extra_letter_spacing(1.2)
            .color(pal.weak),
    );
}

pub fn weak(pal: &Palette, text: impl Into<String>) -> RichText {
    RichText::new(text).size(12.5).color(pal.weak)
}

/// A dim explanation that wraps to the available width.
pub fn hint(ui: &mut Ui, pal: &Palette, text: &str) -> Response {
    ui.add(egui::Label::new(RichText::new(text).size(12.0).color(pal.weak)).wrap())
}

/// An icon and a colored one-line message, e.g. "✓ You're on the latest version".
pub fn status(ui: &mut Ui, color: Color32, icon: Icon, text: &str) -> Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        widgets::icon(ui, icon, 14.0, color);
        ui.add(egui::Label::new(RichText::new(text).size(12.5).color(color)).wrap());
    })
    .response
}

/// A label on the left with `add` filling the rest of the row.
pub fn row<R>(
    ui: &mut Ui,
    pal: &Palette,
    label: &str,
    label_w: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    ui.horizontal(|ui| {
        let (rect, resp) = ui.allocate_exact_size(vec2(label_w, 30.0), Sense::hover());
        // One line, cut with "…" (hover for the rest) so long names can't push the row.
        let g = ui
            .painter()
            .layout_job(one_line(label, FontId::proportional(13.0), pal.weak, label_w - 6.0));
        let elided = g.elided;
        ui.painter()
            .galley(pos2(rect.left(), rect.center().y - g.size().y / 2.0), g, pal.weak);
        if elided {
            resp.on_hover_text(label);
        }
        add(ui)
    })
    .inner
}

/// True when `avail_w` is too narrow for `label_w` + gap + `min_control_w` side by side.
pub fn should_stack_row(avail_w: f32, label_w: f32, min_control_w: f32) -> bool {
    avail_w - label_w - 8.0 < min_control_w
}

/// Like [`row`], but stacks the label cleanly above the control when the container
/// is narrow (e.g. `WINDOW_MIN = 380 px`) so wide controls like segmented pills never clip.
pub fn responsive_row<R>(
    ui: &mut Ui,
    pal: &Palette,
    label: &str,
    label_w: f32,
    min_control_w: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    if should_stack_row(ui.available_width(), label_w, min_control_w) {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.label(weak(pal, label));
            add(ui)
        })
        .inner
    } else {
        row(ui, pal, label, label_w, add)
    }
}

/// A 14 px accent spinner next to a dim status label.
pub fn loading_row(ui: &mut Ui, pal: &Palette, text: &str) -> Response {
    ui.horizontal(|ui| {
        widgets::spinner(ui, 14.0, pal.accent_text);
        ui.label(weak(pal, text));
    })
    .response
}

/// Elevated floating card frame (for overlays like stats or toast notices).
pub fn floating_card(pal: &Palette, radius: u8) -> egui::Frame {
    egui::Frame::new()
        .fill(pal.surface.gamma_multiply(0.97))
        .stroke(Stroke::new(1.0, pal.border))
        .corner_radius(CornerRadius::same(radius))
        .inner_margin(Margin::same(12))
        .shadow(Shadow {
            offset: [0, 6],
            blur: 20,
            spread: 0,
            color: Color32::from_black_alpha(shadow_alpha(pal, 40)),
        })
}

/// Elevated floating pill frame (for floating call controls, hover toolbars, and status bars).
pub fn floating_pill(pal: &Palette, radius: u8) -> egui::Frame {
    egui::Frame::new()
        .fill(pal.surface.gamma_multiply(0.95))
        .stroke(Stroke::new(1.0, pal.border))
        .corner_radius(CornerRadius::same(radius))
        .inner_margin(Margin::symmetric(10, 6))
        .shadow(Shadow {
            offset: [0, 5],
            blur: 18,
            spread: 0,
            color: Color32::from_black_alpha(shadow_alpha(pal, 36)),
        })
}

/// `text` on one line, cut with "…" past `width`.
pub fn one_line(text: &str, font: FontId, color: Color32, width: f32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(10.0));
    job
}

#[cfg(test)]
mod tests {
    use super::super::test_util::{headless_ctx, run_pass};
    use super::super::theme::{DARK, LIGHT};
    use super::*;

    #[test]
    fn should_stack_row_checks_label_gap_and_control() {
        assert!(!should_stack_row(340.0, 112.0, 212.0));
        assert!(!should_stack_row(332.0, 112.0, 212.0));
        assert!(should_stack_row(331.0, 112.0, 212.0));
    }

    #[test]
    fn responsive_row_stacks_only_when_narrow_and_loading_row_renders() {
        let ctx = headless_ctx();
        let mut narrow_h = 0.0;
        let mut wide_h = 0.0;
        let mut load_w = 0.0;
        run_pass(
            &ctx,
            egui::RawInput {
                time: Some(1.0),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0))),
                ..Default::default()
            },
            |ui| {
                narrow_h = ui
                    .allocate_ui(vec2(260.0, 100.0), |ui| {
                        responsive_row(ui, &LIGHT, "Theme", 112.0, 176.0, |ui| {
                            ui.allocate_exact_size(vec2(176.0, 32.0), Sense::hover())
                        })
                    })
                    .response
                    .rect
                    .height();
                wide_h = ui
                    .allocate_ui(vec2(360.0, 100.0), |ui| {
                        responsive_row(ui, &LIGHT, "Theme", 112.0, 176.0, |ui| {
                            ui.allocate_exact_size(vec2(176.0, 32.0), Sense::hover())
                        })
                    })
                    .response
                    .rect
                    .height();
                load_w = loading_row(ui, &LIGHT, "Looking for devices…").rect.width();
            },
        );
        assert!(narrow_h > wide_h, "stacked row ({narrow_h}) should be taller than inline ({wide_h})");
        assert!(load_w > 20.0);
    }

    #[test]
    fn floating_frames_adapt_shadows_for_dark_theme() {
        let light_card = floating_card(&LIGHT, 14);
        let dark_card = floating_card(&DARK, 14);
        assert!(dark_card.shadow.color.a() > light_card.shadow.color.a());
        assert_eq!(light_card.corner_radius, CornerRadius::same(14));

        let light_pill = floating_pill(&LIGHT, 20);
        let dark_pill = floating_pill(&DARK, 20);
        assert!(dark_pill.shadow.color.a() > light_pill.shadow.color.a());
        assert_eq!(light_pill.corner_radius, CornerRadius::same(20));
    }
}
