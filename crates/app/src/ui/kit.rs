//! The look of the app: a warm light and a warm dark palette, the egui styles
//! built from them, and the painted widgets (pill buttons, round buttons, chips,
//! switches, strips, menus, tabs) every screen is made of.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, Pos2, Rect, Response, RichText, Role,
    Sense, Shadow, Stroke, StrokeKind, TextStyle, Theme, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use crate::config::ThemeMode;
use crate::ui::widgets::{self, Icon};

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

// ---------------------------------------------------------------- motion & elevation

/// Cubic ease-out curve (`0..=1` -> `0..=1`): fast start, soft settle.
pub fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// True when subtle animations and spatial motion are enabled (Reduce Motion is off).
pub fn motion_on(ui: &Ui) -> bool {
    ui.style().animation_time > 0.0
}

/// Animation duration in seconds, or `0.0` when Reduce Motion is active.
pub fn anim_secs(ui: &Ui, secs: f32) -> f32 {
    if motion_on(ui) { secs } else { 0.0 }
}

/// Smooth `0..=1` hover factor with cubic ease-out. Stops repainting once settled.
pub fn hover_t(ui: &Ui, id: egui::Id, active: bool) -> f32 {
    ui.ctx().animate_bool_with_time_and_easing(
        id.with("hov"),
        active,
        anim_secs(ui, 0.11),
        egui::emath::easing::cubic_out,
    )
}

/// Fast `0..=1` press factor with cubic ease-out for tactile click feedback.
pub fn press_t(ui: &Ui, id: egui::Id, active: bool) -> f32 {
    ui.ctx().animate_bool_with_time_and_easing(
        id.with("prs"),
        active,
        anim_secs(ui, 0.06),
        egui::emath::easing::cubic_out,
    )
}

/// Smooth `0..=1` boolean toggle with cubic ease-out.
pub fn bool_t(ui: &Ui, id: egui::Id, active: bool, secs: f32) -> f32 {
    ui.ctx().animate_bool_with_time_and_easing(
        id,
        active,
        anim_secs(ui, secs),
        egui::emath::easing::cubic_out,
    )
}

/// Smooth scalar interpolation that respects Reduce Motion and stops when settled.
/// Use for discrete targets (e.g. progress bars), NOT continuously changing audio levels.
pub fn smooth_value(ui: &Ui, id: egui::Id, value: f32, secs: f32) -> f32 {
    ui.ctx()
        .animate_value_with_time(id, value, anim_secs(ui, secs))
}

#[derive(Clone, Copy)]
struct LevelEma {
    value: f32,
    last_time: f64,
}

/// Smooth a live audio level (`0..=1`) with fast attack and gentle release,
/// without ever requesting extra repaints (rides on the caller's existing tick).
/// Deadbands values below `0.02` to `0.0` and skips temp-data writes when idle.
pub fn smooth_level(ui: &Ui, id: egui::Id, raw: f32) -> f32 {
    let target = if raw < 0.02 { 0.0 } else { raw.clamp(0.0, 1.0) };
    let key = id.with("lvl_ema");
    if !motion_on(ui) {
        if ui.data(|d| d.get_temp::<LevelEma>(key).is_some()) {
            ui.data_mut(|d| d.remove::<LevelEma>(key));
        }
        return target;
    }
    let prev = ui.data(|d| d.get_temp::<LevelEma>(key));
    if target == 0.0 && prev.is_none() {
        return 0.0;
    }
    let now = ui.input(|i| i.time);
    let next = match prev {
        None => target,
        Some(p) => {
            let dt = ((now - p.last_time) as f32).clamp(0.0, 0.25);
            let tau = if target > p.value { 0.045 } else { 0.11 };
            let alpha = 1.0 - (-dt / tau).exp();
            p.value + (target - p.value) * alpha
        }
    };
    if next < 0.005 && target == 0.0 {
        ui.data_mut(|d| d.remove::<LevelEma>(key));
        0.0
    } else {
        ui.data_mut(|d| d.insert_temp(key, LevelEma { value: next, last_time: now }));
        next
    }
}

/// True while a [`smooth_level`] EMA for `id` is still decaying toward zero.
pub fn level_active(ui: &Ui, id: egui::Id) -> bool {
    ui.data(|d| d.get_temp::<LevelEma>(id.with("lvl_ema")).is_some())
}

#[derive(Clone, Copy)]
struct RevealState {
    last_pass: u64,
    started_at: f64,
}

/// One-shot entrance progress (`0.25..=1.0`, ease-out cubic) for a surface that just
/// appeared. Starts at `0.25` so frame 0 never flashes blank, resets automatically
/// after being absent for > 2 passes, requests no repaints once settled at `1.0`,
/// and returns `1.0` immediately with Reduce Motion.
pub fn reveal_t(ctx: &egui::Context, id: egui::Id, secs: f32) -> f32 {
    if ctx.global_style().animation_time == 0.0 || secs <= 0.0 {
        return 1.0;
    }
    let pass = ctx.cumulative_pass_nr();
    let now = ctx.input(|i| i.time);
    let started = ctx.data_mut(|d| {
        let state = match d.get_temp::<RevealState>(id) {
            Some(prev) if pass.saturating_sub(prev.last_pass) <= 2 => RevealState {
                last_pass: pass,
                started_at: prev.started_at,
            },
            _ => RevealState {
                last_pass: pass,
                started_at: now,
            },
        };
        d.insert_temp(id, state);
        state.started_at
    });
    let raw = ((now - started) as f32 / secs).clamp(0.0, 1.0);
    if raw < 1.0 {
        ctx.request_repaint();
        0.25 + 0.75 * ease_out_cubic(raw)
    } else {
        1.0
    }
}

/// Paint a soft elevation shadow behind `rect`.
pub fn paint_shadow(
    p: &egui::Painter,
    rect: Rect,
    radius: CornerRadius,
    offset_y: i8,
    blur: u8,
    alpha: u8,
) {
    if alpha == 0 {
        return;
    }
    let shadow = Shadow {
        offset: [0, offset_y],
        blur,
        spread: 0,
        color: Color32::from_black_alpha(alpha),
    };
    p.add(shadow.as_shape(rect, radius));
}

/// Show a pointing-hand cursor while an enabled interactive widget is hovered.
pub fn cursor_hand(ui: &Ui, resp: &Response) {
    if resp.hovered() && ui.is_enabled() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
}

/// Paint a dashed rounded rectangle outline without per-dash heap allocations.
pub fn paint_dashed_rect(
    p: &egui::Painter,
    rect: Rect,
    radius: f32,
    dash: f32,
    gap: f32,
    stroke: Stroke,
) {
    let r = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    // 4 quarter-circle corners (7 points each) + closing point = 29 points on the stack.
    let mut pts = [Pos2::ZERO; 29];
    let mut idx = 0;
    let corners = [
        (pos2(rect.right() - r, rect.top() + r), -90.0_f32, 0.0_f32),
        (pos2(rect.right() - r, rect.bottom() - r), 0.0, 90.0),
        (pos2(rect.left() + r, rect.bottom() - r), 90.0, 180.0),
        (pos2(rect.left() + r, rect.top() + r), 180.0, 270.0),
    ];
    for (center, a0_deg, a1_deg) in corners {
        for i in 0..=6 {
            let a = (a0_deg + (a1_deg - a0_deg) * i as f32 / 6.0).to_radians();
            pts[idx] = center + vec2(a.cos(), a.sin()) * r;
            idx += 1;
        }
    }
    pts[idx] = pts[0];

    let period = (dash + gap).max(1.0);
    let mut dist = 0.0_f32;
    for seg in pts.windows(2) {
        let (a, b) = (seg[0], seg[1]);
        let len = a.distance(b);
        if len < 1e-4 {
            continue;
        }
        let mut s = 0.0_f32;
        while s < len {
            let phase = (dist + s) % period;
            let drawing = phase < dash;
            let step = if drawing { dash - phase } else { period - phase }.min(len - s);
            if drawing {
                let p0 = a.lerp(b, s / len);
                let p1 = a.lerp(b, (s + step) / len);
                p.line_segment([p0, p1], stroke);
            }
            s += step;
        }
        dist += len;
    }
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

fn build_style(style: &mut egui::Style, pal: &Palette) {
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

/// A light-theme shadow alpha, heavier on a dark palette so elevation still reads.
pub fn shadow_alpha(pal: &Palette, light_alpha: u8) -> u8 {
    if pal.dark { light_alpha.saturating_mul(2).min(140) } else { light_alpha }
}

// ---------------------------------------------------------------- buttons

/// What a button means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Accent,
    Go,
    Stop,
    Plain,
    Ghost,
}

fn tone_colors_anim(pal: &Palette, tone: Tone, hov: f32, press: f32) -> (Color32, Color32, Stroke) {
    let shade = |c: Color32| {
        let h = mix(c, Color32::BLACK, 0.09 * hov);
        mix(h, Color32::BLACK, 0.10 * press)
    };
    match tone {
        Tone::Accent => (shade(pal.accent), pal.on_accent, Stroke::NONE),
        Tone::Go => (shade(pal.go), pal.on_go, Stroke::NONE),
        Tone::Stop => (shade(pal.stop), Color32::WHITE, Stroke::NONE),
        Tone::Plain => {
            let fill = mix(pal.raised, pal.hover, hov);
            let fill = mix(fill, pal.border, 0.45 * press);
            let border = mix(pal.border, pal.weak, 0.28 * hov);
            (fill, pal.text, Stroke::new(1.0, border))
        }
        Tone::Ghost => {
            let fill = if hov > 0.01 || press > 0.01 {
                let base = mix(pal.raised, pal.hover, press);
                base.gamma_multiply((hov * 0.92 + press * 0.08).clamp(0.0, 1.0))
            } else {
                Color32::TRANSPARENT
            };
            let fg = mix(pal.weak, pal.text, hov.max(press));
            (fill, fg, Stroke::NONE)
        }
    }
}

pub fn focus_ring(ui: &Ui, pal: &Palette, rect: Rect, radius: CornerRadius) {
    ui.painter().rect_stroke(
        rect.expand(2.5),
        radius + 3,
        Stroke::new(2.0, pal.focus),
        StrokeKind::Outside,
    );
}

/// An inset focus ring painted inside `rect`, for full-width rows inside `ScrollArea`s
/// or popups where an outer ring would be clipped by the container edges.
pub fn focus_ring_inset(ui: &Ui, pal: &Palette, rect: Rect, radius: CornerRadius) {
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(2.0, pal.focus),
        StrokeKind::Inside,
    );
}

