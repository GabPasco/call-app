//! Light and dark palettes, egui style construction, and window sizing constants.

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Margin, Shadow, Stroke, TextStyle, Theme, Vec2, vec2,
};

use crate::config::ThemeMode;

/// Colors and shape of the interface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    /// A dark palette (egui's dark style is built from it).
    pub dark: bool,
    pub bg: Color32,
    pub surface: Color32,
    pub raised: Color32,
    pub hover: Color32,
    pub border: Color32,
    /// Fill of text boxes.
    pub input: Color32,
    pub text: Color32,
    pub weak: Color32,
    pub accent: Color32,
    pub on_accent: Color32,
    /// The accent as text or a stroke on `bg` / `surface`.
    pub accent_text: Color32,
    /// Call / accept.
    pub go: Color32,
    pub on_go: Color32,
    pub go_text: Color32,
    /// Hang up / decline / muted.
    pub stop: Color32,
    pub stop_text: Color32,
    pub warn: Color32,
    pub focus: Color32,
    pub radius: u8,
}

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

/// Warm paper and coral: a light speed-dial board.
pub const LIGHT: Palette = Palette {
    dark: false,
    bg: rgb(0xf5f0e8),
    surface: rgb(0xfffdf9),
    raised: rgb(0xede5d9),
    hover: rgb(0xe4dacb),
    border: rgb(0xdfd4c4),
    input: Color32::WHITE,
    text: rgb(0x2a2420),
    weak: rgb(0x6c6157),
    accent: rgb(0xd94f38),
    on_accent: Color32::WHITE,
    accent_text: rgb(0xb83d28),
    go: rgb(0x23804f),
    on_go: Color32::WHITE,
    go_text: rgb(0x1d7044),
    stop: rgb(0xd23a3a),
    stop_text: rgb(0xb42727),
    warn: rgb(0x9a600f),
    focus: rgb(0x2a2420),
    radius: 22,
};

/// Warm charcoal and the same coral, lifted for contrast on dark surfaces.
pub const DARK: Palette = Palette {
    dark: true,
    bg: rgb(0x1c1916),
    surface: rgb(0x26221f),
    raised: rgb(0x312c28),
    hover: rgb(0x3c3631),
    border: rgb(0x4a423b),
    input: rgb(0x1e1b18),
    text: rgb(0xf3ece3),
    weak: rgb(0xb3a89c),
    accent: rgb(0xe05a43),
    on_accent: Color32::WHITE,
    accent_text: rgb(0xff8f78),
    go: rgb(0x288a56),
    on_go: Color32::WHITE,
    go_text: rgb(0x5fcf8f),
    stop: rgb(0xd8403d),
    stop_text: rgb(0xff8078),
    warn: rgb(0xe8ad55),
    focus: rgb(0xf3ece3),
    radius: 22,
};

impl Palette {
    /// The palette egui's `theme` style is built from.
    pub fn of(theme: Theme) -> &'static Palette {
        match theme {
            Theme::Light => &LIGHT,
            Theme::Dark => &DARK,
        }
    }
}

/// The palette of the theme in effect this pass (follows the OS under
/// [`ThemeMode::System`]). Cheap: a read of egui's options, no allocation.
pub fn palette(ctx: &egui::Context) -> &'static Palette {
    Palette::of(ctx.theme())
}

fn theme_preference(mode: ThemeMode) -> egui::ThemePreference {
    match mode {
        ThemeMode::System => egui::ThemePreference::System,
        ThemeMode::Light => egui::ThemePreference::Light,
        ThemeMode::Dark => egui::ThemePreference::Dark,
    }
}

/// The theme `mode` stands for right now, whether or not [`sync_theme`] has
/// applied it yet.
pub fn resolve_theme(ctx: &egui::Context, mode: ThemeMode) -> Theme {
    match mode {
        ThemeMode::Light => Theme::Light,
        ThemeMode::Dark => Theme::Dark,
        ThemeMode::System => {
            ctx.system_theme().unwrap_or_else(|| ctx.options(|o| o.fallback_theme))
        }
    }
}

/// Point egui at the light, dark or OS-matching style when `mode` differs from
/// `applied`. Both styles are built once by [`apply`], so this only flips egui's
/// preference; with `System`, egui switches styles itself when the OS theme
/// changes. Returns true when it changed something.
pub fn sync_theme(ctx: &egui::Context, mode: ThemeMode, applied: &mut Option<ThemeMode>) -> bool {
    if *applied == Some(mode) {
        return false;
    }
    ctx.set_theme(theme_preference(mode));
    *applied = Some(mode);
    ctx.request_repaint();
    true
}

