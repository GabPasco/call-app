//! Painted icons, avatar colors, ringing ripples and the spinner.
//!
//! Icons are drawn with strokes instead of emoji so they look the same on every
//! system font. Buttons and other styled widgets live in [`super::kit`].

use eframe::egui::{
    Color32, CornerRadius, Painter, Pos2, Rect, Response, Sense, Stroke, StrokeKind, Ui, Vec2,
    vec2,
};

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
    Chat,
    Users,
    Attach,
    Send,
    Reply,
    Back,
    Forward,
    Down,
    Play,
    Pause,
    Download,
    Clock,
    More,
    Trash,
    Photo,
    Film,
    File,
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
        Icon::Chat => {
            // A speech bubble with its tail at the bottom left.
            p.line(
                [
                    arc(at(0.74, 0.32), 0.15 * s, 90.0, 0.0, 6),
                    arc(at(0.74, 0.55), 0.15 * s, 0.0, -90.0, 6),
                    vec![at(0.44, 0.70), at(0.24, 0.88), at(0.24, 0.70)],
                    arc(at(0.26, 0.55), 0.15 * s, 270.0, 180.0, 6),
                    arc(at(0.26, 0.32), 0.15 * s, 180.0, 90.0, 6),
                    vec![at(0.74, 0.17)],
                ]
                .concat(),
                st,
            );
        }
        Icon::Users => {
            p.circle_stroke(at(0.38, 0.33), 0.15 * s, st);
            p.line(arc(at(0.38, 0.90), 0.29 * s, 12.0, 168.0, 16), st);
            p.line(arc(at(0.66, 0.33), 0.15 * s, -90.0, 100.0, 12), st);
            p.line(arc(at(0.66, 0.90), 0.29 * s, 12.0, 74.0, 8), st);
        }
        Icon::Attach => {
            // A paperclip, drawn upright and leaning right.
            line(&[(0.80, 0.44), (0.47, 0.77)]);
            p.line(arc(at(0.345, 0.645), 0.177 * s, -45.0, -225.0, 12), st);
            line(&[(0.22, 0.52), (0.55, 0.19)]);
            p.line(arc(at(0.635, 0.275), 0.12 * s, 135.0, -45.0, 10), st);
            line(&[(0.72, 0.36), (0.41, 0.67)]);
            p.line(arc(at(0.368, 0.628), 0.06 * s, -45.0, -225.0, 8), st);
            line(&[(0.326, 0.586), (0.60, 0.31)]);
        }
        Icon::Send => {
            line(&[(0.12, 0.16), (0.90, 0.50), (0.12, 0.84), (0.26, 0.50), (0.12, 0.16)]);
            line(&[(0.26, 0.50), (0.56, 0.50)]);
        }
        Icon::Reply => {
            line(&[(0.38, 0.20), (0.12, 0.44), (0.38, 0.68)]);
            line(&[(0.12, 0.44), (0.58, 0.44)]);
            p.line(arc(at(0.58, 0.72), 0.28 * s, 90.0, 0.0, 10), st);
            line(&[(0.86, 0.72), (0.86, 0.82)]);
        }
        Icon::Back => line(&[(0.62, 0.18), (0.30, 0.50), (0.62, 0.82)]),
        Icon::Forward => line(&[(0.38, 0.18), (0.70, 0.50), (0.38, 0.82)]),
        Icon::Down => {
            line(&[(0.5, 0.16), (0.5, 0.82)]);
            line(&[(0.22, 0.54), (0.5, 0.82), (0.78, 0.54)]);
        }
        Icon::Play => {
            let pts = vec![at(0.28, 0.14), at(0.84, 0.50), at(0.28, 0.86)];
            p.add(eframe::egui::Shape::convex_polygon(pts, color, Stroke::new(w, color)));
        }
        Icon::Pause => {
            for x in [0.24, 0.58] {
                p.rect_filled(
                    Rect::from_min_max(at(x, 0.16), at(x + 0.18, 0.84)),
                    CornerRadius::same((s * 0.05) as u8),
                    color,
                );
            }
        }
        Icon::Download => {
            line(&[(0.5, 0.12), (0.5, 0.62)]);
            line(&[(0.28, 0.42), (0.5, 0.64), (0.72, 0.42)]);
            line(&[(0.14, 0.66), (0.14, 0.86), (0.86, 0.86), (0.86, 0.66)]);
        }
        Icon::Clock => {
            p.circle_stroke(at(0.5, 0.5), 0.38 * s, st);
            line(&[(0.5, 0.28), (0.5, 0.52), (0.66, 0.60)]);
        }
        Icon::More => {
            for x in [0.20, 0.5, 0.80] {
                p.circle_filled(at(x, 0.5), 0.085 * s, color);
            }
        }
        Icon::Trash => {
            line(&[(0.14, 0.26), (0.86, 0.26)]);
            line(&[(0.38, 0.26), (0.38, 0.12), (0.62, 0.12), (0.62, 0.26)]);
            line(&[(0.23, 0.26), (0.29, 0.88), (0.71, 0.88), (0.77, 0.26)]);
        }
        Icon::Photo => {
            rect_stroke(0.10, 0.16, 0.90, 0.84, 0.10);
            p.circle_filled(at(0.33, 0.38), 0.075 * s, color);
            line(&[(0.14, 0.74), (0.38, 0.54), (0.52, 0.66), (0.68, 0.46), (0.87, 0.68)]);
        }
        Icon::Film => {
            rect_stroke(0.08, 0.22, 0.66, 0.78, 0.10);
            line(&[(0.66, 0.44), (0.92, 0.28), (0.92, 0.72), (0.66, 0.56)]);
        }
        Icon::File => {
            // A page with its corner folded, and two lines on it.
            line(&[(0.58, 0.09), (0.20, 0.09), (0.20, 0.91), (0.80, 0.91), (0.80, 0.31), (0.58, 0.09)]);
            line(&[(0.58, 0.09), (0.58, 0.31), (0.80, 0.31)]);
            line(&[(0.35, 0.53), (0.65, 0.53)]);
            line(&[(0.35, 0.71), (0.65, 0.71)]);
        }
    }
}

