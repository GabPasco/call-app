//! Home: a light speed-dial board. Your invite code is the first tile, every
//! saved friend is a tile you click to call, and the box on top calls any code.

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Key, Layout, Margin, Modifiers, Rect, Response,
    RichText, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use super::kit::{self, Palette, Tone};
use super::widgets::{self, Icon};
use super::{App, keys, shortcut_text};
use crate::call::logic::{normalize_target, short_id};
use crate::call::{Command, Phase, UiState};
use crate::chat::ConversationId;
use crate::config::Contact;
use crate::update::Status as UpdateStatus;

/// Show a filter over the grid once there are this many friends.
const FILTER_MIN: usize = 6;
/// Space between tiles.
pub const GAP: f32 = 10.0;
/// Height kept under the dial box for its hint line.
const JOIN_HINT_H: f32 = 26.0;
/// Longest display name, in characters.
pub const NAME_MAX: usize = 48;

/// What the dial box thinks of its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Empty,
    Own,
    Invalid(&'static str),
    Valid(String),
}

pub fn check_target(input: &str, state: &UiState) -> Target {
    if input.trim().is_empty() {
        return Target::Empty;
    }
    match normalize_target(input) {
        Err(e) => Target::Invalid(e),
        Ok(t)
            if state.ticket.as_deref() == Some(t.as_str())
                || state.my_id.as_deref() == Some(t.as_str())
                || state
                    .my_id
                    .as_deref()
                    .is_some_and(|me| call_net::target_id(&t).ok().as_deref() == Some(me)) =>
        {
            Target::Own
        }
        Ok(t) => Target::Valid(t),
    }
}

/// Why calling isn't possible right now, if it isn't.
pub fn blocker(phase: &Phase) -> Option<&'static str> {
    match phase {
        Phase::Idle => None,
        Phase::Starting => Some("Still connecting to the network…"),
        Phase::Failed { .. } => Some("Offline. Retry the connection first."),
        _ => Some("Finish the current call first."),
    }
}

/// Contacts whose name contains `query` or whose id starts with it
/// (case-insensitive), in saved order.
pub fn matching_contacts<'a>(contacts: &'a [Contact], query: &str) -> Vec<&'a Contact> {
    let q = query.trim().to_lowercase();
    contacts
        .iter()
        .filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q) || c.id.starts_with(&q))
        .collect()
}

/// Columns for `count` tiles at least `min_w` wide in `avail_w`.
pub fn columns(avail_w: f32, min_w: f32, gap: f32, count: usize) -> usize {
    let fit = ((avail_w + gap) / (min_w + gap)).floor().max(1.0) as usize;
    fit.min(count.max(1))
}

/// How many tile columns fit: at least 2, at most 4.
pub fn tile_columns(avail_w: f32, count: usize) -> usize {
    columns(avail_w, 118.0, GAP, count.max(2)).clamp(2, 4)
}

