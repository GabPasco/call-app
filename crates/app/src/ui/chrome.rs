//! The window's own title bar, used instead of the OS one where
//! [`CUSTOM_TITLE_BAR`] is on: a thin strip in the app's colors with the
//! title, minimize and close buttons. Dragging the strip moves the window
//! (Aero Snap included, since the OS runs the move), double-clicking it
//! maximizes or restores, and the window edges resize it.
//!
//! The close button sends the same close request as the OS one, so close to
//! tray keeps working.

use eframe::egui::{
    self, Color32, CursorIcon, FontId, Id, Margin, Order, PointerButton, Rect, ResizeDirection,
    Response, Role, Sense, Stroke, Ui, ViewportCommand, WidgetInfo, pos2, vec2,
};

use super::kit::{self, Palette};

/// Draw the window frame ourselves. Windows only for now: other platforms keep
/// their native decorations until the custom bar is checked there.
pub const CUSTOM_TITLE_BAR: bool = cfg!(windows);

/// Height of the title bar, in points.
pub const BAR_H: f32 = 32.0;
/// Width of a caption button, in points (as on Windows 11).
const BUTTON_W: f32 = 46.0;
/// How far inside the window edges a press starts a resize, in points.
const EDGE: f32 = 5.0;
/// Corners take a larger grab area, so diagonal resizes are easy to hit.
const CORNER: f32 = 12.0;

/// Windows 11's close-button red, and its pressed shade.
const CLOSE_HOVER: Color32 = Color32::from_rgb(0xc4, 0x2b, 0x1c);
const CLOSE_PRESS: Color32 = Color32::from_rgb(0xa8, 0x25, 0x18);

/// Height the title bar takes from the top of the window this pass: none
/// where the OS draws the frame, and none in full screen (the bar is hidden).
pub fn top_inset(ctx: &egui::Context) -> f32 {
    let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
    if CUSTOM_TITLE_BAR && !fullscreen { BAR_H } else { 0.0 }
}

