//! The look of the app: one warm light palette, the egui style built from it,
//! and the painted widgets (pill buttons, round buttons, chips, switches,
//! strips, menus, tabs) every screen is made of.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, Pos2, Rect, Response, RichText, Role,
    Sense, Shadow, Stroke, StrokeKind, TextStyle, Theme, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use crate::ui::widgets::{self, Icon};

/// Colors and shape of the interface.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: Color32,
    pub surface: Color32,
    pub raised: Color32,
    pub hover: Color32,
    pub border: Color32,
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
pub const PAL: Palette = Palette {
    bg: rgb(0xf5f0e8),
    surface: rgb(0xfffdf9),
    raised: rgb(0xede5d9),
    hover: rgb(0xe4dacb),
    border: rgb(0xdfd4c4),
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

/// Starting window size, in points.
pub const WINDOW_SIZE: Vec2 = vec2(468.0, 620.0);
/// Smallest window size, in points.
pub const WINDOW_MIN: Vec2 = vec2(380.0, 480.0);

/// Linear mix of two colors (`t` = 0 gives `a`).
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(
        l(a.r(), b.r()),
        l(a.g(), b.g()),
        l(a.b(), b.b()),
        l(a.a(), b.a()),
    )
}

/// Build the egui style for `pal`.
pub fn apply(ctx: &egui::Context, pal: &Palette) {
    ctx.set_theme(Theme::Light);
    let pal = *pal;
    ctx.style_mut_of(Theme::Light, move |style| {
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
        style.interaction.tooltip_delay = 0.3;

        let v = &mut style.visuals;
        v.dark_mode = false;
        v.override_text_color = Some(pal.text);
        v.panel_fill = pal.bg;
        v.window_fill = pal.surface;
        v.window_stroke = Stroke::new(1.0, pal.border);
        v.window_corner_radius = CornerRadius::same(pal.radius);
        let shadow_alpha = 40;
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
        let input = Color32::WHITE;
        v.extreme_bg_color = input;
        v.text_edit_bg_color = Some(input);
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
    });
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

fn tone_colors(pal: &Palette, tone: Tone, hovered: bool) -> (Color32, Color32, Stroke) {
    let darken = |c: Color32| mix(c, Color32::BLACK, 0.10);
    let pick = |c: Color32| if hovered { darken(c) } else { c };
    match tone {
        Tone::Accent => (pick(pal.accent), pal.on_accent, Stroke::NONE),
        Tone::Go => (pick(pal.go), pal.on_go, Stroke::NONE),
        Tone::Stop => (pick(pal.stop), Color32::WHITE, Stroke::NONE),
        Tone::Plain => (
            if hovered { pal.hover } else { pal.raised },
            pal.text,
            Stroke::new(1.0, pal.border),
        ),
        Tone::Ghost => (
            if hovered { pal.raised } else { Color32::TRANSPARENT },
            if hovered { pal.text } else { pal.weak },
            Stroke::NONE,
        ),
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

fn pill_radius(h: f32) -> CornerRadius {
    CornerRadius::same((h / 2.0).clamp(0.0, 255.0) as u8)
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
    let h = size.y.max(24.0);
    let font = FontId::proportional(if h >= 40.0 { 15.0 } else { 14.0 });
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER);
    let icon_sz = (h * 0.45).clamp(14.0, 20.0);
    let icon_w = match (icon.is_some(), text.is_empty()) {
        (false, _) => 0.0,
        (true, true) => icon_sz,
        (true, false) => icon_sz + 7.0,
    };
    let pad = if text.is_empty() { (h - icon_sz) / 2.0 } else { 16.0 };
    let w = (galley.size().x + icon_w + 2.0 * pad).max(size.x);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let enabled = ui.is_enabled();
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, text));
    if ui.is_rect_visible(rect) {
        let (fill, fg, stroke) = tone_colors(pal, tone, resp.hovered() && enabled);
        let (fill, fg) = if enabled {
            (fill, fg)
        } else {
            (fill.gamma_multiply(0.45), fg.gamma_multiply(0.5))
        };
        let radius = pill_radius(h);
        let p = ui.painter();
        p.rect(rect, radius, fill, stroke, StrokeKind::Inside);
        let content = icon_w + galley.size().x;
        let mut x = rect.center().x - content / 2.0;
        if let Some(i) = icon {
            let r = Rect::from_center_size(pos2(x + icon_sz / 2.0, rect.center().y), Vec2::splat(icon_sz));
            widgets::paint_icon(p, r, i, fg);
            x += icon_w;
        }
        p.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, fg);
        if resp.has_focus() {
            focus_ring(ui, pal, rect, radius);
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
    if ui.is_rect_visible(rect) {
        let (fill, fg, stroke) = tone_colors(pal, tone, resp.hovered() && enabled);
        let (fill, fg) = if enabled {
            (fill, fg)
        } else {
            (fill.gamma_multiply(0.45), fg.gamma_multiply(0.5))
        };
        let p = ui.painter();
        let c = rect.center();
        let r = diameter / 2.0;
        if level > 0.03 {
            let t = level.clamp(0.0, 1.0).sqrt();
            p.circle_stroke(
                c,
                r + 2.0 + 2.5 * t,
                Stroke::new(2.5, pal.go_text.gamma_multiply(0.35 + 0.65 * t)),
            );
        }
        p.circle(c, r, fill, stroke);
        let s = diameter * 0.44;
        widgets::paint_icon(p, Rect::from_center_size(c, Vec2::splat(s)), icon, fg);
        if resp.has_focus() {
            focus_ring(ui, pal, rect, pill_radius(diameter));
        }
    }
    resp.on_hover_text(tip)
}

/// A small selectable pill, e.g. "1080p".
pub fn chip(ui: &mut Ui, pal: &Palette, text: &str, selected: bool) -> Response {
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        FontId::proportional(13.0),
        Color32::PLACEHOLDER,
    );
    let size = vec2(galley.size().x + 22.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, selected, text));
    if ui.is_rect_visible(rect) {
        let (fill, fg, stroke) = if selected {
            (pal.accent, pal.on_accent, Stroke::NONE)
        } else if resp.hovered() {
            (pal.hover, pal.text, Stroke::new(1.0, pal.border))
        } else {
            (pal.raised, pal.weak, Stroke::new(1.0, pal.border))
        };
        let radius = pill_radius(size.y);
        ui.painter().rect(rect, radius, fill, stroke, StrokeKind::Inside);
        ui.painter().galley(
            rect.center() - galley.size() / 2.0,
            galley,
            fg,
        );
        if resp.has_focus() {
            focus_ring(ui, pal, rect, radius);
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
    let mut te = egui::TextEdit::singleline(text)
        .hint_text(RichText::new(hint).color(pal.weak))
        .desired_width(width)
        .margin(Margin::symmetric(12, 9));
    if mono {
        te = te.font(TextStyle::Monospace);
    }
    let resp = ui.add(te);
    let value = text.clone();
    resp.widget_info(|| WidgetInfo::text_edit(true, &value, &value, name));
    resp
}

/// A label on the left and an on/off switch on the right, full width.
pub fn switch(ui: &mut Ui, pal: &Palette, on: &mut bool, label: &str) -> Response {
    switch_with(ui, pal, on, label, None)
}

fn switch_with(ui: &mut Ui, pal: &Palette, on: &mut bool, label: &str, hint: Option<&str>) -> Response {
    let w = ui.available_width();
    // A disabled `Ui` already fades its painter: no extra dimming here.
    let enabled = ui.is_enabled();
    let text_w = (w - 52.0).max(60.0);
    let galley = ui.painter().layout(label.to_owned(), FontId::proportional(14.0), pal.text, text_w);
    let hint_galley = hint.map(|h| ui.painter().layout(h.to_owned(), FontId::proportional(12.0), pal.weak, text_w));
    let text_h = galley.size().y + hint_galley.as_ref().map_or(0.0, |g| g.size().y + 2.0);
    let h = (text_h + 8.0).max(30.0);
    let (rect, mut resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let value = *on;
    resp.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, value, label));
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let top = rect.center().y - text_h / 2.0;
        let label_h = galley.size().y;
        p.galley(pos2(rect.left(), top), galley, pal.text);
        if let Some(g) = hint_galley {
            p.galley(pos2(rect.left(), top + label_h + 2.0), g, pal.weak);
        }
        // The track sits level with the label's first line.
        let track_y = if hint.is_some() { top + 10.0 } else { rect.center().y };
        let track = Rect::from_center_size(pos2(rect.right() - 19.0, track_y), vec2(36.0, 20.0));
        let t = ui.ctx().animate_bool(resp.id, value);
        let hovered = resp.hovered() && enabled;
        let (off, on) = if hovered {
            (mix(pal.hover, pal.weak, 0.5), mix(pal.accent, pal.text, 0.15))
        } else {
            (mix(pal.hover, pal.weak, 0.35), pal.accent)
        };
        p.rect_filled(track, pill_radius(20.0), mix(off, on, t));
        let knob_x = egui::lerp(track.left() + 10.0..=track.right() - 10.0, t);
        p.circle_filled(pos2(knob_x, track.center().y), 7.0, Color32::WHITE);
        if resp.has_focus() {
            focus_ring(ui, pal, track, pill_radius(20.0));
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
    strip_with(ui, pal, color, icon, text, Extra::None, add)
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
    strip_with(ui, pal, color, icon, text, Extra::Tip(tip), add)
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
    strip_with(ui, pal, color, icon, title, Extra::Detail(detail), add)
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
    icon: Icon,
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
                widgets::icon(ui, icon, 16.0, color);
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

/// A right-click menu for `resp`, opened at the pointer, in the app's menu look.
/// Fill it with [`menu_person`], [`menu_title`], [`menu_item`] and [`menu_separator`].
pub fn context_menu<'a>(resp: &'a Response, pal: &Palette) -> egui::Popup<'a> {
    egui::Popup::context_menu(resp).frame(
        egui::Frame::new()
            .fill(pal.surface)
            .stroke(Stroke::new(1.0, pal.border))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::same(6))
            .shadow(Shadow {
                offset: [0, 6],
                blur: 20,
                spread: 0,
                color: Color32::from_black_alpha(36),
            }),
    )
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
        let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), FontId::proportional(size), color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(text_w);
        p.layout_job(job)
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
    resp.widget_info(|| WidgetInfo::labeled(Role::MenuItem, true, label));
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let radius = CornerRadius::same(9);
        if resp.hovered() || resp.has_focus() {
            p.rect_filled(rect, radius, pal.hover);
        }
        if let Some(icon) = icon {
            let r = Rect::from_center_size(pos2(rect.left() + MENU_PAD + 8.0, rect.center().y), Vec2::splat(16.0));
            widgets::paint_icon(p, r, icon, color);
        }
        let x = rect.left() + MENU_PAD + 16.0 + 10.0;
        let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), FontId::proportional(14.0), color);
        job.wrap = egui::text::TextWrapping::truncate_at_width((rect.right() - MENU_PAD - x).max(20.0));
        let g = p.layout_job(job);
        p.galley(pos2(x, rect.center().y - g.size().y / 2.0), g, color);
    }
    resp
}

