//! Chat screens: the conversation list, a conversation, the group sheets and the
//! viewer for images and videos. Draws [`crate::chat::ChatState`], sends [`crate::chat::ChatCommand`]s.
//!
//! Out of a call the chat is a page like Home. In a call it opens next to the call
//! board, or in its place when the window is narrow; the call's header, notices and
//! controls always stay.

mod bubble;
mod composer;
mod conversation;
#[cfg(test)]
pub(super) mod demo;
#[cfg(test)]
mod e2e;
mod file;
#[cfg(test)]
mod fixtures;
mod group;
mod list;
mod media;
#[cfg(test)]
mod shots;
mod text;
mod thread;
mod viewer;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

#[cfg(test)]
use call_proto::chat::AttachmentKind;
use call_proto::chat::MessageId;
use eframe::egui::{self, Color32, Key, Modifiers, Pos2, Rect, Stroke, Ui, UiBuilder, vec2};
use eframe::egui_wgpu::RenderState;

use super::kit::{self, Palette, Tone};
use super::widgets::{self, Icon};
use super::{ActiveSheet, App, Loader};
use crate::call::logic::short_id;
use crate::call::{NoticeKind, UiState};
use crate::chat::{ChatCommand, Conversation, ConversationId};

/// From this width on, the list and a conversation fit side by side.
const TWO_PANES_MIN_W: f32 = 640.0;
const LIST_PANE_W: f32 = 264.0;
/// In a call, the chat gets its own column from this window width on.
const CALL_SIDE_MIN_W: f32 = 760.0;
pub(super) const CALL_SIDE_W: f32 = 350.0;

/// Everything the chat screens remember between frames.
pub struct ChatUi {
    /// The chat page is showing instead of Home.
    pub open: bool,
    /// The chat is showing during a call.
    pub in_call: bool,
    current: Option<ConversationId>,
    /// The conversation drawn this frame, if any.
    on_screen: Option<ConversationId>,
    /// What the service was last told we're looking at.
    viewing: Option<ConversationId>,
    thread: thread::Thread,
    bodies: bubble::Bodies,
    /// A message lit up by a jump, and since when.
    glow: Option<(MessageId, Instant)>,
    confirm_delete: Option<MessageId>,
    confirm_delete_chat: Option<ConversationId>,
    drafts: HashMap<ConversationId, composer::Draft>,
    focus_composer: bool,
    /// Height of the composer last frame, to keep the toast above it.
    composer_h: f32,
    /// Files from the native dialog and from the clipboard, each with the conversation
    /// they were asked for in.
    picking: Loader<(ConversationId, Vec<PathBuf>)>,
    pasting: Loader<(ConversationId, Vec<PathBuf>)>,
    paste: composer::PasteWatch,
    /// "Save as" and "Copy": what to say when it worked (empty: nothing).
    file_job: Loader<&'static str>,
    images: media::Images,
    filter: String,
    people: group::PeoplePicker,
    /// The new group's name.
    group_name: String,
    /// The name field of the group sheet.
    rename: group::Rename,
    /// The group sheet is choosing people to add.
    adding: bool,
    confirm_leave: bool,
    viewer: viewer::Viewer,
    render_state: Option<RenderState>,
    /// Unread messages as of the last look, to notice new ones.
    unread: usize,
}

impl ChatUi {
    pub fn new(render_state: Option<RenderState>) -> Self {
        Self {
            open: false,
            in_call: false,
            current: None,
            on_screen: None,
            viewing: None,
            thread: Default::default(),
            bodies: Default::default(),
            glow: None,
            confirm_delete: None,
            confirm_delete_chat: None,
            drafts: HashMap::new(),
            focus_composer: false,
            composer_h: 0.0,
            picking: Loader::default(),
            pasting: Loader::default(),
            paste: Default::default(),
            file_job: Loader::default(),
            images: Default::default(),
            filter: String::new(),
            people: Default::default(),
            group_name: String::new(),
            rename: Default::default(),
            adding: false,
            confirm_leave: false,
            viewer: Default::default(),
            render_state,
            unread: 0,
        }
    }

    fn select(&mut self, id: ConversationId) {
        if self.current.as_ref() != Some(&id) {
            self.thread = Default::default();
            self.bodies = Default::default();
            self.glow = None;
            self.current = Some(id);
        }
        self.focus_composer = true;
    }
}

/// The conversation counts as being looked at only in a window someone can see and
/// that has the keyboard.
fn viewing(on_screen: Option<&ConversationId>, hidden: bool, minimized: bool, focused: bool) -> Option<ConversationId> {
    on_screen.filter(|_| !hidden && !minimized && focused).cloned()
}

/// What Esc does on the chat page once nothing over it wants the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscStep {
    CancelReply,
    BackToList,
    Close,
}