fn pill_radius(h: f32) -> CornerRadius {
    CornerRadius::same((h / 2.0).clamp(0.0, 255.0) as u8)
}

/// Shared sizing metrics for [`button`] and [`button_width`].
fn button_metrics(h: f32, has_icon: bool, text_empty: bool) -> (f32, FontId, f32, f32, f32) {
    let h = h.max(24.0);
    let font = FontId::proportional(if h >= 40.0 { 15.0 } else { 14.0 });
    let icon_sz = (h * 0.45).clamp(14.0, 20.0);
    let icon_w = match (has_icon, text_empty) {
        (false, _) => 0.0,
        (true, true) => icon_sz,
        (true, false) => icon_sz + 7.0,
    };
    let pad = if text_empty { (h - icon_sz) / 2.0 } else { 16.0 };
    (h, font, icon_sz, icon_w, pad)
}

/// Minimum pill button width for `text` at height `h`, with optional leading icon.
pub fn button_width(ui: &Ui, has_icon: bool, text: &str, h: f32) -> f32 {
    let (_, font, _, icon_w, pad) = button_metrics(h, has_icon, text.is_empty());
    let text_w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER)
        .size()
        .x;
    text_w + icon_w + 2.0 * pad
}

/// A pill button with an optional leading icon. `size.y` is its height; `size.x`
/// its minimum width (0 to fit the text).
pub fn button(
    ui: &mut Ui,
    pal: &Palette,
    tone: Tone,
    icon: Option<Icon>,
    text: &str,
    size: Vec2,
) -> Response {
    let (h, font, icon_sz, icon_w, pad) = button_metrics(size.y, icon.is_some(), text.is_empty());
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER);
    let w = (galley.size().x + icon_w + 2.0 * pad).max(size.x);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let enabled = ui.is_enabled();
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, text));
    cursor_hand(ui, &resp);
    if ui.is_rect_visible(rect) {
        // A disabled `Ui` already fades its painter via `disabled_alpha`: no double-dimming.
        let hov = hover_t(ui, resp.id, resp.hovered() && enabled);
        let press = press_t(ui, resp.id, resp.is_pointer_button_down_on() && enabled);
        let (fill, fg, stroke) = tone_colors_anim(pal, tone, hov, press);
        let radius = pill_radius(h);
        let shift = if motion_on(ui) { press * 0.8 } else { 0.0 };
        let draw_rect = rect.translate(vec2(0.0, shift));
        let p = ui.painter();
        if enabled {
            match tone {
                Tone::Accent | Tone::Go | Tone::Stop => {
                    let alpha = (24.0 + 14.0 * hov - 18.0 * press).max(0.0) as u8;
                    paint_shadow(p, draw_rect, radius, 2, 10, alpha);
                }
                Tone::Plain if hov > 0.02 => {
                    let alpha = (14.0 * hov * (1.0 - press)).max(0.0) as u8;
                    paint_shadow(p, draw_rect, radius, 1, 8, alpha);
                }
                _ => {}
            }
        }
        p.rect(draw_rect, radius, fill, stroke, StrokeKind::Inside);
        let content = icon_w + galley.size().x;
        let mut x = draw_rect.center().x - content / 2.0;
        if let Some(i) = icon {
            let r = Rect::from_center_size(pos2(x + icon_sz / 2.0, draw_rect.center().y), Vec2::splat(icon_sz));
            widgets::paint_icon(p, r, i, fg);
            x += icon_w;
        }
        p.galley(pos2(x, draw_rect.center().y - galley.size().y / 2.0), galley, fg);
        if resp.has_focus() {
            focus_ring(ui, pal, draw_rect, radius);
        }
    }
    resp
}

/// A circular icon button. `level` (0..1) draws a live ring, e.g. the mic level.
pub fn round(
    ui: &mut Ui,
    pal: &Palette,
    icon: Icon,
    tone: Tone,
    diameter: f32,
    tip: &str,
    level: f32,
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(diameter), Sense::click());
    let enabled = ui.is_enabled();
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, tip));
    cursor_hand(ui, &resp);
    if ui.is_rect_visible(rect) {
        let hov = hover_t(ui, resp.id, resp.hovered() && enabled);
        let press = press_t(ui, resp.id, resp.is_pointer_button_down_on() && enabled);
        let (fill, fg, stroke) = tone_colors_anim(pal, tone, hov, press);
        let p = ui.painter();
        let shift = if motion_on(ui) { press * 0.7 } else { 0.0 };
        let shrink = if motion_on(ui) { press * 0.4 } else { 0.0 };
        let draw_rect = rect.translate(vec2(0.0, shift));
        let c = draw_rect.center();
        let r = diameter / 2.0 - shrink;
        let smooth_lvl = smooth_level(ui, resp.id, level);
        if smooth_lvl > 0.02 {
            let t = smooth_lvl.sqrt();
            p.circle_stroke(
                c,
                r + 3.5 + 3.0 * t,
                Stroke::new(3.5, pal.go_text.gamma_multiply(0.14 * t)),
            );
            p.circle_stroke(
                c,
                r + 2.0 + 2.2 * t,
                Stroke::new(2.2, pal.go_text.gamma_multiply(0.35 + 0.60 * t)),
            );
        }
        if enabled {
            match tone {
                Tone::Accent | Tone::Go | Tone::Stop => {
                    let alpha = (20.0 + 12.0 * hov - 14.0 * press).max(0.0) as u8;
                    paint_shadow(p, draw_rect, pill_radius(diameter), 2, 8, alpha);
                }
                Tone::Plain if hov > 0.02 => {
                    let alpha = (12.0 * hov * (1.0 - press)).max(0.0) as u8;
                    paint_shadow(p, draw_rect, pill_radius(diameter), 1, 6, alpha);
                }
                _ => {}
            }
        }
        p.circle(c, r, fill, stroke);
        let s = diameter * 0.44;
        widgets::paint_icon(p, Rect::from_center_size(c, Vec2::splat(s)), icon, fg);
        if resp.has_focus() {
            focus_ring(ui, pal, draw_rect, pill_radius(diameter));
        }
    }
    resp.on_hover_text(tip)
}

