//! Sheets to start a chat, create a group and manage one.

use call_proto::chat::{GroupId, MAX_GROUP_MEMBERS, MAX_GROUP_NAME_LEN};
use eframe::egui::{
    self, Align, Key, Layout, Modifiers, Sense, Ui, Vec2, WidgetInfo, vec2,
};

use super::conversation::{person_row, problem};
use super::{composer, paint_conversation_avatar, text};
use crate::call::UiState;
use crate::call::logic::short_id;
use crate::chat::{ChatCommand, Conversation, ConversationId, new_group_id};
use crate::ui::home::{Target, check_target, matching_contacts};
use crate::ui::kit::{self, Palette, Tone};
use crate::ui::widgets::{self, Icon};
use crate::ui::{ActiveSheet, App};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub id: String,
    pub name: String,
}

/// Choosing people: from the contacts, or by an ID or invite code.
#[derive(Default)]
pub struct PeoplePicker {
    query: String,
    pub picked: Vec<Person>,
    /// The search box had the keyboard once since the sheet opened.
    focused: bool,
}

impl PeoplePicker {
    fn toggle(&mut self, person: Person) {
        match self.picked.iter().position(|p| p.id == person.id) {
            Some(i) => {
                self.picked.remove(i);
            }
            None => self.picked.push(person),
        }
    }

    fn ids(&self) -> Vec<String> {
        self.picked.iter().map(|p| p.id.clone()).collect()
    }
}

/// How many more people fit in a group with `others` besides us.
fn room(others: usize) -> usize {
    (MAX_GROUP_MEMBERS - 1).saturating_sub(others)
}

/// A group name as it will be stored: one line, within the limit.
fn group_name(input: &str) -> String {
    let mut name = text::one_liner(input);
    text::truncate_bytes(&mut name, MAX_GROUP_NAME_LEN);
    name.trim_end().to_string()
}

/// The name field of a group that exists. Others can rename the group while it's open:
/// the field follows, unless something was typed in it.
#[derive(Default)]
pub struct Rename {
    pub text: String,
    /// What was last put in the field, or sent from it.
    from: String,
    /// The group's name when last looked at.
    title: String,
}

impl Rename {
    pub fn new(title: String) -> Self {
        Self { text: title.clone(), from: title.clone(), title }
    }

    fn follow(&mut self, title: String) {
        if title != self.title {
            if self.text == self.from {
                self.text = title.clone();
            }
            self.from = title.clone();
            self.title = title;
        }
    }

    /// Back to the group's name.
    fn reset(&mut self) {
        *self = Self::new(std::mem::take(&mut self.title));
    }

    /// The name the user gave, once; `None` when it's still the group's.
    fn take(&mut self) -> Option<String> {
        if self.text == self.from {
            return None;
        }
        let name = group_name(&self.text);
        if name.is_empty() || name == self.title {
            self.reset();
            return None;
        }
        self.text = name.clone();
        self.from = name.clone();
        Some(name)
    }
}

/// A row of a sheet's buttons, from the right. As tall as they are: a sheet has no
/// height to fill.
fn actions(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let size = vec2(ui.available_width(), 34.0);
    ui.allocate_ui_with_layout(size, Layout::right_to_left(Align::Center), add);
}

