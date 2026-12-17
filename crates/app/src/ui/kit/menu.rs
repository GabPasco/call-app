//! Context menus and tile popups: styled menu frame, popup helpers, person
//! headers, titles, separators, and accessible menu rows.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, Pos2, Rect, Response, Role, Sense, Shadow,
    Stroke, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use super::avatar::paint_avatar;
use super::controls::focus_ring_inset;
use super::layout::one_line;
use super::motion::{cursor_hand, hover_t, press_t};
use super::theme::{Palette, mix, shadow_alpha};
use crate::ui::widgets::{self, Icon};

/// Inside padding of menu rows, so headings and items line up.
const MENU_PAD: f32 = 10.0;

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
        let pos = resp
            .interact_pointer_pos()
            .unwrap_or_else(|| resp.rect.center());
        resp.ctx.data_mut(|d| d.insert_temp(anchor_key, Some(pos)));
        Some(egui::SetOpenCommand::Bool(true))
    } else if kbd_open || (open_on_click && resp.clicked()) {
        resp.ctx
            .data_mut(|d| d.insert_temp(anchor_key, Option::<Pos2>::None));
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

/// Show a styled right-click context menu of `width` with `CloseOnClickOutside`
/// and flush vertical item spacing. Returns `Some(InnerResponse)` while open.
pub fn show_context_menu<R>(
    resp: &Response,
    pal: &Palette,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> Option<egui::InnerResponse<R>> {
    show_popup_menu(context_menu(resp, pal), width, add)
}

/// Show a styled left- or right-click tile menu of `width` with `CloseOnClickOutside`
/// and flush vertical item spacing. Returns `Some(InnerResponse)` while open.
pub fn show_tile_menu<R>(
    resp: &Response,
    pal: &Palette,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> Option<egui::InnerResponse<R>> {
    show_popup_menu(tile_menu(resp, pal), width, add)
}

fn show_popup_menu<R>(
    popup: egui::Popup<'_>,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> Option<egui::InnerResponse<R>> {
    popup
        .width(width)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_min_width((width - 10.0).max(0.0));
            ui.spacing_mut().item_spacing.y = 0.0;
            add(ui)
        })
}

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
pub fn menu_item(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    label: &str,
    color: Color32,
) -> Response {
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
            let r = Rect::from_center_size(
                pos2(rect.left() + MENU_PAD + 8.0, rect.center().y),
                Vec2::splat(16.0),
            );
            widgets::paint_icon(p, r, icon, color);
        }
        let x = rect.left() + MENU_PAD + 16.0 + 10.0;
        let g = p.layout_job(one_line(
            label,
            FontId::proportional(14.0),
            color,
            (rect.right() - MENU_PAD - x).max(20.0),
        ));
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

#[cfg(test)]
mod tests {
    use super::super::test_util::{headless_ctx, run_pass};
    use super::super::theme::LIGHT;
    use super::*;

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
                if let Some(inner) = show_tile_menu(&resp, &LIGHT, 220.0, |ui| {
                    let _ = ui.button("Inside action");
                }) {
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
                show_context_menu(&resp, &LIGHT, 220.0, |ui| {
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
}
