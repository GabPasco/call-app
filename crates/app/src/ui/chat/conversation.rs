//! One conversation: its header, the messages and what can be done with them.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use call_proto::chat::{Attachment, GroupId};
use eframe::egui::{
    self, Align, FontId, Key, Layout, Margin, Modifiers, Pos2, Rect, RichText, Role, Sense, Stroke, Ui, UiBuilder,
    Vec2, WidgetInfo, pos2, vec2,
};

use super::bubble::{self, Act, Look};
use super::group::Rename;
use super::{ChatUi, paint_conversation_avatar, text, thread};
use crate::attach;
use crate::call::logic::normalize_target;
use crate::call::{Command, NoticeKind, Phase, UiState};
use crate::chat::{ChatCommand, ChatState, Conversation, ConversationId, Member};
use crate::ui::kit::{self, Palette, Tone};
use crate::ui::widgets::Icon;
use crate::ui::{ActiveSheet, App, home};

/// How long a message stays lit after jumping to it.
const GLOW: Duration = Duration::from_millis(1500);

/// The line under a conversation's name.
pub(super) fn subtitle(conv: &Conversation) -> (String, bool) {
    let online = conv.members.iter().filter(|m| m.online).count();
    match conv.id {
        _ if conv.left => ("You're not in this group anymore".into(), false),
        ConversationId::Direct(_) if online > 0 => ("Online".into(), true),
        ConversationId::Direct(_) => ("Offline · gets messages when online".into(), false),
        ConversationId::Group(_) => {
            let people = match conv.members.len() {
                0 => "Only you".to_string(),
                n => format!("{} people", n + 1),
            };
            let sub = if online > 0 { format!("{people} · {online} online") } else { people };
            (sub, online > 0)
        }
    }
}

/// How bright a message glows `elapsed` after a jump to it: full, then fading out.
fn glow_at(elapsed: Duration, still: bool) -> f32 {
    let t = elapsed.as_secs_f32() / GLOW.as_secs_f32();
    match t {
        t if t >= 1.0 => 0.0,
        t if still || t < 0.5 => 1.0,
        t => 1.0 - kit::ease_out_cubic((t - 0.5) * 2.0),
    }
}

impl App {
    /// A conversation the service hasn't reported yet (just opened): empty, with
    /// what we know about it.
    fn placeholder(&self, id: &ConversationId) -> Arc<Conversation> {
        let title = match id {
            ConversationId::Group(_) if !self.chat.group_name.trim().is_empty() => self.chat.group_name.trim().into(),
            _ => self.conversation_title(id, None),
        };
        let members = match id {
            ConversationId::Direct(peer) => vec![Member { id: peer.clone(), name: title.clone(), online: false }],
            ConversationId::Group(_) => Vec::new(),
        };
        Arc::new(Conversation {
            id: id.clone(),
            title,
            members,
            messages: Vec::new(),
            has_older: false,
            unread: 0,
            preparing: 0,
            last_activity_ms: 0,
            left: false,
        })
    }

    /// Draw the conversation filling `ui`. `back`: there's a list to go back to.
    pub(super) fn conversation(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        state: &UiState,
        chat: &ChatState,
        id: &ConversationId,
        back: bool,
    ) {
        let conv = chat.conversation(id).cloned().unwrap_or_else(|| self.placeholder(id));
        self.chat.on_screen = Some(id.clone());
        let unread_elsewhere = chat.unread().saturating_sub(conv.unread);
        egui::Panel::top("chat_header")
            .frame(egui::Frame::new().inner_margin(Margin { left: 12, right: 12, top: 8, bottom: 8 }))
            .show_separator_line(false)
            .show(ui, |ui| {
                self.conversation_header(ui, pal, state, &conv, back, unread_elsewhere);
                if chat.error.is_some() && back {
                    ui.add_space(6.0);
                    self.chat_error_strip(ui, pal);
                }
            });
        let line = ui.available_rect_before_wrap();
        ui.painter().hline(line.x_range(), line.top(), Stroke::new(1.0, pal.border));
        self.composer(ui, pal, &conv);
        self.preparing_line(ui, pal, conv.preparing);
        let area = ui.available_rect_before_wrap();
        if conv.messages.is_empty() && !conv.has_older {
            self.empty_conversation(ui, pal, &conv, area);
        } else {
            self.message_list(ui, pal, state, &conv, area);
        }
        self.drop_files(ui, pal, &conv, line);
    }