/// Starting window size, in points.
pub const WINDOW_SIZE: Vec2 = vec2(468.0, 620.0);
/// Smallest window size, in points.
pub const WINDOW_MIN: Vec2 = vec2(380.0, 480.0);

/// Maximum tooltip wrap width for a window of `viewport_w` points, so long
/// tooltips never overflow past the edges of the compact window.
pub fn tooltip_width(viewport_w: f32) -> f32 {
    (viewport_w - 36.0).clamp(180.0, 320.0)
}

/// Linear mix of two premultiplied colors (`t` = 0 gives `a`).
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(
        l(a.r(), b.r()),
        l(a.g(), b.g()),
        l(a.b(), b.b()),
        l(a.a(), b.a()),
    )
}

/// A light-theme shadow alpha, heavier on a dark palette so elevation still reads.
pub fn shadow_alpha(pal: &Palette, light_alpha: u8) -> u8 {
    if pal.dark { light_alpha.saturating_mul(2).min(140) } else { light_alpha }
}

/// Build egui's light and dark styles from [`LIGHT`] and [`DARK`]. Rebuilds
/// fonts and visuals: call once at startup, never per frame. Which one is in
/// effect is chosen by [`sync_theme`].
pub fn apply(ctx: &egui::Context) {
    // Used under `System` only when the OS theme can't be read.
    ctx.options_mut(|o| o.fallback_theme = Theme::Light);
    for theme in [Theme::Light, Theme::Dark] {
        let pal = *Palette::of(theme);
        ctx.style_mut_of(theme, move |style| build_style(style, &pal));
    }
}

pub fn build_style(style: &mut egui::Style, pal: &Palette) {
    style.text_styles = [
        (TextStyle::Heading, FontId::proportional(21.0)),
        (TextStyle::Body, FontId::proportional(14.0)),
        (TextStyle::Button, FontId::proportional(14.0)),
        (TextStyle::Monospace, FontId::monospace(12.5)),
        (TextStyle::Small, FontId::proportional(12.0)),
    ]
    .into();

    let s = &mut style.spacing;
    s.item_spacing = vec2(8.0, 8.0);
    s.button_padding = vec2(12.0, 6.0);
    s.interact_size.y = 32.0;
    s.window_margin = Margin::same(18);
    s.menu_margin = Margin::same(6);
    s.combo_width = 220.0;
    s.text_edit_width = 220.0;
    s.slider_width = 150.0;
    s.icon_width = 18.0;
    s.icon_width_inner = 10.0;
    s.tooltip_width = tooltip_width(WINDOW_SIZE.x);
    style.interaction.tooltip_delay = 0.3;

    let v = &mut style.visuals;
    v.dark_mode = pal.dark;
    v.override_text_color = Some(pal.text);
    v.panel_fill = pal.bg;
    v.window_fill = pal.surface;
    v.window_stroke = Stroke::new(1.0, pal.border);
    v.window_corner_radius = CornerRadius::same(pal.radius);
    // Shadows need more weight to read on charcoal.
    let shadow_alpha = shadow_alpha(pal, 40);
    v.window_shadow = Shadow {
        offset: [0, 12],
        blur: 36,
        spread: 0,
        color: Color32::from_black_alpha(shadow_alpha),
    };
    v.popup_shadow = Shadow {
        offset: [0, 6],
        blur: 20,
        spread: 0,
        color: Color32::from_black_alpha(shadow_alpha),
    };
    v.menu_corner_radius = CornerRadius::same(pal.radius.min(12));
    v.extreme_bg_color = pal.input;
    v.text_edit_bg_color = Some(pal.input);
    v.code_bg_color = pal.raised;
    v.faint_bg_color = pal.surface;
    v.hyperlink_color = pal.accent_text;
    v.selection.bg_fill = pal.accent.gamma_multiply(0.3);
    v.selection.stroke = Stroke::new(1.5, pal.text);
    v.error_fg_color = pal.stop_text;
    v.warn_fg_color = pal.warn;
    v.striped = false;
    v.slider_trailing_fill = true;

    let r = CornerRadius::same(pal.radius.min(10));
    let w = &mut v.widgets;
    for (state, fill, stroke) in [
        (&mut w.noninteractive, pal.surface, pal.border),
        (&mut w.inactive, pal.raised, pal.border),
        (&mut w.hovered, pal.hover, mix(pal.border, pal.text, 0.25)),
        (&mut w.open, pal.raised, mix(pal.border, pal.text, 0.25)),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0, stroke);
        state.fg_stroke = Stroke::new(1.0, pal.text);
        state.corner_radius = r;
        state.expansion = 0.0;
    }
    // egui uses "active" for pressed and keyboard-focused widgets alike.
    w.active.bg_fill = pal.hover;
    w.active.weak_bg_fill = pal.hover;
    w.active.bg_stroke = Stroke::new(2.0, pal.focus);
    w.active.fg_stroke = Stroke::new(1.5, pal.text);
    w.active.corner_radius = r;
    w.active.expansion = 0.0;
}

