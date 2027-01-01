//! Writing a message: text, files and what it replies to, kept per conversation.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use call_proto::chat::{AttachmentKind, MAX_ATTACHMENTS, MAX_CHAT_TEXT_LEN, MessageId, ReplyRef};
use eframe::egui::{
    self, Color32, CornerRadius, Event, FontId, Key, KeyboardShortcut, Margin, Modifiers, Rect,
    RichText, Role, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2, WidgetInfo, pos2, vec2,
};

use super::bubble::{self, Look};
use super::{conversation, media, text};
use crate::attach::{self, IMAGE_EXTENSIONS, ImageState, VIDEO_EXTENSIONS};
use crate::call::NoticeKind;
use crate::chat::{ChatCommand, Conversation, ConversationId, MessageBody};
use crate::ui::kit::{self, Palette, Tone};
use crate::ui::widgets::{self, Icon};
use crate::ui::{App, Loader};

/// The box grows with the text up to this height, then scrolls.
const MAX_INPUT_H: f32 = 108.0;
const BUTTON_D: f32 = 38.0;
const CHIP: f32 = 56.0;
/// Padding between the box and its text.
const BOX_PAD: Vec2 = vec2(13.0, 10.5);

/// A message being written.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Draft {
    pub text: String,
    pub files: Vec<PathBuf>,
    pub reply_to: Option<MessageId>,
}

impl Draft {
    pub fn too_long(&self) -> bool {
        self.text.trim().len() > MAX_CHAT_TEXT_LEN
    }

    pub fn ready(&self) -> bool {
        (!self.text.trim().is_empty() || !self.files.is_empty()) && !self.too_long()
    }

    /// Attach what can be attached; what to tell the user about the rest.
    pub fn add_files(&mut self, paths: Vec<PathBuf>) -> Option<String> {
        /// How many files over the limit are still looked at, for problems to tell.
        const LOOK_AT: usize = 100;
        let (mut refused, mut left_out) = (Vec::new(), 0);
        for path in paths {
            // One look at each file's entry. What only reading it can tell comes out when
            // the message is sent.
            if let Some(why) = std::fs::metadata(&path).ok().and_then(|m| attach::refusal(&m)) {
                refused.push(format!("{}: {why}", file_name(&path)));
            } else if self.files.len() < MAX_ATTACHMENTS {
                self.files.push(path);
            } else {
                left_out += 1;
                if left_out == LOOK_AT {
                    break;
                }
            }
        }
        let refused = match refused.as_slice() {
            [] => None,
            [one] => Some(format!("Couldn't attach {one}.")),
            [first, ..] => Some(format!("Couldn't attach {} files. {first}.", refused.len())),
        };
        let limit = (left_out > 0)
            .then(|| format!("A message can have up to {MAX_ATTACHMENTS} files. Send the rest in another one."));
        match (refused, limit) {
            (Some(refused), Some(limit)) => Some(format!("{refused} {limit}")),
            (refused, limit) => refused.or(limit),
        }
    }
}

/// A file's name as it will be sent.
fn file_name(path: &Path) -> String {
    attach::safe_file_name(&path.file_name().unwrap_or_default().to_string_lossy())
}

fn has_extension(path: &Path, list: &[&str]) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| list.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// Notices a paste that egui has no text for. A copied picture comes as an event; for
/// files copied in Explorer there is none: the key press is swallowed and only its
/// release arrives.
#[derive(Default)]
pub struct PasteWatch {
    /// The paste key went down as an ordinary key.
    pressed: bool,
    /// This key press already pasted something.
    handled: bool,
    /// When the paste modifier was last held.
    held_at: f64,
}

impl PasteWatch {
    /// True when the clipboard should be looked at for files or a picture.
    pub fn sees_files(&mut self, events: &[Event], mods: Modifiers, now: f64) -> bool {
        /// The modifier may be let go just before the key.
        const LET_GO: f64 = 0.5;
        let mut files = false;
        for e in events {
            match e {
                Event::Paste(_) => self.handled = true,
                Event::PasteImage(_) => {
                    self.handled = true;
                    files = true;
                }
                Event::Key { key: key @ (Key::V | Key::Insert | Key::Paste), pressed, modifiers, .. } => {
                    if *pressed {
                        self.pressed = true;
                        continue;
                    }
                    let held = match key {
                        Key::V => modifiers.command || now - self.held_at < LET_GO,
                        Key::Insert => modifiers.shift,
                        _ => true,
                    };
                    files |= held && !self.pressed && !self.handled;
                    (self.pressed, self.handled) = (false, false);
                }
                _ => {}
            }
        }
        if mods.command {
            self.held_at = now;
        }
        files
    }
}

