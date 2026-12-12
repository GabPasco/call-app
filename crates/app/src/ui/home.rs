//! Home: a light speed-dial board. Your invite code is the first tile, every
//! saved friend is a tile you click to call, and the box on top calls any code.

use std::time::Duration;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Margin, Modifiers, Rect,
    Response, RichText, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use super::kit::{self, PAL, Palette, Tone};
use super::widgets::{self, Icon};
use super::{App, keys, shortcut_text};
use crate::call::logic::{normalize_target, short_id};
use crate::call::{Command, Phase, UiState};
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
                || state.my_id.as_deref() == Some(t.as_str()) =>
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
        let pal = &PAL;
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new("Hi,").size(24.0).color(pal.weak));
                    let w = (ui.available_width() - 100.0).max(80.0);
                    self.name_label(ui, pal, 24.0, w);
                });
                let (c, text, tip) = network_status(pal, state);
                kit::dot_label(ui, c, text, pal.weak).on_hover_text(tip);
            });
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                let tip = format!("Settings ({})", shortcut_text(&ctx, &keys::SETTINGS));
                ui.spacing_mut().item_spacing.x = 6.0;
                if kit::round(ui, pal, Icon::Sliders, Tone::Plain, 36.0, &tip, 0.0).clicked() {
                    self.toggle_settings();
                }
                self.pin_button(ui, pal, 36.0);
            });
        });
        ui.add_space(8.0);
        self.network_strip(ui, pal, state);
        self.update_strip(ui, pal);

        // The dial box.
        let mut submit = false;
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 96.0).max(120.0);
            let te = kit::field(ui, pal, &mut self.join_input, "Paste an invite code to call", w, true, "Invite code");
            if std::mem::take(&mut self.focus_query) {
                te.request_focus();
            }
            if te.changed() {
                self.join_error = None;
            }
            submit |= te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let ready = blocker(&state.phase).is_none()
                && matches!(check_target(&self.join_input, state), Target::Valid(_));
            let go = ui
                .add_enabled_ui(ready, |ui| {
                    kit::button(ui, pal, Tone::Accent, Some(Icon::Phone), "Call", vec2(88.0, 38.0))
                })
                .inner
                .on_hover_text("Enter");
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
                    let te = kit::field(ui, pal, &mut self.contact_filter, "Find", 140.0, false, "Find a friend");
                    // egui drops focus on Esc before we see it, so check both.
                    if (te.has_focus() || te.lost_focus())
                        && !self.contact_filter.is_empty()
                        && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
                    {
                        self.contact_filter.clear();
                    }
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
                    ui.label(kit::weak(pal, "Nobody matches that search."));
                }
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
        let resp = ui
            .add(
                egui::Label::new(RichText::new(&name).size(size).strong().color(pal.text))
                    .truncate()
                    .show_tooltip_when_elided(false)
                    .sense(Sense::click()),
            )
            .on_hover_text("Your name, as friends see it. Click to change it.");
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
        }
        if saved {
            ui.label(RichText::new("Saved").size(12.0).color(pal.go_text));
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
        if let Some((color, icon, text)) = hint {
            let mut line = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)));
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
        let copied = self.flash.active(&ctx, "ticket");
        let (rect, resp) = ui.allocate_exact_size(size, if ready { Sense::click() } else { Sense::hover() });
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ready, "Copy my invite code"));
        let p = ui.painter();
        let r = CornerRadius::same(pal.radius);
        let fill = match (copied, resp.hovered() && ready) {
            (true, _) => pal.go,
            (false, true) => kit::mix(pal.accent, Color32::BLACK, 0.08),
            (false, false) => pal.accent,
        };
        let fg = if copied { pal.on_go } else { pal.on_accent };
        p.rect_filled(rect, r, fill);
        let icon_r = Rect::from_min_size(rect.min + vec2(16.0, 16.0), Vec2::splat(26.0));
        if ready {
            widgets::paint_icon(p, icon_r, if copied { Icon::Check } else { Icon::Copy }, fg);
        } else {
            let c = icon_r.center();
            // Offline (Failed) shows Retry instead; no point spinning there.
            let still = self.reduce_motion() || matches!(state.phase, Phase::Failed { .. });
            let t = if still { 0.0 } else { ui.input(|i| i.time) as f32 };
            p.circle_stroke(c, 10.0, Stroke::new(2.5, fg.gamma_multiply(0.3)));
            let a = t * 4.0;
            p.circle_filled(c + vec2(a.cos(), a.sin()) * 10.0, 3.0, fg);
            if t > 0.0 {
                ctx.request_repaint_after(Duration::from_millis(33));
            }
        }
        let (title, sub) = match (ready, copied, &state.ticket_error) {
            (false, _, Some(_)) => ("Your code", "Still trying…"),
            (false, _, None) => ("Your code", "Getting ready…"),
            (true, true, _) => ("Copied!", "Send it to a friend"),
            (true, false, _) => ("Your code", "Click to copy"),
        };
        p.text(rect.left_bottom() + vec2(16.0, -38.0), Align2::LEFT_BOTTOM, title, FontId::proportional(18.0), fg);
        p.text(rect.left_bottom() + vec2(16.0, -16.0), Align2::LEFT_BOTTOM, sub, FontId::proportional(12.5), fg.gamma_multiply(0.85));
        if resp.has_focus() {
            kit::focus_ring(ui, pal, rect, r);
        }
        let tip = match &state.ticket_error {
            Some(e) if !ready => format!("Still preparing your invite code: {e}"),
            _ => "Send this code over Discord, WhatsApp, email… Anyone with it can call you while the app is open.".into(),
        };
        if resp.on_hover_text(tip).clicked() {
            self.copy_code(&ctx, state);
        }
    }

    /// Right-click menu on a saved contact: rename, copy their ID, remove.
    /// Returns true while it is open.
    fn contact_menu(&mut self, resp: &Response, pal: &Palette, c: &Contact) -> bool {
        kit::context_menu(resp, pal)
            .width(220.0)
            .show(|ui| {
                ui.set_min_width(210.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                kit::menu_person(ui, pal, &c.name, &c.id, &short_id(&c.id));
                kit::menu_separator(ui, pal);
                if kit::menu_item(ui, pal, Some(Icon::Edit), "Rename", pal.text).clicked() {
                    self.rename_contact = Some((c.id.clone(), c.name.clone()));
                    self.rename_focus = true;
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
    fn network_strip(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState) {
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
                kit::strip(ui, pal, pal.weak, Icon::Refresh, "Connecting to the network…", |_| {});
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
                kit::strip(ui, pal, pal.accent_text, Icon::Refresh, &format!("Downloading {version}… {:.0}%", progress * 100.0), |_| {});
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
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, blocked.is_none(), format!("Call {}", c.name)));
    let hovered = resp.hovered();
    let p = ui.painter();
    let r = CornerRadius::same(pal.radius);
    let tint = widgets::avatar_color(&c.id);
    let fill = kit::mix(pal.surface, tint, if hovered { 0.24 } else { 0.14 });
    let stroke = if hovered {
        Stroke::new(1.5, kit::mix(tint, pal.text, 0.2))
    } else {
        Stroke::new(1.0, pal.border)
    };
    p.rect(rect, r, fill, stroke, StrokeKind::Inside);
    let d = (size.x * 0.36).clamp(36.0, 54.0);
    kit::paint_avatar(p, rect.min + vec2(14.0 + d / 2.0, 14.0 + d / 2.0), d, &c.name, &c.id, 0.0, pal.go_text);
    if hovered && blocked.is_none() {
        let pc = pos2(rect.right() - 26.0, rect.top() + 26.0);
        p.circle_filled(pc, 16.0, pal.go);
        widgets::paint_icon(p, Rect::from_center_size(pc, Vec2::splat(15.0)), Icon::Phone, pal.on_go);
    }
    let text_w = rect.width() - 28.0;
    let mut job = egui::text::LayoutJob::simple_singleline(c.name.clone(), FontId::proportional(15.5), pal.text);
    job.wrap = egui::text::TextWrapping::truncate_at_width(text_w);
    let g = p.layout_job(job);
    p.galley(pos2(rect.left() + 14.0, rect.bottom() - 46.0), g, pal.text);
    let sub = if hovered && blocked.is_none() { "Click to call".to_string() } else { short_id(&c.id) };
    p.text(rect.left_bottom() + vec2(14.0, -14.0), Align2::LEFT_BOTTOM, sub, FontId::proportional(11.5), pal.weak);
    if resp.has_focus() {
        kit::focus_ring(ui, pal, rect, r);
    }
    match blocked {
        Some(why) => resp.on_hover_text(why),
        None => resp.on_hover_text(format!("Call {} · right-click for more", c.name)),
    }
}

/// Shown in the grid before there are any friends.
fn hint_tile(ui: &mut Ui, pal: &Palette, size: Vec2) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    let r = CornerRadius::same(pal.radius);
    p.rect(rect.shrink(1.0), r, Color32::TRANSPARENT, Stroke::new(1.5, pal.border), StrokeKind::Inside);
    widgets::paint_icon(p, Rect::from_min_size(rect.min + vec2(16.0, 16.0), Vec2::splat(24.0)), Icon::UserPlus, pal.weak);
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
}