/// A small selectable pill, e.g. "1080p".
pub fn chip(ui: &mut Ui, pal: &Palette, text: &str, selected: bool) -> Response {
    let max_text = (ui.max_rect().width() - 22.0).max(40.0);
    let galley = ui.painter().layout_job(one_line(
        text,
        FontId::proportional(13.0),
        Color32::PLACEHOLDER,
        max_text,
    ));
    let size = vec2(galley.size().x + 22.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let enabled = ui.is_enabled();
    resp.widget_info(|| WidgetInfo::selected(Role::RadioButton, enabled, selected, text));
    cursor_hand(ui, &resp);
    if ui.is_rect_visible(rect) {
        let sel_t = bool_t(ui, resp.id.with("sel"), selected, 0.13);
        let hov = hover_t(ui, resp.id, resp.hovered() && enabled && !selected);
        let press = press_t(ui, resp.id, resp.is_pointer_button_down_on() && enabled);
        let base_fill = mix(pal.raised, pal.hover, hov);
        let fill = mix(base_fill, pal.accent, sel_t);
        let fill = mix(fill, Color32::BLACK, 0.07 * press);
        let fg = mix(mix(pal.weak, pal.text, hov), pal.on_accent, sel_t);
        let stroke = if sel_t > 0.95 {
            Stroke::NONE
        } else {
            Stroke::new(1.0, pal.border.gamma_multiply(1.0 - sel_t))
        };
        let shift = if motion_on(ui) { press * 0.6 } else { 0.0 };
        let draw_rect = rect.translate(vec2(0.0, shift));
        let radius = pill_radius(size.y);
        let p = ui.painter();
        if enabled && sel_t > 0.05 {
            paint_shadow(p, draw_rect, radius, 1, 6, (18.0 * sel_t) as u8);
        }
        p.rect(draw_rect, radius, fill, stroke, StrokeKind::Inside);
        p.galley(draw_rect.center() - galley.size() / 2.0, galley, fg);
        if resp.has_focus() {
            focus_ring(ui, pal, draw_rect, radius);
        }
    }
    resp
}

/// A one-line text box with a hint. Returns the TextEdit's response.
pub fn field(
    ui: &mut Ui,
    pal: &Palette,
    text: &mut String,
    hint: &str,
    width: f32,
    mono: bool,
    name: &str,
) -> Response {
    field_limited(ui, pal, text, hint, width, mono, name, None)
}

/// Like [`field`], with an optional maximum character count enforced by egui.
#[allow(clippy::too_many_arguments)]
pub fn field_limited(
    ui: &mut Ui,
    pal: &Palette,
    text: &mut String,
    hint: &str,
    width: f32,
    mono: bool,
    name: &str,
    char_limit: Option<usize>,
) -> Response {
    let enabled = ui.is_enabled();
    let mut te = egui::TextEdit::singleline(text)
        .hint_text(RichText::new(hint).color(pal.weak))
        .desired_width(width)
        .margin(Margin::symmetric(12, 9));
    if mono {
        te = te.font(TextStyle::Monospace);
    }
    if let Some(limit) = char_limit {
        te = te.char_limit(limit);
    }
    let resp = ui.add(te);
    let value = text.clone();
    resp.widget_info(|| WidgetInfo::text_edit(enabled, &value, &value, name));
    resp
}

/// A label on the left and an on/off switch on the right, full width.
pub fn switch(ui: &mut Ui, pal: &Palette, on: &mut bool, label: &str) -> Response {
    let w = ui.available_width();
    // A disabled `Ui` already fades its painter: no extra dimming here.
    let enabled = ui.is_enabled();
    let pad_x = 6.0;
    let text_w = (w - 52.0 - 2.0 * pad_x).max(60.0);
    let galley = ui.painter().layout(label.to_owned(), FontId::proportional(14.0), pal.text, text_w);
    let text_h = galley.size().y;
    let h = (text_h + 10.0).max(32.0);
    let (rect, mut resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let value = *on;
    resp.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, value, label));
    cursor_hand(ui, &resp);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hov = hover_t(ui, resp.id, resp.hovered() && enabled);
        let press = press_t(ui, resp.id, resp.is_pointer_button_down_on() && enabled);
        if hov > 0.01 {
            // Paint inside `rect` so a ScrollArea clip rect never squares off the corners.
            p.rect_filled(rect, CornerRadius::same(10), pal.raised.gamma_multiply(0.70 * hov));
        }
        let top = rect.center().y - text_h / 2.0;
        p.galley(pos2(rect.left() + pad_x, top), galley, pal.text);
        let track = Rect::from_center_size(pos2(rect.right() - pad_x - 18.0, rect.center().y), vec2(36.0, 20.0));
        let t = bool_t(ui, resp.id, value, 0.14);
        let off = mix(mix(pal.hover, pal.weak, 0.35), mix(pal.hover, pal.weak, 0.50), hov);
        let on_c = mix(pal.accent, mix(pal.accent, pal.text, 0.15), hov);
        p.rect_filled(track, pill_radius(20.0), mix(off, on_c, t));
        let stretch = if motion_on(ui) { press * 2.5 } else { 0.0 };
        let knob_w = 14.0 + stretch;
        let knob_x = egui::lerp((track.left() + 3.0 + knob_w / 2.0)..=(track.right() - 3.0 - knob_w / 2.0), t);
        let knob = Rect::from_center_size(pos2(knob_x, track.center().y), vec2(knob_w, 14.0));
        paint_shadow(p, knob, pill_radius(14.0), 1, 4, 42);
        p.rect_filled(knob, pill_radius(14.0), Color32::WHITE);
        if resp.has_focus() {
            focus_ring_inset(ui, pal, rect, CornerRadius::same(10));
        }
    }
    resp
}

// ---------------------------------------------------------------- surfaces & text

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
                                let label = egui::Label::new(RichText::new(text).size(13.0).color(pal.text))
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
                                        egui::Label::new(RichText::new(text).size(13.0).strong().color(pal.text)).wrap(),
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

/// The styled frame shared by context menus and click/right-click tile menus.
pub fn menu_frame(pal: &Palette) -> egui::Frame {
    egui::Frame::new()
        .fill(pal.surface)
        .stroke(Stroke::new(1.0, pal.border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(6))
        .shadow(Shadow {
            offset: [0, 6],
            blur: 20,
            spread: 0,
            color: Color32::from_black_alpha(shadow_alpha(pal, 36)),
        })
}

/// Shared popup builder for right-click context menus and click/right-click tile menus.
/// Uses `PopupKind::Menu` so egui enables Up/Down arrow navigation and focus return.
fn popup_menu<'a>(resp: &'a Response, pal: &Palette, open_on_click: bool) -> egui::Popup<'a> {
    let kbd_open = resp.has_focus()
        && resp.ctx.input_mut(|i| {
            i.consume_key(egui::Modifiers::SHIFT, egui::Key::F10)
        });
    let anchor_key = resp.id.with("popup_menu_pos");
    let open_cmd = if resp.secondary_clicked() {
        let pos = resp.interact_pointer_pos().unwrap_or_else(|| resp.rect.center());
        resp.ctx.data_mut(|d| d.insert_temp(anchor_key, Some(pos)));
        Some(egui::SetOpenCommand::Bool(true))
    } else if kbd_open || (open_on_click && resp.clicked()) {
        resp.ctx.data_mut(|d| d.insert_temp(anchor_key, Option::<Pos2>::None));
        Some(egui::SetOpenCommand::Toggle)
    } else if resp.clicked() {
        Some(egui::SetOpenCommand::Bool(false))
    } else {
        None
    };
    let pos = resp
        .ctx
        .data(|d| d.get_temp::<Option<Pos2>>(anchor_key).flatten());
    let mut popup = egui::Popup::from_response(resp)
        .kind(egui::PopupKind::Menu)
        .open_memory(open_cmd)
        .frame(menu_frame(pal));
    if let Some(p) = pos {
        popup = popup.anchor(egui::PopupAnchor::Position(p));
    }
    popup
}

/// A right-click menu for `resp`, opened at the pointer (or anchored to `resp` via
/// Shift+F10 when focused), in the app's menu look.
/// Fill it with [`menu_person`], [`menu_title`], [`menu_item`] and [`menu_separator`].
pub fn context_menu<'a>(resp: &'a Response, pal: &Palette) -> egui::Popup<'a> {
    popup_menu(resp, pal, false)
}

/// A menu for `resp` that opens on EITHER left-click (or Enter/Space) OR right-click
/// (or Shift+F10). Right-click always opens/moves to the exact click coordinate;
/// left-click and keyboard anchor cleanly to the tile.
pub fn tile_menu<'a>(resp: &'a Response, pal: &Palette) -> egui::Popup<'a> {
    popup_menu(resp, pal, true)
}

/// Inside padding of menu rows, so headings and items line up.
const MENU_PAD: f32 = 10.0;

/// A menu heading: someone's avatar, name and a dim line under it.
pub fn menu_person(ui: &mut Ui, pal: &Palette, name: &str, id: &str, sub: &str) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 48.0), Sense::hover());
    let p = ui.painter();
    let d = 30.0;
    let c = pos2(rect.left() + MENU_PAD + d / 2.0, rect.center().y);
    paint_avatar(p, c, d, name, id, 0.0, pal.go_text);
    let x = c.x + d / 2.0 + 10.0;
    let text_w = (rect.right() - MENU_PAD - x).max(20.0);
    let line = |text: &str, size: f32, color: Color32| {
        p.layout_job(one_line(text, FontId::proportional(size), color, text_w))
    };
    let top = line(name, 14.5, pal.text);
    let bottom = line(sub, 12.0, pal.weak);
    let y = rect.center().y - (top.size().y + bottom.size().y) / 2.0;
    let top_h = top.size().y;
    p.galley(pos2(x, y), top, pal.text);
    p.galley(pos2(x, y + top_h), bottom, pal.weak);
    resp
}

/// A small dim heading inside a menu.
pub fn menu_title(ui: &mut Ui, pal: &Palette, text: &str) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 28.0), Sense::hover());
    ui.painter().text(
        pos2(rect.left() + MENU_PAD, rect.center().y),
        Align2::LEFT_CENTER,
        text.to_uppercase(),
        FontId::proportional(11.0),
        pal.weak,
    );
}

/// A thin line between groups of menu items.
pub fn menu_separator(ui: &mut Ui, pal: &Palette) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 9.0), Sense::hover());
    ui.painter().hline(
        (rect.left() + 4.0)..=(rect.right() - 4.0),
        rect.center().y,
        Stroke::new(1.0, pal.border),
    );
}