/// Get files for the conversation `to`, which stays their goal wherever the user goes
/// meanwhile.
pub(super) fn fetch(
    loader: &mut Loader<(ConversationId, Vec<PathBuf>)>,
    ctx: &egui::Context,
    to: &ConversationId,
    get: impl FnOnce() -> anyhow::Result<Vec<PathBuf>> + Send + 'static,
) {
    let to = to.clone();
    loader.start(ctx, move || get().map(|paths| (to, paths)).map_err(|e| format!("{e:#}")));
}

impl App {
    pub(super) fn draft_mut(&mut self) -> Option<&mut Draft> {
        let id = self.chat.current.as_ref()?;
        self.chat.drafts.get_mut(id)
    }

    /// The bar under the messages (a note instead in a group we left).
    pub(super) fn composer(&mut self, ui: &mut Ui, pal: &Palette, conv: &Arc<Conversation>) {
        let frame = egui::Frame::new().inner_margin(Margin { left: 12, right: 12, top: 8, bottom: 10 });
        let panel = egui::Panel::bottom("chat_composer").frame(frame).show_separator_line(false);
        let out = panel.show(ui, |ui| {
            if conv.left {
                ui.vertical_centered(|ui| {
                    ui.label(kit::weak(pal, "You're not in this group anymore. Its messages stay here."));
                });
                return;
            }
            let mut draft = self.chat.drafts.remove(&conv.id).unwrap_or_default();
            ui.spacing_mut().item_spacing.y = 6.0;
            self.reply_bar(ui, pal, conv, &mut draft);
            self.file_chips(ui, pal, &mut draft);
            if draft.too_long() {
                conversation::problem(ui, pal, "Too long to send. Split it into shorter messages.");
            }
            let submit = self.input_row(ui, pal, conv, &mut draft);
            if submit && draft.ready() {
                let Draft { text, files, reply_to } = std::mem::take(&mut draft);
                let text = text.trim().to_string();
                self.send_chat(ChatCommand::Send { to: conv.id.clone(), text, files, reply_to });
                self.chat.thread.jump_to_bottom();
                self.chat.focus_composer = true;
                ui.ctx().request_repaint();
            }
            if draft != Draft::default() {
                self.chat.drafts.insert(conv.id.clone(), draft);
            }
        });
        self.chat.composer_h = out.response.rect.height();
    }

