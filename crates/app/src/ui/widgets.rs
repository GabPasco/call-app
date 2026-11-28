//! Small reusable pieces: cards, colored buttons, avatar, badges, level meter.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, Response, RichText, Sense, Stroke,
    StrokeKind, Ui, Vec2,
};

use super::theme;

/// A rounded surface that groups related controls.
pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(CornerRadius::same(theme::RADIUS))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

pub fn card_title(ui: &mut Ui, title: &str) {
    ui.label(RichText::new(title).size(16.0).strong().color(theme::TEXT));
}

pub fn hint(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(12.5).color(theme::TEXT_WEAK));
}

fn filled_button(
    ui: &mut Ui,
    text: &str,
    fill: Color32,
    hover: Color32,
    min_width: f32,
) -> Response {
    let id = ui.next_auto_id();
    let hovered = ui.ctx().read_response(id).is_some_and(|r| r.hovered());
    let btn = egui::Button::new(RichText::new(text).color(Color32::WHITE).strong())
        .fill(if hovered { hover } else { fill })
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(min_width, 34.0));
    ui.add(btn)
}

pub fn primary_button(ui: &mut Ui, text: &str) -> Response {
    filled_button(ui, text, theme::ACCENT, theme::ACCENT_HI, 0.0)
}

pub fn green_button(ui: &mut Ui, text: &str, min_width: f32) -> Response {
    filled_button(ui, text, theme::GREEN, theme::GREEN_HI, min_width)
}

pub fn red_button(ui: &mut Ui, text: &str, min_width: f32) -> Response {
    filled_button(ui, text, theme::RED, theme::RED_HI, min_width)
}

/// A plain button with a fixed minimum height so rows line up.
pub fn button(ui: &mut Ui, text: impl Into<egui::WidgetText>) -> Response {
    ui.add(egui::Button::new(text).min_size(Vec2::new(0.0, 34.0)))
}

/// A stable color per peer id.
pub fn avatar_color(id: &str) -> Color32 {
    const PALETTE: [Color32; 6] = [
        Color32::from_rgb(0x5b, 0x8c, 0xff),
        Color32::from_rgb(0x8e, 0x6c, 0xf0),
        Color32::from_rgb(0x2f, 0xbf, 0x71),
        Color32::from_rgb(0xf0, 0x8c, 0x3c),
        Color32::from_rgb(0xe0, 0x5a, 0x9b),
        Color32::from_rgb(0x2a, 0xb3, 0xc8),
    ];
    let h = id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    PALETTE[(h % PALETTE.len() as u64) as usize]
}

/// A circle with the name's initial.
pub fn avatar(ui: &mut Ui, name: &str, id: &str, diameter: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(diameter), Sense::hover());
    let p = ui.painter();
    p.circle_filled(rect.center(), diameter / 2.0, avatar_color(id));
    let initial = name
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into());
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        initial,
        FontId::proportional(diameter * 0.45),
        Color32::WHITE,
    );
    resp
}

/// A small rounded label with a colored dot, e.g. "● Direct · 23 ms".
pub fn pill(ui: &mut Ui, dot: Color32, text: &str) -> Response {
    egui::Frame::new()
        .fill(theme::SURFACE_HI)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 4.0, dot);
                ui.label(RichText::new(text).size(12.5).color(theme::TEXT));
            });
        })
        .response
}

/// Horizontal audio level bar. `level` is a 0..1 peak; shown on a perceptual scale.
pub fn level_meter(ui: &mut Ui, level: f32, width: f32, dimmed: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 6.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(3), theme::SURFACE_HI);
    let shown = level.clamp(0.0, 1.0).sqrt();
    if shown > 0.01 {
        let mut fill = rect;
        fill.set_width(rect.width() * shown);
        let color = if dimmed {
            theme::TEXT_WEAK
        } else if shown > 0.9 {
            theme::AMBER
        } else {
            theme::GREEN
        };
        p.rect_filled(fill, CornerRadius::same(3), color);
    }
    resp
}

/// A colored full-width banner (e.g. "You are sharing …").
pub fn banner<R>(ui: &mut Ui, fill: Color32, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// Outline used for the remote video area.
pub fn outline(ui: &Ui, rect: egui::Rect) {
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(theme::RADIUS),
        Stroke::new(1.0, theme::BORDER),
        StrokeKind::Inside,
    );
}