/// A row of choices joined into one pill, one of them lit (`selected`).
/// Returns the index clicked this frame.
pub fn segmented(ui: &mut Ui, pal: &Palette, name: &str, items: &[String], selected: Option<usize>) -> Option<usize> {
    segmented_with(ui, pal, name, items, selected, None, Role::RadioButton)
}

/// A [`segmented`] row stretched to `width`, with equal segments (a tab bar).
pub fn tabs(ui: &mut Ui, pal: &Palette, name: &str, items: &[String], selected: usize) -> Option<usize> {
    let w = ui.available_width();
    segmented_with(ui, pal, name, items, Some(selected), Some(w), Role::Tab)
}

fn segmented_with(
    ui: &mut Ui,
    pal: &Palette,
    name: &str,
    items: &[String],
    selected: Option<usize>,
    width: Option<f32>,
    role: Role,
) -> Option<usize> {
    let font = FontId::proportional(13.0);
    let (h, pad) = (30.0, 3.0);
    let galleys: Vec<_> = items
        .iter()
        .map(|t| ui.painter().layout_no_wrap(t.clone(), font.clone(), Color32::PLACEHOLDER))
        .collect();
    let widths: Vec<f32> = match width {
        // Equal whole-pixel segments; the leftover pixels go to the first ones.
        Some(w) => even_split(w - 2.0 * pad, items.len()),
        None => galleys.iter().map(|g| (g.size().x + 20.0).max(36.0)).collect(),
    };
    let total = widths.iter().sum::<f32>() + 2.0 * pad;
    let (rect, _) = ui.allocate_exact_size(vec2(total, h), Sense::hover());
    let p = ui.painter().clone();
    p.rect(rect, pill_radius(h), pal.raised, Stroke::new(1.0, pal.border), StrokeKind::Inside);
    let mut x = rect.left() + pad;
    let mut picked = None;
    for (i, (g, w)) in galleys.into_iter().zip(widths).enumerate() {
        let r = Rect::from_min_size(pos2(x, rect.top() + pad), vec2(w, h - 2.0 * pad));
        x += w;
        let resp = ui.interact(r, ui.scope_id().with((name, i)), Sense::click());
        let on = selected == Some(i);
        let label = format!("{name}: {}", items[i]);
        resp.widget_info(|| WidgetInfo::selected(role, true, on, &label));
        let radius = pill_radius(r.height());
        let (fill, fg) = if on {
            (pal.accent, pal.on_accent)
        } else if resp.hovered() {
            (pal.hover, pal.text)
        } else {
            (Color32::TRANSPARENT, pal.weak)
        };
        p.rect_filled(r, radius, fill);
        p.galley(r.center() - g.size() / 2.0, g, fg);
        if resp.has_focus() {
            focus_ring(ui, pal, r, radius);
        }
        if resp.clicked() {
            picked = Some(i);
        }
    }
    picked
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
fn one_line(text: &str, font: FontId, color: Color32, width: f32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width);
    job
}