impl App {
    pub(super) fn home(&mut self, ui: &mut Ui, state: &UiState) {
        let pal = kit::palette(ui.ctx());
        let ctx = ui.ctx().clone();
        // The chats button has its name on it when there's room for it and ours.
        let chats_w = if ui.available_width() >= 420.0 { kit::button_width(ui, true, "Chats", 36.0) } else { 36.0 };
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new("Hi,").size(24.0).color(pal.weak));
                    let w = (ui.available_width() - 106.0 - chats_w).max(80.0);
                    self.name_label(ui, pal, 24.0, w);
                });
                let (c, text, tip) = network_status(pal, state);
                let connecting = matches!(state.phase, Phase::Starting);
                kit::dot_label_pulsing(ui, c, text, pal.weak, connecting).on_hover_text(tip);
            });
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                let tip = format!("Settings ({})", shortcut_text(&ctx, &keys::SETTINGS));
                ui.spacing_mut().item_spacing.x = 6.0;
                if kit::round(ui, pal, Icon::Sliders, Tone::Plain, 36.0, &tip, 0.0).clicked() {
                    self.toggle_settings();
                }
                self.pin_button(ui, pal, 36.0);
                self.home_chats_button(ui, pal, state, chats_w > 36.0);
            });
        });
        ui.add_space(8.0);
        self.network_strip(ui, pal, state);
        self.chat_error_strip(ui, pal);
        self.update_strip(ui, pal);

        // The dial box.
        let mut submit = false;
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 96.0).max(110.0);
            let dial = kit::clearable_field(
                ui,
                pal,
                &mut self.join_input,
                "Paste an invite code to call",
                w,
                true,
                "Invite code",
                true,
            );
            // A sheet over Home keeps the keyboard; take it once the sheet closes.
            let covered = self.active_sheet.is_open();
            if !covered && std::mem::take(&mut self.focus_query) {
                dial.response.request_focus();
            }
            if dial.changed() {
                self.join_error = None;
            }
            submit |= dial.submitted;
            let target = check_target(&self.join_input, state);
            let block = blocker(&state.phase);
            let ready = block.is_none() && matches!(target, Target::Valid(_));
            let disabled_tip = match (block, &target) {
                (Some(why), _) => why,
                (None, Target::Empty) => "Paste an invite code first",
                (None, Target::Own) => "That's your own code — send it to a friend instead",
                (None, Target::Invalid(e)) => e,
                (None, Target::Valid(_)) => "",
            };
            let go = ui
                .add_enabled_ui(ready, |ui| {
                    kit::button(ui, pal, Tone::Accent, Some(Icon::Phone), "Call", vec2(88.0, 38.0))
                })
                .inner
                .on_hover_text("Enter")
                .on_disabled_hover_text(disabled_tip);
            submit |= go.clicked();
        });
        if submit {
            self.submit_join(state);
        }
        self.join_hint(ui, pal, state);

        let contacts = self.shared.config().contacts.clone();
        ui.horizontal(|ui| {
            kit::section(ui, pal, "Your people");
            if contacts.len() >= FILTER_MIN || !self.contact_filter.is_empty() {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let w = ui.available_width().min(160.0);
                    kit::search_field(
                        ui,
                        pal,
                        &mut self.contact_filter,
                        "Find a friend",
                        w,
                        "Find a friend",
                        true,
                    );
                });
            }
        });
        ui.add_space(4.0);
        let shown: Vec<Contact> = matching_contacts(&contacts, &self.contact_filter)
            .into_iter()
            .cloned()
            .collect();
        let blocked = blocker(&state.phase);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Keep 5 px inner breathing room so focus rings and hover shadows never clip.
                egui::Frame::new().inner_margin(Margin::same(5)).show(ui, |ui| {
                    // Tiles: our code, then friends (or a hint when there are none).
                    let total = shown.len() + 1 + usize::from(contacts.is_empty());
                    let cols = tile_columns(ui.available_width(), total);
                    let side = ((ui.available_width() - GAP * (cols as f32 - 1.0)) / cols as f32).floor();
                    let size = vec2(side, (side * 0.92).max(110.0));
                    let mut i = 0;
                    let mut menu_open = false;
                    while i < total {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = GAP;
                            for _ in 0..cols {
                                if i >= total {
                                    break;
                                }
                                if i == 0 {
                                    self.code_tile(ui, pal, state, size);
                                } else if contacts.is_empty() {
                                    hint_tile(ui, pal, size);
                                } else {
                                    let c = &shown[i - 1];
                                    let resp = contact_tile(ui, pal, c, size, blocked);
                                    if resp.clicked() && blocked.is_none() {
                                        self.dial(c.id.clone(), c.name.clone());
                                    }
                                    menu_open |= self.contact_menu(&resp, pal, c);
                                }
                                i += 1;
                            }
                        });
                        ui.add_space(GAP - ui.spacing().item_spacing.y);
                    }
                    if !menu_open {
                        // A closed menu forgets a half-confirmed Remove.
                        self.confirm_remove = None;
                    }
                    if shown.is_empty() && !contacts.is_empty() {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(kit::weak(pal, "Nobody matches that search."));
                            if kit::button(ui, pal, Tone::Ghost, None, "Clear search", vec2(0.0, 26.0)).clicked() {
                                self.contact_filter.clear();
                            }
                        });
                    }
                });
            });
    }

    /// Our name, as text that turns into a box when clicked.
    fn name_label(&mut self, ui: &mut Ui, pal: &Palette, size: f32, width: f32) {
        if self.editing_name {
            let te = ui.add(
                egui::TextEdit::singleline(&mut self.name_edit)
                    .font(FontId::proportional(size))
                    .desired_width(width)
                    .char_limit(NAME_MAX)
                    .margin(Margin::symmetric(8, 2)),
            );
            let value = self.name_edit.clone();
            te.widget_info(|| egui::WidgetInfo::text_edit(true, &value, &value, "Display name"));
            if std::mem::take(&mut self.focus_name) {
                te.request_focus();
            }
            if te.lost_focus() {
                // Esc keeps the old name; Enter or clicking away saves.
                if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                    self.name_edit = self.shared.config().display_name.clone();
                } else {
                    self.commit_name();
                }
                self.editing_name = false;
            }
            return;
        }
        let name = self.shared.config().display_name.clone();
        let saved = self.flash.active(ui.ctx(), "name");
        let id = ui.scope_id().with("name_btn");
        let saved_t = kit::bool_t(ui, id.with("saved"), saved, 0.16);
        let badge_galley = (saved_t > 0.02).then(|| {
            ui.painter()
                .layout_no_wrap("Saved".into(), FontId::proportional(11.5), pal.go_text)
        });
        // Keep the badge slot fixed while visible (fade opacity only) so long names
        // never re-truncate and jitter frame-by-frame during fade-in/out.
        let badge_w = badge_galley.as_ref().map_or(0.0, |g| g.size().x + 26.0);
        let badge_reserve = if badge_w > 0.0 { badge_w + 6.0 } else { 0.0 };
        let avail_w = (width - badge_reserve).max(60.0);
        let pad_x = 5.0;
        let galley = ui.painter().layout_job(kit::one_line(
            &name,
            FontId::proportional(size),
            pal.text,
            (avail_w - 26.0 - 2.0 * pad_x).max(34.0),
        ));
        let btn_w = (galley.size().x + 26.0 + 2.0 * pad_x).min(avail_w);
        let btn_h = (galley.size().y + 4.0).max(30.0);
        let (rect, resp) = ui.allocate_exact_size(vec2(btn_w, btn_h), Sense::click());
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Display name: {name}")));
        let hov = kit::hover_t(ui, id, resp.hovered() || resp.has_focus());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
        }
        let p = ui.painter();
        let r = CornerRadius::same(8);
        if hov > 0.01 {
            p.rect_filled(rect, r, pal.raised.gamma_multiply(hov));
        }
        let text_pos = pos2(rect.left() + pad_x, rect.center().y - galley.size().y / 2.0);
        let text_w = galley.size().x;
        p.galley(text_pos, galley, pal.text);
        if hov > 0.04 {
            let icon_r = Rect::from_center_size(
                pos2(rect.left() + pad_x + text_w + 13.0, rect.center().y),
                Vec2::splat(13.0),
            );
            widgets::paint_icon(p, icon_r, Icon::Edit, pal.weak.gamma_multiply(hov));
        }
        if resp.has_focus() {
            kit::focus_ring_inset(ui, pal, rect, r);
        }
        let resp = resp.on_hover_text("Your name, as friends see it. Click to change it.");
        if let Some(g) = badge_galley {
            let (b_rect, _) = ui.allocate_exact_size(vec2(badge_w, g.size().y + 8.0), Sense::hover());
            let bp = ui.painter().with_clip_rect(b_rect);
            bp.rect_filled(
                b_rect,
                CornerRadius::same(10),
                pal.go_text.gamma_multiply(0.14 * saved_t),
            );
            let check_r = Rect::from_center_size(pos2(b_rect.left() + 11.0, b_rect.center().y), Vec2::splat(11.0));
            widgets::paint_icon(&bp, check_r, Icon::Check, pal.go_text.gamma_multiply(saved_t));
            bp.galley(
                pos2(b_rect.left() + 20.0, b_rect.center().y - g.size().y / 2.0),
                g,
                pal.go_text.gamma_multiply(saved_t),
            );
        }
        if resp.clicked() {
            self.name_edit = name;
            self.editing_name = true;
            self.focus_name = true;
        }
    }

    /// Save the edited name; an empty one goes back to the saved name.
    pub(super) fn commit_name(&mut self) {
        let name = self.name_edit.trim().to_string();
        let current = self.shared.config().display_name.clone();
        if name.is_empty() {
            self.name_edit = current;
        } else if name != current {
            self.shared.edit_config(|c| c.display_name = name.clone());
            self.name_edit = name;
            self.flash.set("name");
        }
    }

    /// Display name for a dial target: the saved contact's, or a friendly default.
    pub(super) fn label_for(&self, target: &str) -> String {
        let cfg = self.shared.config();
        cfg.contact(target)
            .or_else(|| {
                call_net::target_id(target)
                    .ok()
                    .and_then(|id| cfg.contacts.iter().find(|c| c.id == id))
            })
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "your friend".into())
    }

    /// Call what's in the dial box, or say why not.
    fn submit_join(&mut self, state: &UiState) {
        match check_target(&self.join_input, state) {
            Target::Empty => self.join_error = Some("Paste an invite code first.".into()),
            Target::Invalid(e) => self.join_error = Some(e.into()),
            Target::Own => {
                self.join_error = Some("That's your own code. Send it to your friend instead.".into());
            }
            Target::Valid(target) => {
                if let Some(why) = blocker(&state.phase) {
                    self.join_error = Some(why.into());
                    return;
                }
                let label = self.label_for(&target);
                self.join_input.clear();
                self.join_error = None;
                self.dial(target, label);
            }
        }
    }

    /// The validation line under the dial box.
    fn join_hint(&self, ui: &mut Ui, pal: &Palette, state: &UiState) {
        let hint: Option<(Color32, Icon, String)> = match (&self.join_error, check_target(&self.join_input, state)) {
            (Some(e), _) => Some((pal.stop_text, Icon::Warning, e.clone())),
            (None, Target::Own) => Some((pal.warn, Icon::Warning, "That's your own code. Send it to your friend instead.".into())),
            (None, Target::Invalid(e)) if self.join_input.trim().len() >= 8 => Some((pal.warn, Icon::Warning, e.into())),
            (None, Target::Valid(_)) => match blocker(&state.phase) {
                Some(why) => Some((pal.weak, Icon::Info, why.into())),
                None => Some((pal.go_text, Icon::Check, "Looks good. Press Enter to call.".into())),
            },
            _ => None,
        };
        // The line is always reserved, so a hint showing up doesn't push the grid down.
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), JOIN_HINT_H), Sense::hover());
        let id = ui.scope_id().with("join_hint");
        let vis = kit::bool_t(ui, id.with("vis"), hint.is_some(), 0.14);
        let cache_id = id.with("last");
        let shown = match hint {
            Some(cur) => {
                let changed = ui.data(|d| {
                    d.get_temp::<(Color32, Icon, String)>(cache_id).as_ref() != Some(&cur)
                });
                if changed {
                    ui.data_mut(|d| d.insert_temp(cache_id, cur.clone()));
                }
                Some(cur)
            }
            None if vis > 0.01 => ui.data(|d| d.get_temp::<(Color32, Icon, String)>(cache_id)),
            None => {
                if ui.data(|d| d.get_temp::<(Color32, Icon, String)>(cache_id).is_some()) {
                    ui.data_mut(|d| d.remove::<(Color32, Icon, String)>(cache_id));
                }
                None
            }
        };
        if let Some((color, icon, text)) = shown
            && vis > 0.01
        {
            let mut line = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)));
            line.multiply_opacity(vis);
            line.spacing_mut().item_spacing.x = 6.0;
            widgets::icon(&mut line, icon, 14.0, color);
            // One line: a long error is cut, with the full text on hover.
            line.add(egui::Label::new(RichText::new(&text).size(12.5).color(color)).truncate());
        }
    }

    /// Copy our invite code. Returns false while it isn't ready.
    pub(super) fn copy_code(&mut self, ctx: &egui::Context, state: &UiState) -> bool {
        match &state.ticket {
            Some(t) => {
                ctx.copy_text(t.clone());
                self.flash.set("ticket");
                true
            }
            None => false,
        }
    }

    /// The first tile: click to copy your invite code.
    fn code_tile(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, size: Vec2) {
        let ctx = ui.ctx().clone();
        let ready = state.ticket.is_some();
        let flash_prog = self.flash.progress(&ctx, "ticket");
        let copied = flash_prog.is_some();
        let (rect, resp) = ui.allocate_exact_size(size, if ready { Sense::click() } else { Sense::hover() });
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ready, "Copy my invite code"));
        if ready {
            kit::cursor_hand(ui, &resp);
        }
        if ui.is_rect_visible(rect) {
            let hov = kit::hover_t(ui, resp.id, (resp.hovered() || resp.has_focus()) && ready);
            let press = kit::press_t(ui, resp.id, resp.is_pointer_button_down_on() && ready);
            let copied_t = kit::bool_t(ui, resp.id.with("copied"), copied, 0.18);

            let shift = if kit::motion_on(ui) { press * 1.2 - hov * 0.8 } else { 0.0 };
            let draw_rect = rect.translate(vec2(0.0, shift));
            let p = ui.painter().clone();
            let r = CornerRadius::same(pal.radius);
            let shadow_alpha = (22.0 + 18.0 * hov - 16.0 * press).max(0.0) as u8;
            kit::paint_shadow(&p, draw_rect, r, 4, 16, shadow_alpha);

            let accent_shaded = kit::mix(pal.accent, Color32::BLACK, 0.08 * hov + 0.08 * press);
            let go_shaded = kit::mix(pal.go, Color32::BLACK, 0.06 * hov + 0.08 * press);
            let fill = kit::mix(accent_shaded, go_shaded, copied_t);
            let fg = kit::mix(pal.on_accent, pal.on_go, copied_t);
            p.rect_filled(draw_rect, r, fill);

            // Subtle decorative corner arc clipped inside the card for depth.
            let clipped = p.with_clip_rect(draw_rect);
            let deco_c = pos2(draw_rect.right() - 8.0, draw_rect.top() + 8.0);
            clipped.circle_stroke(
                deco_c,
                draw_rect.width() * 0.34,
                Stroke::new(1.5, Color32::from_white_alpha((22.0 + 14.0 * hov) as u8)),
            );
            clipped.circle_stroke(
                deco_c,
                draw_rect.width() * 0.50,
                Stroke::new(1.0, Color32::from_white_alpha((12.0 + 8.0 * hov) as u8)),
            );

            let icon_r = Rect::from_min_size(draw_rect.min + vec2(16.0, 16.0), Vec2::splat(26.0));
            // Switch immediately to Check when copied starts (so the ripple rings Check),
            // and switch back to Copy halfway through the green -> coral fade-out.
            let show_copied = copied || copied_t >= 0.5;
            let offline = matches!(state.phase, Phase::Failed { .. });
            if ready {
                // Brief ~320 ms VSync-aligned ripple ring right after clicking Copy.
                if let Some(prog) = flash_prog
                    && kit::motion_on(ui)
                    && prog < 0.18
                {
                    let rp = kit::ease_out_cubic(prog / 0.18);
                    clipped.circle_stroke(
                        icon_r.center(),
                        13.0 + 11.0 * rp,
                        Stroke::new(2.0, fg.gamma_multiply((1.0 - rp) * 0.55)),
                    );
                    ctx.request_repaint();
                }
                widgets::paint_icon(&p, icon_r, if show_copied { Icon::Check } else { Icon::Copy }, fg);
            } else if offline {
                widgets::paint_icon(&p, icon_r, Icon::Warning, fg.gamma_multiply(0.85));
            } else {
                widgets::spinner(
                    &mut ui.new_child(egui::UiBuilder::new().max_rect(icon_r)),
                    24.0,
                    fg,
                );
            }
            let (title, sub) = match (ready, show_copied, offline, &state.ticket_error) {
                (false, _, true, _) => ("Your code", "Offline"),
                (false, _, false, Some(_)) => ("Your code", "Still trying…"),
                (false, _, false, None) => ("Your code", "Getting ready…"),
                (true, true, _, _) => ("Copied!", "Send it to a friend"),
                (true, false, _, _) => ("Your code", "Click to copy"),
            };
            let text_w = (draw_rect.width() - 32.0).max(20.0);
            let paint_truncated = |y_bottom: f32, text: &str, size: f32, color: Color32| {
                let g = p.layout_job(kit::one_line(text, FontId::proportional(size), color, text_w));
                p.galley(pos2(draw_rect.left() + 16.0, y_bottom - g.size().y), g, color);
            };
            paint_truncated(draw_rect.bottom() - 36.0, title, 18.0, fg);
            paint_truncated(draw_rect.bottom() - 16.0, sub, 12.5, fg.gamma_multiply(0.88));
            if resp.has_focus() {
                kit::focus_ring(ui, pal, draw_rect, r);
            }
        }
        let tip = match &state.ticket_error {
            Some(e) if !ready => format!("Still preparing your invite code: {e}"),
            _ => "Send this code over Discord, WhatsApp, email… Anyone with it can call you while the app is open.".into(),
        };
        if resp.on_hover_text(tip).clicked() {
            self.copy_code(&ctx, state);
        }
    }

    /// Right-click menu on a saved contact: message, rename, copy their ID, remove.
    /// Returns true while it is open.
    fn contact_menu(&mut self, resp: &Response, pal: &Palette, c: &Contact) -> bool {
        kit::show_context_menu(resp, pal, 220.0, |ui| {
            kit::menu_person(ui, pal, &c.name, &c.id, &short_id(&c.id));
            kit::menu_separator(ui, pal);
            if kit::menu_item(ui, pal, Some(Icon::Chat), "Message", pal.text).clicked() {
                self.open_chat(false, ConversationId::Direct(c.id.clone()));
                ui.close();
            }
            if kit::menu_item(ui, pal, Some(Icon::Edit), "Rename", pal.text).clicked() {
                self.open_rename_contact(c.id.clone(), c.name.clone());
                ui.close();
            }
            if kit::menu_item(ui, pal, Some(Icon::Copy), "Copy ID", pal.text).clicked() {
                ui.ctx().copy_text(c.id.clone());
                self.shared.notify(crate::call::NoticeKind::Info, format!("Copied {}'s ID", c.name));
                ui.close();
            }
            let confirming = self.confirm_remove.as_deref() == Some(c.id.as_str());
            let label = if confirming { "Click again to remove" } else { "Remove" };
            let remove = kit::menu_item(ui, pal, Some(Icon::Close), label, pal.stop_text)
                .on_hover_text("You'll need a new invite code to call them.");
            if remove.clicked() {
                if confirming {
                    let id = c.id.clone();
                    self.shared.edit_config(|cfg| cfg.remove_contact(&id));
                    self.confirm_remove = None;
                    ui.close();
                } else {
                    self.confirm_remove = Some(c.id.clone());
                }
            }
        })
        .is_some()
    }

    /// The node failed or is still starting: one strip, with Retry when offline.
    pub(super) fn network_strip(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState) {
        match &state.phase {
            Phase::Failed { error } => {
                kit::strip_detail(
                    ui,
                    pal,
                    pal.stop_text,
                    Icon::Warning,
                    "Couldn't connect to the network",
                    &format!("{error}. Check your internet connection, then try again."),
                    |ui| {
                        if kit::button(ui, pal, Tone::Accent, None, "Retry", vec2(0.0, 28.0)).clicked() {
                            self.send(Command::Retry);
                        }
                    },
                );
                ui.add_space(6.0);
            }
            Phase::Starting => {
                kit::strip_loading(ui, pal, pal.weak, "Connecting to the network…", |_| {});
                ui.add_space(6.0);
            }
            _ => {}
        }
    }

    /// A one-line update notice above the dial box.
    fn update_strip(&mut self, ui: &mut Ui, pal: &Palette) {
        let status = self.updater.status();
        let version = match &status {
            UpdateStatus::Available(rel) => rel.version.clone(),
            UpdateStatus::Downloading { version, .. } | UpdateStatus::Installed(version) => version.clone(),
            _ => return,
        };
        if self.update_dismissed.as_ref() == Some(&version) {
            return;
        }
        let ctx = ui.ctx().clone();
        match status {
            UpdateStatus::Downloading { progress, .. } => {
                kit::strip_loading(ui, pal, pal.accent_text, &format!("Downloading {version}… {:.0}%", progress * 100.0), |_| {});
            }
            UpdateStatus::Installed(_) => {
                kit::strip(ui, pal, pal.go_text, Icon::Check, &format!("Version {version} is ready"), |ui| {
                    if kit::button(ui, pal, Tone::Ghost, None, "Later", vec2(0.0, 26.0)).clicked() {
                        self.update_dismissed = Some(version.clone());
                    }
                    if kit::button(ui, pal, Tone::Accent, None, "Restart", vec2(0.0, 26.0)).clicked() {
                        self.restart_into_update(&ctx);
                    }
                });
            }
            _ => {
                kit::strip(ui, pal, pal.accent_text, Icon::Info, &format!("Version {version} is available"), |ui| {
                    if kit::button(ui, pal, Tone::Ghost, None, "Later", vec2(0.0, 26.0)).clicked() {
                        self.update_dismissed = Some(version.clone());
                    }
                    if kit::button(ui, pal, Tone::Accent, None, "Update", vec2(0.0, 26.0)).clicked() {
                        self.updater.install_available();
                    }
                });
            }
        }
        ui.add_space(6.0);
    }
}

