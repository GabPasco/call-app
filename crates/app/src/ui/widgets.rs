//! Reusable pieces: painted icons, buttons, cards, avatar, pills, spinner.
//!
//! Icons are drawn with strokes instead of emoji so they look the same on every
//! system font. Every custom widget reports a label to AccessKit.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, Painter, Pos2, Rect, Response, RichText,
    Role, Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use super::theme;

// ---------------------------------------------------------------- icons

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Mic,
    MicOff,
    Headphones,
    HeadphonesOff,
    Volume,
    VolumeOff,
    ShareScreen,
    Screen,
    Window,
    Switch,
    Refresh,
    Pin,
    Phone,
    HangUp,
    Stats,
    Sliders,
    UserPlus,
    Edit,
    Copy,
    Check,
    Close,
    Fullscreen,
    ExitFullscreen,
    Warning,
    Info,
    Search,
}

/// Points on a circle, angles in degrees, counter-clockwise from +x (y up).
fn arc(c: Pos2, r: f32, a0: f32, a1: f32, n: usize) -> Vec<Pos2> {
    (0..=n)
        .map(|i| {
            let a = (a0 + (a1 - a0) * i as f32 / n as f32).to_radians();
            c + vec2(a.cos(), -a.sin()) * r
        })
        .collect()
}

