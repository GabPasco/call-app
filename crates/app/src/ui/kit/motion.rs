//! Motion curves, hover/press/toggle interpolation, audio-level smoothing,
//! surface reveals, elevation shadows, and dashed outlines.

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Response, Shadow, Stroke, Ui, pos2, vec2};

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

#[cfg(test)]
mod tests {
    use super::super::test_util::{headless_ctx, run_pass};
    use super::*;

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
}