/// A key cap, e.g. "Ctrl+M".
pub fn kbd(ui: &mut Ui, pal: &Palette, keys: &str) -> Response {
    let g = ui.painter().layout_no_wrap(keys.to_owned(), FontId::monospace(11.5), pal.text);
    let (rect, resp) = ui.allocate_exact_size(g.size() + vec2(12.0, 6.0), Sense::hover());
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(6), pal.raised, Stroke::new(1.0, pal.border), StrokeKind::Inside);
    p.galley(rect.min + vec2(6.0, 3.0), g, pal.text);
    resp
}

/// A thin live level meter (0..1): green, amber near the top, red at the peak.
pub fn meter(ui: &mut Ui, pal: &Palette, level: f32, muted: bool) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 6.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(3), pal.raised);
    let t = level.clamp(0.0, 1.0).sqrt();
    if t > 0.01 {
        let fill = Rect::from_min_size(rect.min, vec2(rect.width() * t, rect.height()));
        let c = if muted {
            pal.weak
        } else if t > 0.85 {
            pal.stop_text
        } else if t > 0.65 {
            pal.warn
        } else {
            pal.go_text
        };
        p.rect_filled(fill, CornerRadius::same(3), c);
    }
    resp
}

// ---------------------------------------------------------------- people

/// An avatar disc. `speaking` (0..1) draws a ring in `ring`.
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
            r + 3.0 + 4.0 * t,
            Stroke::new(3.0, ring.gamma_multiply(0.35 + 0.65 * t)),
        );
    }
    p.circle_filled(center, r, widgets::avatar_color(id));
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