/// A full-width menu row: an icon (or its empty slot), a label and a soft hover
/// highlight. Rows sit flush against each other.
pub fn menu_item(ui: &mut Ui, pal: &Palette, icon: Option<Icon>, label: &str, color: Color32) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
    let enabled = ui.is_enabled();
    resp.widget_info(|| WidgetInfo::labeled(Role::MenuItem, enabled, label));
    cursor_hand(ui, &resp);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let radius = CornerRadius::same(9);
        let hov = hover_t(ui, resp.id, (resp.hovered() || resp.has_focus()) && enabled);
        let press = press_t(ui, resp.id, resp.is_pointer_button_down_on() && enabled);
        if hov > 0.01 || press > 0.01 {
            let fill = mix(pal.hover, pal.border, 0.35 * press);
            p.rect_filled(rect, radius, fill.gamma_multiply(hov.max(press)));
        }
        if let Some(icon) = icon {
            let r = Rect::from_center_size(pos2(rect.left() + MENU_PAD + 8.0, rect.center().y), Vec2::splat(16.0));
            widgets::paint_icon(p, r, icon, color);
        }
        let x = rect.left() + MENU_PAD + 16.0 + 10.0;
        let g = p.layout_job(one_line(label, FontId::proportional(14.0), color, (rect.right() - MENU_PAD - x).max(20.0)));
        let elided = g.elided;
        p.galley(pos2(x, rect.center().y - g.size().y / 2.0), g, color);
        if resp.has_focus() {
            focus_ring_inset(ui, pal, rect, radius);
        }
        if elided {
            return resp.on_hover_text(label);
        }
    }
    resp
}

#[derive(Clone, Copy)]
struct SegIndicator {
    last_pass: u64,
    /// Normalized start `(left_frac, width_frac)` within the track's inner span.
    from_x: f32,
    from_w: f32,
    to: usize,
    started_at: f64,
}

/// Advance the sliding indicator for a segmented control: snaps cleanly on initial
/// open, after being absent (> 2 passes), or with Reduce Motion; glides smoothly
/// with cubic ease-out when `sel` changes (including mid-flight retargets without
/// teleporting), with zero resize lag.
fn seg_indicator_rect(ui: &Ui, id: egui::Id, rects: &[Rect], sel: usize) -> Rect {
    let target = rects[sel];
    let dur = anim_secs(ui, 0.16);
    if dur <= 0.0 || rects.is_empty() {
        return target;
    }
    let track_left = rects[0].left();
    let track_w = (rects.last().unwrap().right() - track_left).max(1.0);
    let norm = |r: Rect| ((r.left() - track_left) / track_w, r.width() / track_w);
    let (tx, tw) = norm(target);

    let ctx = ui.ctx();
    let pass = ctx.cumulative_pass_nr();
    let now = ctx.input(|i| i.time);
    let state = ctx.data_mut(|d| {
        let next = match d.get_temp::<SegIndicator>(id) {
            Some(prev) if pass.saturating_sub(prev.last_pass) <= 2 => {
                if prev.to == sel {
                    SegIndicator { last_pass: pass, ..prev }
                } else {
                    // Start the new glide from the indicator's exact current mid-flight
                    // normalized position so rapid retargeting never teleports.
                    let prev_target = norm(rects[prev.to.min(rects.len() - 1)]);
                    let prev_raw = ((now - prev.started_at) as f32 / dur).clamp(0.0, 1.0);
                    let prev_t = ease_out_cubic(prev_raw);
                    let cur_x = egui::lerp(prev.from_x..=prev_target.0, prev_t);
                    let cur_w = egui::lerp(prev.from_w..=prev_target.1, prev_t);
                    SegIndicator {
                        last_pass: pass,
                        from_x: cur_x,
                        from_w: cur_w,
                        to: sel,
                        started_at: now,
                    }
                }
            }
            // First appearance or reopened after being hidden: snap immediately.
            _ => SegIndicator {
                last_pass: pass,
                from_x: tx,
                from_w: tw,
                to: sel,
                started_at: now - dur as f64,
            },
        };
        d.insert_temp(id, next);
        next
    });
    let raw = ((now - state.started_at) as f32 / dur).clamp(0.0, 1.0);
    if raw < 1.0 {
        ctx.request_repaint();
    }
    let t = ease_out_cubic(raw);
    let x = track_left + egui::lerp(state.from_x..=tx, t) * track_w;
    let w = egui::lerp(state.from_w..=tw, t) * track_w;
    Rect::from_min_size(pos2(x, target.top()), vec2(w, target.height()))
}

/// Room around a label inside a segment, and the narrowest a segment gets.
const SEG_LABEL_PAD: f32 = 24.0;
const SEG_MIN_W: f32 = 56.0;

/// The narrowest a segment can be so the longest of its row's labels
/// (`label_ws` wide) is readable.
fn seg_min_width(label_ws: &[f32]) -> f32 {
    (label_ws.iter().copied().fold(0.0, f32::max) + SEG_LABEL_PAD).max(SEG_MIN_W).ceil()
}

/// Segment widths for labels `label_ws` wide: whole pixels adding up to
/// `avail`, but never narrower than the longest label needs (then the control
/// overflows rather than clipping its text). Segments are always equal, so the
/// lit pill keeps one size as it slides and short labels don't make small
/// targets.
fn seg_widths(label_ws: &[f32], avail: f32) -> Vec<f32> {
    let n = label_ws.len().max(1);
    even_split(avail.max(seg_min_width(label_ws) * n as f32), n)
}

/// A row of equal choices joined into one pill, one of them lit (`selected`),
/// filling the available width. Returns the index clicked or chosen with
/// Left/Right arrow keys this frame.
pub fn segmented(ui: &mut Ui, pal: &Palette, name: &str, items: &[String], selected: Option<usize>) -> Option<usize> {
    segmented_with(ui, pal, name, items, selected, Role::RadioButton, None, None)
}

/// Like [`segmented`], with hover tooltips attached directly to each segment
/// (so interactive segments don't swallow an outer container's tooltip).
pub fn segmented_tip(
    ui: &mut Ui,
    pal: &Palette,
    name: &str,
    items: &[String],
    selected: Option<usize>,
    tip: &str,
    disabled_tip: Option<&str>,
) -> Option<usize> {
    segmented_with(ui, pal, name, items, selected, Role::RadioButton, Some(tip), disabled_tip)
}

/// A [`segmented`] row used as a tab bar.
pub fn tabs(ui: &mut Ui, pal: &Palette, name: &str, items: &[String], selected: usize) -> Option<usize> {
    segmented_with(ui, pal, name, items, Some(selected), Role::Tab, None, None)
}

#[allow(clippy::too_many_arguments)]
fn segmented_with(
    ui: &mut Ui,
    pal: &Palette,
    name: &str,
    items: &[String],
    selected: Option<usize>,
    role: Role,
    tip: Option<&str>,
    disabled_tip: Option<&str>,
) -> Option<usize> {
    let font = FontId::proportional(13.0);
    let (h, pad) = (32.0, 3.0);
    let galleys: Vec<_> = items
        .iter()
        .map(|t| ui.painter().layout_no_wrap(t.clone(), font.clone(), Color32::PLACEHOLDER))
        .collect();
    let label_ws: Vec<f32> = galleys.iter().map(|g| g.size().x).collect();
    let widths = seg_widths(&label_ws, ui.available_width() - 2.0 * pad);
    let total = widths.iter().sum::<f32>() + 2.0 * pad;
    let (rect, _) = ui.allocate_exact_size(vec2(total, h), Sense::hover());
    let enabled = ui.is_enabled();
    let p = ui.painter().clone();
    p.rect(rect, pill_radius(h), pal.raised, Stroke::new(1.0, pal.border), StrokeKind::Inside);

    // Precompute each segment rect and interact first so hover/click/arrow states are known.
    let seg_h = h - 2.0 * pad;
    let seg_radius = pill_radius(seg_h);
    let mut rects = Vec::with_capacity(items.len());
    let mut resps = Vec::with_capacity(items.len());
    let mut x = rect.left() + pad;
    let mut picked = None;
    let mut focused_idx = None;
    for (i, &w) in widths.iter().enumerate() {
        let r = Rect::from_min_size(pos2(x, rect.top() + pad), vec2(w, seg_h));
        x += w;
        let mut resp = ui.interact(r, ui.scope_id().with((name, i)), Sense::click());
        let on = selected == Some(i);
        let label = format!("{name}: {}", items[i]);
        resp.widget_info(|| WidgetInfo::selected(role, enabled, on, &label));
        cursor_hand(ui, &resp);
        if let Some(t) = tip {
            resp = resp.on_hover_text(t);
        }
        if let Some(dt) = disabled_tip {
            resp = resp.on_disabled_hover_text(dt);
        }
        if resp.clicked() {
            picked = Some(i);
        }
        if resp.has_focus() {
            focused_idx = Some(i);
        }
        rects.push(r);
        resps.push(resp);
    }

    // Left / Right arrow keys move across segments when one has keyboard focus.
    // Lock horizontal arrows on the focused segment so egui's cardinal focus
    // doesn't step a second time on top of our wrap-around selection move.
    if enabled && !resps.is_empty() && let Some(fi) = focused_idx {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                resps[fi].id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    ..Default::default()
                },
            );
        });
        let dir = ui.input_mut(|i| {
            if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight) {
                Some(1isize)
            } else if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft) {
                Some(-1isize)
            } else {
                None
            }
        });
        if let Some(d) = dir {
            let n = resps.len() as isize;
            let next = (fi as isize + d).rem_euclid(n) as usize;
            resps[next].request_focus();
            picked = Some(next);
        }
    }

    // Paint against `active` (`picked.or(selected)`) so clicks and arrow moves render
    // the new selection on the exact same frame (no 1-frame lag or stale paint under Reduce Motion).
    let active = picked.or(selected);

    // Compute hover factor once per segment and paint subtle unselected hover fills.
    let mut hovs = Vec::with_capacity(rects.len());
    for (i, (r, resp)) in rects.iter().zip(&resps).enumerate() {
        let on = active == Some(i);
        let hov = hover_t(ui, resp.id, resp.hovered() && enabled && !on);
        if hov > 0.01 {
            p.rect_filled(*r, seg_radius, pal.hover.gamma_multiply(hov));
        }
        hovs.push(hov);
    }

    // Smooth sliding active indicator pill (resize-safe, snaps on initial open).
    if let Some(sel) = active.filter(|&s| s < rects.len()) {
        let ind = seg_indicator_rect(ui, ui.scope_id().with((name, "indicator")), &rects, sel);
        if enabled {
            paint_shadow(&p, ind, seg_radius, 1, 6, 28);
        }
        p.rect_filled(ind, seg_radius, pal.accent);
    }

    // Labels and focus rings on top of the sliding indicator.
    for (i, (((g, r), resp), hov)) in galleys.into_iter().zip(&rects).zip(&resps).zip(hovs).enumerate() {
        let on = active == Some(i);
        let sel_t = bool_t(ui, resp.id.with("sel"), on, 0.14);
        let fg = mix(mix(pal.weak, pal.text, hov), pal.on_accent, sel_t);
        p.galley(r.center() - g.size() / 2.0, g, fg);
        if resp.has_focus() {
            focus_ring(ui, pal, *r, seg_radius);
        }
    }
    picked
}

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