#[cfg(test)]
mod tests {
    use super::super::test_util::{contrast, lum, run_pass};
    use super::*;

    // The window opens compact (under half the old 1000×720 one) but stays usable.
    const _: () = {
        assert!(WINDOW_SIZE.x >= WINDOW_MIN.x && WINDOW_SIZE.y >= WINDOW_MIN.y);
        assert!(WINDOW_MIN.x >= 300.0 && WINDOW_MIN.y >= 300.0);
        assert!(WINDOW_SIZE.x * WINDOW_SIZE.y < 1000.0 * 720.0 * 0.5);
    };

    #[test]
    fn palette_keeps_text_readable() {
        for p in [LIGHT, DARK] {
            let dark = p.dark;
            for bg in [p.bg, p.surface, p.raised, p.input] {
                assert!(contrast(p.text, bg) >= 7.0, "text, dark={dark}");
                assert!(contrast(p.weak, bg) >= 4.5, "weak text, dark={dark}");
            }
            for bg in [p.bg, p.surface] {
                for c in [p.accent_text, p.go_text, p.stop_text, p.warn] {
                    assert!(contrast(c, bg) >= 4.5, "colored text {c:?} on {bg:?}, dark={dark}");
                }
            }
            assert!(contrast(p.on_accent, p.accent) >= 3.0, "accent button, dark={dark}");
            assert!(contrast(p.on_go, p.go) >= 3.0, "call button, dark={dark}");
            assert!(contrast(Color32::WHITE, p.stop) >= 3.0, "hang-up button, dark={dark}");
            assert!(contrast(p.focus, p.surface) >= 7.0, "focus ring, dark={dark}");
            // Borders and raised fills separate from the surface without shouting.
            assert!(contrast(p.border, p.surface) >= 1.3, "border, dark={dark}");
        }
    }

    #[test]
    fn palettes_match_their_theme() {
        const { assert!(!LIGHT.dark && DARK.dark) };
        assert_eq!(*Palette::of(Theme::Light), LIGHT);
        assert_eq!(*Palette::of(Theme::Dark), DARK);
        // Same shape and coral family in both themes.
        assert_eq!(LIGHT.radius, DARK.radius);
        assert!(DARK.accent.r() > DARK.accent.g() && DARK.accent.r() > DARK.accent.b());
        assert!(lum(DARK.bg) < lum(DARK.surface) && lum(DARK.surface) < lum(DARK.raised));
        assert!(lum(LIGHT.bg) < lum(LIGHT.surface));
    }

    /// A context with both styles built, warmed up with the OS reporting `os`.
    fn themed_ctx(mode: ThemeMode, os: Option<Theme>) -> (egui::Context, Option<ThemeMode>) {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut applied = None;
        assert!(sync_theme(&ctx, mode, &mut applied));
        run_pass(&ctx, egui::RawInput { system_theme: os, ..Default::default() }, |_| {});
        (ctx, applied)
    }

    #[test]
    fn effective_theme_follows_preference_and_os() {
        for (mode, os, want) in [
            (ThemeMode::System, Some(Theme::Dark), DARK),
            (ThemeMode::System, Some(Theme::Light), LIGHT),
            // OS theme unknown: the light board, as before themes existed.
            (ThemeMode::System, None, LIGHT),
            (ThemeMode::Light, Some(Theme::Dark), LIGHT),
            (ThemeMode::Dark, Some(Theme::Light), DARK),
            (ThemeMode::Dark, None, DARK),
        ] {
            let (ctx, _) = themed_ctx(mode, os);
            assert_eq!(*palette(&ctx), want, "{mode:?} with OS {os:?}");
            assert_eq!(resolve_theme(&ctx, mode), ctx.theme(), "{mode:?} with OS {os:?}");
            let v = &ctx.global_style().visuals;
            assert_eq!(v.panel_fill, want.bg, "{mode:?} with OS {os:?}");
            assert_eq!(v.window_fill, want.surface);
            assert_eq!(v.text_edit_bg_color, Some(want.input));
            assert_eq!(v.dark_mode, want.dark);
        }
    }