/// Draw `icon` filling `rect` (square works best).
pub fn paint_icon(p: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let s = rect.width().min(rect.height());
    let o = rect.center() - Vec2::splat(s / 2.0);
    let at = |x: f32, y: f32| o + vec2(x, y) * s;
    let w = (s * 0.09).max(1.4);
    let st = Stroke::new(w, color);
    let line = |pts: &[(f32, f32)]| {
        p.line(pts.iter().map(|&(x, y)| at(x, y)).collect(), st);
    };
    let rect_stroke = |x0: f32, y0: f32, x1: f32, y1: f32, r: f32| {
        p.rect_stroke(
            Rect::from_min_max(at(x0, y0), at(x1, y1)),
            CornerRadius::same((r * s) as u8),
            st,
            StrokeKind::Middle,
        );
    };
    let mic = || {
        rect_stroke(0.37, 0.10, 0.63, 0.58, 0.13);
        p.line(arc(at(0.5, 0.44), 0.25 * s, 180.0, 360.0, 16), st);
        line(&[(0.5, 0.69), (0.5, 0.86)]);
        line(&[(0.34, 0.87), (0.66, 0.87)]);
    };
    let headphones = || {
        p.line(arc(at(0.5, 0.54), 0.36 * s, 0.0, 180.0, 20), st);
        rect_stroke(0.11, 0.54, 0.28, 0.82, 0.08);
        rect_stroke(0.72, 0.54, 0.89, 0.82, 0.08);
    };
    let speaker = || {
        line(&[
            (0.14, 0.38),
            (0.30, 0.38),
            (0.52, 0.20),
            (0.52, 0.80),
            (0.30, 0.62),
            (0.14, 0.62),
            (0.14, 0.38),
        ]);
    };
    let screen = || {
        rect_stroke(0.09, 0.17, 0.91, 0.69, 0.07);
        line(&[(0.5, 0.69), (0.5, 0.83)]);
        line(&[(0.32, 0.85), (0.68, 0.85)]);
    };
    // A telephone receiver: a thick arch with an ear and mouth piece, rotated.
    let handset = |deg: f32| {
        let (sin, cos) = deg.to_radians().sin_cos();
        let rot = |q: Pos2| {
            let d = q - rect.center();
            rect.center() + vec2(d.x * cos - d.y * sin, d.x * sin + d.y * cos)
        };
        // Arch on top, ear and mouth pieces hanging down; centered in the box.
        let (c, r) = (at(0.5, 0.67), 0.32 * s);
        let pts: Vec<Pos2> = arc(c, r, 26.0, 154.0, 24).into_iter().map(rot).collect();
        p.line(pts, Stroke::new(s * 0.16, color));
        for a in [22.0_f32, 158.0] {
            let a = a.to_radians();
            let end = c + vec2(a.cos(), -a.sin()) * r + vec2(0.0, 0.03 * s);
            p.circle_filled(rot(end), 0.115 * s, color);
        }
    };

    match icon {
        Icon::Mic => mic(),
        Icon::MicOff => {
            mic();
            line(&[(0.14, 0.10), (0.86, 0.90)]);
        }
        Icon::Headphones => headphones(),
        Icon::HeadphonesOff => {
            headphones();
            line(&[(0.12, 0.14), (0.88, 0.88)]);
        }
        Icon::Volume => {
            speaker();
            p.line(arc(at(0.54, 0.50), 0.18 * s, -48.0, 48.0, 10), st);
            p.line(arc(at(0.54, 0.50), 0.32 * s, -52.0, 52.0, 12), st);
        }
        Icon::VolumeOff => {
            speaker();
            line(&[(0.64, 0.36), (0.88, 0.64)]);
            line(&[(0.88, 0.36), (0.64, 0.64)]);
        }
        Icon::Screen => screen(),
        Icon::ShareScreen => {
            screen();
            line(&[(0.5, 0.57), (0.5, 0.30)]);
            line(&[(0.38, 0.42), (0.5, 0.30), (0.62, 0.42)]);
        }
        Icon::Window => {
            rect_stroke(0.11, 0.17, 0.89, 0.83, 0.07);
            line(&[(0.11, 0.35), (0.89, 0.35)]);
        }
        Icon::Switch => {
            line(&[(0.16, 0.34), (0.84, 0.34)]);
            line(&[(0.68, 0.18), (0.84, 0.34), (0.68, 0.50)]);
            line(&[(0.84, 0.66), (0.16, 0.66)]);
            line(&[(0.32, 0.50), (0.16, 0.66), (0.32, 0.82)]);
        }
        Icon::Refresh => {
            p.line(arc(at(0.5, 0.5), 0.32 * s, 40.0, 320.0, 20), st);
            line(&[(0.68, 0.16), (0.76, 0.34), (0.58, 0.36)]);
        }
        Icon::Pin => {
            // Diagonal pushpin: cap at top-right, body, collar, needle to bottom-left.
            line(&[(0.56, 0.14), (0.86, 0.44)]);
            line(&[(0.64, 0.22), (0.44, 0.44)]);
            line(&[(0.78, 0.36), (0.56, 0.56)]);
            line(&[(0.32, 0.38), (0.62, 0.68)]);
            line(&[(0.47, 0.53), (0.16, 0.84)]);
        }
        Icon::Phone => handset(-135.0),
        Icon::HangUp => handset(0.0),
        Icon::Stats => {
            let thick = Stroke::new(s * 0.13, color);
            for (x, top) in [(0.22, 0.56), (0.5, 0.32), (0.78, 0.12)] {
                p.line_segment([at(x, 0.88), at(x, top)], thick);
            }
        }
        Icon::Sliders => {
            for (y, knob) in [(0.25, 0.68), (0.5, 0.32), (0.75, 0.58)] {
                line(&[(0.1, y), (0.9, y)]);
                p.circle_filled(at(knob, y), 0.1 * s, color);
            }
        }
        Icon::UserPlus => {
            p.circle_stroke(at(0.4, 0.32), 0.16 * s, st);
            p.line(arc(at(0.4, 0.94), 0.32 * s, 15.0, 165.0, 16), st);
            line(&[(0.82, 0.30), (0.82, 0.58)]);
            line(&[(0.68, 0.44), (0.96, 0.44)]);
        }
        Icon::Edit => {
            // Diagonal pencil pointing down-left.
            line(&[
                (0.68, 0.14),
                (0.86, 0.32),
                (0.36, 0.82),
                (0.14, 0.86),
                (0.18, 0.64),
                (0.68, 0.14),
            ]);
            line(&[(0.57, 0.25), (0.75, 0.43)]);
        }
        Icon::Copy => {
            line(&[
                (0.30, 0.30),
                (0.30, 0.12),
                (0.86, 0.12),
                (0.86, 0.68),
                (0.70, 0.68),
            ]);
            rect_stroke(0.14, 0.32, 0.70, 0.88, 0.06);
        }
        Icon::Check => line(&[(0.18, 0.52), (0.41, 0.75), (0.84, 0.28)]),
        Icon::Close => {
            line(&[(0.24, 0.24), (0.76, 0.76)]);
            line(&[(0.76, 0.24), (0.24, 0.76)]);
        }
        Icon::Fullscreen => {
            line(&[(0.14, 0.38), (0.14, 0.14), (0.38, 0.14)]);
            line(&[(0.62, 0.14), (0.86, 0.14), (0.86, 0.38)]);
            line(&[(0.86, 0.62), (0.86, 0.86), (0.62, 0.86)]);
            line(&[(0.38, 0.86), (0.14, 0.86), (0.14, 0.62)]);
        }
        Icon::ExitFullscreen => {
            line(&[(0.14, 0.38), (0.38, 0.38), (0.38, 0.14)]);
            line(&[(0.62, 0.14), (0.62, 0.38), (0.86, 0.38)]);
            line(&[(0.86, 0.62), (0.62, 0.62), (0.62, 0.86)]);
            line(&[(0.38, 0.86), (0.38, 0.62), (0.14, 0.62)]);
        }
        Icon::Warning => {
            line(&[(0.5, 0.10), (0.93, 0.86), (0.07, 0.86), (0.5, 0.10)]);
            line(&[(0.5, 0.38), (0.5, 0.60)]);
            p.circle_filled(at(0.5, 0.73), 0.055 * s, color);
        }
        Icon::Info => {
            p.circle_stroke(at(0.5, 0.5), 0.40 * s, st);
            line(&[(0.5, 0.45), (0.5, 0.72)]);
            p.circle_filled(at(0.5, 0.31), 0.055 * s, color);
        }
        Icon::Search => {
            p.circle_stroke(at(0.43, 0.43), 0.27 * s, st);
            line(&[(0.63, 0.63), (0.88, 0.88)]);
        }
    }
}