/// A sleek thin progress bar (`progress` in `0.0..=1.0`) with smooth fill motion.
pub fn progress_bar(ui: &mut Ui, pal: &Palette, id_salt: &str, progress: f32) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 6.0), Sense::hover());
    let target = progress.clamp(0.0, 1.0);
    resp.widget_info(|| {
        WidgetInfo::labeled(
            Role::ProgressIndicator,
            true,
            format!("{:.0}%", target * 100.0),
        )
    });
    let p = ui.painter();
    let r = CornerRadius::same(3);
    p.rect_filled(rect, r, pal.raised);
    let cur = smooth_value(ui, ui.scope_id().with(id_salt), target, 0.18);
    if cur > 0.005 {
        let fill_w = (rect.width() * cur).clamp(6.0_f32.min(rect.width()), rect.width());
        let fill = Rect::from_min_size(rect.min, vec2(fill_w, rect.height()));
        p.rect_filled(fill, r, pal.accent);
    }
    resp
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
pub fn row<R>(ui: &mut Ui, pal: &Palette, label: &str, label_w: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.horizontal(|ui| {
        let (rect, resp) = ui.allocate_exact_size(vec2(label_w, 30.0), Sense::hover());
        // One line, cut with "…" (hover for the rest) so long names can't push the row.
        let g = ui.painter().layout_job(one_line(label, FontId::proportional(13.0), pal.weak, label_w - 6.0));
        let elided = g.elided;
        ui.painter().galley(pos2(rect.left(), rect.center().y - g.size().y / 2.0), g, pal.weak);
        if elided {
            resp.on_hover_text(label);
        }
        add(ui)
    })
    .inner
}

/// `text` on one line, cut with "…" past `width`.
pub fn one_line(text: &str, font: FontId, color: Color32, width: f32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(10.0));
    job
}

/// A key cap, e.g. "Ctrl+M", with a subtle bottom bevel.
pub fn kbd(ui: &mut Ui, pal: &Palette, keys: &str) -> Response {
    let g = ui.painter().layout_no_wrap(keys.to_owned(), FontId::monospace(11.5), pal.text);
    let (rect, resp) = ui.allocate_exact_size(g.size() + vec2(12.0, 7.0), Sense::hover());
    let p = ui.painter();
    let r = CornerRadius::same(6);
    // Subtle 1.5 px keycap bottom lip.
    p.rect_filled(rect.translate(vec2(0.0, 1.5)), r, pal.border);
    p.rect(rect, r, pal.surface, Stroke::new(1.0, pal.border), StrokeKind::Inside);
    p.galley(rect.min + vec2(6.0, 3.0), g, pal.text);
    resp
}

/// A thin live level meter (0..1): smoothly eased green, amber near the top, red at peak.
pub fn meter(ui: &mut Ui, pal: &Palette, level: f32, muted: bool) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 7.0), Sense::hover());
    let pct = (level.clamp(0.0, 1.0) * 100.0).round();
    resp.widget_info(|| {
        WidgetInfo::labeled(
            Role::ProgressIndicator,
            true,
            if muted { format!("Microphone level {pct:.0}% (muted)") } else { format!("Microphone level {pct:.0}%") },
        )
    });
    let p = ui.painter();
    let r = CornerRadius::same(4);
    p.rect(rect, r, pal.raised, Stroke::new(0.5, pal.border), StrokeKind::Inside);
    let t = smooth_level(ui, resp.id, level).sqrt();
    if t > 0.01 {
        let fill_w = (rect.width() * t).clamp(6.0_f32.min(rect.width()), rect.width());
        let fill = Rect::from_min_size(rect.min, vec2(fill_w, rect.height()));
        let c = if muted {
            pal.weak
        } else if t > 0.85 {
            mix(pal.warn, pal.stop_text, ((t - 0.85) / 0.15).clamp(0.0, 1.0))
        } else if t > 0.60 {
            mix(pal.go_text, pal.warn, ((t - 0.60) / 0.25).clamp(0.0, 1.0))
        } else {
            pal.go_text
        };
        p.rect_filled(fill, r, c);
    }
    resp
}

// ---------------------------------------------------------------- people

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
    p.circle_stroke(center, (r - 0.75).max(1.0), Stroke::new(1.5, Color32::from_white_alpha(44)));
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

/// A status dot with a label, no background. When `pulse` is true (e.g.
/// "Connecting…"), a subtle halo breathes around the dot (static with Reduce Motion).
pub fn dot_label(ui: &mut Ui, color: Color32, text: &str, text_color: Color32) -> Response {
    dot_label_ex(ui, color, text, text_color, false)
}

pub fn dot_label_pulsing(ui: &mut Ui, color: Color32, text: &str, text_color: Color32, pulse: bool) -> Response {
    dot_label_ex(ui, color, text, text_color, pulse)
}

fn dot_label_ex(ui: &mut Ui, color: Color32, text: &str, text_color: Color32, pulse: bool) -> Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
        let p = ui.painter();
        if pulse && motion_on(ui) {
            let t = ui.input(|i| i.time) as f32;
            let wave = 0.5 - 0.5 * (t * 3.2).cos();
            // Max radius 5.8 px stays cleanly inside the 12x12 allocated box.
            p.circle_filled(r.center(), 3.6 + 2.2 * wave, color.gamma_multiply(0.14 + 0.22 * (1.0 - wave)));
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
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

// ---------------------------------------------------------------- sheets

/// Padding inside a sheet's frame.
const SHEET_MARGIN: i8 = 18;

/// The part of the window sheets are laid out in: all of it but the custom
/// title bar, which stays above (and usable over) every sheet.
pub fn sheet_bounds(ctx: &egui::Context) -> Rect {
    let mut r = ctx.content_rect();
    r.min.y = (r.min.y + super::chrome::top_inset(ctx)).min(r.max.y);
    r
}

/// A modal sheet (picker, invite, settings…) centered in [`sheet_bounds`], with
/// a subtle fade-in entrance (instant with Reduce Motion).
pub fn sheet<R>(
    ctx: &egui::Context,
    pal: &Palette,
    id: &str,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> egui::ModalResponse<R> {
    let modal_id = egui::Id::unique(id);
    let t = reveal_t(ctx, modal_id.with("reveal"), 0.14);
    let mut shadow = ctx.global_style().visuals.window_shadow;
    shadow.color = shadow.color.gamma_multiply(t);
    // A dark board needs a deeper dim for the sheet to stand apart.
    let backdrop = if pal.dark { 120.0 } else { 76.0 };
    // The default area is anchored at the center of its constrain rect.
    let area = egui::Modal::default_area(modal_id).constrain_to(sheet_bounds(ctx));
    egui::Modal::new(modal_id)
        .area(area)
        .frame(
            egui::Frame::new()
                .fill(pal.surface.gamma_multiply(t))
                .stroke(Stroke::new(1.0, pal.border.gamma_multiply(t)))
                .corner_radius(CornerRadius::same(pal.radius))
                .inner_margin(Margin::same(SHEET_MARGIN))
                .shadow(shadow),
        )
        .backdrop_color(Color32::from_black_alpha((backdrop * t) as u8))
        .show(ctx, |ui| {
            ui.multiply_opacity(t);
            ui.set_width(width);
            add(ui)
        })
}

/// Title row of a sheet with a close button. True when closed.
pub fn sheet_header(ui: &mut Ui, pal: &Palette, title: &str, extra: Option<&str>) -> bool {
    let mut close = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).size(18.0).strong().color(pal.text));
        if let Some(e) = extra {
            ui.label(weak(pal, e));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if round(ui, pal, Icon::Close, Tone::Ghost, 30.0, "Close (Esc)", 0.0).clicked() {
                close = true;
            }
        });
    });
    ui.add_space(4.0);
    close
}