    #[test]
    fn system_theme_switches_with_the_os_while_running() {
        let (ctx, mut applied) = themed_ctx(ThemeMode::System, Some(Theme::Light));
        assert_eq!(*palette(&ctx), LIGHT);
        // The OS flips to dark: the next pass picks the dark style, no re-apply needed.
        let mut seen = None;
        run_pass(&ctx, egui::RawInput { system_theme: Some(Theme::Dark), ..Default::default() }, |ui| {
            seen = Some(*palette(ui.ctx()));
        });
        assert_eq!(seen, Some(DARK));
        assert_eq!(ctx.global_style().visuals.panel_fill, DARK.bg);
        assert!(!sync_theme(&ctx, ThemeMode::System, &mut applied), "unchanged preference is a no-op");
        run_pass(&ctx, egui::RawInput { system_theme: Some(Theme::Light), ..Default::default() }, |_| {});
        assert_eq!(*palette(&ctx), LIGHT);
    }

    #[test]
    fn resolved_theme_does_not_wait_for_the_style() {
        // Started hidden in the tray: no style applied yet, but the icon must match.
        let ctx = egui::Context::default();
        apply(&ctx);
        run_pass(&ctx, egui::RawInput { system_theme: Some(Theme::Dark), ..Default::default() }, |_| {});
        assert_eq!(resolve_theme(&ctx, ThemeMode::Light), Theme::Light);
        assert_eq!(resolve_theme(&ctx, ThemeMode::Dark), Theme::Dark);
        assert_eq!(resolve_theme(&ctx, ThemeMode::System), Theme::Dark);
        // Back to System from a forced theme, before the next `sync_theme`.
        ctx.set_theme(egui::ThemePreference::Light);
        assert_eq!(resolve_theme(&ctx, ThemeMode::System), Theme::Dark);
    }

    #[test]
    fn theme_is_reapplied_only_when_the_preference_changes() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut applied = None;
        assert!(sync_theme(&ctx, ThemeMode::System, &mut applied));
        for _ in 0..3 {
            assert!(!sync_theme(&ctx, ThemeMode::System, &mut applied));
        }
        assert!(sync_theme(&ctx, ThemeMode::Dark, &mut applied));
        assert_eq!(applied, Some(ThemeMode::Dark));
        assert_eq!(ctx.options(|o| o.theme_preference), egui::ThemePreference::Dark);
        assert!(!sync_theme(&ctx, ThemeMode::Dark, &mut applied));
        // Switching never touches the built styles: both stay as `apply` made them.
        assert!(sync_theme(&ctx, ThemeMode::Light, &mut applied));
        assert_eq!(ctx.style_of(Theme::Dark).visuals.panel_fill, DARK.bg);
        assert_eq!(ctx.style_of(Theme::Light).visuals.panel_fill, LIGHT.bg);
        // Settings applied to every style (Reduce Motion, tooltip width) survive a switch.
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        assert!(sync_theme(&ctx, ThemeMode::Dark, &mut applied));
        assert_eq!(ctx.global_style().animation_time, 0.0);
    }

    #[test]
    fn mix_blends_linearly() {
        let a = Color32::from_rgb(0, 100, 200);
        let b = Color32::from_rgb(100, 200, 0);
        assert_eq!(mix(a, b, 0.0), a);
        assert_eq!(mix(a, b, 1.0), b);
        assert_eq!(mix(a, b, 0.5), Color32::from_rgb(50, 150, 100));
        assert_eq!(mix(a, b, 7.0), b);
        // Premultiplied translucent colors must NOT be double-premultiplied.
        let translucent = LIGHT.accent.gamma_multiply(0.14);
        assert_eq!(mix(Color32::TRANSPARENT, translucent, 1.0), translucent);
        assert_eq!(mix(Color32::TRANSPARENT, translucent, 0.0), Color32::TRANSPARENT);
        let mid = mix(Color32::TRANSPARENT, translucent, 0.5);
        assert!((mid.r() as i32 - translucent.r() as i32 / 2).abs() <= 1);
        assert!((mid.a() as i32 - translucent.a() as i32 / 2).abs() <= 1);
    }

    #[test]
    fn tooltip_width_fits_inside_window_min_and_default() {
        assert!(tooltip_width(WINDOW_MIN.x) <= WINDOW_MIN.x - 36.0);
        assert!(tooltip_width(WINDOW_SIZE.x) <= 320.0);
        assert!(tooltip_width(200.0) >= 180.0);
    }
}