/// A status dot with a label, no background.
pub fn dot_label(ui: &mut Ui, color: Color32, text: &str, text_color: Color32) -> Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
        ui.painter().circle_filled(r.center(), 4.0, color);
        ui.label(RichText::new(text).size(12.5).color(text_color));
    })
    .response
}

// ---------------------------------------------------------------- sheets

/// Padding inside a sheet's frame.
const SHEET_MARGIN: i8 = 18;

/// A modal sheet (picker, invite, settings…) centered over the window.
pub fn sheet<R>(
    ctx: &egui::Context,
    pal: &Palette,
    id: &str,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> egui::ModalResponse<R> {
    egui::Modal::new(egui::Id::unique(id))
        .frame(
            egui::Frame::new()
                .fill(pal.surface)
                .stroke(Stroke::new(1.0, pal.border))
                .corner_radius(CornerRadius::same(pal.radius))
                .inner_margin(Margin::same(SHEET_MARGIN))
                .shadow(ctx.global_style().visuals.window_shadow),
        )
        .backdrop_color(Color32::from_black_alpha(70))
        .show(ctx, |ui| {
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
    fn switch_knob_stands_out_on_both_tracks() {
        let p = PAL;
        let off = mix(p.hover, p.weak, 0.35);
        assert!(contrast(Color32::WHITE, off) > contrast(Color32::WHITE, p.hover));
        assert!(contrast(Color32::WHITE, p.accent) >= 3.0);
    }

    #[test]
    fn palette_keeps_text_readable() {
        let p = PAL;
        for bg in [p.bg, p.surface, p.raised] {
            assert!(contrast(p.text, bg) >= 7.0, "text");
            assert!(contrast(p.weak, bg) >= 4.5, "weak text");
        }
        for c in [p.accent_text, p.go_text, p.stop_text, p.warn] {
            assert!(contrast(c, p.surface) >= 4.5, "colored text {c:?}");
        }
        assert!(contrast(p.on_accent, p.accent) >= 3.0, "accent button");
        assert!(contrast(p.on_go, p.go) >= 3.0, "call button");
        assert!(contrast(Color32::WHITE, p.stop) >= 3.0, "hang-up button");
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
    }
}