fn esc_step(replying: bool, in_conversation: bool, two_panes: bool) -> EscStep {
    if replying {
        EscStep::CancelReply
    } else if in_conversation && !two_panes {
        EscStep::BackToList
    } else {
        EscStep::Close
    }
}

/// True when the call window has room for the chat beside the board.
pub(super) fn beside_call(window_w: f32) -> bool {
    window_w >= CALL_SIDE_MIN_W
}

impl App {
    fn send_chat(&self, cmd: ChatCommand) {
        self.shared.chat.send(cmd);
    }

    /// Show a conversation, from anywhere. Keeps a call going.
    pub(super) fn open_chat(&mut self, in_call: bool, id: ConversationId) {
        self.send_chat(ChatCommand::Open(id.clone()));
        self.chat.select(id);
        self.show_chats(in_call);
    }

    /// Delete a conversation here, with what was being written in it.
    fn delete_chat(&mut self, id: &ConversationId) {
        self.send_chat(ChatCommand::DeleteConversation(id.clone()));
        self.chat.drafts.remove(id);
        if self.chat.current.as_ref() == Some(id) {
            self.chat.current = None;
        }
    }

    fn show_chats(&mut self, in_call: bool) {
        if in_call {
            self.chat.in_call = true;
        } else {
            self.chat.open = true;
        }
    }

    /// Open or close the chats. In a 1:1 call they open at that person's.
    pub(super) fn toggle_chats(&mut self, state: &UiState) {
        let in_call = state.phase.is_in_call();
        if if in_call { self.chat.in_call } else { self.chat.open } {
            self.close_chats();
            return;
        }
        let peer = state
            .call
            .as_ref()
            .filter(|c| in_call && !c.is_group())
            .and_then(|c| c.peers.first())
            .map(|p| ConversationId::Direct(p.id.clone()));
        match peer {
            Some(id) => self.open_chat(true, id),
            None => {
                self.chat.focus_composer = self.chat.current.is_some();
                self.show_chats(in_call);
            }
        }
    }

    fn close_chats(&mut self) {
        self.chat.open = false;
        self.chat.in_call = false;
        self.chat.images.clear();
    }

    /// Once a call ends, a chat that was open beside it stays open.
    pub(super) fn leave_call_chat(&mut self) {
        if std::mem::take(&mut self.chat.in_call) {
            self.chat.open = true;
        }
    }

    pub(super) fn chat_visible(&self, state: &UiState) -> bool {
        use crate::call::Phase;
        match state.phase {
            Phase::Outgoing { .. } | Phase::Incoming { .. } => false,
            _ if state.phase.is_in_call() => self.chat.in_call,
            _ => self.chat.open,
        }
    }

    /// Before the screens are drawn: results of background work, and what won't be
    /// on screen unless it's drawn again.
    pub(super) fn begin_chat(&mut self) {
        self.chat.on_screen = None;
        self.chat.composer_h = 0.0;
        self.poll_files();
        self.chat.file_job.poll();
        match self.chat.file_job.value.take() {
            Some(Ok("")) | None => {}
            Some(Ok(done)) => self.shared.notify(NoticeKind::Info, done),
            Some(Err(e)) => self.shared.notify(NoticeKind::Error, e),
        }
        if self.active_sheet != ActiveSheet::Media {
            self.chat.viewer.close();
        }
    }

    /// Tell the service which conversation is being read, when that changes.
    pub(super) fn sync_viewing(&mut self, ctx: &egui::Context) {
        let (minimized, focused) = ctx.input(|i| {
            let v = i.viewport();
            (v.minimized.unwrap_or(false), v.focused.unwrap_or(i.focused))
        });
        let hidden = crate::desktop::window::is_hidden();
        if hidden {
            self.chat.viewer.pause();
        }
        // Pictures take memory only while the chat is on screen. The window is still
        // drawn once on its way to the tray.
        let shown = self.chat_visible(&self.shared.state());
        if !shown {
            // `begin_chat` would, but it doesn't run while minimized, and a clip would
            // play on over the ringtone.
            self.chat.viewer.close();
        }
        if self.hiding {
            ctx.request_repaint();
        } else if hidden || !shown {
            self.chat.images.clear();
        }
        let now = viewing(self.chat.on_screen.as_ref(), hidden, minimized, focused);
        if now != self.chat.viewing {
            self.chat.viewing = now.clone();
            self.send_chat(ChatCommand::SetViewing(now));
        }
    }