/// Sheet width for the current window: `max` at most, never past the edges.
pub fn sheet_width(ctx: &egui::Context, max: f32) -> f32 {
    // Leave ~20 px of backdrop each side once the frame's margins are added.
    (ctx.content_rect().width() - 40.0 - 2.0 * SHEET_MARGIN as f32).clamp(260.0, max)
}

/// `total` split into `n` whole-pixel parts that add back up to `total` (floored).
fn even_split(total: f32, n: usize) -> Vec<f32> {
    let n = n.max(1);
    let total = total.max(0.0).floor();
    let base = (total / n as f32).floor();
    let extra = (total - base * n as f32) as usize;
    (0..n).map(|i| base + if i < extra { 1.0 } else { 0.0 }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lum(c: Color32) -> f32 {
        let f = |v: u8| {
            let v = v as f32 / 255.0;
            if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn even_split_uses_every_whole_pixel() {
        assert_eq!(even_split(10.0, 4), vec![3.0, 3.0, 2.0, 2.0]);
        assert_eq!(even_split(392.7, 4).iter().sum::<f32>(), 392.0);
        assert_eq!(even_split(-5.0, 2), vec![0.0, 0.0]);
        assert_eq!(even_split(7.0, 0), vec![7.0]);
    }

    #[test]
    fn segments_are_equal_and_fit_their_labels() {
        let labels = [40.0, 31.5, 28.0]; // "System", "Light", "Dark"
        let fill = seg_widths(&labels, 301.0);
        assert_eq!(fill.iter().sum::<f32>(), 301.0, "fill spans the row");
        assert!(fill.iter().all(|&w| (w - fill[0]).abs() <= 1.0), "equal to the pixel: {fill:?}");
        // Too narrow to fill: keep every label readable instead of squeezing.
        assert_eq!(seg_widths(&labels, 100.0), vec![64.0; 3]);
        // Very short labels still make comfortable targets.
        assert_eq!(seg_widths(&[8.0, 9.0], 0.0), vec![SEG_MIN_W; 2]);
    }

    #[test]
    fn sheets_stay_below_the_custom_title_bar() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 500.0));
        let mut sheet_rect = Rect::NOTHING;
        for t in 0..4 {
            let input = egui::RawInput {
                time: Some(t as f64),
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let r = sheet(ui.ctx(), &LIGHT, "test_sheet", 300.0, |ui| ui.add_space(300.0));
                sheet_rect = r.response.rect;
            });
            out.textures_delta.clear();
        }
        let inset = crate::ui::chrome::top_inset(&ctx);
        assert_eq!(inset, if crate::ui::chrome::CUSTOM_TITLE_BAR { crate::ui::chrome::BAR_H } else { 0.0 });
        assert!(sheet_rect.top() >= inset, "sheet {sheet_rect:?} under the bar ({inset})");
        // Centered in the room below the bar, not in the whole window.
        let mid = (inset + screen.bottom()) / 2.0;
        assert!((sheet_rect.center().y - mid).abs() <= 1.0, "sheet {sheet_rect:?}, room center {mid}");
        assert_eq!(sheet_bounds(&ctx).top(), inset);

        // Tiny / minimized window: sheet_bounds stays non-inverted.
        let mut tiny = ctx.run_ui(
            egui::RawInput {
                time: Some(5.0),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(0.0, 10.0))),
                ..Default::default()
            },
            |ui| {
                let b = sheet_bounds(ui.ctx());
                assert!(b.min.y <= b.max.y && b.height() >= 0.0, "inverted bounds {b:?}");
            },
        );
        tiny.textures_delta.clear();
    }

    #[test]
    fn switch_knob_stands_out_on_both_tracks() {
        for p in [LIGHT, DARK] {
            let off = mix(p.hover, p.weak, 0.35);
            // The off track shows on the sheet, and the white knob shows on both tracks.
            assert!(contrast(off, p.surface) >= 2.0, "off track on surface, dark={}", p.dark);
            assert!(contrast(Color32::WHITE, off) >= 2.0, "knob on off track, dark={}", p.dark);
            assert!(contrast(Color32::WHITE, p.accent) >= 3.0, "knob on on track, dark={}", p.dark);
        }
        // The light board keeps its original rule: the off track is darker than hover.
        let off = mix(LIGHT.hover, LIGHT.weak, 0.35);
        assert!(contrast(Color32::WHITE, off) > contrast(Color32::WHITE, LIGHT.hover));
    }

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

    // The window opens compact (under half the old 1000×720 one) but stays usable.
    const _: () = {
        assert!(WINDOW_SIZE.x >= WINDOW_MIN.x && WINDOW_SIZE.y >= WINDOW_MIN.y);
        assert!(WINDOW_MIN.x >= 300.0 && WINDOW_MIN.y >= 300.0);
        assert!(WINDOW_SIZE.x * WINDOW_SIZE.y < 1000.0 * 720.0 * 0.5);
    };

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
    fn ease_out_cubic_is_monotonic_and_clamped() {
        assert_eq!(ease_out_cubic(-0.5), 0.0);
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert_eq!(ease_out_cubic(2.0), 1.0);
        // Fast start: midpoint is well above 0.5 (1 - 0.5^3 = 0.875).
        assert!((ease_out_cubic(0.5) - 0.875).abs() < 1e-5);
        assert!(ease_out_cubic(0.25) < ease_out_cubic(0.5));
        assert!(ease_out_cubic(0.5) < ease_out_cubic(0.75));
    }

    #[test]
    fn animated_button_tones_preserve_contrast() {
        let tones = [
            (Tone::Accent, 3.0),
            (Tone::Go, 3.0),
            (Tone::Stop, 3.0),
            (Tone::Plain, 7.0),
        ];
        for p in [LIGHT, DARK] {
            for (tone, min_ratio) in tones {
                for hov in [0.0, 0.5, 1.0] {
                    for press in [0.0, 1.0] {
                        let (fill, fg, _) = tone_colors_anim(&p, tone, hov, press);
                        assert!(
                            contrast(fg, fill) >= min_ratio,
                            "dark={} tone={tone:?} hov={hov} press={press} contrast={}",
                            p.dark,
                            contrast(fg, fill)
                        );
                    }
                }
            }
        }
    }

    /// Run one headless pass, returning whether an immediate repaint was requested.
    fn run_pass(ctx: &egui::Context, input: egui::RawInput, f: impl FnMut(&mut Ui)) -> bool {
        let mut out = ctx.run_ui(input, f);
        out.textures_delta.clear();
        out.viewport_output
            .values()
            .any(|v| v.repaint_delay.is_zero())
    }

    /// A fresh `egui::Context` warmed up past its initial layout passes.
    fn headless_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        for t in [0.1, 0.2] {
            run_pass(&ctx, egui::RawInput { time: Some(t), ..Default::default() }, |_| {});
        }
        ctx
    }

    #[test]
    fn reveal_t_respects_reduce_motion_settles_and_resets() {
        let ctx = headless_ctx();
        let id = egui::Id::unique("test_reveal");
        // Reduce motion: immediate 1.0 and zero repaint requested.
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let mut v = 0.0;
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(1.0), ..Default::default() }, |ui| {
            v = reveal_t(ui.ctx(), id, 0.2);
        });
        assert_eq!(v, 1.0);
        assert!(!repaint);

        // Normal motion: starts at 0.25 floor (no 1-frame blank flash), advances, settles at 1.
        ctx.all_styles_mut(|s| s.animation_time = 1.0 / 12.0);
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(2.0), ..Default::default() }, |ui| {
            v = reveal_t(ui.ctx(), id, 0.2);
        });
        assert!((v - 0.25).abs() < 1e-4);
        assert!(repaint);

        let repaint = run_pass(&ctx, egui::RawInput { time: Some(2.1), ..Default::default() }, |ui| {
            v = reveal_t(ui.ctx(), id, 0.2);
        });
        assert!(v > 0.7 && v < 1.0);
        assert!(repaint);

        run_pass(&ctx, egui::RawInput { time: Some(2.3), ..Default::default() }, |ui| {
            v = reveal_t(ui.ctx(), id, 0.2);
        });
        assert_eq!(v, 1.0);
        // egui's `request_repaint()` carries 1 trailing settle pass; after it, repaints stop.
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(2.35), ..Default::default() }, |ui| {
            v = reveal_t(ui.ctx(), id, 0.2);
        });
        assert_eq!(v, 1.0);
        assert!(!repaint);

        // Absent for > 2 passes: reappearing resets the entrance cleanly.
        for t in [3.0, 3.1, 3.2] {
            run_pass(&ctx, egui::RawInput { time: Some(t), ..Default::default() }, |_| {});
        }
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(3.3), ..Default::default() }, |ui| {
            v = reveal_t(ui.ctx(), id, 0.2);
        });
        assert!((v - 0.25).abs() < 1e-4);
        assert!(repaint);
    }

    #[test]
    fn smooth_level_deadbands_and_never_requests_repaints() {
        let ctx = headless_ctx();
        ctx.all_styles_mut(|s| s.animation_time = 1.0 / 12.0);
        let id = egui::Id::unique("mic_level");
        let mut out = -1.0;
        // Noise floor below 0.02 deadbands to 0.0 with no repaint.
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(1.0), ..Default::default() }, |ui| {
            out = smooth_level(ui, id, 0.015);
        });
        assert_eq!(out, 0.0);
        assert!(!repaint);

        // Speech jumps cleanly without scheduling extra repaints.
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(1.05), ..Default::default() }, |ui| {
            out = smooth_level(ui, id, 0.8);
        });
        assert!(out > 0.5);
        assert!(!repaint);

        // Silence decays smoothly across 50 ms ticks and settles to 0.0.
        let mut prev = out;
        for step in 1..=20 {
            let t = 1.05 + step as f64 * 0.05;
            let repaint = run_pass(&ctx, egui::RawInput { time: Some(t), ..Default::default() }, |ui| {
                out = smooth_level(ui, id, 0.0);
            });
            assert!(out <= prev);
            assert!(!repaint);
            prev = out;
        }
        assert_eq!(out, 0.0);

        // Under Reduce Motion: snaps immediately to target and cleans up temp state.
        let _ = run_pass(&ctx, egui::RawInput { time: Some(3.0), ..Default::default() }, |ui| {
            out = smooth_level(ui, id, 0.9);
        });
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(3.05), ..Default::default() }, |ui| {
            out = smooth_level(ui, id, 0.0);
            assert!(ui.data(|d| d.get_temp::<LevelEma>(id.with("lvl_ema")).is_none()));
        });
        assert_eq!(out, 0.0);
        assert!(!repaint);
    }

    #[test]
    fn seg_indicator_snaps_on_open_retargets_smoothly_and_respects_reduce_motion() {
        let ctx = headless_ctx();
        ctx.all_styles_mut(|s| s.animation_time = 1.0 / 12.0);
        let id = egui::Id::unique("tabs_ind");
        let rects = [
            Rect::from_min_size(pos2(0.0, 0.0), vec2(80.0, 26.0)),
            Rect::from_min_size(pos2(80.0, 0.0), vec2(80.0, 26.0)),
            Rect::from_min_size(pos2(160.0, 0.0), vec2(80.0, 26.0)),
            Rect::from_min_size(pos2(240.0, 0.0), vec2(80.0, 26.0)),
        ];
        // Initial open directly on tab 0 snaps with zero repaint.
        let mut r = Rect::NOTHING;
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(1.0), ..Default::default() }, |ui| {
            r = seg_indicator_rect(ui, id, &rects, 0);
        });
        assert_eq!(r, rects[0]);
        assert!(!repaint);

        // Switching 0 -> 3 starts sliding rightward.
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(1.05), ..Default::default() }, |ui| {
            r = seg_indicator_rect(ui, id, &rects, 3);
        });
        assert_eq!(r.left(), 0.0);
        assert!(repaint);

        // Mid-flight at +0.04 s, retarget to tab 1: must start from current mid-flight
        // x (NOT teleport to tab 3 at x = 240.0).
        let _ = run_pass(&ctx, egui::RawInput { time: Some(1.09), ..Default::default() }, |ui| {
            r = seg_indicator_rect(ui, id, &rects, 1);
        });
        assert!(
            r.left() > 0.0 && r.left() < 200.0,
            "mid-flight retarget should not teleport to tab 3: left={}",
            r.left()
        );

        // Settles cleanly at tab 1 and stops repainting.
        run_pass(&ctx, egui::RawInput { time: Some(1.40), ..Default::default() }, |ui| {
            r = seg_indicator_rect(ui, id, &rects, 1);
        });
        assert_eq!(r, rects[1]);
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(1.45), ..Default::default() }, |ui| {
            r = seg_indicator_rect(ui, id, &rects, 1);
        });
        assert_eq!(r, rects[1]);
        assert!(!repaint);

        // Absent for > 2 passes: reopening directly on tab 3 snaps with no fly-in.
        for t in [2.0, 2.1, 2.2] {
            run_pass(&ctx, egui::RawInput { time: Some(t), ..Default::default() }, |_| {});
        }
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(2.3), ..Default::default() }, |ui| {
            r = seg_indicator_rect(ui, id, &rects, 3);
        });
        assert_eq!(r, rects[3]);
        assert!(!repaint);

        // Reduce motion: snaps immediately on switch with zero repaint.
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let repaint = run_pass(&ctx, egui::RawInput { time: Some(2.35), ..Default::default() }, |ui| {
            r = seg_indicator_rect(ui, id, &rects, 0);
        });
        assert_eq!(r, rects[0]);
        assert!(!repaint);
    }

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

    #[test]
    fn tile_menu_handles_left_right_click_close_outside_and_keyboard() {
        let ctx = headless_ctx();
        let tile_rect = Rect::from_min_size(pos2(20.0, 20.0), vec2(120.0, 100.0));
        let click_at = tile_rect.center();

        let run_step = |raw: egui::RawInput| -> Option<Rect> {
            let mut popup_rect = None;
            run_pass(&ctx, raw, |ui| {
                let resp = ui.put(tile_rect, |ui: &mut Ui| {
                    ui.allocate_exact_size(tile_rect.size(), Sense::click()).1
                });
                if let Some(inner) = tile_menu(&resp, &LIGHT)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        let _ = ui.button("Inside action");
                    })
                {
                    popup_rect = Some(inner.response.rect);
                }
            });
            popup_rect
        };

        let click_pos = |t: f64, pos: Pos2, button: egui::PointerButton| -> Option<Rect> {
            let mut press = egui::RawInput { time: Some(t), ..Default::default() };
            press.events.push(egui::Event::PointerMoved(pos));
            press.events.push(egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
            run_step(press);
            let mut release = egui::RawInput { time: Some(t + 0.05), ..Default::default() };
            release.events.push(egui::Event::PointerMoved(pos));
            release.events.push(egui::Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
            run_step(release)
        };

        // Frame 1: closed initially.
        assert!(run_step(egui::RawInput { time: Some(1.0), ..Default::default() }).is_none());

        // Left-click opens the menu, and a second left-click toggles it closed.
        let rect = click_pos(1.1, click_at, egui::PointerButton::Primary)
            .expect("left-click should open tile_menu");

        // Clicking inside the popup keeps it open (`CloseOnClickOutside`).
        assert!(click_pos(1.3, rect.center(), egui::PointerButton::Primary).is_some());

        // Second left-click on the tile toggles the popup closed.
        click_pos(1.4, click_at, egui::PointerButton::Primary);
        assert!(run_step(egui::RawInput { time: Some(1.48), ..Default::default() }).is_none());

        // Re-open via left-click, then clicking outside closes it.
        assert!(click_pos(1.5, click_at, egui::PointerButton::Primary).is_some());
        let outside = pos2(400.0, 400.0);
        click_pos(1.6, outside, egui::PointerButton::Primary);
        assert!(run_step(egui::RawInput { time: Some(1.68), ..Default::default() }).is_none());

        // Right-click opens it at the click point.
        let r1 = pos2(40.0, 40.0);
        let first_rect = click_pos(1.7, r1, egui::PointerButton::Secondary)
            .expect("right-click should open tile_menu");

        // Right-clicking another spot on the tile moves the popup cleanly and keeps it open
        // on the subsequent settle pass (`CloseOnClickOutside` must not close it).
        let r2 = pos2(115.0, 95.0);
        let second_rect = click_pos(1.9, r2, egui::PointerButton::Secondary)
            .expect("second right-click should keep tile_menu open");
        assert!(
            second_rect.min.distance(first_rect.min) > 20.0,
            "second right-click should reposition popup: {:?} -> {:?}",
            first_rect.min,
            second_rect.min
        );
        assert!(
            run_step(egui::RawInput { time: Some(2.0), ..Default::default() }).is_some(),
            "repositioned popup must remain open on the following pass"
        );

        // Close outside, then focus via Tab and open with keyboard Enter and Shift+F10.
        click_pos(2.1, outside, egui::PointerButton::Primary);
        assert!(run_step(egui::RawInput { time: Some(2.2), ..Default::default() }).is_none());
        let mut tab = egui::RawInput { time: Some(2.3), ..Default::default() };
        tab.events.push(egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        run_step(tab);
        let mut enter = egui::RawInput { time: Some(2.4), ..Default::default() };
        enter.events.push(egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        assert!(run_step(enter).is_some(), "Enter on focused tile should open tile_menu");

        // Close outside, re-focus tile, and verify Shift+F10 opens it too.
        click_pos(2.5, outside, egui::PointerButton::Primary);
        assert!(run_step(egui::RawInput { time: Some(2.6), ..Default::default() }).is_none());
        let mut tab2 = egui::RawInput { time: Some(2.7), ..Default::default() };
        tab2.events.push(egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        run_step(tab2);
        let mut sf10 = egui::RawInput { time: Some(2.8), ..Default::default() };
        sf10.events.push(egui::Event::Key {
            key: egui::Key::F10,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        });
        assert!(run_step(sf10).is_some(), "Shift+F10 on focused tile should open tile_menu");
    }

    #[test]
    fn context_menu_with_close_on_click_outside_supports_two_step_confirm() {
        let ctx = headless_ctx();
        let tile_rect = Rect::from_min_size(pos2(20.0, 20.0), vec2(120.0, 100.0));
        let mut confirming = false;
        let mut removed = false;

        let run_step = |raw: egui::RawInput, confirming: &mut bool, removed: &mut bool| -> Option<Rect> {
            let mut item_rect = None;
            run_pass(&ctx, raw, |ui| {
                let resp = ui.put(tile_rect, |ui: &mut Ui| {
                    ui.allocate_exact_size(tile_rect.size(), Sense::click()).1
                });
                context_menu(&resp, &LIGHT)
                    .width(220.0)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.set_min_width(210.0);
                        let label = if *confirming { "Click again to remove" } else { "Remove" };
                        let r = menu_item(ui, &LIGHT, Some(Icon::Close), label, LIGHT.stop_text);
                        item_rect = Some(r.rect);
                        if r.clicked() {
                            if *confirming {
                                *removed = true;
                                *confirming = false;
                                ui.close();
                            } else {
                                *confirming = true;
                            }
                        }
                    });
            });
            item_rect
        };

        let click = |t: f64, pos: Pos2, btn: egui::PointerButton, confirming: &mut bool, removed: &mut bool| -> Option<Rect> {
            let mut p = egui::RawInput { time: Some(t), ..Default::default() };
            p.events.push(egui::Event::PointerMoved(pos));
            p.events.push(egui::Event::PointerButton { pos, button: btn, pressed: true, modifiers: egui::Modifiers::NONE });
            run_step(p, confirming, removed);
            let mut r = egui::RawInput { time: Some(t + 0.05), ..Default::default() };
            r.events.push(egui::Event::PointerMoved(pos));
            r.events.push(egui::Event::PointerButton { pos, button: btn, pressed: false, modifiers: egui::Modifiers::NONE });
            run_step(r, confirming, removed)
        };

        run_step(egui::RawInput { time: Some(1.0), ..Default::default() }, &mut confirming, &mut removed);
        // Right-click opens menu; let its initial sizing pass settle before clicking inside.
        click(1.1, tile_rect.center(), egui::PointerButton::Secondary, &mut confirming, &mut removed)
            .expect("right-click opens contact menu");
        let r1 = run_step(egui::RawInput { time: Some(1.2), ..Default::default() }, &mut confirming, &mut removed)
            .expect("menu remains open after layout pass");
        // First click arms confirmation and keeps the menu open on the next pass.
        click(1.3, r1.center(), egui::PointerButton::Primary, &mut confirming, &mut removed);
        let r2 = run_step(egui::RawInput { time: Some(1.4), ..Default::default() }, &mut confirming, &mut removed)
            .expect("menu must stay open for second confirm click");
        assert!(confirming && !removed);
        // Second click completes removal and closes the menu.
        click(1.5, r2.center(), egui::PointerButton::Primary, &mut confirming, &mut removed);
        assert!(run_step(egui::RawInput { time: Some(1.6), ..Default::default() }, &mut confirming, &mut removed).is_none());
        assert!(removed && !confirming);
    }

    #[test]
    fn segmented_arrow_keys_move_focus_and_selection_in_lockstep() {
        let ctx = headless_ctx();
        let items: Vec<String> = ["A", "B", "C"].iter().map(|s| s.to_string()).collect();
        let mut selected = 0usize;

        let run_step = |raw: egui::RawInput, selected: &mut usize| -> [egui::Id; 3] {
            let mut seg_ids = [egui::Id::NULL; 3];
            run_pass(&ctx, raw, |ui| {
                if let Some(i) = segmented(ui, &LIGHT, "Seg", &items, Some(*selected)) {
                    *selected = i;
                }
                for (i, slot) in seg_ids.iter_mut().enumerate() {
                    *slot = ui.scope_id().with(("Seg", i));
                }
            });
            seg_ids
        };

        let seg_ids = run_step(egui::RawInput { time: Some(1.0), ..Default::default() }, &mut selected);
        ctx.memory_mut(|m| m.request_focus(seg_ids[0]));
        run_step(egui::RawInput { time: Some(1.1), ..Default::default() }, &mut selected);
        assert_eq!(ctx.memory(|m| m.focused()), Some(seg_ids[0]));

        let press_key = |t: f64, key: egui::Key, selected: &mut usize| {
            let mut raw = egui::RawInput { time: Some(t), ..Default::default() };
            raw.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
            run_step(raw, selected);
            run_step(egui::RawInput { time: Some(t + 0.05), ..Default::default() }, selected);
        };

        // Right arrow moves 0 -> 1 (not 2!).
        press_key(1.2, egui::Key::ArrowRight, &mut selected);
        assert_eq!(selected, 1);
        assert_eq!(ctx.memory(|m| m.focused()), Some(seg_ids[1]));

        // Right arrow 1 -> 2, then wraps cleanly 2 -> 0.
        press_key(1.4, egui::Key::ArrowRight, &mut selected);
        assert_eq!(selected, 2);
        assert_eq!(ctx.memory(|m| m.focused()), Some(seg_ids[2]));

        press_key(1.6, egui::Key::ArrowRight, &mut selected);
        assert_eq!(selected, 0);
        assert_eq!(ctx.memory(|m| m.focused()), Some(seg_ids[0]));

        // Left arrow wraps 0 -> 2.
        press_key(1.8, egui::Key::ArrowLeft, &mut selected);
        assert_eq!(selected, 2);
        assert_eq!(ctx.memory(|m| m.focused()), Some(seg_ids[2]));
    }

    #[test]
    fn tooltip_width_fits_inside_window_min_and_default() {
        assert!(tooltip_width(WINDOW_MIN.x) <= WINDOW_MIN.x - 36.0);
        assert!(tooltip_width(WINDOW_SIZE.x) <= 320.0);
        assert!(tooltip_width(200.0) >= 180.0);
    }

    #[test]
    fn segmented_updates_active_state_on_click_frame_under_reduce_motion() {
        let ctx = headless_ctx();
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let items: Vec<String> = ["General", "Audio"].iter().map(|s| s.to_string()).collect();
        let mut selected = 0usize;

        let run_step = |raw: egui::RawInput, selected: &mut usize| -> (Rect, Vec<Rect>) {
            let mut seg1_rect = Rect::NOTHING;
            let mut out = ctx.run_ui(raw, |ui| {
                let scope_id = ui.scope_id();
                if let Some(i) = segmented(ui, &LIGHT, "TabTest", &items, Some(*selected)) {
                    *selected = i;
                }
                if let Some(r) = ui.ctx().read_response(scope_id.with(("TabTest", 1))) {
                    seg1_rect = r.rect;
                }
            });
            out.textures_delta.clear();
            let accent_rects: Vec<Rect> = out
                .shapes
                .iter()
                .filter_map(|cs| match &cs.shape {
                    egui::Shape::Rect(r) if r.fill == LIGHT.accent => Some(r.rect),
                    _ => None,
                })
                .collect();
            (seg1_rect, accent_rects)
        };

        let (seg1_rect, _) = run_step(egui::RawInput { time: Some(1.0), ..Default::default() }, &mut selected);
        let click_at = seg1_rect.center();
        let mut press = egui::RawInput { time: Some(1.1), ..Default::default() };
        press.events.push(egui::Event::PointerMoved(click_at));
        press.events.push(egui::Event::PointerButton {
            pos: click_at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        run_step(press, &mut selected);

        let mut release = egui::RawInput { time: Some(1.15), ..Default::default() };
        release.events.push(egui::Event::PointerMoved(click_at));
        release.events.push(egui::Event::PointerButton {
            pos: click_at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let (seg1_rect, accent_rects) = run_step(release, &mut selected);
        assert_eq!(selected, 1);
        assert!(
            accent_rects.iter().any(|r| (*r).center().distance(seg1_rect.center()) < 1.0),
            "accent indicator must paint on segment 1 on the exact click-release frame: {accent_rects:?} vs {seg1_rect:?}"
        );
    }
}