/// An icon as an inline, non-interactive widget.
pub fn icon(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint_icon(ui.painter(), rect, icon, color);
    resp
}

// ---------------------------------------------------------------- buttons

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Main action of a card (accent blue).
    Primary,
    /// Start or accept a call (green).
    Success,
    /// End, decline or destroy (red).
    Danger,
    /// A regular button.
    Secondary,
    /// No background until hovered.
    Ghost,
}

struct Palette {
    fill: Color32,
    hover: Color32,
    text: Color32,
    stroke: Stroke,
}

fn palette(kind: Kind) -> Palette {
    let white = Color32::WHITE;
    match kind {
        Kind::Primary => Palette {
            fill: theme::ACCENT,
            hover: theme::ACCENT_HOVER,
            text: white,
            stroke: Stroke::NONE,
        },
        Kind::Success => Palette {
            fill: theme::GREEN,
            hover: theme::GREEN_HOVER,
            text: white,
            stroke: Stroke::NONE,
        },
        Kind::Danger => Palette {
            fill: theme::RED,
            hover: theme::RED_HOVER,
            text: white,
            stroke: Stroke::NONE,
        },
        Kind::Secondary => Palette {
            fill: theme::SURFACE_HI,
            hover: theme::SURFACE_HOVER,
            text: theme::TEXT,
            stroke: Stroke::new(1.0, theme::BORDER),
        },
        Kind::Ghost => Palette {
            fill: Color32::TRANSPARENT,
            hover: theme::SURFACE_HOVER,
            text: theme::TEXT_WEAK,
            stroke: Stroke::NONE,
        },
    }
}

/// Paint the keyboard-focus ring around `rect`.
pub fn focus_ring(ui: &Ui, rect: Rect, radius: CornerRadius) {
    ui.painter().rect_stroke(
        rect.expand(2.5),
        radius + 3,
        Stroke::new(2.0, theme::FOCUS),
        StrokeKind::Outside,
    );
}

/// A button with an optional leading icon. Height is [`theme::CONTROL_H`].
pub fn btn(ui: &mut Ui, kind: Kind, icon: Option<Icon>, text: &str) -> Response {
    btn_sized(ui, kind, icon, text, Vec2::new(0.0, theme::CONTROL_H))
}

pub fn btn_sized(
    ui: &mut Ui,
    kind: Kind,
    icon: Option<Icon>,
    text: &str,
    min_size: Vec2,
) -> Response {
    let font = FontId::proportional(14.5);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), font, Color32::PLACEHOLDER);
    let icon_size = 16.0;
    let pad_x = if text.is_empty() { 9.0 } else { 14.0 };
    let gap = if icon.is_some() && !text.is_empty() {
        8.0
    } else {
        0.0
    };
    let content_w = galley.size().x + icon.map_or(0.0, |_| icon_size) + gap;
    let size = Vec2::new(
        (content_w + 2.0 * pad_x).max(min_size.x),
        min_size.y.max(theme::CONTROL_H),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let enabled = ui.is_enabled();
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, text));

    if ui.is_rect_visible(rect) {
        let pal = palette(kind);
        let hot = enabled && (resp.hovered() || resp.is_pointer_button_down_on());
        let mut fill = if hot { pal.hover } else { pal.fill };
        let mut text_color = if kind == Kind::Ghost && hot {
            theme::TEXT
        } else {
            pal.text
        };
        if !enabled {
            fill = if fill == Color32::TRANSPARENT {
                fill
            } else {
                theme::SURFACE_HI
            };
            text_color = theme::TEXT_DISABLED;
        }
        let radius = CornerRadius::same(theme::RADIUS_SM);
        let p = ui.painter();
        p.rect(
            rect,
            radius,
            fill,
            if enabled { pal.stroke } else { Stroke::NONE },
            StrokeKind::Inside,
        );
        let mut x = rect.center().x - content_w / 2.0;
        if let Some(i) = icon {
            let r = Rect::from_min_size(
                pos2(x, rect.center().y - icon_size / 2.0),
                Vec2::splat(icon_size),
            );
            paint_icon(p, r, i, text_color);
            x += icon_size + gap;
        }
        p.galley(
            pos2(x, rect.center().y - galley.size().y / 2.0),
            galley,
            text_color,
        );
        if resp.has_focus() {
            focus_ring(ui, rect, radius);
        }
    }
    resp
}