    /// Flash the taskbar when a message comes in and the window isn't in front.
    /// Returns the unread count, for the title.
    pub(super) fn notice_unread(&mut self, ctx: &egui::Context, incoming: bool) -> usize {
        let unread = self.shared.chat.snapshot().unread();
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(i.focused));
        if unread > self.chat.unread && !focused && !incoming && !crate::desktop::window::is_hidden() {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Informational,
            ));
        }
        self.chat.unread = unread;
        unread
    }

    /// Esc on the chat page, after sheets, menus, fields and the toast had their turn.
    pub(super) fn chat_esc(&mut self, ctx: &egui::Context, state: &UiState, esc_free: bool) {
        if !esc_free
            || !self.chat_visible(state)
            || self.active_sheet.is_open()
            || !ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            return;
        }
        let replying = self.draft_mut().is_some_and(|d| d.reply_to.is_some());
        let two_panes = !state.phase.is_in_call() && ctx.content_rect().width() >= TWO_PANES_MIN_W;
        match esc_step(replying, self.chat.current.is_some(), two_panes) {
            EscStep::CancelReply => {
                if let Some(d) = self.draft_mut() {
                    d.reply_to = None;
                }
            }
            EscStep::BackToList => self.chat.current = None,
            EscStep::Close => self.close_chats(),
        }
        // Show the result of a key nothing else repaints for.
        ctx.request_repaint();
    }

    /// The name to show for a conversation, known to the service or not yet.
    fn conversation_title(&self, id: &ConversationId, conv: Option<&Conversation>) -> String {
        if let Some(c) = conv.filter(|c| !c.title.trim().is_empty()) {
            return text::one_liner(&c.title);
        }
        match id {
            ConversationId::Direct(peer) => {
                self.shared.config().contact(peer).map_or_else(|| short_id(peer), |c| c.name.clone())
            }
            ConversationId::Group(_) => "Group".into(),
        }
    }

    /// The chat filling `ui`: list, conversation, or both.
    pub(super) fn chat_page(&mut self, ui: &mut Ui, state: &UiState) {
        let pal = kit::palette(ui.ctx());
        let area = ui.available_rect_before_wrap();
        let chat = self.shared.chat.snapshot();
        let in_call = state.phase.is_in_call();
        let two_panes = !in_call && area.width() >= TWO_PANES_MIN_W;
        let pane = |ui: &mut Ui, rect: Rect, salt: &str| {
            let mut child = ui.new_child(UiBuilder::new().id_salt(salt).max_rect(rect));
            child.shrink_clip_rect(rect);
            child
        };
        if two_panes {
            let x = area.left() + LIST_PANE_W;
            let list = Rect::from_min_max(area.min, Pos2::new(x, area.bottom()));
            let rest = Rect::from_min_max(Pos2::new(x + 1.0, area.top()), area.max);
            self.conversation_list(&mut pane(ui, list, "chat_list"), pal, state, &chat);
            ui.painter().vline(x + 0.5, area.y_range(), Stroke::new(1.0, pal.border));
            let mut right = pane(ui, rest, "chat_conversation");
            match self.chat.current.clone() {
                Some(id) => self.conversation(&mut right, pal, state, &chat, &id, false),
                None => {
                    let c = rest.center();
                    empty_art(&right, pal, c - vec2(0.0, 24.0), Icon::Chat);
                    centered_line(&right, pal, c + vec2(0.0, 28.0), "Pick a chat, or start a new one.", rest.width());
                }
            }
        } else {
            match self.chat.current.clone() {
                Some(id) => {
                    self.conversation(&mut pane(ui, area, "chat_conversation"), pal, state, &chat, &id, true);
                }
                None => self.conversation_list(&mut pane(ui, area, "chat_list"), pal, state, &chat),
            }
        }
        ui.allocate_rect(area, egui::Sense::hover());
    }

    /// Something went wrong in the chat service: one strip, until dismissed.
    pub(super) fn chat_error_strip(&mut self, ui: &mut Ui, pal: &Palette) {
        let Some(error) = self.shared.chat.snapshot().error.clone() else {
            return;
        };
        kit::strip(ui, pal, pal.stop_text, Icon::Warning, &text::one_liner(&error), |ui| {
            if kit::round(ui, pal, Icon::Close, Tone::Ghost, 26.0, "Dismiss", 0.0).clicked() {
                self.send_chat(ChatCommand::DismissError);
            }
        });
        ui.add_space(6.0);
    }

    /// Home's way into the chats.
    pub(super) fn home_chats_button(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, named: bool) {
        if !named {
            self.chats_button(ui, pal, state, 36.0, Tone::Plain);
            return;
        }
        let unread = self.shared.chat.snapshot().unread();
        let r = kit::button(ui, pal, Tone::Plain, Some(Icon::Chat), "Chats", vec2(0.0, 36.0))
            .on_hover_text(chats_tip(ui.ctx(), unread));
        kit::count_badge(ui.painter(), pal, r.rect.right_top() + vec2(-8.0, 3.0), unread);
        if r.clicked() {
            self.toggle_chats(state);
        }
    }

    /// The round button that opens the chats, with the unread count on it.
    pub(super) fn chats_button(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, d: f32, tone: Tone) {
        let unread = self.shared.chat.snapshot().unread();
        let on = self.chat_visible(state);
        let tip = if on {
            format!("Close the chat ({})", super::shortcut_text(ui.ctx(), &super::keys::CHATS))
        } else {
            chats_tip(ui.ctx(), unread)
        };
        let r = kit::round(ui, pal, Icon::Chat, if on { Tone::Accent } else { tone }, d, &tip, 0.0);
        kit::count_badge(ui.painter(), pal, r.rect.center() + vec2(d * 0.34, -d * 0.34), unread);
        if r.clicked() {
            self.toggle_chats(state);
        }
    }

    /// Sheets that belong to the chat.
    pub(super) fn chat_sheets(&mut self, ctx: &egui::Context, state: &UiState) {
        match self.active_sheet.clone() {
            ActiveSheet::NewChat => self.new_chat_sheet(ctx, state),
            ActiveSheet::NewGroup => self.new_group_sheet(ctx, state),
            ActiveSheet::GroupInfo(id) => self.group_sheet(ctx, state, id),
            ActiveSheet::Media => self.media_viewer(ctx),
            _ => {}
        }
    }

    /// How far above the bottom a toast has to sit to clear the composer.
    pub(super) fn chat_lift(&self) -> f32 {
        self.chat.composer_h
    }
}