    fn reply_bar(&mut self, ui: &mut Ui, pal: &Palette, conv: &Conversation, draft: &mut Draft) {
        let Some(id) = draft.reply_to else { return };
        // The message may have been deleted since.
        let Some(msg) = conv.messages.iter().find(|m| m.id == id) else {
            draft.reply_to = None;
            return;
        };
        let mut excerpt = match &msg.body {
            MessageBody::User { text, .. } => text::one_liner(text),
            MessageBody::System(_) => String::new(),
        };
        let files = text::attachments(msg);
        let attachment = files.first().map(|a| a.meta.kind);
        if let (Some(AttachmentKind::File), true) = (attachment, excerpt.is_empty()) {
            excerpt = super::file::shown_name(&files[0].meta);
        }
        let quote = ReplyRef { id, author: msg.author.clone(), excerpt, attachment };
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 42.0), Sense::hover());
        // Our messages are marked `mine`, whatever id they carry.
        let my_id = if msg.mine { msg.author.as_str() } else { "" };
        let look = Look { pal, conv, my_id };
        let color = if msg.mine { pal.accent_text } else { bubble::name_color(pal, &msg.author) };
        let p = ui.painter().clone();
        bubble::paint_quote(&p, pal, rect, color, 0.0);
        let (name, body, icon) = bubble::quote_lines(&p, &look, &quote, rect.width() - 56.0);
        let x = rect.left() + 12.0;
        let by = rect.bottom() - 5.0 - body.size().y;
        p.galley(pos2(x, rect.top() + 4.0), name, pal.text);
        if let Some(icon) = icon {
            let r = Rect::from_center_size(pos2(x + 6.5, by + body.size().y / 2.0), Vec2::splat(13.0));
            widgets::paint_icon(&p, r, icon, pal.weak);
        }
        p.galley(pos2(x + if icon.is_some() { 18.0 } else { 0.0 }, by), body, pal.weak);
        let close = Rect::from_center_size(pos2(rect.right() - 20.0, rect.center().y), Vec2::splat(28.0));
        let mut child = ui.new_child(egui::UiBuilder::new().id_salt("reply_close").max_rect(close));
        if kit::round(&mut child, pal, Icon::Close, Tone::Ghost, 28.0, "Don't reply to this (Esc)", 0.0).clicked() {
            draft.reply_to = None;
        }
    }

    /// Small previews of the files going with the message.
    fn file_chips(&mut self, ui: &mut Ui, pal: &Palette, draft: &mut Draft) {
        if draft.files.is_empty() {
            return;
        }
        let mut remove = None;
        ui.spacing_mut().scroll = egui::style::ScrollStyle::thin();
        // Many files scroll rather than push the messages out of a small window.
        egui::ScrollArea::vertical().id_salt("chips").max_height(2.5 * CHIP).auto_shrink([false, true]).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                for (i, path) in draft.files.iter().enumerate() {
                    // Not in a `Ui` of its own, which wouldn't wrap.
                    let id = ui.scope_id().with(("remove", i));
                    if self.file_chip(ui, pal, path, id) {
                        remove = Some(i);
                    }
                }
            });
        });
        if let Some(i) = remove {
            draft.files.remove(i);
            self.chat.focus_composer = true;
        }
    }

    /// One file; true when it was taken off.
    fn file_chip(&mut self, ui: &mut Ui, pal: &Palette, path: &Path, remove_id: egui::Id) -> bool {
        let name = file_name(path);
        let key = format!("draft:{}", path.display());
        let image = has_extension(path, IMAGE_EXTENSIONS);
        let picture = image.then(|| self.chat.images.file(ui.ctx(), &key, path, 160));
        // By its name, as far as that goes: what it is gets decided when it's sent.
        let plain = match picture {
            Some(ImageState::Failed) => true,
            Some(_) => false,
            None => !has_extension(path, VIDEO_EXTENSIONS),
        };
        let size = if plain { vec2(super::file::chip_width(ui.painter(), &name).min(ui.max_rect().width()), CHIP) } else { Vec2::splat(CHIP) };
        let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
        let radius = CornerRadius::same(12);
        let p = ui.painter().clone();
        p.rect_filled(rect, radius, pal.raised);
        match picture {
            _ if plain => {
                let size_id = egui::Id::unique(&key);
                let bytes = ui.data_mut(|d| {
                    *d.get_temp_mut_or_insert_with(size_id, || std::fs::metadata(path).map_or(0, |m| m.len()))
                });
                super::file::chip(ui, pal, rect, &name, bytes);
            }
            Some(ImageState::Ready { texture, size }) => {
                media::paint_picture(&p, rect, radius, texture, media::cover_uv(size, rect.size()));
            }
            _ => {
                let icon = if image { Icon::Photo } else { Icon::Film };
                let at = Rect::from_center_size(rect.center() - vec2(9.0, 6.0), Vec2::splat(20.0));
                widgets::paint_icon(&p, at, icon, pal.weak);
                let g = super::file::name_line(&p, &name, 10.0, pal.weak, CHIP - 10.0);
                p.galley(pos2(rect.center().x - g.size().x / 2.0, rect.bottom() - 17.0), g, pal.weak);
            }
        }
        p.rect_stroke(rect, radius, Stroke::new(1.0, pal.border), StrokeKind::Inside);
        resp.on_hover_text(&name);
        let d = 20.0;
        let c = pos2(rect.right() - d / 2.0 - 3.0, rect.top() + d / 2.0 + 3.0);
        let x = ui.interact(Rect::from_center_size(c, Vec2::splat(d)), remove_id, Sense::click());
        x.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Remove {name}")));
        kit::cursor_hand(ui, &x);
        let hov = kit::hover_t(ui, x.id, x.hovered());
        p.circle_filled(c, d / 2.0, Color32::from_black_alpha((160.0 + 60.0 * hov) as u8));
        widgets::paint_icon(&p, Rect::from_center_size(c, Vec2::splat(10.0)), Icon::Close, Color32::WHITE);
        if x.has_focus() {
            p.circle_stroke(c, d / 2.0 + 1.5, Stroke::new(2.0, pal.focus));
        }
        x.on_hover_text("Remove").clicked()
    }

    /// Attach, the text box and Send. True when the message should go.
    fn input_row(&mut self, ui: &mut Ui, pal: &Palette, conv: &Conversation, draft: &mut Draft) -> bool {
        let ctx = ui.ctx().clone();
        let id = egui::Id::unique("chat_input").with(&conv.id);
        let free = !self.active_sheet.is_open() && !egui::Popup::is_any_open(&ctx);
        let focused = ctx.memory(|m| m.focused());
        if free {
            // Start typing anywhere in the chat and it lands in the box.
            let typed = focused.is_none() && ctx.input(|i| i.events.iter().any(|e| matches!(e, Event::Text(_))));
            if std::mem::take(&mut self.chat.focus_composer) || typed {
                ctx.memory_mut(|m| m.request_focus(id));
            }
            let (events, mods, now) = ctx.input(|i| (i.events.clone(), i.modifiers, i.time));
            if self.chat.paste.sees_files(&events, mods, now) && focused.is_none_or(|f| f == id) {
                self.paste_files(&ctx, &conv.id);
            }
        }
        let has_focus = ctx.memory(|m| m.has_focus(id));
        // Enter that ends a composed character (IME) isn't ours.
        let enter = has_focus
            && ctx.input_mut(|i| {
                let composing = i.events.iter().any(|e| matches!(e, Event::Ime(_)));
                !i.modifiers.shift && !composing && i.consume_key(Modifiers::NONE, Key::Enter)
            });

        // The row is placed by hand: the box grows with the text, the buttons stay at its foot.
        let full_w = ui.available_width();
        let box_w = full_w - 2.0 * (BUTTON_D + 8.0);
        let font = FontId::proportional(14.0);
        let text_w = box_w - 2.0 * BOX_PAD.x;
        let text_h = ui.painter().layout(draft.text.clone(), font, pal.text, text_w).size().y;
        let box_h = (text_h.min(MAX_INPUT_H) + 2.0 * BOX_PAD.y).max(BUTTON_D);
        let (row, _) = ui.allocate_exact_size(vec2(full_w, box_h), Sense::hover());
        let corner = Vec2::splat(BUTTON_D);
        let child = |ui: &mut Ui, rect: Rect, salt: &str| ui.new_child(UiBuilder::new().id_salt(salt).max_rect(rect));

        let mut left = child(ui, Rect::from_min_size(row.left_bottom() - vec2(0.0, BUTTON_D), corner), "attach");
        self.attach_button(&mut left, pal, conv, draft);
        let input = Rect::from_min_size(row.min + vec2(BUTTON_D + 8.0, 0.0), vec2(box_w, box_h));
        self.text_box(&mut child(ui, input, "input"), pal, conv, draft, id, has_focus);

        let tip = if draft.too_long() { "Too long to send" } else { "Write something first" };
        let mut right = child(ui, Rect::from_min_size(row.max - corner, corner), "send");
        let send = right
            .add_enabled_ui(draft.ready(), |ui| {
                kit::round(ui, pal, Icon::Send, Tone::Accent, BUTTON_D, "Send (Enter)", 0.0)
            })
            .inner
            .on_disabled_hover_text(tip);
        enter || send.clicked()
    }

    fn attach_button(&mut self, ui: &mut Ui, pal: &Palette, conv: &Conversation, draft: &Draft) {
        let full = draft.files.len() >= MAX_ATTACHMENTS;
        let why = if full {
            format!("Up to {MAX_ATTACHMENTS} files in a message")
        } else {
            "Choose files in the window that opened".into()
        };
        let attach = ui
            .add_enabled_ui(!self.chat.picking.loading && !full, |ui| {
                kit::round(ui, pal, Icon::Attach, Tone::Plain, BUTTON_D, "Attach files", 0.0)
            })
            .inner
            .on_disabled_hover_text(why);
        if attach.clicked() {
            fetch(&mut self.chat.picking, ui.ctx(), &conv.id, attach::pick_files);
        }
    }

    /// The text box filling `ui`.
    fn text_box(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        conv: &Conversation,
        draft: &mut Draft,
        id: egui::Id,
        has_focus: bool,
    ) {
        let hint = match conv.id {
            ConversationId::Direct(_) => format!("Message {}", self.conversation_title(&conv.id, Some(conv))),
            ConversationId::Group(_) => "Message the group".into(),
        };
        let rect = ui.max_rect();
        let border = if has_focus { kit::mix(pal.border, pal.accent, 0.7) } else { pal.border };
        ui.painter().rect(rect, CornerRadius::same(18), pal.input, Stroke::new(1.0, border), StrokeKind::Inside);
        // Anywhere in the box starts writing, not just on the line of text.
        if ui.interact(rect, id.with("box"), Sense::click()).clicked() {
            ui.memory_mut(|m| m.request_focus(id));
        }
        let mut ui = ui.new_child(UiBuilder::new().max_rect(rect.shrink2(BOX_PAD)));
        ui.spacing_mut().scroll = egui::style::ScrollStyle::thin();
        let w = ui.available_width();
        if draft.text.is_empty() {
            // One line, however long the name.
            let g = ui.painter().layout_job(kit::one_line(&hint, FontId::proportional(14.0), pal.weak, w));
            ui.painter().galley(ui.max_rect().min, g, pal.weak);
        }
        egui::ScrollArea::vertical()
            .id_salt(("chat_input_scroll", &conv.id))
            .max_height(MAX_INPUT_H)
            .auto_shrink([false, true])
            .show(&mut ui, |ui| {
                let te = ui.add(
                    egui::TextEdit::multiline(&mut draft.text)
                        .id(id)
                        .frame(egui::Frame::NONE)
                        .margin(Margin::ZERO)
                        .font(FontId::proportional(14.0))
                        .desired_rows(1)
                        .desired_width(w)
                        .char_limit(4 * MAX_CHAT_TEXT_LEN)
                        .return_key(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter)),
                );
                te.widget_info(|| WidgetInfo::text_edit(true, &draft.text, &draft.text, &hint));
                // egui already took the focus away: Esc first drops the reply, then leaves the box.
                if te.lost_focus()
                    && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
                    && draft.reply_to.take().is_some()
                {
                    te.request_focus();
                }
            });
    }

    fn paste_files(&mut self, ctx: &egui::Context, id: &ConversationId) {
        let dir = self.shared.chat.paste_dir();
        fetch(&mut self.chat.pasting, ctx, id, move || attach::paste_files(&dir));
    }

    /// Files picked or pasted go to the conversation they were meant for.
    pub(super) fn poll_files(&mut self) {
        self.chat.picking.poll();
        self.chat.pasting.poll();
        for result in [self.chat.picking.value.take(), self.chat.pasting.value.take()].into_iter().flatten() {
            match result {
                Ok((_, paths)) if paths.is_empty() => {}
                Ok((id, paths)) => self.attach_files(id, paths),
                Err(e) => self.shared.notify(NoticeKind::Error, e),
            }
        }
    }

    pub(super) fn attach_files(&mut self, id: ConversationId, paths: Vec<PathBuf>) {
        self.chat.focus_composer |= self.chat.current.as_ref() == Some(&id);
        let problem = self.chat.drafts.entry(id).or_default().add_files(paths);
        if let Some(line) = problem {
            self.shared.notify(NoticeKind::Info, line);
        }
    }

    /// Files dragged over the window: an invitation, then attach them.
    pub(super) fn drop_files(&mut self, ui: &Ui, pal: &Palette, conv: &Conversation, area: Rect) {
        if conv.left || self.active_sheet.is_open() {
            return;
        }
        let (hovering, dropped): (bool, Vec<PathBuf>) = ui.input(|i| {
            let files = i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect();
            (!i.raw.hovered_files.is_empty(), files)
        });
        if hovering {
            conversation::drop_overlay(ui, pal, area, "Drop to attach");
        }
        let dropped: Vec<_> = dropped.into_iter().filter(|p| !p.as_os_str().is_empty()).collect();
        if !dropped.is_empty() {
            self.attach_files(conv.id.clone(), dropped);
            ui.ctx().request_repaint();
        }
    }
}