/// Draw the title bar along the top of `ui`.
///
/// A top panel reserves the space; the bar itself is painted in a
/// [`Order::Tooltip`] area so it stays above (and usable over) the dimmed
/// backdrop of the settings and other sheets, like an OS title bar would.
pub fn title_bar(ui: &mut Ui, pal: &Palette, title: &str) {
    let (focused, maximized) = ui.input(|i| {
        let v = i.viewport();
        (v.focused.unwrap_or(true), v.maximized.unwrap_or(false))
    });
    let bar = egui::Panel::top("title_bar")
        .exact_size(BAR_H)
        .resizable(false)
        .show_separator_line(false)
        .frame(egui::Frame::new().fill(pal.bg).inner_margin(Margin::ZERO))
        .show(ui, |ui| ui.max_rect())
        .inner;
    let ctx = ui.ctx().clone();
    egui::Area::new(Id::unique("title_bar_area"))
        .order(Order::Tooltip)
        .fixed_pos(bar.min)
        .constrain(false)
        .show(&ctx, |ui| {
            ui.painter().rect_filled(bar, 0.0, pal.bg);
            // Registered first, so the buttons drawn after it win the hit test.
            // Non-focusable so Tab stays in app content, like a native title bar.
            let drag = ui.interact(bar, Id::unique("title_bar_drag"), Sense::CLICK | Sense::DRAG);
            if drag.double_clicked() {
                ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
            } else if drag.is_pointer_button_down_on()
                && ui.input(|i| i.pointer.button_pressed(PointerButton::Primary))
            {
                // Hand the move to the OS on press, as a native caption does:
                // waiting for egui's drag threshold would leave the window
                // trailing the cursor by that distance.
                ctx.send_viewport_cmd(ViewportCommand::StartDrag);
            }

            let close = Rect::from_min_size(pos2(bar.right() - BUTTON_W, bar.top()), vec2(BUTTON_W, BAR_H));
            let min = close.translate(vec2(-BUTTON_W, 0.0));
            let fg = if focused { pal.weak } else { kit::mix(pal.weak, pal.bg, 0.45) };
            let text_left = bar.left() + 14.0;
            let text_w = min.left() - 8.0 - text_left;
            if text_w >= 10.0 {
                let text_clip = Rect::from_min_max(bar.min, pos2(min.left() - 8.0, bar.bottom()));
                let g = ui.painter().layout_job(kit::one_line(title, FontId::proportional(12.5), fg, text_w));
                ui.painter().with_clip_rect(text_clip).galley(
                    pos2(text_left, bar.center().y - g.size().y / 2.0),
                    g,
                    fg,
                );
            }

            if caption_button(ui, pal, min, Glyph::Minimize, focused).clicked() {
                ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
            }
            if caption_button(ui, pal, close, Glyph::Close, focused).clicked() {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Glyph {
    Minimize,
    Close,
}

fn caption_button(ui: &mut Ui, pal: &Palette, rect: Rect, glyph: Glyph, focused: bool) -> Response {
    let id = Id::unique(("caption_button", glyph as u8));
    // Sensing drags too makes the button, not the bar under it, own a press
    // that starts on it: egui routes clicks and drags to separate widgets.
    // Non-focusable so Tab stays in app content, like native caption buttons.
    let resp = ui.interact(rect, id, Sense::CLICK | Sense::DRAG);
    let label = match glyph {
        Glyph::Minimize => "Minimize",
        Glyph::Close => "Close",
    };
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let hov = kit::hover_t(ui, id, resp.hovered());
    let pressed = resp.is_pointer_button_down_on();
    let (fill, fg) = match glyph {
        Glyph::Close => {
            let fill = if pressed { CLOSE_PRESS } else { CLOSE_HOVER };
            let idle = if focused { pal.text } else { pal.weak };
            (fill.gamma_multiply(hov), kit::mix(idle, Color32::WHITE, hov))
        }
        Glyph::Minimize => {
            let fill = if pressed { kit::mix(pal.hover, pal.text, 0.08) } else { pal.hover };
            (fill.gamma_multiply(hov), if focused { pal.text } else { pal.weak })
        }
    };
    let p = ui.painter();
    if fill.a() > 0 {
        p.rect_filled(rect, 0.0, fill);
    }
    // Hairline glyphs, snapped to physical pixels so they stay crisp at 125 %/150 %.
    let ppp = ui.ctx().pixels_per_point();
    let snap = |v: f32| (v * ppp).round() / ppp;
    let c = pos2(snap(rect.center().x), snap(rect.center().y));
    let stroke = Stroke::new(1.0, fg);
    let h = 5.0;
    match glyph {
        Glyph::Minimize => {
            p.line_segment([pos2(c.x - h, c.y), pos2(c.x + h, c.y)], stroke);
        }
        Glyph::Close => {
            p.line_segment([pos2(c.x - h, c.y - h), pos2(c.x + h, c.y + h)], stroke);
            p.line_segment([pos2(c.x - h, c.y + h), pos2(c.x + h, c.y - h)], stroke);
        }
    }
    resp
}

fn cursor_for(dir: ResizeDirection) -> CursorIcon {
    match dir {
        ResizeDirection::North | ResizeDirection::South => CursorIcon::ResizeVertical,
        ResizeDirection::East | ResizeDirection::West => CursorIcon::ResizeHorizontal,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::ResizeNwSe,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::ResizeNeSw,
    }
}

/// The resize handles of a window whose content fills `screen`: edge bands
/// [`EDGE`] deep, then L-shaped corners reaching [`CORNER`] along each edge
/// (two rects each). Later entries win where they overlap, as egui's hit test
/// prefers the widget registered last.
fn handles(screen: Rect) -> [(ResizeDirection, Rect); 12] {
    use ResizeDirection::*;
    let (l, r, t, b) = (screen.left(), screen.right(), screen.top(), screen.bottom());
    let rect = |x0: f32, y0: f32, x1: f32, y1: f32| Rect::from_min_max(pos2(x0, y0), pos2(x1, y1));
    let (c, e) = (CORNER, EDGE);
    [
        (North, rect(l, t, r, t + e)),
        (South, rect(l, b - e, r, b)),
        (West, rect(l, t, l + e, b)),
        (East, rect(r - e, t, r, b)),
        (NorthWest, rect(l, t, l + c, t + e)),
        (NorthWest, rect(l, t, l + e, t + c)),
        (NorthEast, rect(r - c, t, r, t + e)),
        (NorthEast, rect(r - e, t, r, t + c)),
        (SouthWest, rect(l, b - e, l + c, b)),
        (SouthWest, rect(l, b - c, l + e, b)),
        (SouthEast, rect(r - c, b - e, r, b)),
        (SouthEast, rect(r - e, b - c, r, b)),
    ]
}

/// Resize handles along the window edges, above everything else so a press
/// there never reaches a widget underneath (the close button sits in the
/// top-right corner). Call last in the pass. Off while maximized or fullscreen.
///
/// The area is shown every pass, even when the pointer is nowhere near an
/// edge: egui gives an area's first pass to an invisible sizing pass, so one
/// that only appeared on hover would let the very first press fall through.
pub fn resize_edges(ctx: &egui::Context) {
    let (maximized, fullscreen) = ctx.input(|i| {
        let v = i.viewport();
        (v.maximized.unwrap_or(false), v.fullscreen.unwrap_or(false))
    });
    let screen = ctx.content_rect();
    let active = !(maximized || fullscreen)
        && screen.width() >= 2.0 * CORNER
        && screen.height() >= 2.0 * CORNER;
    egui::Area::new(Id::unique("resize_edges"))
        .order(Order::Tooltip)
        .fixed_pos(screen.min)
        .constrain(false)
        .show(ctx, |ui| {
            if !active {
                return;
            }
            for (i, (dir, rect)) in handles(screen).into_iter().enumerate() {
                // Click too, so the press can't also click a button underneath.
                // Non-focusable so the 12 edge handles don't enter keyboard Tab order.
                let resp = ui.interact(rect, Id::unique(("resize_handle", i)), Sense::CLICK | Sense::DRAG);
                if resp.hovered() || resp.is_pointer_button_down_on() {
                    ctx.set_cursor_icon(cursor_for(dir));
                }
                if resp.is_pointer_button_down_on() && ctx.input(|i| i.pointer.primary_pressed()) {
                    ctx.send_viewport_cmd(ViewportCommand::BeginResize(dir));
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Pos2;

    /// Which resize handle `pos` should be on, for a window whose content fills
    /// `screen`, written plainly as the spec [`handles`] is checked against.
    fn resize_direction(screen: Rect, pos: Pos2) -> Option<ResizeDirection> {
        if !screen.contains(pos) {
            return None;
        }
        let near = |d: f32, band: f32| d < band;
        let (l, r) = (pos.x - screen.left(), screen.right() - pos.x);
        let (t, b) = (pos.y - screen.top(), screen.bottom() - pos.y);
        let corner = |a: f32, b: f32| near(a, CORNER) && near(b, CORNER) && (near(a, EDGE) || near(b, EDGE));
        Some(if corner(t, l) {
            ResizeDirection::NorthWest
        } else if corner(t, r) {
            ResizeDirection::NorthEast
        } else if corner(b, l) {
            ResizeDirection::SouthWest
        } else if corner(b, r) {
            ResizeDirection::SouthEast
        } else if near(t, EDGE) {
            ResizeDirection::North
        } else if near(b, EDGE) {
            ResizeDirection::South
        } else if near(l, EDGE) {
            ResizeDirection::West
        } else if near(r, EDGE) {
            ResizeDirection::East
        } else {
            return None;
        })
    }

    /// Run one pass of `title_bar` (over a central panel, as in the app) on a
    /// 400x500 window with `events`, returning the viewport commands it sent.
    fn bar_pass(ctx: &egui::Context, t: f64, events: Vec<egui::Event>) -> Vec<ViewportCommand> {
        let input = egui::RawInput {
            time: Some(t),
            screen_rect: Some(screen()),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            title_bar(ui, &kit::LIGHT, "call-app");
            egui::CentralPanel::default().show(ui, |_| {});
            resize_edges(ui.ctx());
        });
        out.textures_delta.clear();
        out.viewport_output.into_values().flat_map(|v| v.commands).collect()
    }

    fn click_at(ctx: &egui::Context, t: f64, pos: Pos2) -> Vec<ViewportCommand> {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let mut cmds = bar_pass(ctx, t, vec![egui::Event::PointerMoved(pos), button(true)]);
        cmds.extend(bar_pass(ctx, t + 0.05, vec![button(false)]));
        cmds
    }

    fn warm_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        for t in [0.1, 0.2] {
            bar_pass(&ctx, t, Vec::new());
        }
        ctx
    }

    #[test]
    fn caption_buttons_send_minimize_and_close() {
        let ctx = warm_ctx();
        let y = BAR_H / 2.0;
        let close = click_at(&ctx, 1.0, pos2(400.0 - BUTTON_W / 2.0, y));
        assert!(close.contains(&ViewportCommand::Close), "{close:?}");
        assert!(!close.contains(&ViewportCommand::StartDrag), "{close:?}");
        let min = click_at(&ctx, 2.0, pos2(400.0 - BUTTON_W * 1.5, y));
        assert!(min.contains(&ViewportCommand::Minimized(true)), "{min:?}");
        assert!(!min.contains(&ViewportCommand::Close), "{min:?}");
    }

    #[test]
    fn a_press_on_the_corner_resizes_instead_of_closing() {
        let ctx = warm_ctx();
        let corner = pos2(399.0, 1.0);
        bar_pass(&ctx, 1.0, vec![egui::Event::PointerMoved(corner)]);
        let cmds = click_at(&ctx, 1.1, corner);
        assert!(
            cmds.contains(&ViewportCommand::BeginResize(ResizeDirection::NorthEast)),
            "{cmds:?}"
        );
        assert!(!cmds.contains(&ViewportCommand::Close), "{cmds:?}");
        assert!(!cmds.contains(&ViewportCommand::StartDrag), "{cmds:?}");
    }

    #[test]
    fn pressing_the_bar_moves_the_window_and_double_click_maximizes() {
        let ctx = warm_ctx();
        let pos = pos2(150.0, BAR_H / 2.0);
        let first = click_at(&ctx, 1.0, pos);
        assert!(first.contains(&ViewportCommand::StartDrag), "{first:?}");
        let second = click_at(&ctx, 1.15, pos);
        assert!(second.contains(&ViewportCommand::Maximized(true)), "{second:?}");
        // Below the bar is app content, not the caption.
        let body = click_at(&ctx, 3.0, pos2(150.0, BAR_H + 20.0));
        assert!(!body.contains(&ViewportCommand::StartDrag), "{body:?}");
    }

    fn screen() -> Rect {
        Rect::from_min_size(Pos2::ZERO, vec2(400.0, 500.0))
    }

    #[test]
    fn edges_and_corners_map_to_resize_directions() {
        let s = screen();
        assert_eq!(resize_direction(s, pos2(200.0, 1.0)), Some(ResizeDirection::North));
        assert_eq!(resize_direction(s, pos2(200.0, 498.0)), Some(ResizeDirection::South));
        assert_eq!(resize_direction(s, pos2(1.0, 250.0)), Some(ResizeDirection::West));
        assert_eq!(resize_direction(s, pos2(399.0, 250.0)), Some(ResizeDirection::East));
        assert_eq!(resize_direction(s, pos2(2.0, 2.0)), Some(ResizeDirection::NorthWest));
        assert_eq!(resize_direction(s, pos2(398.0, 2.0)), Some(ResizeDirection::NorthEast));
        assert_eq!(resize_direction(s, pos2(2.0, 498.0)), Some(ResizeDirection::SouthWest));
        assert_eq!(resize_direction(s, pos2(398.0, 498.0)), Some(ResizeDirection::SouthEast));
        // Corners reach further along each edge than the edge band is deep.
        assert_eq!(resize_direction(s, pos2(390.0, 2.0)), Some(ResizeDirection::NorthEast));
        assert_eq!(resize_direction(s, pos2(398.0, 10.0)), Some(ResizeDirection::NorthEast));
    }

    #[test]
    fn interior_and_outside_points_do_not_resize() {
        let s = screen();
        assert_eq!(resize_direction(s, pos2(200.0, 250.0)), None);
        // Inside the corner square but away from both edges: a plain click.
        assert_eq!(resize_direction(s, pos2(390.0, 10.0)), None);
        // Just inside the band limit.
        assert_eq!(resize_direction(s, pos2(200.0, EDGE + 0.5)), None);
        assert_eq!(resize_direction(s, pos2(-1.0, 250.0)), None);
        assert_eq!(resize_direction(s, pos2(200.0, 501.0)), None);
    }

    #[test]
    fn handles_agree_with_resize_direction() {
        let s = screen();
        // The last handle containing a point is the one egui hands the press to.
        let owner = |p: Pos2| handles(s).into_iter().rev().find(|(_, r)| r.contains(p)).map(|(d, _)| d);
        let mut y = 0.25;
        while y < 500.0 {
            let mut x = 0.25;
            while x < 400.0 {
                let p = pos2(x, y);
                assert_eq!(owner(p), resize_direction(s, p), "at {p:?}");
                x += if (14.0..386.0).contains(&x) { 7.0 } else { 0.5 };
            }
            y += if (14.0..486.0).contains(&y) { 7.0 } else { 0.5 };
        }
    }

    #[test]
    fn resize_cursors_match_their_axis() {
        assert_eq!(cursor_for(ResizeDirection::North), CursorIcon::ResizeVertical);
        assert_eq!(cursor_for(ResizeDirection::West), CursorIcon::ResizeHorizontal);
        assert_eq!(cursor_for(ResizeDirection::SouthEast), CursorIcon::ResizeNwSe);
        assert_eq!(cursor_for(ResizeDirection::SouthWest), CursorIcon::ResizeNeSw);
    }

    #[test]
    fn chrome_and_resize_handles_do_not_enter_tab_order() {
        let ctx = egui::Context::default();
        let pass = |t: f64, events: Vec<egui::Event>| -> (Id, Id) {
            let mut ids = (Id::NULL, Id::NULL);
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(screen()),
                    events,
                    ..Default::default()
                },
                |ui| {
                    title_bar(ui, &kit::LIGHT, "call-app");
                    egui::CentralPanel::default().show(ui, |ui| {
                        ids.0 = ui.button("First").id;
                        ids.1 = ui.button("Second").id;
                    });
                    resize_edges(ui.ctx());
                },
            );
            out.textures_delta.clear();
            ids
        };
        pass(0.1, Vec::new());
        let (a, b) = pass(0.2, Vec::new());
        let tab = || {
            vec![egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }]
        };
        let mut seen = Vec::new();
        for step in 0..4 {
            pass(0.3 + step as f64 * 0.1, tab());
            let f = ctx.memory(|m| m.focused());
            assert!(
                f.is_none() || f == Some(a) || f == Some(b),
                "step {step} landed on chrome: {f:?}"
            );
            seen.push(f);
        }
        assert!(seen.contains(&Some(a)) && seen.contains(&Some(b)), "{seen:?}");
    }

    #[test]
    fn long_title_ellipsizes_and_tiny_window_stays_valid() {
        let ctx = egui::Context::default();
        let long = "In call with Maximiliana Wolfeschlegelsteinhausen, Ardeshir — call-app";
        let mut last_shapes = Vec::new();
        for t in [0.1, 0.2, 0.3] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(380.0, 480.0))),
                    ..Default::default()
                },
                |ui| {
                    title_bar(ui, &kit::LIGHT, long);
                    egui::CentralPanel::default().show(ui, |_| {});
                    resize_edges(ui.ctx());
                },
            );
            out.textures_delta.clear();
            last_shapes = out.shapes;
        }
        let max_x = 380.0 - 2.0 * BUTTON_W - 8.0;
        let mut saw_title = false;
        for clipped in &last_shapes {
            if let egui::Shape::Text(t) = &clipped.shape {
                saw_title = true;
                assert!(t.galley.elided, "long title should ellipsize: {:?}", t.galley.text());
                let r = t.galley.rect.translate(t.pos.to_vec2());
                assert!(r.right() <= max_x + 0.5, "title ran past caption buttons: {r:?} > {max_x}");
            }
        }
        assert!(saw_title);

        // Zero-size / minimized window must not panic or send resize commands.
        let mut tiny = ctx.run_ui(
            egui::RawInput {
                time: Some(0.4),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::Vec2::ZERO)),
                ..Default::default()
            },
            |ui| {
                title_bar(ui, &kit::LIGHT, long);
                egui::CentralPanel::default().show(ui, |_| {});
                resize_edges(ui.ctx());
            },
        );
        tiny.textures_delta.clear();
    }
}