    fn conversation_header(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        state: &UiState,
        conv: &Arc<Conversation>,
        back: bool,
        unread_elsewhere: usize,
    ) {
        let title = self.conversation_title(&conv.id, Some(conv));
        let row = vec2(ui.available_width(), 40.0);
        ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if back {
                let r = kit::round(ui, pal, Icon::Back, Tone::Ghost, 34.0, "All chats (Esc)", 0.0);
                kit::count_badge(ui.painter(), pal, r.rect.center() + vec2(12.0, -11.0), unread_elsewhere);
                if r.clicked() {
                    self.chat.current = None;
                }
            }
            // Buttons first, so a long name is cut instead of pushing them out.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let more = kit::round(ui, pal, Icon::More, Tone::Ghost, 34.0, "More", 0.0);
                let open = kit::show_tile_menu(&more, pal, 220.0, |ui| self.conversation_menu_items(ui, pal, conv));
                if open.is_none() && !egui::Popup::is_any_open(ui.ctx()) {
                    self.chat.confirm_delete_chat = None;
                }
                if let ConversationId::Direct(peer) = &conv.id {
                    self.call_from_chat(ui, pal, state, peer, &title);
                }
                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::click());
                self.header_person(ui, pal, conv, &title, rect, &resp);
            });
        });
    }

    /// Avatar, name and status; in a group a click opens its details.
    fn header_person(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        conv: &Conversation,
        title: &str,
        rect: Rect,
        resp: &egui::Response,
    ) {
        let group = match &conv.id {
            ConversationId::Group(id) => Some(*id),
            ConversationId::Direct(_) => None,
        };
        let (sub, online) = subtitle(conv);
        resp.widget_info(|| {
            let role = if group.is_some() { Role::Button } else { Role::Label };
            WidgetInfo::labeled(role, true, format!("{title}, {sub}"))
        });
        let p = ui.painter();
        if group.is_some() {
            kit::cursor_hand(ui, resp);
            let hov = kit::hover_t(ui, resp.id, resp.hovered() || resp.has_focus());
            p.rect_filled(rect.expand2(vec2(4.0, 2.0)), 12.0, pal.raised.gamma_multiply(0.7 * hov));
        }
        let d = 36.0;
        let c = pos2(rect.left() + d / 2.0, rect.center().y);
        paint_conversation_avatar(p, pal, c, d, &conv.id, title);
        if online && group.is_none() {
            kit::online_dot(p, pal, c, d);
        }
        let x = c.x + d / 2.0 + 10.0;
        let w = rect.right() - x;
        let name = p.layout_job(kit::one_line(title, FontId::proportional(16.0), pal.text, w));
        let line = p.layout_job(kit::one_line(&sub, FontId::proportional(12.0), pal.weak, w));
        let y = rect.center().y - (name.size().y + line.size().y) / 2.0;
        let name_h = name.size().y;
        p.galley(pos2(x, y), name, pal.text);
        p.galley(pos2(x, y + name_h), line, pal.weak);
        if resp.has_focus() {
            kit::focus_ring_inset(ui, pal, rect.expand2(vec2(4.0, 2.0)), egui::CornerRadius::same(12));
        }
        if let Some(id) = group.filter(|_| resp.clicked()) {
            self.open_group_info(id, conv);
        }
    }

    /// Call the person we're writing with, or ring them into the call we're in.
    fn call_from_chat(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, peer: &str, name: &str) {
        if let Some(call) = state.call.as_ref().filter(|_| state.phase.is_in_call()) {
            if call.peer(peer).is_some() {
                return;
            }
            let why = match state.phase {
                Phase::Reconnecting { .. } => Some("Wait for the call to reconnect"),
                _ if call.is_full() => Some("This call is full"),
                _ => None,
            };
            let r = ui
                .add_enabled_ui(why.is_none(), |ui| {
                    let tip = format!("Add {name} to this call");
                    kit::round(ui, pal, Icon::UserPlus, Tone::Plain, 34.0, &tip, 0.0)
                })
                .inner
                .on_disabled_hover_text(why.unwrap_or_default());
            if r.clicked() {
                self.send(Command::InvitePeer { target: peer.to_owned(), label: name.to_owned() });
                self.shared.notify(NoticeKind::Info, format!("Ringing {name}…"));
            }
            return;
        }
        let why = home::blocker(&state.phase).or_else(|| normalize_target(peer).err());
        let r = ui
            .add_enabled_ui(why.is_none(), |ui| {
                kit::round(ui, pal, Icon::Phone, Tone::Go, 34.0, &format!("Call {name}"), 0.0)
            })
            .inner
            .on_disabled_hover_text(why.unwrap_or_default());
        if r.clicked() {
            self.dial(peer.to_owned(), name.to_owned());
        }
    }

    fn empty_conversation(&self, ui: &Ui, pal: &Palette, conv: &Conversation, area: Rect) {
        let title = self.conversation_title(&conv.id, Some(conv));
        let c = area.center() - vec2(0.0, 30.0);
        paint_conversation_avatar(ui.painter(), pal, c, 64.0, &conv.id, &title);
        let line = match conv.id {
            ConversationId::Direct(_) => {
                format!("This is the start of your chat with {title}. Messages wait here until they're online.")
            }
            ConversationId::Group(_) => {
                format!("This is the start of {title}. Everyone in the group sees what's sent here.")
            }
        };
        super::centered_line(ui, pal, c + vec2(0.0, 46.0), &line, area.width());
    }

    /// "Preparing 2 files…" while what was just sent is checked and copied, at the foot of
    /// the messages, where it will appear.
    fn preparing_line(&self, ui: &mut Ui, pal: &Palette, files: usize) {
        // Most photos take no time, so this waits a moment before making room.
        let t = ui.ctx().animate_bool_with_time(egui::Id::unique("chat_preparing"), files > 0, 0.4);
        let open = if self.reduce_motion() { t.floor() } else { kit::ease_out_cubic((t * 2.0 - 1.0).max(0.0)) };
        if files == 0 || open <= 0.0 {
            return;
        }
        let line = if files == 1 { "Preparing 1 file…".to_string() } else { format!("Preparing {files} files…") };
        egui::Panel::bottom("chat_preparing")
            .exact_size(30.0 * open)
            .resizable(false)
            .frame(egui::Frame::new())
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.multiply_opacity(open);
                let r = ui.max_rect();
                let g = ui.painter().layout_no_wrap(line, FontId::proportional(12.5), pal.weak);
                let text = pos2(r.right() - 16.0 - g.size().x, r.top() + 13.0 - g.size().y / 2.0);
                let spin = Rect::from_center_size(pos2(text.x - 15.0, r.top() + 13.0), Vec2::splat(15.0));
                let resp = ui.interact(r, ui.scope_id().with("line"), Sense::hover());
                resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, g.text()));
                ui.painter().galley(text, g, pal.weak);
                crate::ui::widgets::spinner(&mut ui.new_child(UiBuilder::new().max_rect(spin)), 15.0, pal.accent_text);
            });
    }

    fn message_list(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, conv: &Arc<Conversation>, area: Rect) {
        let ctx = ui.ctx().clone();
        let covered = self.active_sheet.is_open();
        let still = self.reduce_motion();
        let file_busy = self.chat.file_job.loading;
        let ChatUi { thread, bodies, images, glow, confirm_delete, .. } = &mut self.chat;
        let look = Look { pal, conv, my_id: state.my_id.as_deref().unwrap_or("") };
        let width = area.width() - 2.0 * bubble::SIDE;
        let view_h = area.height();
        let painter = ui.painter().clone();
        let mut measure = |msg: &crate::chat::Message, row: &thread::Row| {
            bubble::lay_out(&painter, &look, msg, bodies.of(msg), row, width).height
        };

        thread.update(conv, width, text::local_day(text::now_ms()));
        let mut offset = thread.settle(view_h, &mut measure);
        // Page keys move through the messages, also while typing.
        if !covered && !egui::Popup::is_any_open(&ctx) {
            let pages = ctx.input_mut(|i| {
                i.count_and_consume_key(Modifiers::NONE, Key::PageDown) as f32
                    - i.count_and_consume_key(Modifiers::NONE, Key::PageUp) as f32
            });
            if pages != 0.0 {
                let max = (thread.total() - view_h).max(0.0);
                thread.scrolled_to((offset + pages * view_h * 0.85).clamp(0.0, max), view_h);
                offset = thread.settle(view_h, &mut measure);
            }
        }

        let glowing = glow.map(|(id, since)| (id, glow_at(since.elapsed(), still)));
        match glowing {
            Some((_, g)) if g <= 0.0 => *glow = None,
            Some(_) if still => ctx.request_repaint_after(GLOW),
            Some(_) => ctx.request_repaint(),
            None => {}
        }

        let mut acts = Vec::new();
        let mut heights = Vec::new();
        let mut menu_open = false;
        let pad = (view_h - thread.total()).max(0.0);
        let total = thread.total().max(view_h);
        // Bouncing would undo offsets past the previous frame's end, such as the one
        // that brings a new message into view.
        ui.spacing_mut().scroll.kinetic.rubber_band = false;
        let out = egui::ScrollArea::vertical()
            .id_salt(&conv.id)
            .auto_shrink([false, false])
            .vertical_scroll_offset(offset)
            .show_viewport(ui, |ui, view| {
                let origin = ui.min_rect().left_top() + vec2(bubble::SIDE, pad);
                ui.allocate_space(vec2(area.width(), total));
                // Apart, so that the rows add nothing to the height just taken: with more
                // below, the end would never be reached and stay faded.
                let ui = &mut ui.new_child(UiBuilder::new().id_salt("rows").max_rect(ui.max_rect()));
                if conv.has_older && view.top() < thread::OLDER_H {
                    let at = pos2(area.center().x, origin.y + thread::OLDER_H / 2.0);
                    let font = FontId::proportional(12.0);
                    ui.painter().text(at, egui::Align2::CENTER_CENTER, "Loading older messages…", font, pal.weak);
                }
                let loaded = |id: &call_proto::chat::MessageId| thread.has(id);
                let mut px = bubble::Paint {
                    images,
                    acts: &mut acts,
                    confirm_delete,
                    menu_open: false,
                    file_busy,
                    loaded: &loaded,
                };
                for i in thread.visible(view.top(), view_h) {
                    let row = thread.row(i);
                    let msg = &conv.messages[row.msg];
                    let body = bodies.of(msg);
                    let layout = bubble::lay_out(ui.painter(), &look, msg, body, row, width);
                    heights.push((i, layout.height));
                    let at = origin + vec2(0.0, thread.top(i));
                    let g = glowing.filter(|(id, _)| *id == msg.id).map_or(0.0, |(_, g)| g);
                    ui.push_id(msg.id, |ui| bubble::paint(ui, &look, &mut px, msg, body, row, layout, at, width, g));
                }
                menu_open = px.menu_open;
            });
        debug_assert!((out.content_size.y - total).abs() < 1.0, "{} tall, not {total}", out.content_size.y);
        if !menu_open {
            *confirm_delete = None;
        }
        let now_at = out.state.unclamped_offset().y.clamp(0.0, (thread.total() - view_h).max(0.0));
        thread.scrolled_to(now_at, view_h);
        for (i, h) in heights {
            if thread.correct(i, h) {
                ctx.request_repaint();
            }
        }
        if thread.wants_older(now_at, view_h) {
            self.shared.chat.send(ChatCommand::LoadOlder(conv.id.clone()));
        }
        if !self.chat.thread.at_bottom(now_at, view_h) {
            self.jump_button(ui, pal, area);
        }
        for act in acts {
            self.message_act(&ctx, conv, act);
        }
    }

    /// Back to the newest message, saying how many came in meanwhile.
    fn jump_button(&mut self, ui: &mut Ui, pal: &Palette, area: Rect) {
        let new = self.chat.thread.new_below();
        let h = 34.0;
        let label = match new {
            0 => String::new(),
            1 => "1 new message".into(),
            n => format!("{n} new messages"),
        };
        let w = if new == 0 { h } else { kit::button_width(ui, true, &label, h) };
        let center = if new == 0 { area.right() - 16.0 - w / 2.0 } else { area.center().x };
        let r = Rect::from_center_size(pos2(center, area.bottom() - 12.0 - h / 2.0), vec2(w, h));
        kit::paint_shadow(ui.painter(), r, egui::CornerRadius::same(17), 2, 10, kit::shadow_alpha(pal, 40));
        let mut child = ui.new_child(UiBuilder::new().id_salt("jump").max_rect(r));
        let clicked = if new == 0 {
            kit::round(&mut child, pal, Icon::Down, Tone::Plain, h, "To the newest message", 0.0).clicked()
        } else {
            kit::button(&mut child, pal, Tone::Accent, Some(Icon::Down), &label, vec2(0.0, h)).clicked()
        };
        if clicked {
            self.chat.thread.jump_to_bottom();
            ui.ctx().request_repaint();
        }
    }

    fn message_act(&mut self, ctx: &egui::Context, conv: &Conversation, act: Act) {
        match act {
            Act::Reply(id) => {
                self.chat.drafts.entry(conv.id.clone()).or_default().reply_to = Some(id);
                self.chat.focus_composer = true;
            }
            Act::JumpTo(id) => {
                if self.chat.thread.jump_to(&id) {
                    self.chat.glow = Some((id, Instant::now()));
                }
            }
            Act::View(id, i) => {
                self.chat.viewer.show(conv.id.clone(), id, i);
                self.active_sheet = ActiveSheet::Media;
            }
            Act::Download(hash) => self.send_chat(ChatCommand::Download(hash)),
            Act::CancelDownload(hash) => self.send_chat(ChatCommand::CancelDownload(hash)),
            Act::SaveAs(path, meta) => self.save_file(ctx, path, &meta),
            Act::CopyFile(path, meta) => self.copy_file(ctx, path, &meta),
            Act::CopyText(t) => {
                ctx.copy_text(t);
                self.shared.notify(NoticeKind::Info, "Copied");
            }
            Act::OpenLink(url) => ctx.open_url(egui::OpenUrl::new_tab(url)),
            Act::Delete(id) => {
                self.send_chat(ChatCommand::DeleteMessage { conversation: conv.id.clone(), id });
            }
        }
        ctx.request_repaint();
    }

    pub(super) fn save_file(&mut self, ctx: &egui::Context, path: PathBuf, meta: &Attachment) {
        let (name, kind) = (meta.name.clone(), meta.kind);
        self.chat.file_job.start(ctx, move || match attach::save_as(&path, &name, kind) {
            Ok(true) => Ok("Saved"),
            Ok(false) => Ok(""),
            Err(e) => Err(format!("Couldn't save the file: {e:#}")),
        });
    }

    pub(super) fn copy_file(&mut self, ctx: &egui::Context, path: PathBuf, meta: &Attachment) {
        let (name, kind) = (meta.name.clone(), meta.kind);
        self.chat.file_job.start(ctx, move || {
            attach::copy_out(&path, &name, kind)
                .map_err(|e| format!("{e:#}"))
                .and_then(|copy| crate::desktop::clipboard::copy_file(&copy))
                .map(|()| "Copied. Paste it in any app or chat.")
                .map_err(|e| format!("Couldn't copy the file: {e}"))
        });
    }

    pub(super) fn open_group_info(&mut self, id: GroupId, conv: &Conversation) {
        self.chat.people = Default::default();
        self.chat.adding = false;
        self.chat.confirm_leave = false;
        self.chat.rename = Rename::new(text::one_liner(&conv.title));
        self.active_sheet = ActiveSheet::GroupInfo(id);
    }
}