/// A square icon-only button. `label` is the tooltip and the accessible name.
pub fn icon_btn(ui: &mut Ui, kind: Kind, icon: Icon, label: &str) -> Response {
    let resp = btn_sized(ui, kind, Some(icon), "", Vec2::splat(theme::CONTROL_H));
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    resp.on_hover_text(label)
}

/// Width of one call-control slot, so the control bar can be centered.
pub const ROUND_SLOT: f32 = 76.0;

/// A round call-control button with a caption underneath.
/// `on` shows the toggled look (e.g. muted, sharing).
pub struct RoundBtn<'a> {
    pub icon: Icon,
    pub caption: &'a str,
    pub kind: Kind,
    pub on: bool,
    /// Draw a live level ring around the button (microphone).
    pub level: Option<f32>,
    pub width: f32,
}

impl<'a> RoundBtn<'a> {
    pub fn new(icon: Icon, caption: &'a str) -> Self {
        Self {
            icon,
            caption,
            kind: Kind::Secondary,
            on: false,
            level: None,
            width: 56.0,
        }
    }

    pub fn kind(mut self, kind: Kind) -> Self {
        self.kind = kind;
        self
    }

    pub fn on(mut self, on: bool) -> Self {
        self.on = on;
        self
    }

    pub fn level(mut self, level: f32) -> Self {
        self.level = Some(level);
        self
    }

    pub fn width(mut self, width: f32) -> Self {
        self.width = width;
        self
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        let h = 48.0;
        let caption = ui.painter().layout_no_wrap(
            self.caption.to_string(),
            FontId::proportional(theme::SIZE_SMALL),
            Color32::PLACEHOLDER,
        );
        let total = Vec2::new(
            self.width.max(caption.size().x).max(ROUND_SLOT),
            h + 6.0 + caption.size().y,
        );
        let (rect, resp) = ui.allocate_exact_size(total, Sense::click());
        let enabled = ui.is_enabled();
        resp.widget_info(|| WidgetInfo::selected(Role::Button, enabled, self.on, self.caption));

        if ui.is_rect_visible(rect) {
            let btn = Rect::from_center_size(
                pos2(rect.center().x, rect.top() + h / 2.0),
                Vec2::new(self.width, h),
            );
            let pal = palette(self.kind);
            let hot = enabled && (resp.hovered() || resp.is_pointer_button_down_on());
            let (mut fill, mut fg) = match (self.kind, self.on) {
                (Kind::Secondary, true) => (Color32::WHITE, theme::BG),
                _ => (if hot { pal.hover } else { pal.fill }, pal.text),
            };
            if self.kind == Kind::Secondary && self.on && hot {
                fill = Color32::from_gray(0xd8);
            }
            if !enabled {
                fill = theme::SURFACE_HI;
                fg = theme::TEXT_DISABLED;
            }
            let radius = CornerRadius::same((h / 2.0) as u8);
            let p = ui.painter();
            if let Some(level) = self.level.filter(|_| enabled) {
                let shown = level.clamp(0.0, 1.0).sqrt();
                if shown > 0.05 {
                    let ring = btn.expand(1.5 + 3.5 * shown);
                    p.rect_stroke(
                        ring,
                        radius + 4,
                        Stroke::new(2.0, theme::GREEN_TEXT.gamma_multiply(0.35 + 0.65 * shown)),
                        StrokeKind::Outside,
                    );
                }
            }
            p.rect(
                btn,
                radius,
                fill,
                if self.on { Stroke::NONE } else { pal.stroke },
                StrokeKind::Inside,
            );
            paint_icon(
                p,
                Rect::from_center_size(btn.center(), Vec2::splat(22.0)),
                self.icon,
                fg,
            );
            let cap_color = if enabled {
                theme::TEXT_WEAK
            } else {
                theme::TEXT_DISABLED
            };
            p.galley(
                pos2(rect.center().x - caption.size().x / 2.0, btn.bottom() + 6.0),
                caption,
                cap_color,
            );
            if resp.has_focus() {
                focus_ring(ui, btn, radius);
            }
        }
        resp
    }
}