/// The network status as a dot, a short word and a tooltip.
fn network_status(pal: &Palette, state: &UiState) -> (Color32, &'static str, &'static str) {
    match &state.phase {
        Phase::Starting => (pal.warn, "Connecting…", "Joining the peer-to-peer network."),
        Phase::Failed { .. } => (pal.stop_text, "Offline", "Couldn't reach the network. Retry above."),
        _ => (pal.go_text, "Online", "Ready. Friends with your invite code or ID can call you."),
    }
}

/// A friend's tile: tinted with their color; click to call.
fn contact_tile(ui: &mut Ui, pal: &Palette, c: &Contact, size: Vec2, blocked: Option<&str>) -> Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let callable = blocked.is_none();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, callable, format!("Call {}", c.name)));
    if callable {
        kit::cursor_hand(ui, &resp);
    }
    if ui.is_rect_visible(rect) {
        let hov = kit::hover_t(ui, resp.id, (resp.hovered() || resp.has_focus()) && callable);
        let press = kit::press_t(ui, resp.id, resp.is_pointer_button_down_on() && callable);
        let shift = if kit::motion_on(ui) { press * 1.2 - hov * 0.8 } else { 0.0 };
        let draw_rect = rect.translate(vec2(0.0, shift));

        let p = ui.painter();
        let r = CornerRadius::same(pal.radius);
        let tint = widgets::avatar_color(&c.id);
        if hov > 0.01 {
            let shadow_alpha = (22.0 * hov * (1.0 - 0.6 * press)).max(0.0) as u8;
            kit::paint_shadow(p, draw_rect, r, 4, 14, shadow_alpha);
        }
        let fill = kit::mix(pal.surface, tint, 0.12 + 0.11 * hov + 0.04 * press);
        let border_c = kit::mix(pal.border, kit::mix(tint, pal.text, 0.2), hov);
        let stroke = Stroke::new(1.0 + 0.5 * hov, border_c);
        p.rect(draw_rect, r, fill, stroke, StrokeKind::Inside);

        let d = (size.x * 0.36).clamp(36.0, 54.0);
        kit::paint_avatar(p, draw_rect.min + vec2(14.0 + d / 2.0, 14.0 + d / 2.0), d, &c.name, &c.id, 0.0, pal.go_text);

        if hov > 0.02 && callable {
            let pc = pos2(draw_rect.right() - 26.0, draw_rect.top() + 26.0);
            let scale = 0.72 + 0.28 * hov;
            let rad = 16.0 * scale;
            kit::paint_shadow(
                p,
                Rect::from_center_size(pc, Vec2::splat(rad * 2.0)),
                CornerRadius::same(rad as u8),
                2,
                8,
                (28.0 * hov) as u8,
            );
            p.circle_filled(pc, rad, pal.go.gamma_multiply(hov));
            widgets::paint_icon(
                p,
                Rect::from_center_size(pc, Vec2::splat(15.0 * scale)),
                Icon::Phone,
                pal.on_go.gamma_multiply(hov),
            );
        }

        let text_w = draw_rect.width() - 28.0;
        let sub_font = FontId::proportional(11.5);
        let sub_g = p.layout_job(kit::one_line(&short_id(&c.id), sub_font.clone(), pal.weak, text_w));
        let sub_h = sub_g.size().y;
        let name_g = p.layout_job(kit::one_line(&c.name, FontId::proportional(15.5), pal.text, text_w));
        let sub_y = draw_rect.bottom() - 12.0 - sub_h;
        // Explicit 4 px gap keeps descenders (g, y, p) cleanly above the subtitle.
        let name_y = sub_y - 4.0 - name_g.size().y;
        p.galley(pos2(draw_rect.left() + 14.0, name_y), name_g, pal.text);

        let sub_pos = pos2(draw_rect.left() + 14.0, sub_y);
        if callable && hov > 0.02 {
            let a_id = (1.0 - hov * 1.5).clamp(0.0, 1.0);
            let a_call = ((hov - 0.25) / 0.75).clamp(0.0, 1.0);
            if a_id > 0.02 {
                p.galley(sub_pos, sub_g, pal.weak.gamma_multiply(a_id));
            }
            if a_call > 0.02 {
                let call_g = p.layout_job(kit::one_line("Click to call", sub_font, pal.go_text, text_w));
                p.galley(sub_pos, call_g, pal.go_text.gamma_multiply(a_call));
            }
        } else {
            p.galley(sub_pos, sub_g, pal.weak);
        }

        if resp.has_focus() {
            kit::focus_ring(ui, pal, draw_rect, r);
        }
    }
    match blocked {
        Some(why) => resp.on_hover_text(why),
        None => resp.on_hover_text(format!("Call {} · right-click or Shift+F10 for more", c.name)),
    }
}

