//! Core interactive controls: buttons, round icon buttons, chips, switches,
//! segmented controls, tabs, combo boxes, progress bars, level meters, and keycaps.

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Rect, Response, Role, Sense, Stroke, StrokeKind, Ui, Vec2,
    WidgetInfo, pos2, vec2,
};

use super::layout::one_line;
use super::motion::{
    anim_secs, bool_t, cursor_hand, ease_out_cubic, hover_t, motion_on, paint_shadow, press_t,
    smooth_level, smooth_value,
};
use super::theme::{Palette, mix};
use crate::ui::widgets::{self, Icon};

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
            let r = Rect::from_center_size(
                pos2(x + icon_sz / 2.0, draw_rect.center().y),
                Vec2::splat(icon_sz),
            );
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

/// A label on the left and an on/off switch on the right, full width.
pub fn switch(ui: &mut Ui, pal: &Palette, on: &mut bool, label: &str) -> Response {
    let w = ui.available_width();
    // A disabled `Ui` already fades its painter: no extra dimming here.
    let enabled = ui.is_enabled();
    let pad_x = 6.0;
    let text_w = (w - 52.0 - 2.0 * pad_x).max(60.0);
    let galley = ui
        .painter()
        .layout(label.to_owned(), FontId::proportional(14.0), pal.text, text_w);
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
        let track = Rect::from_center_size(
            pos2(rect.right() - pad_x - 18.0, rect.center().y),
            vec2(36.0, 20.0),
        );
        let t = bool_t(ui, resp.id, value, 0.14);
        let off = mix(mix(pal.hover, pal.weak, 0.35), mix(pal.hover, pal.weak, 0.50), hov);
        let on_c = mix(pal.accent, mix(pal.accent, pal.text, 0.15), hov);
        p.rect_filled(track, pill_radius(20.0), mix(off, on_c, t));
        let stretch = if motion_on(ui) { press * 2.5 } else { 0.0 };
        let knob_w = 14.0 + stretch;
        let knob_x = egui::lerp(
            (track.left() + 3.0 + knob_w / 2.0)..=(track.right() - 3.0 - knob_w / 2.0),
            t,
        );
        let knob = Rect::from_center_size(pos2(knob_x, track.center().y), vec2(knob_w, 14.0));
        paint_shadow(p, knob, pill_radius(14.0), 1, 4, 42);
        p.rect_filled(knob, pill_radius(14.0), Color32::WHITE);
        if resp.has_focus() {
            focus_ring_inset(ui, pal, rect, CornerRadius::same(10));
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

/// `total` split into `n` whole-pixel parts that add back up to `total` (floored).
fn even_split(total: f32, n: usize) -> Vec<f32> {
    let n = n.max(1);
    let total = total.max(0.0).floor();
    let base = (total / n as f32).floor();
    let extra = (total - base * n as f32) as usize;
    (0..n).map(|i| base + if i < extra { 1.0 } else { 0.0 }).collect()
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
pub fn segmented(
    ui: &mut Ui,
    pal: &Palette,
    name: &str,
    items: &[String],
    selected: Option<usize>,
) -> Option<usize> {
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
pub fn tabs(
    ui: &mut Ui,
    pal: &Palette,
    name: &str,
    items: &[String],
    selected: usize,
) -> Option<usize> {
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

/// An accessible dropdown filling `width` (or `ui.available_width()` when `None`).
pub fn combo(
    ui: &mut Ui,
    id: &str,
    name: &str,
    shown: &str,
    width: Option<f32>,
    add: impl FnOnce(&mut Ui),
) -> Response {
    let enabled = ui.is_enabled();
    let w = width.unwrap_or_else(|| ui.available_width());
    let resp = egui::ComboBox::from_id_salt(ui.scope_id().with(id))
        .width(w)
        .selected_text(shown)
        .truncate()
        .show_ui(ui, add)
        .response;
    let label = format!("{name}: {shown}");
    resp.widget_info(|| WidgetInfo::labeled(Role::ComboBox, enabled, &label));
    resp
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

/// A thin live level meter (0..1): smoothly eased green, amber near the top, red at peak.
pub fn meter(ui: &mut Ui, pal: &Palette, level: f32, muted: bool) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 7.0), Sense::hover());
    let pct = (level.clamp(0.0, 1.0) * 100.0).round();
    resp.widget_info(|| {
        WidgetInfo::labeled(
            Role::ProgressIndicator,
            true,
            if muted {
                format!("Microphone level {pct:.0}% (muted)")
            } else {
                format!("Microphone level {pct:.0}%")
            },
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

/// A key cap, e.g. "Ctrl+M", with a subtle bottom bevel.
pub fn kbd(ui: &mut Ui, pal: &Palette, keys: &str) -> Response {
    let g = ui
        .painter()
        .layout_no_wrap(keys.to_owned(), FontId::monospace(11.5), pal.text);
    let (rect, resp) = ui.allocate_exact_size(g.size() + vec2(12.0, 7.0), Sense::hover());
    let p = ui.painter();
    let r = CornerRadius::same(6);
    // Subtle 1.5 px keycap bottom lip.
    p.rect_filled(rect.translate(vec2(0.0, 1.5)), r, pal.border);
    p.rect(rect, r, pal.surface, Stroke::new(1.0, pal.border), StrokeKind::Inside);
    p.galley(rect.min + vec2(6.0, 3.0), g, pal.text);
    resp
}

#[cfg(test)]
mod tests {
    use super::super::test_util::{contrast, headless_ctx, run_pass};
    use super::super::theme::{DARK, LIGHT};
    use super::*;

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

    #[test]
    fn combo_uses_explicit_or_available_width() {
        let ctx = headless_ctx();
        let mut fixed_w = 0.0;
        let mut fill_w = 0.0;
        run_pass(
            &ctx,
            egui::RawInput {
                time: Some(1.0),
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0))),
                ..Default::default()
            },
            |ui| {
                fixed_w = combo(ui, "fixed", "Codec", "Auto", Some(96.0), |_| {}).rect.width();
                fill_w = combo(ui, "fill", "Device", "Default", None, |_| {}).rect.width();
            },
        );
        assert!((fixed_w - 96.0).abs() <= 2.0, "expected ~96.0, got {fixed_w}");
        assert!(fill_w > 200.0, "expected combo to fill available width, got {fill_w}");
    }
}