// ---------------------------------------------------------------- layout

/// A rounded surface that groups related controls.
pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(CornerRadius::same(theme::RADIUS))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

pub fn card_title(ui: &mut Ui, title: &str) {
    ui.label(
        RichText::new(title)
            .size(theme::SIZE_H2)
            .strong()
            .color(theme::TEXT),
    );
}

pub fn hint(ui: &mut Ui, text: &str) -> Response {
    ui.label(
        RichText::new(text)
            .size(theme::SIZE_SMALL)
            .color(theme::TEXT_WEAK),
    )
}

/// A small inline status line with an icon (validation, "Saved").
pub fn status_line(ui: &mut Ui, icon: Icon, color: Color32, text: &str) -> Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        self::icon(ui, icon, 14.0, color);
        ui.label(RichText::new(text).size(theme::SIZE_SMALL).color(color));
    })
    .response
}

/// A keyboard shortcut chip, e.g. `Ctrl+M`.
pub fn kbd(ui: &mut Ui, keys: &str) {
    egui::Frame::new()
        .fill(theme::SURFACE_HI)
        .stroke(Stroke::new(1.0, theme::BORDER_HI))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(
                RichText::new(keys)
                    .monospace()
                    .size(12.0)
                    .color(theme::TEXT),
            );
        });
}

/// A read-only, selectable one-line monospace field for codes and ids.
/// Long values scroll sideways; the full value is in the tooltip.
/// `name` is what a screen reader announces for the field.
pub fn code_box(ui: &mut Ui, name: &str, text: &str) -> Response {
    let mut shown = text;
    ui.add(
        egui::TextEdit::singleline(&mut shown)
            .font(egui::TextStyle::Monospace)
            .desired_width(f32::INFINITY)
            .text_color(theme::TEXT_WEAK)
            .margin(Margin::symmetric(10, 8)),
    )
    .accessible_name(format!("{name} (read only)"))
}

// ---------------------------------------------------------------- people & status

/// A stable color per peer id. All are dark enough for white initials (≥ 3:1).
pub fn avatar_color(id: &str) -> Color32 {
    const PALETTE: [Color32; 6] = [
        Color32::from_rgb(0x3b, 0x6e, 0xe6),
        Color32::from_rgb(0x7a, 0x58, 0xdc),
        Color32::from_rgb(0x1a, 0x85, 0x4f),
        Color32::from_rgb(0xb8, 0x5e, 0x1c),
        Color32::from_rgb(0xbd, 0x3f, 0x7a),
        Color32::from_rgb(0x1b, 0x83, 0x95),
    ];
    let h = id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    PALETTE[(h % PALETTE.len() as u64) as usize]
}

pub fn initial(name: &str) -> String {
    name.trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into())
}

/// Paint an avatar disc at `center`. `speaking` (0..1) draws a green ring.
pub fn paint_avatar(p: &Painter, center: Pos2, diameter: f32, name: &str, id: &str, speaking: f32) {
    let r = diameter / 2.0;
    if speaking > 0.02 {
        let t = speaking.clamp(0.0, 1.0);
        p.circle_stroke(
            center,
            r + 3.0 + 3.0 * t,
            Stroke::new(2.5, theme::GREEN_TEXT.gamma_multiply(0.3 + 0.7 * t)),
        );
    }
    p.circle_filled(center, r, avatar_color(id));
    p.text(
        center,
        Align2::CENTER_CENTER,
        initial(name),
        FontId::proportional(diameter * 0.44),
        Color32::WHITE,
    );
}

/// A circle with the name's initial.
pub fn avatar(ui: &mut Ui, name: &str, id: &str, diameter: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(diameter), Sense::hover());
    paint_avatar(ui.painter(), rect.center(), diameter, name, id, 0.0);
    resp
}