/// Shown in the grid before there are any friends.
fn hint_tile(ui: &mut Ui, pal: &Palette, size: Vec2) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let r = CornerRadius::same(pal.radius);
    p.rect_filled(rect.shrink(1.0), r, pal.surface.gamma_multiply(0.45));
    kit::paint_dashed_rect(
        p,
        rect.shrink(1.5),
        pal.radius as f32,
        7.0,
        5.0,
        Stroke::new(1.5, pal.border),
    );
    let icon_bg = Rect::from_min_size(rect.min + vec2(14.0, 14.0), Vec2::splat(36.0));
    p.circle_filled(icon_bg.center(), 18.0, pal.raised);
    widgets::paint_icon(p, Rect::from_center_size(icon_bg.center(), Vec2::splat(18.0)), Icon::UserPlus, pal.weak);
    let g = p.layout(
        "Save friends during a call to call them here in one click.".into(),
        FontId::proportional(12.5),
        pal.weak,
        rect.width() - 32.0,
    );
    p.galley(pos2(rect.left() + 16.0, rect.bottom() - 16.0 - g.size().y), g, pal.weak);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> UiState {
        UiState {
            phase: Phase::Idle,
            my_id: Some("a".repeat(52)),
            ticket: Some("t".repeat(80)),
            ..Default::default()
        }
    }

    #[test]
    fn dial_box_rejects_own_code_and_garbage() {
        let s = state();
        assert_eq!(check_target("   ", &s), Target::Empty);
        assert!(matches!(check_target("abc", &s), Target::Invalid(_)));
        assert_eq!(check_target(&"t".repeat(80), &s), Target::Own);
        assert_eq!(check_target(&format!("  \"{}\" ", "a".repeat(52)), &s), Target::Own);
        let other = "b".repeat(52);
        assert_eq!(check_target(&other, &s), Target::Valid(other.clone()));
    }

    #[tokio::test]
    async fn dial_box_rejects_own_ticket_even_when_current_ticket_differs() {
        let node = call_net::Node::bind_local(Some([41u8; 32])).await.unwrap();
        let my_id = node.id();
        let old_ticket = node.ticket().await.unwrap();
        node.shutdown().await;
        let s = UiState {
            phase: Phase::Idle,
            my_id: Some(my_id),
            ticket: Some("different-refreshed-ticket".into()),
            ..Default::default()
        };
        assert_eq!(check_target(&old_ticket, &s), Target::Own);
    }

    #[test]
    fn blocked_until_online_and_free() {
        assert_eq!(blocker(&Phase::Idle), None);
        assert!(blocker(&Phase::Starting).is_some());
        assert!(blocker(&Phase::Failed { error: "x".into() }).is_some());
        assert!(blocker(&Phase::InCall).is_some());
    }

    #[test]
    fn contacts_filter_by_name_or_id() {
        let list = vec![
            Contact { name: "Alice".into(), id: "k1".into() },
            Contact { name: "Bob".into(), id: "k2".into() },
            Contact { name: "alina".into(), id: "z3".into() },
        ];
        let names = |q| matching_contacts(&list, q).iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(""), ["Alice", "Bob", "alina"]);
        assert_eq!(names("ALI"), ["Alice", "alina"]);
        assert_eq!(names(" bo "), ["Bob"]);
        assert_eq!(names("k"), ["Alice", "Bob"]);
        assert_eq!(names("z3"), ["alina"]);
        assert!(names("zed").is_empty());
    }

    #[test]
    fn tile_columns_fit_the_width() {
        assert_eq!(columns(400.0, 120.0, 10.0, 10), 3);
        assert_eq!(columns(400.0, 120.0, 10.0, 2), 2);
        assert_eq!(columns(100.0, 120.0, 10.0, 5), 1);
        assert_eq!(columns(1000.0, 120.0, 10.0, 0), 1);
    }

    #[test]
    fn grid_keeps_two_to_four_columns() {
        assert_eq!(tile_columns(200.0, 1), 2);
        assert_eq!(tile_columns(430.0, 10), 3);
        assert_eq!(tile_columns(2000.0, 10), 4);
    }

    #[test]
    fn dial_box_and_filter_stay_aligned_inside_min_window_and_handle_esc() {
        use std::sync::Arc;
        use crate::call::{ControllerHandle, Shared};
        use crate::call_log::CallLogConfig;
        use crate::config::{Config, ConfigStore};
        use crate::update::Updater;

        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let dir = std::env::temp_dir().join("call-app-home-tests");
        let mut config = Config {
            display_name: "Tester".into(),
            close_to_tray: false,
            reduce_motion: true,
            ..Default::default()
        };
        for i in 0..FILTER_MIN {
            config.contacts.push(Contact {
                name: format!("Friend {i}"),
                id: format!("peer-{i}"),
            });
        }
        let log = CallLogConfig {
            dir: dir.clone(),
            profile: None,
            force_disabled: true,
        };
        let shared = Shared::new(config, ConfigStore::at(dir.join("config.toml")), log, Arc::new(|| {}));
        {
            let mut s = shared.state();
            s.phase = Phase::Idle;
            s.my_id = Some("a".repeat(52));
            s.ticket = Some("t".repeat(80));
        }
        let ctx = egui::Context::default();
        kit::apply(&ctx);
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let updater = Updater::new(rt.handle(), shared.clone());
        let mut app = App::new(ControllerHandle::detached(shared), updater, &ctx, "call-app".into(), None);

        let screen = Rect::from_min_size(egui::Pos2::ZERO, kit::WINDOW_MIN);
        let mut t = 0.0;
        let mut run = |app: &mut App, events: Vec<egui::Event>| -> (Vec<(String, Rect)>, bool) {
            t += 0.1;
            let state = app.shared.snapshot();
            let mut esc_left = false;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().inner_margin(Margin::same(16)))
                        .show(ui, |ui| app.home(ui, &state));
                    esc_left = ui.input(|i| i.key_pressed(Key::Escape));
                },
            );
            out.textures_delta.clear();
            fn walk(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
                match shape {
                    egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                    egui::Shape::Text(t) if !t.galley.text().trim().is_empty() => {
                        out.push((t.galley.text().to_string(), t.galley.rect.translate(t.pos.to_vec2())));
                    }
                    _ => {}
                }
            }
            let mut texts = Vec::new();
            for s in &out.shapes {
                walk(&s.shape, &mut texts);
            }
            (texts, esc_left)
        };

        // Warm up layout.
        let (texts_empty, _) = run(&mut app, Vec::new());
        let call_empty = texts_empty.iter().find(|(s, _)| s == "Call").expect("Call button").1;
        let filter_hint_empty = texts_empty.iter().find(|(s, _)| s == "Find a friend").expect("filter hint").1;
        assert!(call_empty.right() <= screen.right(), "Call button overflows at WINDOW_MIN: {call_empty:?}");
        assert!(filter_hint_empty.right() <= screen.right(), "Filter overflows at WINDOW_MIN: {filter_hint_empty:?}");

        // Typing into join_input and contact_filter must not jump the Call button or overflow.
        app.join_input = "some-invite-code".into();
        app.join_error = Some("Old error".into());
        app.contact_filter = "Friend".into();
        let (texts_filled, _) = run(&mut app, Vec::new());
        let call_filled = texts_filled.iter().find(|(s, _)| s == "Call").expect("Call button").1;
        assert!(
            (call_empty.left() - call_filled.left()).abs() <= 0.5,
            "Call button jumped horizontally: empty={call_empty:?} filled={call_filled:?}"
        );
        assert!(call_filled.right() <= screen.right(), "Call button overflows when filled: {call_filled:?}");

        // Focus dial box via focus_query, then press Esc: clears input and join_error, and consumes Esc.
        app.focus_query = true;
        run(&mut app, Vec::new());
        let esc_event = || {
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }]
        };
        let (_, esc_left) = run(&mut app, esc_event());
        assert!(app.join_input.is_empty(), "Esc should clear dial box");
        assert!(app.join_error.is_none(), "Esc clear should reset join_error");
        assert!(!esc_left, "Esc in dial box must be consumed");

        // Esc in empty dial box is also consumed (doesn't leak to toast).
        app.focus_query = true;
        run(&mut app, Vec::new());
        let (_, esc_left_empty) = run(&mut app, esc_event());
        assert!(!esc_left_empty, "Esc in empty dial box must still be consumed");
    }
}