/// A person in a sheet: avatar, name and a dim line, with `add` on the right.
/// Returns the row's response and what `add` returned.
pub(super) fn person_row<R>(
    ui: &mut Ui,
    pal: &Palette,
    person: (&str, &str),
    sub: &str,
    online: bool,
    sense: Sense,
    add: impl FnOnce(&mut Ui) -> R,
) -> (egui::Response, R) {
    let (id, name) = person;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), sense);
    if sense.senses_click() {
        kit::cursor_hand(ui, &resp);
        let hov = kit::hover_t(ui, resp.id, resp.hovered() || resp.has_focus());
        ui.painter().rect_filled(rect, 11.0, pal.raised.gamma_multiply(0.75 * hov));
        if resp.has_focus() {
            kit::focus_ring_inset(ui, pal, rect, egui::CornerRadius::same(11));
        }
    }
    let inner = rect.shrink2(vec2(6.0, 0.0));
    let mut right = ui.new_child(
        UiBuilder::new().id_salt(("person", id)).max_rect(inner).layout(Layout::right_to_left(Align::Center)),
    );
    let out = add(&mut right);
    let end = right.min_rect().left().min(inner.right());
    let p = ui.painter();
    let d = 32.0;
    let c: Pos2 = pos2(inner.left() + d / 2.0, rect.center().y);
    kit::paint_avatar(p, c, d, name, id, 0.0, pal.go_text);
    if online {
        kit::online_dot(p, pal, c, d);
    }
    let x = c.x + d / 2.0 + 10.0;
    let w = end - 8.0 - x;
    let top = p.layout_job(kit::one_line(name, FontId::proportional(14.0), pal.text, w));
    let bottom = p.layout_job(kit::one_line(sub, FontId::proportional(11.5), pal.weak, w));
    let (top_h, bottom_h) = (top.size().y, if sub.is_empty() { 0.0 } else { bottom.size().y });
    let y = rect.center().y - (top_h + bottom_h) / 2.0;
    p.galley(pos2(x, y), top, pal.text);
    if !sub.is_empty() {
        p.galley(pos2(x, y + top_h), bottom, pal.weak);
    }
    (resp, out)
}