fn chats_tip(ctx: &egui::Context, unread: usize) -> String {
    let key = super::shortcut_text(ctx, &super::keys::CHATS);
    match unread {
        0 => format!("Chats ({key})"),
        1 => format!("Chats: 1 unread message ({key})"),
        n => format!("Chats: {n} unread messages ({key})"),
    }
}

/// A conversation's picture: the person's initial, or people on the group's color.
fn paint_conversation_avatar(p: &egui::Painter, pal: &Palette, center: Pos2, d: f32, id: &ConversationId, title: &str) {
    match id {
        ConversationId::Direct(peer) => kit::paint_avatar(p, center, d, title, peer, 0.0, pal.go_text),
        ConversationId::Group(g) => {
            p.circle_filled(center, d / 2.0, widgets::avatar_color(&media::hex(g)));
            p.circle_stroke(center, d / 2.0 - 0.75, Stroke::new(1.5, Color32::from_white_alpha(44)));
            let r = Rect::from_center_size(center, egui::Vec2::splat(d * 0.54));
            widgets::paint_icon(p, r, Icon::Users, Color32::WHITE);
        }
    }
}

/// The soft round icon over an empty screen's text.
fn empty_art(ui: &Ui, pal: &Palette, center: Pos2, icon: Icon) {
    let p = ui.painter();
    p.circle_filled(center, 32.0, pal.raised);
    widgets::paint_icon(p, Rect::from_center_size(center, egui::Vec2::splat(28.0)), icon, pal.weak);
}

fn centered_line(ui: &Ui, pal: &Palette, center: Pos2, line: &str, width: f32) {
    let p = ui.painter();
    let mut job = egui::text::LayoutJob::simple(
        line.to_owned(),
        egui::FontId::proportional(13.0),
        pal.weak,
        (width - 48.0).clamp(80.0, 300.0),
    );
    job.halign = egui::Align::Center;
    p.galley(center, p.layout_job(job), pal.weak);
}

#[cfg(test)]
impl App {
    /// Have `files` and nothing else in what is being written in a conversation.
    pub(super) fn attach_for_test(&mut self, id: ConversationId, files: Vec<PathBuf>) {
        self.chat.drafts.insert(id, composer::Draft { files, ..Default::default() });
    }

