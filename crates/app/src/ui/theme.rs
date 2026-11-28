//! Dark theme and shared colors.

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Margin, Shadow, Stroke, TextStyle, Theme, Vec2,
};

pub const BG: Color32 = Color32::from_rgb(0x0f, 0x11, 0x16);
pub const SURFACE: Color32 = Color32::from_rgb(0x17, 0x1a, 0x22);
pub const SURFACE_HI: Color32 = Color32::from_rgb(0x20, 0x24, 0x2e);
pub const BORDER: Color32 = Color32::from_rgb(0x2a, 0x2f, 0x3b);
pub const TEXT: Color32 = Color32::from_rgb(0xe6, 0xe8, 0xee);
pub const TEXT_WEAK: Color32 = Color32::from_rgb(0x8b, 0x93, 0xa7);
pub const ACCENT: Color32 = Color32::from_rgb(0x5b, 0x8c, 0xff);
pub const ACCENT_HI: Color32 = Color32::from_rgb(0x74, 0x9e, 0xff);
pub const GREEN: Color32 = Color32::from_rgb(0x2f, 0xbf, 0x71);
pub const GREEN_HI: Color32 = Color32::from_rgb(0x3d, 0xd6, 0x83);
pub const RED: Color32 = Color32::from_rgb(0xe5, 0x48, 0x4d);
pub const RED_HI: Color32 = Color32::from_rgb(0xf0, 0x5e, 0x63);
pub const AMBER: Color32 = Color32::from_rgb(0xf5, 0xa5, 0x24);

pub const RADIUS: u8 = 10;

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(Theme::Dark);
    ctx.style_mut_of(Theme::Dark, |style| {
        style.text_styles = [
            (TextStyle::Heading, FontId::proportional(22.0)),
            (TextStyle::Body, FontId::proportional(14.5)),
            (TextStyle::Button, FontId::proportional(14.5)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
            (TextStyle::Small, FontId::proportional(12.0)),
        ]
        .into();

        let s = &mut style.spacing;
        s.item_spacing = Vec2::new(8.0, 8.0);
        s.button_padding = Vec2::new(12.0, 6.0);
        s.interact_size.y = 30.0;
        s.window_margin = Margin::same(16);
        s.combo_width = 260.0;
        s.text_edit_width = 260.0;
        s.slider_width = 200.0;

        let v = &mut style.visuals;
        v.dark_mode = true;
        v.override_text_color = None;
        v.panel_fill = BG;
        v.window_fill = SURFACE;
        v.window_stroke = Stroke::new(1.0, BORDER);
        v.window_corner_radius = CornerRadius::same(14);
        v.window_shadow = Shadow {
            offset: [0, 8],
            blur: 28,
            spread: 0,
            color: Color32::from_black_alpha(140),
        };
        v.popup_shadow = Shadow {
            offset: [0, 4],
            blur: 16,
            spread: 0,
            color: Color32::from_black_alpha(120),
        };
        v.menu_corner_radius = CornerRadius::same(8);
        v.extreme_bg_color = Color32::from_rgb(0x0b, 0x0d, 0x11);
        v.faint_bg_color = SURFACE;
        v.hyperlink_color = ACCENT_HI;
        v.selection.bg_fill = ACCENT.linear_multiply(0.55);
        v.selection.stroke = Stroke::new(1.0, TEXT);
        v.error_fg_color = RED_HI;
        v.warn_fg_color = AMBER;

        let r = CornerRadius::same(8);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        w.noninteractive.corner_radius = r;

        w.inactive.bg_fill = SURFACE_HI;
        w.inactive.weak_bg_fill = SURFACE_HI;
        w.inactive.bg_stroke = Stroke::NONE;
        w.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        w.inactive.corner_radius = r;

        w.hovered.bg_fill = Color32::from_rgb(0x2a, 0x30, 0x3d);
        w.hovered.weak_bg_fill = Color32::from_rgb(0x2a, 0x30, 0x3d);
        w.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x3a, 0x41, 0x52));
        w.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        w.hovered.corner_radius = r;
        w.hovered.expansion = 0.0;

        w.active.bg_fill = Color32::from_rgb(0x33, 0x3a, 0x4a);
        w.active.weak_bg_fill = Color32::from_rgb(0x33, 0x3a, 0x4a);
        w.active.bg_stroke = Stroke::new(1.0, ACCENT);
        w.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        w.active.corner_radius = r;
        w.active.expansion = 0.0;

        w.open.bg_fill = SURFACE_HI;
        w.open.weak_bg_fill = SURFACE_HI;
        w.open.corner_radius = r;
    });
}