/// The dim line shown while there's nothing to pick from.
pub(super) fn note(ui: &mut Ui, pal: &Palette, line: &str) {
    ui.add(egui::Label::new(RichText::new(line).size(13.0).color(pal.weak)).wrap());
}

#[cfg(test)]
mod tests {
    use super::*;
    use call_proto::chat::MAX_ATTACHMENT_BYTES;

    #[test]
    fn a_draft_is_ready_with_text_or_files_within_the_limit() {
        let mut d = Draft::default();
        assert!(!d.ready());
        d.text = "  \n ".into();
        assert!(!d.ready(), "only blanks");
        d.files.push("a.png".into());
        assert!(d.ready(), "a photo needs no text");
        d = Draft { text: "x".repeat(MAX_CHAT_TEXT_LEN), ..Default::default() };
        assert!(d.ready());
        d.text.push('x');
        assert!(d.too_long() && !d.ready());
        // The limit is in bytes.
        d.text = "é".repeat(MAX_CHAT_TEXT_LEN / 2 + 1);
        assert!(!d.ready());
    }

    #[test]
    fn any_file_is_attached_but_only_so_many() {
        let mut d = Draft::default();
        let paths = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(d.add_files(paths(&["a.PNG", "b.mp4", "c.exe", "d"])), None);
        assert_eq!(d.files, paths(&["a.PNG", "b.mp4", "c.exe", "d"]));
        // What can't be sent is said at once, and doesn't keep the others out.
        let dir = std::env::temp_dir().join(format!("call-app-draft-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Trip")).unwrap();
        let file = |name: &str, len: u64| {
            let path = dir.join(name);
            std::fs::File::create(&path).unwrap().set_len(len).unwrap();
            path
        };
        let (empty, big, good) = (file("empty.txt", 0), file("film.iso", MAX_ATTACHMENT_BYTES + 1), file("good.txt", 1));
        let problem = d.add_files(vec![dir.join("Trip")]).unwrap();
        assert_eq!(problem, "Couldn't attach Trip: it's a folder. Send its files, or a ZIP of it.");
        assert_eq!(d.add_files(vec![empty.clone()]).unwrap(), "Couldn't attach empty.txt: it's empty.");
        let problem = d.add_files(vec![big, empty, good.clone()]).unwrap();
        assert!(problem.starts_with("Couldn't attach 2 files. film.iso: it's too large (201 MB)"), "{problem}");
        assert_eq!(d.files[4..], [good]);
        let mut many: Vec<_> = (0..MAX_ATTACHMENTS).map(|i| PathBuf::from(format!("{i}.png"))).collect();
        let limit = "A message can have up to 10 files. Send the rest in another one.";
        assert_eq!(d.add_files(many.clone()).unwrap(), limit);
        assert_eq!(d.files.len(), MAX_ATTACHMENTS);
        // Too many, and one that can't go wherever it is among them.
        for at in [0, many.len()] {
            many.insert(at, dir.join("Trip"));
            d.files.clear();
            many.push("one more.png".into());
            let problem = d.add_files(many.clone()).unwrap();
            assert!(problem.starts_with("Couldn't attach Trip: it's a folder.") && problem.ends_with(limit), "{problem}");
            many.retain(|p| !p.ends_with("Trip"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_is_called_what_it_will_be_sent_as() {
        // Longer than a line of a preview, still fine for Windows.
        let long = format!("x/{}.exe", "a".repeat(200));
        let name = file_name(Path::new(&long));
        assert!(name.len() > 100 && name.ends_with("aaa.exe"), "{name}");
        assert_eq!(name, attach::safe_file_name(&long));
        assert_eq!(file_name(Path::new("x/photo.jpg   \u{202E}.exe")), "photo.jpg.exe");
        assert_eq!(file_name(Path::new("x/.gitignore")), ".gitignore");
    }

    #[test]
    fn a_paste_without_text_is_noticed() {
        let key = |key, pressed, modifiers| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
        let none = Modifiers::NONE;
        let ctrl = Modifiers::COMMAND;
        let run = |steps: &[(Vec<Event>, Modifiers)]| {
            let mut w = PasteWatch { held_at: -10.0, ..Default::default() };
            steps.iter().enumerate().filter(|(i, (e, m))| w.sees_files(e, *m, *i as f64 * 0.1)).count()
        };
        // Files from Explorer: no press, no text, only the release.
        assert_eq!(run(&[(vec![], ctrl), (vec![key(Key::V, false, ctrl)], ctrl)]), 1);
        // Ctrl let go first.
        assert_eq!(run(&[(vec![], ctrl), (vec![], none), (vec![key(Key::V, false, none)], none)]), 1);
        // A picture; its key's release doesn't count twice.
        let picture = Event::PasteImage(Arc::new(egui::ColorImage::filled([1, 1], Color32::RED)));
        assert_eq!(run(&[(vec![picture], ctrl), (vec![key(Key::V, false, ctrl)], ctrl)]), 1);
        // Text, and a typed "v".
        assert_eq!(run(&[(vec![Event::Paste("hi".into())], ctrl), (vec![key(Key::V, false, ctrl)], ctrl)]), 0);
        assert_eq!(run(&[(vec![key(Key::V, true, none)], none), (vec![key(Key::V, false, none)], none)]), 0);
    }
}