impl App {
    /// The search box and the people to choose from. `taken` are already in the group.
    /// Returns who was clicked (or confirmed with Enter).
    fn people_picker(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, taken: &[String], full: bool) -> Option<Person> {
        let contacts = self.shared.config().contacts.clone();
        let pick = &mut self.chat.people;
        let w = ui.available_width();
        let field = kit::search_field(
            ui,
            pal,
            &mut pick.query,
            "Search, or paste an ID or invite code",
            w,
            "Search people, or paste an ID or invite code",
            false,
        );
        if !std::mem::replace(&mut pick.focused, true) {
            field.response.request_focus();
        }
        let mut shown: Vec<Person> = matching_contacts(&contacts, &pick.query)
            .into_iter()
            .map(|c| Person { id: c.id.clone(), name: c.name.clone() })
            .collect();
        let mut trouble = None;
        // An ID or invite code of someone who isn't a contact (or is).
        if shown.is_empty() {
            match check_target(&pick.query, state) {
                Target::Own => trouble = Some("That's your own code."),
                Target::Valid(target) => match call_net::target_id(&target) {
                    Ok(id) => {
                        let name = contacts.iter().find(|c| c.id == id).map_or_else(|| short_id(&id), |c| c.name.clone());
                        shown.push(Person { id, name });
                    }
                    Err(_) => trouble = Some("That doesn't look like an ID or invite code."),
                },
                Target::Invalid(_) if !contacts.is_empty() => trouble = Some("Nobody matches that."),
                Target::Invalid(_) => trouble = Some("That doesn't look like an ID or invite code."),
                Target::Empty => {
                    composer::note(
                        ui,
                        pal,
                        "You have no saved contacts yet. Paste a friend's ID or invite code above, or save people during a call.",
                    );
                }
            }
        }
        if let Some(line) = trouble {
            composer::note(ui, pal, line);
        }
        let free = |p: &Person| !taken.contains(&p.id);
        let mut chosen = shown
            .first()
            .filter(|p| field.submitted && shown.len() == 1 && free(p) && !pick.query.trim().is_empty())
            .cloned();
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for person in &shown {
                let picked = pick.picked.iter().any(|p| p.id == person.id);
                let can = free(person) && (picked || !full);
                let sub = if free(person) { short_id(&person.id) } else { "Already in the group".into() };
                let sense = if can { Sense::click() } else { Sense::hover() };
                let (r, ()) = ui
                    .add_enabled_ui(can, |ui| {
                        person_row(ui, pal, (&person.id, &person.name), &sub, false, sense, |ui| {
                            if picked {
                                let (r, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
                                ui.painter().circle_filled(r.center(), 11.0, pal.accent);
                                widgets::paint_icon(ui.painter(), r.shrink(5.0), Icon::Check, pal.on_accent);
                            }
                        })
                    })
                    .inner;
                r.widget_info(|| WidgetInfo::selected(egui::Role::CheckBox, can, picked, &person.name));
                if r.clicked() {
                    chosen = Some(person.clone());
                }
            }
        });
        if chosen.is_some() && field.submitted {
            pick.query.clear();
            field.response.request_focus();
        }
        chosen
    }

    /// The people chosen so far; a click takes one off.
    fn picked_chips(&mut self, ui: &mut Ui, pal: &Palette) {
        if self.chat.people.picked.is_empty() {
            return;
        }
        let mut off = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            for p in &self.chat.people.picked {
                // Long names are cut so a chip never outgrows the sheet.
                let mut name: String = p.name.chars().take(22).collect();
                if name.len() < p.name.len() {
                    name.push('…');
                }
                let r = kit::button(ui, pal, Tone::Plain, Some(Icon::Close), &name, vec2(0.0, 28.0));
                if r.on_hover_text(format!("Remove {}", p.name)).clicked() {
                    off = Some(p.clone());
                }
            }
        });
        if let Some(p) = off {
            self.chat.people.toggle(p);
        }
    }

    fn close_sheet(&mut self) {
        self.active_sheet = ActiveSheet::None;
    }

    pub(super) fn new_chat_sheet(&mut self, ctx: &egui::Context, state: &UiState) {
        let pal = kit::palette(ctx);
        let resp = kit::Sheet::new("new_chat", "New chat").max_width(400.0).with_footer().show_sections(ctx, pal, |s| {
            s.body(|ui| {
                if let Some(p) = self.people_picker(ui, pal, state, &[], false) {
                    self.close_sheet();
                    self.open_chat(state.phase.is_in_call(), ConversationId::Direct(p.id));
                }
            });
            s.footer(|ui| {
                let w = ui.available_width();
                if kit::button(ui, pal, Tone::Plain, Some(Icon::Users), "New group", vec2(w, 34.0)).clicked() {
                    self.open_new_group();
                }
            });
        });
        if resp.should_close() && self.active_sheet == ActiveSheet::NewChat {
            self.close_sheet();
        }
    }

    pub(super) fn new_group_sheet(&mut self, ctx: &egui::Context, state: &UiState) {
        let pal = kit::palette(ctx);
        let mut create = false;
        let count = format!("{} / {MAX_GROUP_MEMBERS}", self.chat.people.picked.len() + 1);
        let resp = kit::Sheet::new("new_group", "New group")
            .subtitle(&count)
            .max_width(400.0)
            .with_footer()
            .show_sections(ctx, pal, |s| {
                s.body(|ui| {
                    let w = ui.available_width();
                    let limit = Some(MAX_GROUP_NAME_LEN);
                    kit::field_limited(ui, pal, &mut self.chat.group_name, "Group name", w, false, "Group name", limit);
                    ui.add_space(2.0);
                    kit::section(ui, pal, "People");
                    self.picked_chips(ui, pal);
                    let full = room(self.chat.people.picked.len()) == 0;
                    if full {
                        problem(ui, pal, &format!("A group can have up to {MAX_GROUP_MEMBERS} people."));
                    }
                    if let Some(p) = self.people_picker(ui, pal, state, &[], full) {
                        self.chat.people.toggle(p);
                    }
                });
                s.footer(|ui| {
                    actions(ui, |ui| {
                        let why = if group_name(&self.chat.group_name).is_empty() {
                            Some("Give the group a name first")
                        } else if self.chat.people.picked.is_empty() {
                            Some("Choose at least one person")
                        } else {
                            None
                        };
                        create = ui
                            .add_enabled_ui(why.is_none(), |ui| {
                                kit::button(ui, pal, Tone::Accent, None, "Create", vec2(96.0, 34.0))
                            })
                            .inner
                            .on_disabled_hover_text(why.unwrap_or_default())
                            .clicked();
                        if kit::button(ui, pal, Tone::Ghost, None, "Cancel", vec2(0.0, 34.0)).clicked() {
                            self.close_sheet();
                        }
                    });
                });
            });
        if create {
            self.create_group(new_group_id(), state.phase.is_in_call());
        } else if resp.should_close() && self.active_sheet == ActiveSheet::NewGroup {
            self.close_sheet();
        }
    }

    /// Create the group from the sheet and show it.
    pub(super) fn create_group(&mut self, id: GroupId, in_call: bool) {
        let name = group_name(&self.chat.group_name);
        let members = self.chat.people.ids();
        self.send_chat(ChatCommand::CreateGroup { id, name, members });
        self.close_sheet();
        self.chat.select(ConversationId::Group(id));
        self.show_chats(in_call);
    }

    pub(super) fn group_sheet(&mut self, ctx: &egui::Context, state: &UiState, id: GroupId) {
        let pal = kit::palette(ctx);
        let chat = self.shared.chat.snapshot();
        let Some(conv) = chat.conversation(&ConversationId::Group(id)).cloned() else {
            self.close_sheet();
            return;
        };
        self.chat.rename.follow(text::one_liner(&conv.title));
        let adding = self.chat.adding && !conv.left;
        let count = format!("{} / {MAX_GROUP_MEMBERS}", conv.members.len() + 1);
        let title = if adding { "Add people" } else { "Group info" };
        let resp = kit::Sheet::new("group_info", title)
            .subtitle(&count)
            .max_width(400.0)
            .with_footer()
            .show_sections(ctx, pal, |s| {
                if adding {
                    s.body(|ui| self.add_members_body(ui, pal, state, &conv));
                    s.footer(|ui| self.add_members_footer(ui, pal, id));
                } else {
                    s.body(|ui| self.group_body(ui, pal, state, &conv, id));
                    s.footer(|ui| self.group_footer(ui, pal, &conv, id));
                }
            });
        if resp.should_close() && self.active_sheet == ActiveSheet::GroupInfo(id) {
            if adding {
                self.chat.adding = false;
            } else {
                self.save_group_name(id, &conv);
                self.close_sheet();
            }
        }
    }

    fn save_group_name(&mut self, id: GroupId, conv: &Conversation) {
        if conv.left {
            self.chat.rename.reset();
        } else if let Some(name) = self.chat.rename.take() {
            self.send_chat(ChatCommand::RenameGroup { id, name });
        }
    }

    fn group_body(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, conv: &Conversation, id: GroupId) {
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
            paint_conversation_avatar(ui.painter(), pal, r.center(), 40.0, &conv.id, &conv.title);
            let w = ui.available_width();
            ui.add_enabled_ui(!conv.left, |ui| {
                let limit = Some(MAX_GROUP_NAME_LEN);
                let text = &mut self.chat.rename.text;
                let te = kit::field_limited(ui, pal, text, "Group name", w, false, "Group name", limit);
                if te.lost_focus() {
                    // Esc goes back to the saved name without closing the sheet.
                    if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                        self.chat.rename.reset();
                    } else {
                        self.save_group_name(id, conv);
                    }
                }
            });
        });
        if conv.left {
            composer::note(ui, pal, "You're not in this group anymore.");
        }
        ui.add_space(2.0);
        kit::section(ui, pal, "People");
        let me = self.shared.config().display_name.clone();
        let my_id = state.my_id.clone().unwrap_or_default();
        let in_call = state.phase.is_in_call();
        let mut open = None;
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            if !conv.left {
                person_row(ui, pal, (&my_id, &me), "You", false, Sense::hover(), |_| {});
            }
            for m in &conv.members {
                let sub = if m.online { "Online" } else { "Offline" };
                let name = text::one_liner(&m.name);
                person_row(ui, pal, (&m.id, &name), sub, m.online, Sense::hover(), |ui| {
                    if kit::round(ui, pal, Icon::Chat, Tone::Ghost, 32.0, &format!("Message {name}"), 0.0).clicked() {
                        open = Some(m.id.clone());
                    }
                });
            }
        });
        if let Some(peer) = open {
            self.close_sheet();
            self.open_chat(in_call, ConversationId::Direct(peer));
        }
    }

    fn group_footer(&mut self, ui: &mut Ui, pal: &Palette, conv: &Conversation, id: GroupId) {
        if conv.left {
            let del = kit::button(ui, pal, Tone::Plain, Some(Icon::Trash), "Delete chat", vec2(ui.available_width(), 34.0));
            if del.on_hover_text("Its messages and files go from this device only.").clicked() {
                self.delete_chat(&conv.id);
                self.close_sheet();
            }
            return;
        }
        if self.chat.confirm_leave {
            composer::note(ui, pal, "Leave this group? You won't get new messages, and someone has to add you back.");
            ui.add_space(4.0);
            actions(ui, |ui| {
                if kit::button(ui, pal, Tone::Stop, None, "Leave group", vec2(0.0, 34.0)).clicked() {
                    self.send_chat(ChatCommand::LeaveGroup(id));
                    self.close_sheet();
                }
                if kit::button(ui, pal, Tone::Ghost, None, "Stay", vec2(0.0, 34.0)).clicked() {
                    self.chat.confirm_leave = false;
                }
            });
            return;
        }
        ui.horizontal(|ui| {
            let full = room(conv.members.len()) == 0;
            let add = ui
                .add_enabled_ui(!full, |ui| {
                    kit::button(ui, pal, Tone::Accent, Some(Icon::UserPlus), "Add people", vec2(0.0, 34.0))
                })
                .inner
                .on_disabled_hover_text(format!("A group can have up to {MAX_GROUP_MEMBERS} people."));
            if add.clicked() {
                self.chat.people = Default::default();
                self.chat.adding = true;
            }
            actions(ui, |ui| {
                if kit::button(ui, pal, Tone::Ghost, None, "Leave group", vec2(0.0, 34.0)).clicked() {
                    self.chat.confirm_leave = true;
                }
            });
        });
    }

    fn add_members_body(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, conv: &Conversation) {
        self.picked_chips(ui, pal);
        let taken: Vec<String> = conv.members.iter().map(|m| m.id.clone()).collect();
        let full = room(taken.len() + self.chat.people.picked.len()) == 0;
        if full {
            problem(ui, pal, &format!("A group can have up to {MAX_GROUP_MEMBERS} people."));
        }
        if let Some(p) = self.people_picker(ui, pal, state, &taken, full) {
            self.chat.people.toggle(p);
        }
    }

    fn add_members_footer(&mut self, ui: &mut Ui, pal: &Palette, id: GroupId) {
        actions(ui, |ui| {
            let n = self.chat.people.picked.len();
            let label = if n > 1 { format!("Add {n} people") } else { "Add".into() };
            let add = ui
                .add_enabled_ui(n > 0, |ui| kit::button(ui, pal, Tone::Accent, None, &label, vec2(88.0, 34.0)))
                .inner
                .on_disabled_hover_text("Choose at least one person");
            if add.clicked() {
                let members = self.chat.people.ids();
                self.send_chat(ChatCommand::AddMembers { id, members });
                self.chat.adding = false;
            }
            if kit::button(ui, pal, Tone::Ghost, None, "Back", vec2(0.0, 34.0)).clicked() {
                self.chat.adding = false;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_names_are_one_line_within_the_limit() {
        assert_eq!(group_name("  Friday\n games "), "Friday games");
        assert_eq!(group_name(" \n "), "");
        let long = group_name(&"é".repeat(MAX_GROUP_NAME_LEN));
        assert!(long.len() <= MAX_GROUP_NAME_LEN && long.chars().all(|c| c == 'é'));
    }

    #[test]
    fn renaming_sends_only_what_the_user_typed() {
        let title = |s: &str| s.to_string();
        // Someone else renames the group while the sheet is open.
        let mut r = Rename::new(title("Lake"));
        r.follow(title("Lake 2027"));
        assert_eq!((r.take(), r.text.as_str()), (None, "Lake 2027"));
        // Typed over it: theirs doesn't touch the field, ours is sent, once.
        r.text = " Our  lake ".into();
        r.follow(title("Cabin"));
        assert_eq!(r.take().as_deref(), Some("Our lake"));
        r.follow(title("Cabin"));
        assert_eq!((r.take(), r.text.as_str()), (None, "Our lake"), "on its way");
        r.follow(title("Our lake"));
        assert_eq!((r.take(), r.text.as_str()), (None, "Our lake"));
        // Nothing, or the same name spelled with blanks, changes nothing.
        for same in ["  ", " Our lake "] {
            r.text = same.into();
            assert_eq!(r.take(), None);
            assert_eq!(r.text, "Our lake");
        }
        // A name longer than we'd allow isn't "fixed" by looking at it.
        let long = "x".repeat(MAX_GROUP_NAME_LEN + 9);
        r.follow(long.clone());
        assert_eq!((r.take(), r.text), (None, long));
    }

    #[test]
    fn a_group_has_room_for_the_limit_with_us_in_it() {
        assert_eq!(room(0), MAX_GROUP_MEMBERS - 1);
        assert_eq!(room(MAX_GROUP_MEMBERS - 1), 0);
        assert_eq!(room(MAX_GROUP_MEMBERS + 5), 0);
    }

    #[test]
    fn picking_someone_twice_takes_them_off() {
        let mut p = PeoplePicker::default();
        let bob = Person { id: "bob".into(), name: "Bob".into() };
        p.toggle(bob.clone());
        p.toggle(Person { id: "eve".into(), name: "Eve".into() });
        p.toggle(bob);
        assert_eq!(p.ids(), ["eve"]);
    }
}
