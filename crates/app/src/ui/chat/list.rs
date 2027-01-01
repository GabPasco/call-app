//! The list of conversations.

use eframe::egui::{
    self, Align, CornerRadius, FontId, Layout, Margin, Response, RichText, Role, Sense, Ui, UiBuilder, Vec2,
    WidgetInfo, pos2, vec2,
};

use super::{empty_art, paint_conversation_avatar, text};
use crate::call::UiState;
use crate::chat::{ChatCommand, ChatState, Conversation, ConversationId};
use crate::ui::kit::{self, Palette, Tone};
use crate::ui::widgets::{self, Icon};
use crate::ui::{ActiveSheet, App};

/// Show a search box once there are this many conversations.
const SEARCH_MIN: usize = 7;
const ROW_H: f32 = 62.0;

/// Does a conversation match what's typed in the search box (its name or a member's)?
fn matches(conv: &Conversation, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    q.is_empty()
        || conv.title.to_lowercase().contains(&q)
        || conv.members.iter().any(|m| m.name.to_lowercase().contains(&q))
}

impl App {
    pub(super) fn conversation_list(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, chat: &ChatState) {
        let in_call = state.phase.is_in_call();
        egui::Frame::new().inner_margin(Margin { left: 12, right: 12, top: 8, bottom: 6 }).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let tip = if in_call { "Back to the call (Esc)" } else { "Back to Home (Esc)" };
                if kit::round(ui, pal, Icon::Back, Tone::Ghost, 34.0, tip, 0.0).clicked() {
                    self.close_chats();
                }
                ui.label(RichText::new("Chats").size(20.0).color(pal.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if kit::round(ui, pal, Icon::Edit, Tone::Accent, 34.0, "New chat", 0.0).clicked() {
                        self.open_new_chat();
                    }
                    if kit::round(ui, pal, Icon::Users, Tone::Plain, 34.0, "New group", 0.0).clicked() {
                        self.open_new_group();
                    }
                });
            });
            ui.add_space(4.0);
            self.chat_error_strip(ui, pal);
            if !in_call {
                self.network_strip(ui, pal, state);
            }
            if chat.conversations.len() >= SEARCH_MIN || !self.chat.filter.is_empty() {
                let w = ui.available_width();
                kit::search_field(ui, pal, &mut self.chat.filter, "Find a chat", w, "Find a chat", true);
            }
        });
        if chat.conversations.is_empty() {
            self.no_conversations(ui, pal);
            return;
        }
        let shown: Vec<_> = chat.conversations.iter().filter(|c| matches(c, &self.chat.filter)).cloned().collect();
        if shown.is_empty() {
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                ui.label(kit::weak(pal, "No chat matches that search."));
            });
            return;
        }
        let now = text::now_ms();
        let mut menu_open = false;
        ui.spacing_mut().item_spacing.y = 2.0;
        egui::ScrollArea::vertical().id_salt("chat_list").auto_shrink([false, false]).show_rows(
            ui,
            ROW_H,
            shown.len(),
            |ui, range| {
                for conv in &shown[range] {
                    let resp = ui.push_id(&conv.id, |ui| self.conversation_row(ui, pal, conv, now)).inner;
                    if resp.clicked() {
                        self.open_chat(in_call, conv.id.clone());
                    }
                    menu_open |= self.conversation_menu(&resp, pal, conv);
                }
            },
        );
        if !menu_open && self.chat.on_screen.is_none() {
            self.chat.confirm_delete_chat = None;
        }
    }

    fn no_conversations(&mut self, ui: &mut Ui, pal: &Palette) {
        let area = ui.available_rect_before_wrap();
        let c = pos2(area.center().x, area.top() + (area.height() * 0.36).max(50.0));
        empty_art(ui, pal, c, Icon::Chat);
        let w = (area.width() - 40.0).min(300.0);
        let rect = egui::Rect::from_min_size(pos2(c.x - w / 2.0, c.y + 46.0), vec2(w, 160.0));
        let mut ui = ui.new_child(UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Center)));
        ui.label(RichText::new("No chats yet").size(17.0).color(pal.text));
        ui.label(kit::weak(
            pal,
            "Send messages, photos and videos to your friends. They go straight to them, with no server in between.",
        ));
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let (a, b) = ("New chat", "New group");
            let used = kit::button_width(ui, true, a, 36.0) + kit::button_width(ui, true, b, 36.0) + 8.0;
            ui.add_space(((w - used) / 2.0).max(0.0));
            if kit::button(ui, pal, Tone::Accent, Some(Icon::Edit), a, vec2(0.0, 36.0)).clicked() {
                self.open_new_chat();
            }
            if kit::button(ui, pal, Tone::Plain, Some(Icon::Users), b, vec2(0.0, 36.0)).clicked() {
                self.open_new_group();
            }
        });
    }

    fn conversation_row(&self, ui: &mut Ui, pal: &Palette, conv: &Conversation, now: i64) -> Response {
        let (full, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
        let title = self.conversation_title(&conv.id, Some(conv));
        let (preview, kind) = text::preview(conv);
        let when = if conv.last_activity_ms > 0 { text::short_when(conv.last_activity_ms, now) } else { String::new() };
        let online = matches!(conv.id, ConversationId::Direct(_)) && conv.members.iter().any(|m| m.online);
        resp.widget_info(|| {
            let unread = if conv.unread > 0 { format!(", {} unread", conv.unread) } else { String::new() };
            let online = if online { ", online" } else { "" };
            WidgetInfo::labeled(Role::Button, true, format!("Chat with {title}{online}{unread}: {preview}"))
        });
        kit::cursor_hand(ui, &resp);
        if !ui.is_rect_visible(full) {
            return resp;
        }
        let rect = full.shrink2(vec2(8.0, 0.0));
        let radius = CornerRadius::same(14);
        let p = ui.painter();
        let on = self.chat.current.as_ref() == Some(&conv.id);
        let hov = kit::hover_t(ui, resp.id, resp.hovered() || resp.has_focus());
        if on {
            p.rect_filled(rect, radius, kit::mix(pal.raised, pal.accent, 0.10));
        } else if hov > 0.01 {
            p.rect_filled(rect, radius, pal.raised.gamma_multiply(0.75 * hov));
        }
        let d = 42.0;
        let c = pos2(rect.left() + 10.0 + d / 2.0, rect.center().y);
        paint_conversation_avatar(p, pal, c, d, &conv.id, &title);
        if online {
            kit::online_dot(p, pal, c, d);
        }
        let x = c.x + d / 2.0 + 12.0;
        let right = rect.right() - 12.0;
        let (top, bottom) = (rect.center().y - 11.0, rect.center().y + 11.0);

        let when_color = if conv.unread > 0 { pal.accent_text } else { pal.weak };
        let wg = p.layout_no_wrap(when, FontId::proportional(11.5), when_color);
        p.galley(pos2(right - wg.size().x, top - wg.size().y / 2.0), wg.clone(), when_color);
        let name_w = right - wg.size().x - 10.0 - x;
        let ng = p.layout_job(kit::one_line(&title, FontId::proportional(15.0), pal.text, name_w));
        p.galley(pos2(x, top - ng.size().y / 2.0), ng, pal.text);

        let mut end = right;
        if conv.unread > 0 {
            let w = if conv.unread > 99 { 30.0 } else if conv.unread > 9 { 24.0 } else { 18.0 };
            kit::count_badge(p, pal, pos2(right - w / 2.0, bottom), conv.unread);
            end -= w + 10.0;
        }
        let mut tx = x;
        // Who wrote it comes with the text, so the icon only stands for a bare photo or video.
        if let Some(kind) = kind.filter(|_| !conv.messages.last().is_some_and(|m| has_text(m))) {
            let icon = match kind {
                call_proto::chat::AttachmentKind::Image => Icon::Photo,
                call_proto::chat::AttachmentKind::Video => Icon::Film,
            };
            widgets::paint_icon(p, egui::Rect::from_center_size(pos2(x + 7.0, bottom), Vec2::splat(13.0)), icon, pal.weak);
            tx += 20.0;
        }
        let color = if conv.unread > 0 { pal.text } else { pal.weak };
        let pg = p.layout_job(kit::one_line(&preview, FontId::proportional(13.0), color, end - tx));
        p.galley(pos2(tx, bottom - pg.size().y / 2.0), pg, color);
        if resp.has_focus() {
            kit::focus_ring_inset(ui, pal, rect, radius);
        }
        resp
    }

    /// Right-click menu on a conversation. Returns true while it is open.
    fn conversation_menu(&mut self, resp: &Response, pal: &Palette, conv: &Conversation) -> bool {
        kit::show_context_menu(resp, pal, 220.0, |ui| self.conversation_menu_items(ui, pal, conv)).is_some()
    }

    pub(super) fn conversation_menu_items(&mut self, ui: &mut Ui, pal: &Palette, conv: &Conversation) {
        match &conv.id {
            ConversationId::Group(id) => {
                if kit::menu_item(ui, pal, Some(Icon::Info), "Group info", pal.text).clicked() {
                    self.open_group_info(*id, conv);
                    ui.close();
                }
                // Deleting a group we're in would only bring it back with the next message.
                if !conv.left {
                    return;
                }
            }
            ConversationId::Direct(peer) => {
                let contact = self.shared.config().contact(peer).cloned();
                let title = self.conversation_title(&conv.id, Some(conv));
                let (icon, label) = match &contact {
                    Some(_) => (Icon::Edit, "Rename contact"),
                    None => (Icon::UserPlus, "Save contact"),
                };
                if kit::menu_item(ui, pal, Some(icon), label, pal.text).clicked() {
                    match contact {
                        Some(c) => self.open_rename_contact(c.id, c.name),
                        None => {
                            self.shared.edit_config(|c| {
                                c.upsert_contact(&title, peer);
                            });
                            self.shared
                                .notify(crate::call::NoticeKind::Info, format!("Saved {title} to your contacts"));
                        }
                    }
                    ui.close();
                }
            }
        }
        kit::menu_separator(ui, pal);
        let sure = self.chat.confirm_delete_chat.as_ref() == Some(&conv.id);
        let label = if sure { "Click again to delete" } else { "Delete chat" };
        let del = kit::menu_item(ui, pal, Some(Icon::Trash), label, pal.stop_text)
            .on_hover_text("Its messages and files go from this device only.");
        if del.clicked() {
            if sure {
                self.send_chat(ChatCommand::DeleteConversation(conv.id.clone()));
                self.chat.drafts.remove(&conv.id);
                if self.chat.current.as_ref() == Some(&conv.id) {
                    self.chat.current = None;
                }
                self.chat.confirm_delete_chat = None;
                ui.close();
            } else {
                self.chat.confirm_delete_chat = Some(conv.id.clone());
            }
        }
    }

    fn open_new_chat(&mut self) {
        self.chat.people = Default::default();
        self.active_sheet = ActiveSheet::NewChat;
    }

    pub(super) fn open_new_group(&mut self) {
        self.chat.people = Default::default();
        self.chat.group_name.clear();
        self.active_sheet = ActiveSheet::NewGroup;
    }
}

fn has_text(msg: &crate::chat::Message) -> bool {
    matches!(&msg.body, crate::chat::MessageBody::User { text, .. } if !text.trim().is_empty())
}
