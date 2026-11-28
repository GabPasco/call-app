//! Dark theme: color tokens, type scale, spacing, and the egui style built from them.

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Margin, Shadow, Stroke, TextStyle, Theme, Vec2,
};

// Surfaces, darkest to lightest.
pub const BG: Color32 = Color32::from_rgb(0x0f, 0x11, 0x16);
pub const SURFACE: Color32 = Color32::from_rgb(0x17, 0x1a, 0x22);
pub const SURFACE_HI: Color32 = Color32::from_rgb(0x20, 0x24, 0x2e);
pub const SURFACE_HOVER: Color32 = Color32::from_rgb(0x2a, 0x30, 0x3d);
pub const SURFACE_ACTIVE: Color32 = Color32::from_rgb(0x33, 0x3a, 0x4a);
pub const INPUT_BG: Color32 = Color32::from_rgb(0x0b, 0x0d, 0x11);
pub const BORDER: Color32 = Color32::from_rgb(0x2a, 0x2f, 0x3b);
pub const BORDER_HI: Color32 = Color32::from_rgb(0x3a, 0x41, 0x52);

// Text. TEXT_WEAK is ~6:1 on SURFACE, so it stays readable for hints.
pub const TEXT: Color32 = Color32::from_rgb(0xe6, 0xe8, 0xee);
pub const TEXT_WEAK: Color32 = Color32::from_rgb(0x9a, 0xa2, 0xb5);
pub const TEXT_DISABLED: Color32 = Color32::from_rgb(0x60, 0x67, 0x78);

// Accents. Fills keep white button text at >= 4.5:1; *_HOVER is a little darker.
// *_HI / *_TEXT are the light versions for text and strokes on dark surfaces.
pub const ACCENT: Color32 = Color32::from_rgb(0x3b, 0x6e, 0xe6);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x32, 0x5f, 0xcf);
pub const ACCENT_HI: Color32 = Color32::from_rgb(0x74, 0x9e, 0xff);
pub const GREEN: Color32 = Color32::from_rgb(0x15, 0x80, 0x4a);
pub const GREEN_HOVER: Color32 = Color32::from_rgb(0x12, 0x6e, 0x40);
pub const GREEN_TEXT: Color32 = Color32::from_rgb(0x4a, 0xd8, 0x8c);
pub const RED: Color32 = Color32::from_rgb(0xd6, 0x3a, 0x40);
pub const RED_HOVER: Color32 = Color32::from_rgb(0xbd, 0x30, 0x36);
pub const RED_TEXT: Color32 = Color32::from_rgb(0xff, 0x7a, 0x7f);
pub const AMBER: Color32 = Color32::from_rgb(0xf5, 0xa5, 0x24);

/// Keyboard focus ring.
pub const FOCUS: Color32 = Color32::from_rgb(0xa9, 0xc4, 0xff);

// Radii.
pub const RADIUS: u8 = 12;
pub const RADIUS_SM: u8 = 8;

// Spacing scale.
pub const GAP: f32 = 12.0;
pub const GAP_LG: f32 = 20.0;

// Type scale.
pub const SIZE_TITLE: f32 = 24.0;
pub const SIZE_H2: f32 = 16.0;
pub const SIZE_SMALL: f32 = 12.5;

/// Height of regular buttons and inputs, so rows line up.
pub const CONTROL_H: f32 = 34.0;

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(Theme::Dark);
    ctx.style_mut_of(Theme::Dark, |style| {
        style.text_styles = [
            (TextStyle::Heading, FontId::proportional(SIZE_TITLE)),
            (TextStyle::Body, FontId::proportional(14.5)),
            (TextStyle::Button, FontId::proportional(14.5)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
            (TextStyle::Small, FontId::proportional(SIZE_SMALL)),
        ]
        .into();

        let s = &mut style.spacing;
        s.item_spacing = Vec2::new(8.0, 8.0);
        s.button_padding = Vec2::new(14.0, 7.0);
        s.interact_size.y = CONTROL_H;
        s.window_margin = Margin::same(20);
        s.menu_margin = Margin::same(8);
        s.combo_width = 280.0;
        s.text_edit_width = 260.0;
        s.slider_width = 220.0;
        s.icon_width = 18.0;
        s.icon_width_inner = 10.0;

        style.interaction.tooltip_delay = 0.35;

        let v = &mut style.visuals;
        v.dark_mode = true;
        v.override_text_color = None;
        v.panel_fill = BG;
        v.window_fill = SURFACE;
        v.window_stroke = Stroke::new(1.0, BORDER);
        v.window_corner_radius = CornerRadius::same(16);
        v.window_shadow = Shadow {
            offset: [0, 10],
            blur: 32,
            spread: 0,
            color: Color32::from_black_alpha(150),
        };
        v.popup_shadow = Shadow {
            offset: [0, 4],
            blur: 18,
            spread: 0,
            color: Color32::from_black_alpha(130),
        };
        v.menu_corner_radius = CornerRadius::same(RADIUS_SM);
        v.extreme_bg_color = INPUT_BG;
        v.text_edit_bg_color = Some(INPUT_BG);
        v.faint_bg_color = SURFACE;
        v.hyperlink_color = ACCENT_HI;
        v.selection.bg_fill = ACCENT.linear_multiply(0.6);
        v.selection.stroke = Stroke::new(1.5, TEXT);
        v.error_fg_color = RED_TEXT;
        v.warn_fg_color = AMBER;
        v.striped = false;

        let r = CornerRadius::same(RADIUS_SM);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        w.noninteractive.corner_radius = r;

        w.inactive.bg_fill = SURFACE_HI;
        w.inactive.weak_bg_fill = SURFACE_HI;
        w.inactive.bg_stroke = Stroke::new(1.0, BORDER);
        w.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        w.inactive.corner_radius = r;

        w.hovered.bg_fill = SURFACE_HOVER;
        w.hovered.weak_bg_fill = SURFACE_HOVER;
        w.hovered.bg_stroke = Stroke::new(1.0, BORDER_HI);
        w.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        w.hovered.corner_radius = r;
        w.hovered.expansion = 0.0;

        // egui uses the "active" look for pressed *and* keyboard-focused widgets,
        // so its stroke doubles as the focus ring.
        w.active.bg_fill = SURFACE_ACTIVE;
        w.active.weak_bg_fill = SURFACE_ACTIVE;
        w.active.bg_stroke = Stroke::new(2.0, FOCUS);
        w.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        w.active.corner_radius = r;
        w.active.expansion = 0.0;

        w.open.bg_fill = SURFACE_HI;
        w.open.weak_bg_fill = SURFACE_HI;
        w.open.bg_stroke = Stroke::new(1.0, BORDER_HI);
        w.open.corner_radius = r;
    });
}
