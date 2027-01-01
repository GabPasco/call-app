//! People and status visuals: avatar discs with speaking glow rings,
//! icon badges, connection quality summaries, and status dots.

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Response, RichText, Sense, Stroke, Ui, Vec2};

use super::motion::motion_on;
use super::theme::Palette;
use crate::ui::widgets::{self, Icon};

/// An avatar disc. `speaking` (0..1) draws a layered glow ring in `ring`.
pub fn paint_avatar(
    p: &egui::Painter,
    center: Pos2,
    diameter: f32,
    name: &str,
    id: &str,
    speaking: f32,
    ring: Color32,
) {
    let r = diameter / 2.0;
    if speaking > 0.02 {
        let t = speaking.clamp(0.0, 1.0).sqrt();
        p.circle_stroke(
            center,
            r + 4.5 + 4.5 * t,
            Stroke::new(4.0, ring.gamma_multiply(0.14 * t)),
        );
        p.circle_stroke(
            center,
            r + 2.5 + 3.0 * t,
            Stroke::new(2.5, ring.gamma_multiply(0.35 + 0.60 * t)),
        );
    }
    let bg = widgets::avatar_color(id);
    p.circle_filled(center, r, bg);
    // Crisp soft inner rim so the disc sits cleanly on tinted tiles.
    p.circle_stroke(
        center,
        (r - 0.75).max(1.0),
        Stroke::new(1.5, Color32::from_white_alpha(44)),
    );
    p.text(
        center,
        Align2::CENTER_CENTER,
        widgets::initial(name),
        FontId::proportional(diameter * 0.42),
        Color32::WHITE,
    );
}

/// A small round badge (e.g. a muted mic) at `center`.
pub fn badge(p: &egui::Painter, pal: &Palette, center: Pos2, d: f32, icon: Icon, fill: Color32) {
    p.circle(center, d / 2.0, fill, Stroke::new(2.0, pal.surface));
    widgets::paint_icon(
        p,
        Rect::from_center_size(center, Vec2::splat(d * 0.58)),
        icon,
        Color32::WHITE,
    );
}

/// How many unread messages, as a small accent pill centered on `center`.
pub fn count_badge(p: &egui::Painter, pal: &Palette, center: Pos2, count: usize) {
    if count == 0 {
        return;
    }
    let text = if count > 99 { "99+".to_string() } else { count.to_string() };
    let g = p.layout_no_wrap(text, FontId::proportional(11.0), pal.on_accent);
    let size = egui::vec2((g.size().x + 10.0).max(18.0), 18.0);
    let r = Rect::from_center_size(center, size);
    // The surface-colored rim keeps it apart from whatever it sits on.
    p.rect(r, 9.0, pal.accent, Stroke::new(1.5, pal.surface), egui::StrokeKind::Outside);
    p.galley(r.center() - g.size() / 2.0, g, pal.on_accent);
}

/// A green dot on the lower right of an avatar: this person is online.
pub fn online_dot(p: &egui::Painter, pal: &Palette, center: Pos2, diameter: f32) {
    let c = center + Vec2::splat(diameter * 0.36);
    p.circle(c, (diameter * 0.14).max(4.0), pal.go_text, Stroke::new(2.0, pal.surface));
}

/// Link quality as a color and short text.
pub fn quality(pal: &Palette, ping: Option<u32>, loss: f32) -> (Color32, String) {
    use crate::ui::call_view::{Quality, quality};
    let q = quality(ping, loss);
    let ms = ping.map(|p| format!(" · {p} ms")).unwrap_or_default();
    match q {
        Quality::Good => (pal.go_text, format!("Good{ms}")),
        Quality::Fair => (pal.warn, format!("Fair{ms}")),
        Quality::Poor => (pal.stop_text, format!("Poor{ms}")),
        Quality::Unknown => (pal.weak, "Measuring…".into()),
    }
}

/// A status dot with a label, no background.
pub fn dot_label(ui: &mut Ui, color: Color32, text: &str, text_color: Color32) -> Response {
    dot_label_ex(ui, color, text, text_color, false)
}

/// Like [`dot_label`]; when `pulse` is true (e.g. "Connecting…"), a subtle halo
/// breathes around the dot (static with Reduce Motion).
pub fn dot_label_pulsing(
    ui: &mut Ui,
    color: Color32,
    text: &str,
    text_color: Color32,
    pulse: bool,
) -> Response {
    dot_label_ex(ui, color, text, text_color, pulse)
}

fn dot_label_ex(
    ui: &mut Ui,
    color: Color32,
    text: &str,
    text_color: Color32,
    pulse: bool,
) -> Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
        let p = ui.painter();
        if pulse && motion_on(ui) {
            let t = ui.input(|i| i.time) as f32;
            let wave = 0.5 - 0.5 * (t * 3.2).cos();
            // Max radius 5.8 px stays cleanly inside the 12x12 allocated box.
            p.circle_filled(
                r.center(),
                3.6 + 2.2 * wave,
                color.gamma_multiply(0.14 + 0.22 * (1.0 - wave)),
            );
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(33));
        } else {
            p.circle_filled(r.center(), 5.2, color.gamma_multiply(0.16));
        }
        p.circle_filled(r.center(), 3.6, color);
        ui.add(
            egui::Label::new(RichText::new(text).size(12.5).color(text_color))
                .truncate()
                .show_tooltip_when_elided(false),
        );
    })
    .response
}

#[cfg(test)]
mod tests {
    use super::super::test_util::headless_ctx;
    use super::super::theme::LIGHT;
    use super::*;

    #[test]
    fn pulsing_dot_and_spinner_do_not_repaint_under_reduce_motion() {
        let ctx = headless_ctx();
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let mut out = ctx.run_ui(egui::RawInput { time: Some(1.0), ..Default::default() }, |ui| {
            dot_label_pulsing(ui, LIGHT.warn, "Connecting…", LIGHT.weak, true);
            widgets::spinner(ui, 16.0, LIGHT.accent_text);
        });
        out.textures_delta.clear();
        assert!(
            out.viewport_output
                .values()
                .all(|v| v.repaint_delay == std::time::Duration::MAX),
            "reduce_motion should not schedule periodic repaints for pulsing dot or spinner"
        );
    }
}