/// An icon as an inline, non-interactive widget.
pub fn icon(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint_icon(ui.painter(), rect, icon, color);
    resp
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
        let phase = (t / 2.6 + k as f32 / 3.0).fract();
        // Ease-out radius so ripples glide gently outward and decelerate.
        let eased = 1.0 - (1.0 - phase).powi(2);
        let r = radius * (1.0 + 0.78 * eased);
        // Smooth fade-in from the avatar edge, then soft decay.
        let fade_in = (phase * 6.0).min(1.0);
        let alpha = fade_in * (1.0 - phase).powi(2) * 0.48;
        let width = 2.4 - 0.8 * phase;
        p.circle_stroke(center, r, Stroke::new(width, color.gamma_multiply(alpha)));
    }
}

/// A calm breathing halo for "Connecting…" before ringing begins.
pub fn paint_pulse_halo(p: &Painter, center: Pos2, radius: f32, t: Option<f32>, color: Color32) {
    let wave = match t {
        Some(t) => 0.5 - 0.5 * (t * 2.6).cos(),
        None => 0.5,
    };
    let r = radius * (1.12 + 0.14 * wave);
    let alpha = 0.22 + 0.26 * wave;
    p.circle_stroke(center, r, Stroke::new(2.5, color.gamma_multiply(alpha)));
}

/// A spinner drawn as a rotating arc on a faint track, matching the icon stroke style.
pub fn spinner(ui: &mut Ui, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let stroke = Stroke::new((size * 0.11).max(1.5), color);
    let track = Stroke::new(stroke.width, color.gamma_multiply(0.20));
    let r = size * 0.4;
    ui.painter().circle_stroke(rect.center(), r, track);
    // Reduced motion (animations off): a still, partly filled ring.
    if ui.style().animation_time == 0.0 {
        ui.painter()
            .line(arc(rect.center(), r, -90.0, 90.0, 16), stroke);
        return resp;
    }
    let t = ui.input(|i| i.time) as f32;
    // `arc` uses counter-clockwise angles (y up), so decreasing angles spin clockwise.
    let start = -(t * 320.0) % 360.0;
    // Gentle arc breathing gives a crisp modern spinner without extra cost.
    let sweep = 215.0 + 55.0 * (t * 2.2).sin();
    ui.painter().line(
        arc(rect.center(), r, start, start - sweep, 24),
        stroke,
    );
    // ~30 fps is plenty for a spinner and halves the cost on high-refresh screens.
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
    resp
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

    #[test]
    fn avatar_colors_keep_white_initial_readable() {
        let white_l = 1.0_f32;
        for id in ["a", "b", "c", "d", "e", "f", "alice", "bob", "carol", "dave", "eve", "frank"] {
            let c = avatar_color(id);
            let ratio = (white_l + 0.05) / (lum(c) + 0.05);
            assert!(ratio >= 3.0, "avatar_color({id:?}) = {c:?} has contrast {ratio:.2} < 3.0");
        }
    }

    #[test]
    fn clipped_offscreen_spinner_requests_no_repaint() {
        let ctx = eframe::egui::Context::default();
        ctx.all_styles_mut(|s| s.animation_time = 1.0 / 12.0);
        // Warm up initial context layout passes.
        for t in [0.1, 0.2] {
            let mut out = ctx.run_ui(eframe::egui::RawInput { time: Some(t), ..Default::default() }, |_| {});
            out.textures_delta.clear();
        }
        let mut out = ctx.run_ui(eframe::egui::RawInput { time: Some(1.0), ..Default::default() }, |ui| {
            // Clip rect excludes the spinner completely.
            ui.set_clip_rect(Rect::from_min_size(Pos2::new(500.0, 500.0), vec2(50.0, 50.0)));
            spinner(ui, 16.0, Color32::WHITE);
        });
        out.textures_delta.clear();
        assert!(
            out.viewport_output
                .values()
                .all(|v| v.repaint_delay == std::time::Duration::MAX),
            "offscreen clipped spinner must not schedule 30 fps repaints"
        );
    }
}