/// Expanding rings behind an avatar while a call rings. `t` is seconds.
pub fn paint_ripples(p: &Painter, center: Pos2, radius: f32, t: Option<f32>, color: Color32) {
    // Reduced motion: one still halo instead of expanding rings.
    let Some(t) = t else {
        p.circle_stroke(
            center,
            radius * 1.22,
            Stroke::new(3.0, color.gamma_multiply(0.45)),
        );
        return;
    };
    for k in 0..3 {
        let phase = (t / 2.4 + k as f32 / 3.0).fract();
        let r = radius * (1.0 + 0.7 * phase);
        let alpha = (1.0 - phase).powi(2) * 0.5;
        p.circle_stroke(center, r, Stroke::new(2.0, color.gamma_multiply(alpha)));
    }
}

/// What leads a pill's text.
enum Lead {
    Dot(Color32),
    Icon(Icon, Color32),
}

/// A small rounded label with a colored dot, e.g. "● Good connection · 23 ms".
pub fn pill(ui: &mut Ui, dot: Color32, text: &str) -> Response {
    paint_pill(ui, Lead::Dot(dot), text)
}

/// A pill with an icon instead of a dot.
pub fn icon_pill(ui: &mut Ui, icon: Icon, color: Color32, text: &str) -> Response {
    paint_pill(ui, Lead::Icon(icon, color), text)
}

fn paint_pill(ui: &mut Ui, lead: Lead, text: &str) -> Response {
    let galley = ui.painter().layout_no_wrap(
        text.to_string(),
        FontId::proportional(theme::SIZE_SMALL),
        theme::TEXT,
    );
    let lead_w = match lead {
        Lead::Dot(_) => 8.0,
        Lead::Icon(..) => 14.0,
    };
    let size = Vec2::new(10.0 + lead_w + 6.0 + galley.size().x + 12.0, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));
    let p = ui.painter();
    p.rect(
        rect,
        CornerRadius::same(13),
        theme::SURFACE_HI,
        Stroke::new(1.0, theme::BORDER),
        StrokeKind::Inside,
    );
    let lead_c = pos2(rect.left() + 10.0 + lead_w / 2.0, rect.center().y);
    match lead {
        Lead::Dot(c) => {
            p.circle_filled(lead_c, 4.0, c);
        }
        Lead::Icon(i, c) => paint_icon(p, Rect::from_center_size(lead_c, Vec2::splat(14.0)), i, c),
    }
    p.galley(
        pos2(
            rect.left() + 10.0 + lead_w + 6.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        theme::TEXT,
    );
    resp
}

/// A colored full-width banner (e.g. "You are sharing …").
pub fn banner<R>(ui: &mut Ui, fill: Color32, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(theme::RADIUS_SM))
        .inner_margin(Margin::symmetric(14, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A horizontal live audio level bar (0..1), green → amber → red at high peaks.
pub fn level_bar(ui: &mut Ui, level: f32, muted: bool) -> Response {
    let width = ui.available_width().clamp(80.0, 220.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 6.0), Sense::hover());
    let p = ui.painter();
    let radius = CornerRadius::same(3);
    p.rect_filled(rect, radius, theme::INPUT_BG);
    let shown = level.clamp(0.0, 1.0).sqrt();
    if shown > 0.01 {
        let fill_rect = Rect::from_min_size(rect.min, Vec2::new(rect.width() * shown, rect.height()));
        let color = if muted {
            theme::TEXT_WEAK
        } else if shown > 0.85 {
            theme::RED_TEXT
        } else if shown > 0.65 {
            theme::AMBER
        } else {
            theme::GREEN_TEXT
        };
        p.rect_filled(fill_rect, radius, color);
    }
    resp
}

/// A spinner drawn as a rotating arc, matching the icon stroke style.
pub fn spinner(ui: &mut Ui, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let stroke = Stroke::new((size * 0.11).max(1.5), color);
    // Reduced motion (animations off): a still, partly filled ring.
    if ui.style().animation_time == 0.0 {
        ui.painter().circle_stroke(
            rect.center(),
            size * 0.4,
            Stroke::new(stroke.width, color.gamma_multiply(0.3)),
        );
        ui.painter()
            .line(arc(rect.center(), size * 0.4, -90.0, 90.0, 16), stroke);
        return resp;
    }
    let t = ui.input(|i| i.time) as f32;
    let start = (t * 300.0) % 360.0;
    ui.painter().line(
        arc(rect.center(), size * 0.4, start, start + 270.0, 24),
        stroke,
    );
    ui.ctx().request_repaint();
    resp
}