    /// Put a conversation (or the list) on screen, with the sheets set up for it.
    pub(super) fn show_for_test(&mut self, in_call: bool, id: Option<ConversationId>, sheets_for: &Conversation) {
        self.chat.current = id;
        self.show_chats(in_call);
        if let ConversationId::Group(g) = sheets_for.id {
            self.open_group_info(g, sheets_for);
        }
        let newest = sheets_for.messages.iter().rev().find_map(|m| {
            let i = text::attachments(m).iter().position(|a| a.meta.kind != AttachmentKind::File)?;
            Some((m.id, i))
        });
        if let Some((id, i)) = newest {
            self.chat.viewer.show(sheets_for.id.clone(), id, i);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use eframe::egui::{Event, PointerButton};

    use super::*;
    use crate::call::{CallInfo, Phase};
    use crate::chat::ChatState;
    use crate::ui::layout_tests::{Rig, collect_texts};

    const SIZE: egui::Vec2 = kit::WINDOW_SIZE;
    /// How long background work may take before the app has to rest.
    const PATIENCE: Duration = Duration::from_secs(10);

    fn rig(conversations: Vec<Arc<Conversation>>, in_call: bool) -> Rig {
        let rig = Rig::new(CallInfo::new("Mira".into(), demo::peer("Mira"), false));
        rig.app.shared.chat.set_state(ChatState { conversations, error: None });
        if !in_call {
            idle(&rig);
        }
        rig
    }

    fn idle(rig: &Rig) {
        let mut s = rig.app.shared.state();
        s.phase = Phase::Idle;
        s.call = None;
    }

    fn mira() -> ConversationId {
        demo::direct("Mira")
    }

    fn draft(rig: &mut Rig) -> composer::Draft {
        rig.app.draft_mut().cloned().unwrap_or_default()
    }

    fn shows(texts: &[(String, Rect, Rect)], what: &str) -> bool {
        texts.iter().any(|(t, r, clip)| t == what && clip.intersects(*r))
    }

    #[test]
    fn a_conversation_is_viewed_only_in_a_window_in_front() {
        let id = mira();
        assert_eq!(viewing(Some(&id), false, false, true), Some(id.clone()));
        assert_eq!(viewing(Some(&id), true, false, true), None, "in the tray");
        assert_eq!(viewing(Some(&id), false, true, true), None, "minimized");
        assert_eq!(viewing(Some(&id), false, false, false), None, "behind another window");
        assert_eq!(viewing(None, false, false, true), None);
    }

    #[test]
    fn viewing_follows_the_screen_the_focus_and_calls() {
        let mut rig = rig(vec![demo::with_mira(), demo::group()], false);
        rig.run(SIZE, vec![]);
        assert_eq!(rig.app.chat.viewing, None, "home");
        rig.app.open_chat(false, mira());
        rig.run(SIZE, vec![]);
        assert_eq!(rig.app.chat.viewing, Some(mira()));
        rig.focused = false;
        rig.run(SIZE, vec![]);
        assert_eq!(rig.app.chat.viewing, None);
        rig.focused = true;
        rig.run(SIZE, vec![]);
        assert_eq!(rig.app.chat.viewing, Some(mira()));
        // Someone calls: their call has the window.
        rig.app.shared.state().phase =
            Phase::Incoming { peer_name: "Theo".into(), peer_id: demo::peer("Theo"), room_peers: vec![] };
        let texts = rig.run(SIZE, vec![]);
        assert_eq!(rig.app.chat.viewing, None);
        assert!(!shows(&texts, "I'll bring coffee"));
        // In the call the board shows; the chat comes back with the shortcut.
        {
            let mut s = rig.app.shared.state();
            s.phase = Phase::InCall;
            s.call = Some(CallInfo::new("Theo".into(), demo::peer("Theo"), false));
        }
        rig.run(SIZE, vec![]);
        assert_eq!(rig.app.chat.viewing, None);
        let texts = rig.key(Key::T, Modifiers::COMMAND, SIZE);
        assert_eq!(rig.app.chat.viewing, Some(demo::direct("Theo")), "opens at the other person's chat");
        assert!(shows(&texts, "Leave"), "the call's controls stay");
        rig.key(Key::T, Modifiers::COMMAND, SIZE);
        assert_eq!(rig.app.chat.viewing, None);
    }

    #[test]
    fn a_chat_open_in_a_call_stays_open_after_it() {
        let mut rig = rig(vec![demo::with_mira()], true);
        rig.key(Key::T, Modifiers::COMMAND, SIZE);
        rig.run(SIZE, vec![Event::Text("half a thought".into())]);
        idle(&rig);
        let texts = rig.run(SIZE, vec![]);
        assert_eq!(rig.app.chat.viewing, Some(mira()));
        assert!(shows(&texts, "half a thought"));
    }

    #[test]
    fn esc_goes_back_one_step_at_a_time() {
        assert_eq!(esc_step(true, true, false), EscStep::CancelReply);
        assert_eq!(esc_step(false, true, false), EscStep::BackToList);
        assert_eq!(esc_step(false, true, true), EscStep::Close, "the list is already there");
        assert_eq!(esc_step(false, false, false), EscStep::Close);

        let mut rig = rig(vec![demo::with_mira()], false);
        rig.app.open_chat(false, mira());
        rig.run(SIZE, vec![]);
        rig.app.chat.drafts.entry(mira()).or_default().reply_to = Some(demo::with_mira().messages[0].id);
        let esc = |rig: &mut Rig| rig.key(Key::Escape, Modifiers::NONE, SIZE);
        // The box has the keyboard: the reply goes first, then the focus.
        esc(&mut rig);
        assert_eq!(draft(&mut rig).reply_to, None);
        esc(&mut rig);
        assert_eq!(rig.app.chat.current, Some(mira()), "only left the text box");
        esc(&mut rig);
        assert_eq!(rig.app.chat.current, None);
        assert!(rig.app.chat.open);
        esc(&mut rig);
        assert!(!rig.app.chat.open);
    }

    #[test]
    fn enter_sends_shift_enter_breaks_the_line_and_drafts_are_kept_apart() {
        let mut rig = rig(vec![demo::with_mira(), demo::group()], false);
        rig.app.open_chat(false, mira());
        rig.run(SIZE, vec![]);
        rig.run(SIZE, vec![Event::Text("one".into())]);
        rig.key(Key::Enter, Modifiers::SHIFT, SIZE);
        rig.run(SIZE, vec![Event::Text("two".into())]);
        assert_eq!(draft(&mut rig).text, "one\ntwo");
        rig.app.open_chat(false, ConversationId::Group(demo::GROUP));
        rig.run(SIZE, vec![]);
        assert_eq!(draft(&mut rig), composer::Draft::default());
        rig.app.open_chat(false, mira());
        rig.run(SIZE, vec![]);
        assert_eq!(draft(&mut rig).text, "one\ntwo");
        rig.key(Key::Enter, Modifiers::NONE, SIZE);
        assert_eq!(draft(&mut rig), composer::Draft::default(), "sent");
        // And it's ready for the next one.
        rig.run(SIZE, vec![Event::Text("three".into())]);
        assert_eq!(draft(&mut rig).text, "three");
    }

    #[test]
    fn a_text_over_the_limit_is_kept_instead_of_sent() {
        let mut rig = rig(vec![demo::with_mira()], false);
        rig.app.open_chat(false, mira());
        rig.run(SIZE, vec![]);
        let long = "x".repeat(call_proto::chat::MAX_CHAT_TEXT_LEN + 1);
        rig.run(SIZE, vec![Event::Paste(long.clone())]);
        rig.key(Key::Enter, Modifiers::NONE, SIZE);
        assert_eq!(draft(&mut rig).text, long);
    }

    fn scroll(rig: &mut Rig, points: f32) -> Vec<(String, Rect, Rect)> {
        rig.run(SIZE, vec![Event::PointerMoved(Pos2::new(200.0, 300.0))]);
        let delta = vec2(0.0, points);
        let wheel = Event::MouseWheel {
            source: egui::MouseWheelSource::Wheel,
            unit: egui::MouseWheelUnit::Point,
            delta,
            phase: egui::TouchPhase::Move,
            modifiers: Modifiers::NONE,
        };
        rig.run(SIZE, vec![wheel]);
        rig.run(SIZE, vec![])
    }

    /// Where the message starting with `n` is drawn.
    fn place(texts: &[(String, Rect, Rect)], n: usize) -> Option<f32> {
        texts.iter().find(|(t, ..)| t.starts_with(&format!("{n} "))).map(|(_, r, _)| r.top())
    }

    #[test]
    fn a_long_chat_draws_what_shows_and_stays_put() {
        let all = demo::long(6000);
        let part = |from: usize, to: usize, older: bool| {
            let mut c = (*all).clone();
            c.messages = all.messages[from..to].to_vec();
            c.has_older = older;
            Arc::new(c)
        };
        let set = |rig: &Rig, c| {
            rig.app.shared.chat.set_state(ChatState { conversations: vec![c], error: None });
        };
        let mut rig = rig(vec![part(1000, 5990, true)], false);
        rig.app.open_chat(false, mira());
        rig.ctx.all_styles_mut(|s| s.visuals.text_cursor.blink = false);
        let texts = rig.run(SIZE, vec![]);
        assert!(place(&texts, 5989).is_some(), "starts at the newest");
        assert!(texts.len() < 80, "{} texts drawn", texts.len());
        rig.rests(SIZE, PATIENCE).unwrap();

        // At the end, new messages scroll in, however tall.
        set(&rig, part(1000, 5994, true));
        let texts = rig.run(SIZE, vec![]);
        assert!(place(&texts, 5993).is_some());
        assert!(!texts.iter().any(|(t, ..)| t.contains("new message")));

        // Scrolled up, nothing moves when one comes in or older ones load.
        let texts = scroll(&mut rig, 1500.0);
        let seen = (5900..5994).find(|n| place(&texts, *n).is_some()).expect("some message");
        let at = place(&texts, seen);
        assert!(place(&texts, 5993).is_none());
        set(&rig, part(500, 5996, true));
        let texts = rig.run(SIZE, vec![]);
        assert_eq!(place(&texts, seen), at);
        let pill = texts.iter().find(|(t, ..)| t.contains("new message")).expect("new messages button");
        let center = pill.1.center();
        let texts = rig.click(center, PointerButton::Primary, SIZE);
        assert!(place(&texts, 5995).is_some(), "went to the newest");
    }

    #[test]
    fn a_resize_keeps_the_newest_message_in_view() {
        let mut rig = rig(vec![demo::long(300)], false);
        rig.app.open_chat(false, mira());
        for size in [SIZE, kit::WINDOW_MIN, vec2(900.0, 700.0), SIZE] {
            let texts = rig.run(size, vec![]);
            assert!(place(&texts, 299).is_some(), "at {size:?}");
        }
    }

    #[test]
    fn files_being_prepared_show_under_the_messages_without_hiding_any() {
        let mut rig = rig(vec![demo::with_mira()], false);
        rig.app.open_chat(false, mira());
        // Nothing but the line may ask for frames: no blinking text cursor.
        rig.app.shared.edit_config(|c| c.reduce_motion = false);
        rig.ctx.all_styles_mut(|s| s.visuals.text_cursor.blink = false);
        let set = |rig: &mut Rig, files| {
            let mut conv = (*demo::with_mira()).clone();
            conv.preparing = files;
            let state = ChatState { conversations: vec![Arc::new(conv)], error: None };
            rig.app.shared.chat.set_state(state);
        };
        let prepare = |rig: &mut Rig, files| {
            set(rig, files);
            rig.run(kit::WINDOW_SIZE, vec![]);
            rig.run(kit::WINDOW_SIZE, vec![])
        };
        let bottom = |texts: &[(String, Rect, Rect)], what: &str| {
            texts.iter().filter(|t| t.0 == what).map(|t| t.1.bottom()).next_back().unwrap()
        };
        let before = prepare(&mut rig, 0);
        // A photo is done before anything shows.
        set(&mut rig, 1);
        let mut out = rig.pass(kit::WINDOW_SIZE, 1.0, vec![]);
        out.textures_delta.clear();
        let mut texts = Vec::new();
        out.shapes.iter().for_each(|s| collect_texts(&s.shape, s.clip_rect, &mut texts));
        assert_eq!(texts, before);
        let during = prepare(&mut rig, 2);
        assert!(rig.rests(SIZE, Duration::ZERO).is_err(), "the line doesn't move");
        let last = "See you on Saturday";
        assert!(bottom(&during, last) < bottom(&during, "Preparing 2 files…") - 10.0);
        assert!(bottom(&during, last) < bottom(&before, last), "still at the end");
        assert!(shows(&prepare(&mut rig, 1), "Preparing 1 file…"));
        assert_eq!(prepare(&mut rig, 0), before);
        rig.rests(SIZE, PATIENCE).unwrap();
    }

    #[test]
    fn a_quote_leads_to_its_original() {
        let mut rig = rig(vec![demo::with_mira()], false);
        rig.app.open_chat(false, mira());
        let texts = rig.run(kit::WINDOW_MIN, vec![]);
        let quote = texts.iter().find(|(t, ..)| t == "Mira" ).unwrap();
        let quotes: Vec<_> = texts.iter().filter(|(t, r, _)| t == "Mira" && r.top() > 90.0).collect();
        let quote = quotes.first().copied().unwrap_or(quote);
        rig.click(quote.1.center(), PointerButton::Primary, kit::WINDOW_MIN);
        let original = demo::with_mira().messages[3].id;
        assert_eq!(rig.app.chat.glow.map(|g| g.0), Some(original));
    }

    /// Until the files asked for have come.
    fn wait_for_files(rig: &mut Rig, pasted_only: bool) {
        let started = Instant::now();
        while rig.app.chat.pasting.loading || (!pasted_only && rig.app.chat.picking.loading) {
            assert!(started.elapsed() < Duration::from_secs(10), "no files");
            std::thread::sleep(Duration::from_millis(5));
            rig.run(SIZE, vec![]);
        }
    }

    #[test]
    fn files_go_to_the_chat_they_were_asked_for_in() {
        let mut rig = rig(vec![demo::with_mira(), demo::group()], false);
        let group = ConversationId::Group(demo::GROUP);
        let ctx = rig.ctx.clone();
        // The file dialog is opened at Mira's and left open.
        rig.app.open_chat(false, mira());
        let (confirm, dialog) = std::sync::mpsc::channel();
        composer::fetch(&mut rig.app.chat.picking, &ctx, &mira(), move || Ok(dialog.recv()?));
        // Meanwhile something is pasted in the group.
        rig.app.open_chat(false, group.clone());
        composer::fetch(&mut rig.app.chat.pasting, &ctx, &group, || Ok(vec!["pasted.png".into()]));
        wait_for_files(&mut rig, true);
        confirm.send(vec![PathBuf::from("private.png")]).unwrap();
        wait_for_files(&mut rig, false);
        let files = |id: &ConversationId| rig.app.chat.drafts[id].files.clone();
        assert_eq!(files(&group), [PathBuf::from("pasted.png")]);
        assert_eq!(files(&mira()), [PathBuf::from("private.png")]);
    }

    #[test]
    fn a_rename_by_someone_else_is_kept_when_the_sheet_closes() {
        let mut rig = rig(vec![demo::group()], false);
        let id = ConversationId::Group(demo::GROUP);
        rig.app.open_chat(false, id);
        rig.app.open_group_info(demo::GROUP, &demo::group());
        rig.run(SIZE, vec![]);
        let mut renamed = (*demo::group()).clone();
        renamed.title = "Cabin weekend".into();
        rig.app.shared.chat.set_state(ChatState { conversations: vec![Arc::new(renamed)], error: None });
        rig.run(SIZE, vec![]);
        assert_eq!(rig.app.chat.rename.text, "Cabin weekend", "the field follows");
        rig.key(Key::Escape, Modifiers::NONE, SIZE);
        assert_eq!(rig.app.active_sheet, ActiveSheet::None);
        assert_eq!(rig.app.chat.rename.text, "Cabin weekend");
    }

    #[test]
    fn deleting_a_chat_takes_its_draft() {
        let mut rig = rig(vec![demo::group()], false);
        let id = ConversationId::Group(demo::GROUP);
        rig.app.open_chat(false, id.clone());
        rig.app.chat.drafts.entry(id.clone()).or_default().text = "half a thought".into();
        rig.app.delete_chat(&id);
        assert!(rig.app.chat.drafts.is_empty() && rig.app.chat.current.is_none());
    }

    #[test]
    fn typing_is_noticed_and_shortcuts_are_not() {
        let mut rig = rig(vec![demo::with_mira()], false);
        rig.key(Key::T, Modifiers::COMMAND, SIZE);
        assert!(rig.app.typed_at.is_none());
        rig.app.open_chat(false, mira());
        rig.run(SIZE, vec![Event::Text("on my w".into())]);
        assert!(rig.app.typed_at.is_some(), "Enter waits before it answers a call");
    }

    #[test]
    fn creating_a_group_opens_it() {
        let mut rig = rig(vec![], false);
        rig.app.show_chats(false);
        rig.app.open_new_group();
        rig.app.chat.group_name = " Board games ".into();
        rig.app.create_group([9; 16], false);
        let texts = rig.run(SIZE, vec![]);
        assert_eq!(rig.app.active_sheet, ActiveSheet::None);
        assert_eq!(rig.app.chat.viewing, Some(ConversationId::Group([9; 16])));
        assert!(shows(&texts, "Board games"), "named before the service reports it");
    }

    #[test]
    fn the_viewer_steps_through_every_picture_and_closes_with_esc() {
        let mut rig = rig(vec![demo::group()], false);
        let id = ConversationId::Group(demo::GROUP);
        rig.app.open_chat(false, id.clone());
        rig.run(SIZE, vec![]);
        rig.app.chat.viewer.show(id, demo::group().messages[2].id, 4);
        rig.app.active_sheet = ActiveSheet::Media;
        let count = |texts: &[(String, Rect, Rect)], what: &str| texts.iter().any(|(t, ..)| t.starts_with(what));
        // Opening it takes the keyboard from the text box.
        rig.run(SIZE, vec![]);
        let texts = rig.key(Key::ArrowRight, Modifiers::NONE, SIZE);
        assert!(count(&texts, "6 of 6"), "{texts:?}");
        let texts = rig.key(Key::ArrowRight, Modifiers::NONE, SIZE);
        assert!(count(&texts, "6 of 6"), "stays at the last");
        let texts = rig.key(Key::ArrowLeft, Modifiers::NONE, SIZE);
        assert!(count(&texts, "5 of 6"));
        rig.key(Key::Escape, Modifiers::NONE, SIZE);
        assert_eq!(rig.app.active_sheet, ActiveSheet::None);
        assert!(rig.app.chat.current.is_some(), "Esc closed the viewer only");
    }

    #[test]
    fn a_call_coming_in_while_minimized_closes_the_viewer_and_frees_the_pictures() {
        use eframe::App as _;
        let mut rig = rig(vec![demo::group()], false);
        let id = ConversationId::Group(demo::GROUP);
        rig.app.open_chat(false, id.clone());
        rig.app.chat.viewer.show(id, demo::group().messages[2].id, 4);
        rig.app.active_sheet = ActiveSheet::Media;
        rig.run(SIZE, vec![]);
        assert!(rig.app.chat.viewer.is_open() && !rig.app.chat.images.is_empty());

        let (peer_name, peer_id) = ("Mira".into(), demo::peer("Mira"));
        rig.app.shared.state().phase = Phase::Incoming { peer_name, peer_id, room_peers: vec![] };
        // eframe runs only `logic` for a minimized window.
        let app = &mut rig.app;
        let mut out = rig.ctx.run_ui(Default::default(), |ui| {
            app.logic(&ui.ctx().clone(), &mut eframe::Frame::_new_kittest());
        });
        out.textures_delta.clear();
        assert!(!rig.app.chat.viewer.is_open());
        assert!(rig.app.chat.images.is_empty());
    }
}