/// The dashed card over the messages while files are dragged over the window.
pub(super) fn drop_overlay(ui: &Ui, pal: &Palette, area: Rect, label: &str) {
    let p = ui.painter();
    p.rect_filled(area, 0.0, pal.bg.gamma_multiply(0.86));
    let r = area.shrink(14.0);
    p.rect_filled(r, pal.radius, kit::mix(pal.surface, pal.accent, 0.08));
    kit::paint_dashed_rect(p, r, pal.radius as f32, 9.0, 6.0, Stroke::new(2.0, pal.accent_text));
    let c = r.center();
    p.circle_filled(c - vec2(0.0, 18.0), 26.0, kit::mix(pal.surface, pal.accent, 0.18));
    let icon = Rect::from_center_size(c - vec2(0.0, 18.0), Vec2::splat(24.0));
    crate::ui::widgets::paint_icon(p, icon, Icon::Attach, pal.accent_text);
    p.text(c + vec2(0.0, 24.0), egui::Align2::CENTER_CENTER, label, FontId::proportional(15.0), pal.text);
}

/// Small print under a field or a sheet's action.
pub(super) fn problem(ui: &mut Ui, pal: &Palette, line: &str) {
    ui.label(RichText::new(line).size(12.5).color(pal.stop_text));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_jumped_to_message_lights_up_then_fades() {
        assert_eq!(glow_at(Duration::ZERO, false), 1.0);
        assert_eq!(glow_at(GLOW / 3, false), 1.0);
        let late = glow_at(GLOW * 3 / 4, false);
        assert!(late > 0.0 && late < 1.0, "{late}");
        assert_eq!(glow_at(GLOW * 3 / 4, true), 1.0, "no fading with reduced motion");
        assert_eq!(glow_at(GLOW, false), 0.0);
        assert_eq!(glow_at(GLOW, true), 0.0);
    }

    #[test]
    fn subtitles_say_who_is_around() {
        let member = |id: &str, online| Member { id: id.into(), name: id.into(), online };
        let conv = |id, members, left| Conversation {
            id,
            title: "x".into(),
            members,
            messages: vec![],
            has_older: false,
            unread: 0,
            preparing: 0,
            last_activity_ms: 0,
            left,
        };
        let bob = || ConversationId::Direct("bob".into());
        let group = || ConversationId::Group([1; 16]);
        assert_eq!(subtitle(&conv(bob(), vec![member("bob", true)], false)).0, "Online");
        assert!(subtitle(&conv(bob(), vec![member("bob", false)], false)).0.starts_with("Offline"));
        let two = vec![member("a", true), member("b", false)];
        assert_eq!(subtitle(&conv(group(), two.clone(), false)).0, "3 people · 1 online");
        assert_eq!(subtitle(&conv(group(), vec![], false)).0, "Only you");
        assert!(!subtitle(&conv(group(), two, true)).1);
    }
}
