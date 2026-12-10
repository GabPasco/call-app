//! Home screen (name, join, invite, contacts) and the settings tab.

use eframe::egui::{self, Align, CornerRadius, Layout, RichText, Shape, Vec2};

use super::widgets::{Icon, Kind};
use super::{App, keys, shortcut_text, theme, widgets};
use crate::call::logic::{normalize_target, short_id};
use crate::call::{CallInfo, Command, Phase, UiState};
use crate::config::{
    Contact, SHARE_BITRATE_CHOICES, SHARE_FPS_CHOICES, ShareCodec, ShareResolution,
    share_bitrate_hint, share_bitrate_label,
};

const CONTENT_MAX_WIDTH: f32 = 960.0;
/// Below this width the home screen uses a single column.
const TWO_COLUMN_MIN: f32 = 760.0;
/// Show a filter box once the list gets long.
const CONTACT_FILTER_MIN: usize = 6;

/// Center a column of at most `max` width.
fn centered_column(ui: &mut egui::Ui, max: f32, add: impl FnOnce(&mut egui::Ui)) {
    let avail = ui.available_width();
    let width = avail.min(max);
    let pad = ((avail - width) / 2.0).max(0.0);
    ui.horizontal_top(|ui| {
        ui.add_space(pad);
        ui.vertical(|ui| {
            ui.set_width(width);
            add(ui);
        });
    });
}

fn page_header(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.add_space(6.0);
    ui.label(
        RichText::new(title)
            .size(theme::SIZE_TITLE)
            .strong()
            .color(theme::TEXT),
    );
    ui.label(RichText::new(subtitle).color(theme::TEXT_WEAK));
    ui.add_space(theme::GAP);
}

/// Why calling isn't possible right now, if it isn't.
fn call_blocker(phase: &Phase) -> Option<&'static str> {
    match phase {
        Phase::Idle => None,
        Phase::Starting => Some("Still connecting to the network…"),
        Phase::Failed { .. } => Some("Offline. Retry the connection first."),
        _ => Some("Finish the current call first."),
    }
}

/// What the join box thinks of its current text.
enum JoinCheck {
    Empty,
    Own,
    Invalid(&'static str),
    Valid(String),
}

impl App {
    pub(super) fn home(&mut self, ui: &mut egui::Ui, state: &UiState) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            centered_column(ui, CONTENT_MAX_WIDTH, |ui| {
                page_header(
                    ui,
                    "Start a call",
                    "Talk and share your screen directly with a friend. End-to-end encrypted, no accounts.",
                );
                self.network_status(ui, state);
                self.update_banner(ui);

                if ui.available_width() >= TWO_COLUMN_MIN {
                    ui.columns(2, |cols| {
                        cols[0].vertical(|ui| self.left_column(ui, state));
                        cols[1].vertical(|ui| self.contacts_card(ui, state));
                    });
                } else {
                    self.left_column(ui, state);
                    ui.add_space(theme::GAP);
                    self.contacts_card(ui, state);
                }
                ui.add_space(theme::GAP_LG);
            });
        });
    }

    fn network_status(&mut self, ui: &mut egui::Ui, state: &UiState) {
        match &state.phase {
            Phase::Failed { error } => {
                widgets::banner(ui, theme::RED.linear_multiply(0.22), |ui| {
                    ui.horizontal(|ui| {
                        widgets::icon(ui, Icon::Warning, 20.0, theme::RED_TEXT);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(
                                RichText::new("Couldn't connect to the network")
                                    .strong()
                                    .color(theme::TEXT),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(error)
                                        .size(theme::SIZE_SMALL)
                                        .color(theme::RED_TEXT),
                                )
                                .wrap(),
                            );
                            widgets::hint(ui, "Check your internet connection, then try again.");
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if widgets::btn(ui, Kind::Primary, None, "Retry").clicked() {
                                self.send(Command::Retry);
                            }
                        });
                    });
                });
                ui.add_space(theme::GAP);
            }
            Phase::Starting => {
                widgets::banner(ui, theme::SURFACE, |ui| {
                    ui.horizontal(|ui| {
                        widgets::spinner(ui, 16.0, theme::ACCENT_HI);
                        ui.label(
                            RichText::new("Connecting to the network…").color(theme::TEXT_WEAK),
                        );
                    });
                });
                ui.add_space(theme::GAP);
            }
            _ => {}
        }
    }

    fn left_column(&mut self, ui: &mut egui::Ui, state: &UiState) {
        self.name_card(ui);
        ui.add_space(theme::GAP);
        self.join_card(ui, state);
        ui.add_space(theme::GAP);
        self.invite_card(ui, state);
    }

    fn name_card(&mut self, ui: &mut egui::Ui) {
        widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                let id = state_id(self);
                widgets::avatar(ui, &self.name_edit, &id, 44.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Your name").strong().color(theme::TEXT));
                        if self.flash.active(ui.ctx(), "name") {
                            widgets::status_line(ui, Icon::Check, theme::GREEN_TEXT, "Saved");
                        }
                    });
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.name_edit)
                            .hint_text("How friends see you")
                            .char_limit(48)
                            .desired_width(f32::INFINITY)
                            .margin(egui::Margin::symmetric(10, 7)),
                    );
                    resp.widget_info(|| {
                        egui::WidgetInfo::text_edit(
                            true,
                            &self.name_edit,
                            &self.name_edit,
                            "Your name",
                        )
                    });
                    if resp.lost_focus() {
                        self.commit_name();
                    }
                    widgets::hint(ui, "Shown to the people you call. Saved automatically.");
                });
            });
        });
    }

    fn commit_name(&mut self) {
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

    fn invite_card(&mut self, ui: &mut egui::Ui, state: &UiState) {
        widgets::card(ui, |ui| {
            widgets::card_title(ui, "Invite a friend");
            widgets::hint(
                ui,
                "Send your invite code over Discord, WhatsApp, email… Anyone with it can call you \
                 while the app is open.",
            );
            ui.add_space(4.0);
            match &state.ticket {
                Some(ticket) => {
                    widgets::code_box(ui, "Your invite code", ticket)
                        .on_hover_text("Your invite code. Click to select it.");
                    ui.add_space(2.0);
                    let copied = self.flash.active(ui.ctx(), "ticket");
                    let (kind, icon, label) = if copied {
                        (Kind::Success, Icon::Check, "Copied to clipboard")
                    } else {
                        (Kind::Primary, Icon::Copy, "Copy invite code")
                    };
                    if widgets::btn(ui, kind, Some(icon), label).clicked() {
                        ui.ctx().copy_text(ticket.clone());
                        self.flash.set("ticket");
                    }
                }
                None => {
                    ui.horizontal(|ui| {
                        widgets::spinner(ui, 16.0, theme::ACCENT_HI);
                        ui.label(
                            RichText::new("Preparing your invite code…").color(theme::TEXT_WEAK),
                        );
                    });
                    if let Some(e) = &state.ticket_error {
                        widgets::hint(ui, &format!("Still trying: {e}"));
                    }
                }
            }
        });
    }

    fn check_join(&self, state: &UiState) -> JoinCheck {
        if self.join_input.trim().is_empty() {
            return JoinCheck::Empty;
        }
        match normalize_target(&self.join_input) {
            Err(e) => JoinCheck::Invalid(e),
            Ok(t)
                if state.ticket.as_deref() == Some(t.as_str())
                    || state.my_id.as_deref() == Some(t.as_str()) =>
            {
                JoinCheck::Own
            }
            Ok(t) => JoinCheck::Valid(t),
        }
    }

    fn join_card(&mut self, ui: &mut egui::Ui, state: &UiState) {
        widgets::card(ui, |ui| {
            widgets::card_title(ui, "Join with an invite code");
            widgets::hint(
                ui,
                "Got a code from a friend? Paste it here and press Call.",
            );
            ui.add_space(4.0);
            let blocker = call_blocker(&state.phase);
            let mut submit = false;
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 96.0).max(120.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.join_input)
                        .hint_text("Paste invite code (Ctrl+V)")
                        .font(egui::TextStyle::Monospace)
                        .desired_width(w)
                        .margin(egui::Margin::symmetric(10, 8)),
                );
                resp.widget_info(|| {
                    egui::WidgetInfo::text_edit(
                        true,
                        &self.join_input,
                        &self.join_input,
                        "Invite code",
                    )
                });
                if resp.changed() {
                    self.join_error = None;
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                let ready =
                    blocker.is_none() && matches!(self.check_join(state), JoinCheck::Valid(_));
                let call = ui
                    .add_enabled_ui(ready, |ui| {
                        widgets::btn_sized(
                            ui,
                            Kind::Success,
                            Some(Icon::Phone),
                            "Call",
                            Vec2::new(88.0, 36.0),
                        )
                    })
                    .inner;
                let call = match blocker {
                    Some(why) => call.on_disabled_hover_text(why),
                    None => call.on_disabled_hover_text("Paste an invite code first"),
                };
                if call.clicked() {
                    submit = true;
                }
            });
            if submit {
                self.submit_join(state);
            }
            match (&self.join_error, self.check_join(state)) {
                (Some(e), _) => widgets::status_line(ui, Icon::Warning, theme::RED_TEXT, e),
                (None, JoinCheck::Own) => widgets::status_line(
                    ui,
                    Icon::Warning,
                    theme::AMBER,
                    "That's your own invite code. Send it to your friend instead.",
                ),
                (None, JoinCheck::Invalid(e)) if self.join_input.trim().len() >= 8 => {
                    widgets::status_line(ui, Icon::Warning, theme::AMBER, e)
                }
                (None, JoinCheck::Valid(_)) => match blocker {
                    Some(why) => widgets::status_line(ui, Icon::Info, theme::TEXT_WEAK, why),
                    None => widgets::status_line(
                        ui,
                        Icon::Check,
                        theme::GREEN_TEXT,
                        "Looks good. Press Enter to call.",
                    ),
                },
                _ => return,
            };
        });
    }

    fn submit_join(&mut self, state: &UiState) {
        match self.check_join(state) {
            JoinCheck::Empty => self.join_error = Some("Paste an invite code first.".into()),
            JoinCheck::Invalid(e) => self.join_error = Some(e.into()),
            JoinCheck::Own => {
                self.join_error =
                    Some("That's your own invite code. Send it to your friend instead.".into());
            }
            JoinCheck::Valid(target) => {
                if let Some(why) = call_blocker(&state.phase) {
                    self.join_error = Some(why.into());
                    return;
                }
                let label = self
                    .shared
                    .config()
                    .contact(&target)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "your friend".into());
                self.join_error = None;
                self.join_input.clear();
                self.dial(target, label);
            }
        }
    }

    fn contacts_card(&mut self, ui: &mut egui::Ui, state: &UiState) {
        let contacts = self.shared.config().contacts.clone();
        widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                widgets::card_title(ui, "Contacts");
                if !contacts.is_empty() {
                    ui.label(
                        RichText::new(contacts.len().to_string())
                            .size(theme::SIZE_SMALL)
                            .color(theme::TEXT_WEAK),
                    );
                }
            });
            if contacts.is_empty() {
                empty_contacts(ui);
                return;
            }
            widgets::hint(ui, "Call them any time, no invite code needed.");

            // Keep the field while a query is active, even if removals drop the list below the threshold.
            if contacts.len() >= CONTACT_FILTER_MIN || !self.contact_filter.is_empty() {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    widgets::icon(ui, Icon::Search, 16.0, theme::TEXT_WEAK);
                    let has_query = !self.contact_filter.is_empty();
                    let clear_w = if has_query {
                        theme::CONTROL_H + ui.spacing().item_spacing.x
                    } else {
                        0.0
                    };
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.contact_filter)
                            .hint_text("Find a contact")
                            .desired_width(ui.available_width() - clear_w),
                    );
                    resp.widget_info(|| {
                        egui::WidgetInfo::text_edit(
                            true,
                            &self.contact_filter,
                            &self.contact_filter,
                            "Find a contact",
                        )
                    });
                    if resp.has_focus()
                        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                    {
                        self.contact_filter.clear();
                    }
                    if has_query
                        && widgets::icon_btn(ui, Kind::Ghost, Icon::Close, "Clear search (Esc)")
                            .clicked()
                    {
                        self.contact_filter.clear();
                    }
                });
            }
            ui.add_space(4.0);

            let needle = self.contact_filter.trim().to_lowercase();
            let shown: Vec<&Contact> = contacts
                .iter()
                .filter(|c| {
                    needle.is_empty()
                        || c.name.to_lowercase().contains(&needle)
                        || c.id.starts_with(&needle)
                })
                .collect();
            if shown.is_empty() {
                ui.horizontal(|ui| {
                    widgets::hint(
                        ui,
                        &format!("No contact matches \"{}\".", self.contact_filter.trim()),
                    );
                    if ui.link("Clear search").clicked() {
                        self.contact_filter.clear();
                    }
                });
            }
            let blocker = call_blocker(&state.phase);
            for c in shown {
                self.contact_row(ui, c, blocker);
            }
        });
    }

    fn contact_row(&mut self, ui: &mut egui::Ui, c: &Contact, blocker: Option<&str>) {
        let bg = ui.painter().add(Shape::Noop);
        let confirming = self.confirm_remove.as_deref() == Some(c.id.as_str());
        let renaming = self
            .rename_contact
            .as_ref()
            .is_some_and(|(id, _)| id == &c.id);
        let inner = ui.horizontal(|ui| {
            ui.add_space(6.0);
            widgets::avatar(ui, &c.name, &c.id, 36.0);
            let actions_w = 186.0;
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() - actions_w).max(60.0));
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.add_space(1.0);
                let name_resp = ui
                    .add(
                        egui::Label::new(RichText::new(&c.name).strong().color(theme::TEXT))
                            .truncate()
                            .sense(egui::Sense::click()),
                    )
                    .on_hover_text(format!("{} (double-click to rename)", c.name));
                if name_resp.double_clicked() {
                    self.confirm_remove = None;
                    self.rename_contact = Some((c.id.clone(), c.name.clone()));
                    self.rename_focus = true;
                }
                ui.label(
                    RichText::new(short_id(&c.id))
                        .monospace()
                        .size(11.5)
                        .color(theme::TEXT_WEAK),
                )
                .on_hover_text(&c.id);
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if confirming || renaming {
                    // The confirmation or rename editor gets its own row below.
                } else {
                    let remove = widgets::icon_btn(
                        ui,
                        Kind::Ghost,
                        Icon::Close,
                        &format!("Remove {}", c.name),
                    );
                    if remove.clicked() {
                        self.rename_contact = None;
                        self.confirm_remove = Some(c.id.clone());
                    }
                    let rename = widgets::icon_btn(
                        ui,
                        Kind::Ghost,
                        Icon::Edit,
                        &format!("Rename {}", c.name),
                    );
                    if rename.clicked() {
                        self.confirm_remove = None;
                        self.rename_contact = Some((c.id.clone(), c.name.clone()));
                        self.rename_focus = true;
                    }
                    let call = ui
                        .add_enabled_ui(blocker.is_none(), |ui| {
                            widgets::btn(ui, Kind::Success, Some(Icon::Phone), "Call")
                        })
                        .inner
                        .on_hover_text(format!("Call {}", c.name))
                        .on_disabled_hover_text(blocker.unwrap_or_default());
                    call.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::Role::Button,
                            blocker.is_none(),
                            format!("Call {}", c.name),
                        )
                    });
                    if call.clicked() {
                        self.dial(c.id.clone(), c.name.clone());
                    }
                }
            });
        });
        let mut rect = inner.response.rect;
        if renaming {
            let mut commit = false;
            let mut cancel = false;
            let edit_row = ui.horizontal(|ui| {
                ui.add_space(6.0);
                if let Some((_, draft)) = self.rename_contact.as_mut() {
                    let buttons_w = 156.0;
                    let resp = ui.add(
                        egui::TextEdit::singleline(draft)
                            .hint_text("Contact name")
                            .char_limit(48)
                            .desired_width((ui.available_width() - buttons_w).max(100.0))
                            .margin(egui::Margin::symmetric(10, 7)),
                    );
                    let text = draft.as_str();
                    resp.widget_info(|| {
                        egui::WidgetInfo::text_edit(true, text, text, "Rename contact")
                    });
                    if self.rename_focus {
                        resp.request_focus();
                        self.rename_focus = false;
                    }
                    let valid = !draft.trim().is_empty();
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && valid {
                        commit = true;
                    }
                    if ui
                        .add_enabled_ui(valid, |ui| widgets::btn(ui, Kind::Primary, None, "Save"))
                        .inner
                        .on_hover_text("Enter")
                        .clicked()
                    {
                        commit = true;
                    }
                    if widgets::btn(ui, Kind::Secondary, None, "Cancel")
                        .on_hover_text("Esc")
                        .clicked()
                        || ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                    {
                        cancel = true;
                    }
                }
            });
            rect = rect.union(edit_row.response.rect);
            if commit {
                if let Some((id, draft)) = self.rename_contact.take() {
                    let trimmed = draft.trim();
                    if !trimmed.is_empty() {
                        self.shared.edit_config(|cfg| {
                            cfg.upsert_contact(trimmed, &id);
                        });
                    }
                }
            } else if cancel {
                self.rename_contact = None;
            }
        } else if confirming {
            let confirm = ui.horizontal_wrapped(|ui| {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("Remove {}?", c.name))
                        .strong()
                        .color(theme::TEXT),
                );
                widgets::hint(ui, "You'll need a new invite code to call them.");
                ui.end_row();
                ui.add_space(6.0);
                if widgets::btn(ui, Kind::Danger, None, "Remove").clicked() {
                    self.shared.edit_config(|cfg| cfg.remove_contact(&c.id));
                    self.confirm_remove = None;
                }
                if widgets::btn(ui, Kind::Secondary, None, "Cancel")
                    .on_hover_text("Esc")
                    .clicked()
                    || ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    self.confirm_remove = None;
                }
            });
            rect = rect.union(confirm.response.rect);
        }
        let rect = rect.expand2(Vec2::new(0.0, 5.0));
        let hovered = ui.rect_contains_pointer(rect);
        let fill = if confirming {
            theme::RED.linear_multiply(0.14)
        } else if renaming || hovered {
            theme::SURFACE_HI
        } else {
            egui::Color32::TRANSPARENT
        };
        ui.painter().set(
            bg,
            Shape::rect_filled(rect, CornerRadius::same(theme::RADIUS_SM), fill),
        );
        ui.add_space(8.0);
    }

    // ------------------------------------------------------------ settings

    pub(super) fn settings(&mut self, ui: &mut egui::Ui, state: &UiState) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            centered_column(ui, 640.0, |ui| {
                page_header(ui, "Settings", "Changes are saved automatically.");
                widgets::card(ui, |ui| {
                    widgets::card_title(ui, "Audio");
                    widgets::hint(ui, "Takes effect right away, also during a call.");
                    ui.add_space(4.0);
                    self.audio_settings(ui, None);
                });
                ui.add_space(theme::GAP);
                widgets::card(ui, |ui| {
                    widgets::card_title(ui, "Screen sharing");
                    widgets::hint(
                        ui,
                        "Also configurable during a call. Changes apply live while sharing.",
                    );
                    ui.add_space(4.0);
                    self.share_settings(ui, None);
                    ui.add_space(6.0);
                    let enc_note = if call_video::has_hardware_encoder() {
                        let names: Vec<&str> = call_video::encodable_codecs()
                            .into_iter()
                            .map(|c| c.name())
                            .collect();
                        format!("Hardware encoding available on this PC: {}.", names.join(", "))
                    } else {
                        format!(
                            "No hardware video encoder detected — using software H.264 (up to {} fps).",
                            call_video::SOFTWARE_MAX_FPS
                        )
                    };
                    widgets::hint(ui, &enc_note);
                });
                ui.add_space(theme::GAP);
                widgets::card(ui, |ui| {
                    widgets::card_title(ui, "Window & calls");
                    let ctx = ui.ctx().clone();
                    let mut pin = self.always_on_top;
                    if ui.checkbox(&mut pin, "Always on top").changed() {
                        self.set_always_on_top(&ctx, pin);
                    }
                    widgets::hint(
                        ui,
                        "Keeps the window floating above other apps. You can also toggle it from the call bar.",
                    );
                    ui.add_space(6.0);
                    let mut stats = self.show_stats;
                    if ui
                        .checkbox(&mut stats, "Show connection stats during calls")
                        .changed()
                    {
                        self.set_show_stats(stats);
                    }
                    widgets::hint(
                        ui,
                        "Displays path, ping, loss, bitrate and FPS over the call view.",
                    );
                    ui.add_space(6.0);
                    self.startup_settings(ui);
                });
                ui.add_space(theme::GAP);
                widgets::card(ui, |ui| {
                    widgets::card_title(ui, "Sounds");
                    self.sound_settings(ui);
                    widgets::hint(
                        ui,
                        "Played on your speaker at the call volume. Cues are skipped while you're deafened.",
                    );
                });
                ui.add_space(theme::GAP);
                widgets::card(ui, |ui| {
                    widgets::card_title(ui, "Accessibility");
                    let mut reduce = self.shared.config().reduce_motion;
                    if ui.checkbox(&mut reduce, "Reduce motion").changed() {
                        self.shared.edit_config(|c| c.reduce_motion = reduce);
                    }
                    widgets::hint(ui, "Replaces the ringing ripples and interface animations with still visuals.");
                });
                ui.add_space(theme::GAP);
                widgets::card(ui, |ui| {
                    widgets::card_title(ui, "Privacy");
                    let mut only = self.shared.config().only_contacts_can_call;
                    if ui.checkbox(&mut only, "Only contacts can call me").changed() {
                        self.shared.edit_config(|c| c.only_contacts_can_call = only);
                    }
                    widgets::hint(ui, "Calls from anyone else are declined automatically, even with your invite code.");
                });
                ui.add_space(theme::GAP);
                widgets::card(ui, |ui| {
                    widgets::card_title(ui, "Your id");
                    match &state.my_id {
                        Some(id) => {
                            widgets::hint(ui, "Contacts can call you by this id, without an invite code.");
                            widgets::code_box(ui, "Your id", id);
                            let copied = self.flash.active(ui.ctx(), "id");
                            let (kind, icon, label) = if copied {
                                (Kind::Success, Icon::Check, "Copied")
                            } else {
                                (Kind::Secondary, Icon::Copy, "Copy id")
                            };
                            if widgets::btn(ui, kind, Some(icon), label).clicked() {
                                ui.ctx().copy_text(id.clone());
                                self.flash.set("id");
                            }
                        }
                        None => {
                            widgets::hint(ui, "Available once you're connected to the network.");
                        }
                    }
                });
                ui.add_space(theme::GAP);
                widgets::card(ui, |ui| {
                    widgets::card_title(ui, "Diagnostics");
                    let mut logging = self.shared.config().call_logging;
                    if ui
                        .checkbox(&mut logging, "Save call diagnostic logs")
                        .changed()
                    {
                        self.shared.edit_config(|c| c.call_logging = logging);
                    }
                    widgets::hint(
                        ui,
                        "Writes lightweight JSONL telemetry (audio, screen share, and network stats) per call. Never records audio or video content.",
                    );
                    if self.shared.log_config.force_disabled {
                        widgets::hint(ui, "Disabled for this run via --no-call-log.");
                    }
                    ui.add_space(4.0);
                    let log_dir = self.shared.log_config.dir.display().to_string();
                    ui.horizontal_wrapped(|ui| {
                        widgets::hint(ui, "Log folder:");
                        ui.label(
                            RichText::new(&log_dir)
                                .monospace()
                                .size(11.5)
                                .color(theme::TEXT_WEAK),
                        );
                    });
                    let copied = self.flash.active(ui.ctx(), "log_dir");
                    let (kind, icon, label) = if copied {
                        (Kind::Success, Icon::Check, "Copied")
                    } else {
                        (Kind::Secondary, Icon::Copy, "Copy folder path")
                    };
                    if widgets::btn(ui, kind, Some(icon), label).clicked() {
                        ui.ctx().copy_text(log_dir);
                        self.flash.set("log_dir");
                    }
                });
                ui.add_space(theme::GAP);
                widgets::card(ui, |ui| {
                    widgets::card_title(ui, "Updates");
                    self.update_settings(ui);
                });
                ui.add_space(theme::GAP);
                widgets::card(ui, |ui| {
                    widgets::card_title(ui, "Keyboard shortcuts");
                    let ctx = ui.ctx().clone();
                    egui::Grid::new("shortcuts").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                        let rows = [
                            (shortcut_text(&ctx, &keys::MUTE), "Mute or unmute"),
                            (shortcut_text(&ctx, &keys::DEAFEN), "Deafen or undeafen"),
                            (shortcut_text(&ctx, &keys::SHARE), "Share screen / stop sharing"),
                            (shortcut_text(&ctx, &keys::HANG_UP), "Hang up"),
                            (shortcut_text(&ctx, &keys::STATS), "Show connection stats"),
                            (shortcut_text(&ctx, &keys::FULLSCREEN), "Full screen (while watching a share)"),
                            ("Enter / Esc".to_string(), "Accept / decline an incoming call"),
                            ("Esc".to_string(), "Cancel an outgoing call, close panel, leave full screen"),
                            (shortcut_text(&ctx, &keys::SETTINGS), "Open or close settings (works in a call too)"),
                        ];
                        for (k, what) in rows {
                            widgets::kbd(ui, &k);
                            ui.label(RichText::new(what).color(theme::TEXT));
                            ui.end_row();
                        }
                    });
                });
                ui.add_space(theme::GAP);
                ui.horizontal_wrapped(|ui| {
                    widgets::hint(ui, "Settings file:");
                    ui.label(
                        RichText::new(self.shared.store.path().display().to_string())
                            .monospace()
                            .size(11.5)
                            .color(theme::TEXT_WEAK),
                    );
                });
                ui.add_space(theme::GAP_LG);
            });
        });
    }

    /// Launch at sign-in and close to tray.
    fn startup_settings(&mut self, ui: &mut egui::Ui) {
        use crate::desktop::autostart::{self, State};
        // The OS state comes from the registry: re-read it at most this often (so
        // a change in Task Manager shows up), never every frame.
        const REFRESH_SECS: f64 = 2.0;
        let id = egui::Id::unique("autostart_state");
        let profile = self.shared.log_config.profile.clone();
        let profile = profile.as_deref();
        let now = ui.input(|i| i.time);
        let cached = ui
            .data(|d| d.get_temp::<(State, f64)>(id))
            .filter(|&(_, at)| now - at < REFRESH_SECS);
        let os_state = match cached {
            Some((s, _)) => s,
            None => {
                let s = autostart::state(profile);
                ui.data_mut(|d| d.insert_temp(id, (s, now)));
                s
            }
        };

        let (mut launch, editable, note) = match os_state {
            State::Unsupported => (
                self.shared.config().launch_at_startup,
                false,
                autostart::unsupported_reason(profile).map(str::to_string),
            ),
            State::DisabledByUser => (
                false,
                false,
                Some("Turned off in Task Manager > Startup apps. Turn it back on there.".to_string()),
            ),
            // Show what Windows will actually do (a write may have failed, or the
            // entry was removed elsewhere); toggling re-syncs it with the config.
            State::Enabled | State::Disabled => (os_state == State::Enabled, true, None),
        };
        if ui
            .add_enabled(editable, egui::Checkbox::new(&mut launch, "Start call-app when I sign in"))
            .changed()
        {
            self.shared.edit_config(|c| c.launch_at_startup = launch);
            autostart::sync(launch, profile);
            let s = autostart::state(profile);
            ui.data_mut(|d| d.insert_temp(id, (s, now)));
        }
        widgets::hint(
            ui,
            if self.shared.config().close_to_tray {
                "Starts hidden in the tray, so contacts can reach you right away."
            } else {
                "Opens the window when you sign in, so contacts can reach you right away."
            },
        );
        if let Some(note) = note {
            widgets::hint(ui, &note);
        }
        ui.add_space(6.0);
        let mut tray = self.shared.config().close_to_tray;
        let tray_supported = cfg!(windows);
        if ui
            .add_enabled(
                tray_supported,
                egui::Checkbox::new(&mut tray, "Keep running in the tray when the window is closed"),
            )
            .changed()
        {
            self.shared.edit_config(|c| c.close_to_tray = tray);
        }
        widgets::hint(ui, "Closing the window keeps call-app running in the system tray, reachable for incoming calls. Quit from the tray icon.");
        if !tray_supported {
            widgets::hint(ui, "Not available on this platform yet.");
        } else if self.tray_failed {
            widgets::hint(ui, "Couldn't create the system tray icon; closing the window will quit.");
        }
    }

    /// Device pickers, noise suppression and volumes. Also used from the in-call menu.
    pub(super) fn audio_settings(&mut self, ui: &mut egui::Ui, call: Option<&CallInfo>) {
        let (mut input, mut output, mut denoise, mut volume, mut share_volume) = {
            let c = self.shared.config();
            (
                c.input_device.clone(),
                c.output_device.clone(),
                c.denoise,
                c.output_volume,
                c.share_volume,
            )
        };
        if volume > 0.01 {
            self.saved_voice_volume = volume;
        }
        if share_volume > 0.01 {
            self.saved_share_volume = share_volume;
        }

        // Cheap Arc clone of the watcher's snapshot; it updates on hot-plug by itself.
        let devices = self.devices.clone();

        let mut devices_changed = false;
        egui::Grid::new(ui.scope_id().with("audio_settings"))
            .num_columns(2)
            .spacing([14.0, 10.0])
            .show(ui, |ui| {
                let l = ui.label(RichText::new("Microphone").color(theme::TEXT_WEAK));
                devices_changed |= device_combo(
                    ui,
                    "mic_combo",
                    l.id,
                    "Microphone",
                    &mut input,
                    &devices.inputs,
                    devices.default_input.as_deref(),
                );
                ui.end_row();
                if let Some(info) = call {
                    ui.label(RichText::new("Mic level").color(theme::TEXT_WEAK));
                    widgets::level_bar(ui, info.input_level, info.muted).on_hover_text(
                        if info.muted {
                            "Live microphone test level (your mic is muted to the peer)."
                        } else {
                            "Live microphone input level."
                        },
                    );
                    ui.end_row();
                }
                let l = ui.label(RichText::new("Speaker").color(theme::TEXT_WEAK));
                devices_changed |= device_combo(
                    ui,
                    "speaker_combo",
                    l.id,
                    "Speaker",
                    &mut output,
                    &devices.outputs,
                    devices.default_output.as_deref(),
                );
                ui.end_row();
                let vol_label = ui.label(RichText::new("Volume").color(theme::TEXT_WEAK));
                ui.horizontal(|ui| {
                    let muted = volume <= 0.001;
                    let icon = if muted { Icon::VolumeOff } else { Icon::Volume };
                    let tip = if muted {
                        "Restore call volume"
                    } else {
                        "Mute call volume"
                    };
                    if widgets::icon_btn(ui, Kind::Ghost, icon, tip).clicked() {
                        volume = if muted {
                            self.saved_voice_volume.max(0.1)
                        } else {
                            0.0
                        };
                        self.shared.edit_config(|c| c.output_volume = volume);
                        self.send(Command::ApplyAudioSettings);
                    }
                    let resp = volume_slider(ui, &mut volume).labelled_by(vol_label.id);
                    self.apply_volume(&resp, |c| c.output_volume = volume);
                });
                ui.end_row();
                let share_label = ui
                    .label(RichText::new("Screen share sound").color(theme::TEXT_WEAK))
                    .on_hover_text("Volume of the sound a friend shares along with their screen.");
                ui.horizontal(|ui| {
                    let muted = share_volume <= 0.001;
                    let icon = if muted { Icon::VolumeOff } else { Icon::Volume };
                    let tip = if muted {
                        "Restore screen share sound"
                    } else {
                        "Mute screen share sound"
                    };
                    if widgets::icon_btn(ui, Kind::Ghost, icon, tip).clicked() {
                        self.toggle_share_sound_mute();
                        share_volume = self.shared.config().share_volume;
                    }
                    let resp = volume_slider(ui, &mut share_volume).labelled_by(share_label.id);
                    self.apply_volume(&resp, |c| c.share_volume = share_volume);
                });
                ui.end_row();
                ui.label("");
                if ui
                    .checkbox(&mut denoise, "Noise suppression")
                    .on_hover_text("Removes steady background noise like fans and keyboards.")
                    .changed()
                {
                    self.shared.edit_config(|c| c.denoise = denoise);
                    self.send(Command::ApplyAudioSettings);
                }
                ui.end_row();
            });

        ui.horizontal(|ui| {
            if self.devices_gen == 0 {
                widgets::spinner(ui, 16.0, theme::ACCENT_HI);
                widgets::hint(ui, "Looking for devices…");
            } else if widgets::btn(ui, Kind::Secondary, None, "Refresh devices")
                .on_hover_text("Devices you plug in show up on their own; this checks again now.")
                .clicked()
            {
                self.refresh_devices();
            }
        });

        if devices_changed {
            self.shared.edit_config(|c| {
                c.input_device = input;
                c.output_device = output;
            });
            self.send(Command::RestartAudio);
        }

        // Per-peer playback volume sliders (0–200%) while in a call.
        if let Some(info) = call
            && !info.peers.is_empty()
        {
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);
            ui.label(
                RichText::new(if info.is_group() {
                    "People in this call"
                } else {
                    "Peer volume"
                })
                .strong()
                .color(theme::TEXT),
            );
            ui.add_space(4.0);
            egui::Grid::new(ui.scope_id().with("peer_volumes"))
                .num_columns(2)
                .spacing([14.0, 8.0])
                .show(ui, |ui| {
                    for p in &info.peers {
                        if p.volume > 0.01 {
                            self.saved_peer_volumes.insert(p.id.clone(), p.volume);
                        }
                        let lbl = ui
                            .push_id(&p.id, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&p.name).color(theme::TEXT_WEAK),
                                    )
                                    .truncate(),
                                )
                            })
                            .inner;
                        ui.push_id(&p.id, |ui| {
                            ui.horizontal(|ui| {
                                let mut vol = p.volume;
                                let muted = vol <= 0.001;
                                let icon = if muted { Icon::VolumeOff } else { Icon::Volume };
                                let tip = if muted {
                                    format!("Unmute {}", p.name)
                                } else {
                                    format!("Mute {} for you", p.name)
                                };
                                if widgets::icon_btn(ui, Kind::Ghost, icon, &tip).clicked() {
                                    let next = if muted {
                                        self.saved_peer_volumes
                                            .get(&p.id)
                                            .copied()
                                            .unwrap_or(1.0)
                                            .max(0.1)
                                    } else {
                                        0.0
                                    };
                                    self.send(Command::SetPeerVolume {
                                        peer_id: p.id.clone(),
                                        volume: next,
                                    });
                                }
                                let resp = volume_slider(ui, &mut vol).labelled_by(lbl.id);
                                if resp.changed() {
                                    self.send(Command::SetPeerVolume {
                                        peer_id: p.id.clone(),
                                        volume: vol,
                                    });
                                }
                            });
                        });
                        ui.end_row();
                    }
                });
        }
    }

    /// Ringtone and sound-effect toggles.
    pub(super) fn sound_settings(&mut self, ui: &mut egui::Ui) {
        let (mut ring, mut cues) = {
            let c = self.shared.config();
            (c.ringtone_enabled, c.sounds_enabled)
        };
        if ui.checkbox(&mut ring, "Ringtone for incoming calls").changed() {
            self.shared.edit_config(|c| c.ringtone_enabled = ring);
        }
        if ui
            .checkbox(&mut cues, "Sound effects")
            .on_hover_text(
                "Dialing tone, call connected and ended, screen sharing started and stopped, \
                 mute and deafen, connection lost and restored.",
            )
            .changed()
        {
            self.shared.edit_config(|c| c.sounds_enabled = cues);
        }
    }

    /// One-click mute/unmute for the peer's shared screen audio.
    pub(super) fn toggle_share_sound_mute(&mut self) {
        let cur = self.shared.config().share_volume;
        let next = if cur <= 0.001 {
            self.saved_share_volume.max(0.1)
        } else {
            self.saved_share_volume = cur;
            0.0
        };
        self.shared.edit_config(|c| c.share_volume = next);
        self.send(Command::ApplyAudioSettings);
    }

    /// Apply a volume slider's value live while it moves; save it once it settles.
    pub(super) fn apply_volume(
        &self,
        resp: &egui::Response,
        set: impl Fn(&mut crate::config::Config),
    ) {
        if resp.changed() {
            set(&mut self.shared.config());
            self.send(Command::ApplyAudioSettings);
        }
        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
            self.shared.edit_config(set);
        }
    }

    /// Screen sharing quality and audio settings. Applies live when a share is active.
    pub(super) fn share_settings(&mut self, ui: &mut egui::Ui, call: Option<&CallInfo>) {
        let (mut res, mut fps, mut max_bitrate, mut codec, mut audio, mut hide) = {
            let c = self.shared.config();
            (
                c.share_max_resolution,
                c.share_fps,
                c.share_max_bitrate_kbps,
                c.share_codec,
                c.share_audio,
                c.hide_self_from_share,
            )
        };
        let hide_before = hide;
        let before = (res, fps, max_bitrate, codec, audio);
        let encodable = call_video::encodable_codecs();
        let hw = call_video::has_hardware_encoder();
        let common_decoders = call.map(CallInfo::common_decoders);
        let peer_decoders = common_decoders.as_deref();

        egui::Grid::new(ui.scope_id().with("share_settings"))
            .num_columns(2)
            .spacing([14.0, 10.0])
            .show(ui, |ui| {
                let res_label = ui.label(RichText::new("Max resolution").color(theme::TEXT_WEAK));
                let combo = egui::ComboBox::from_id_salt(ui.scope_id().with("share_res"))
                    .selected_text(res.label())
                    .show_ui(ui, |ui| {
                        for r in ShareResolution::ALL {
                            ui.selectable_value(&mut res, r, r.label());
                        }
                    });
                let shown = res.label();
                combo.response.labelled_by(res_label.id).widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::ComboBox,
                        true,
                        format!("Max resolution: {shown}"),
                    )
                });
                ui.end_row();

                let fps_label = ui.label(RichText::new("Frame rate").color(theme::TEXT_WEAK));
                let combo = egui::ComboBox::from_id_salt(ui.scope_id().with("share_fps"))
                    .selected_text(format!("{fps} fps"))
                    .show_ui(ui, |ui| {
                        for f in SHARE_FPS_CHOICES {
                            let label = if !hw && f > call_video::SOFTWARE_MAX_FPS {
                                format!("{f} fps (needs GPU encoder)")
                            } else {
                                format!("{f} fps")
                            };
                            ui.selectable_value(&mut fps, f, label);
                        }
                    });
                combo.response.labelled_by(fps_label.id).widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::ComboBox,
                        true,
                        format!("Frame rate: {fps} fps"),
                    )
                });
                ui.end_row();

                let br_label = ui
                    .label(RichText::new("Max bitrate").color(theme::TEXT_WEAK))
                    .on_hover_text(share_bitrate_hint());
                let br_text = share_bitrate_label(max_bitrate);
                let combo = egui::ComboBox::from_id_salt(ui.scope_id().with("share_bitrate"))
                    .selected_text(&br_text)
                    .show_ui(ui, |ui| {
                        for choice in SHARE_BITRATE_CHOICES {
                            ui.selectable_value(
                                &mut max_bitrate,
                                choice,
                                share_bitrate_label(choice),
                            );
                        }
                        if let Some(cur) = max_bitrate
                            && !SHARE_BITRATE_CHOICES.contains(&Some(cur))
                        {
                            ui.selectable_value(
                                &mut max_bitrate,
                                Some(cur),
                                share_bitrate_label(Some(cur)),
                            );
                        }
                    });
                let shown = share_bitrate_label(max_bitrate);
                combo.response.labelled_by(br_label.id).widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::ComboBox,
                        true,
                        format!("Max bitrate: {shown}"),
                    )
                });
                ui.end_row();

                let codec_label = ui
                    .label(RichText::new("Video codec").color(theme::TEXT_WEAK))
                    .on_hover_text(
                        "Auto picks the best codec supported by both devices (AV1 → HEVC → H.264).",
                    );
                let combo = egui::ComboBox::from_id_salt(ui.scope_id().with("share_codec"))
                    .selected_text(codec.label())
                    .show_ui(ui, |ui| {
                        for c in ShareCodec::ALL {
                            let text = codec_choice_label(c, &encodable, peer_decoders);
                            ui.selectable_value(&mut codec, c, text);
                        }
                    });
                let shown = codec.label();
                combo.response.labelled_by(codec_label.id).widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::ComboBox,
                        true,
                        format!("Video codec: {shown}"),
                    )
                });
                ui.end_row();

                ui.label("");
                share_audio_checkbox(ui, &mut audio);
                ui.end_row();

                ui.label("");
                hide_self_checkbox(ui, &mut hide);
                ui.end_row();
            });
        if hide != hide_before {
            self.shared.edit_config(|c| c.hide_self_from_share = hide);
        }
        if (res, fps, max_bitrate, codec, audio) != before {
            self.shared.edit_config(|c| {
                c.share_max_resolution = res;
                c.share_fps = fps;
                c.share_max_bitrate_kbps = max_bitrate;
                c.share_codec = codec;
                c.share_audio = audio;
            });
            self.send(Command::ApplyShareSettings);
        }
    }
}

pub(super) fn codec_choice_label(
    choice: ShareCodec,
    encodable: &[call_video::VideoCodec],
    peer_decoders: Option<&[call_video::VideoCodec]>,
) -> String {
    let Some(vc) = choice.video_codec() else {
        return choice.label().to_string();
    };
    if !encodable.contains(&vc) {
        return format!("{} (not on this PC)", choice.label());
    }
    if let Some(peer) = peer_decoders
        && !peer.contains(&vc)
    {
        return format!("{} (peer unsupported)", choice.label());
    }
    choice.label().to_string()
}

/// A 0–200% gain slider.
pub(super) fn volume_slider(ui: &mut egui::Ui, value: &mut f32) -> egui::Response {
    ui.add(
        egui::Slider::new(value, 0.0..=2.0)
            .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
            .custom_parser(|s| {
                s.trim()
                    .trim_end_matches('%')
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .map(|v| v / 100.0)
            }),
    )
}

/// The "Share audio" toggle, in settings and in the share picker.
pub(super) fn share_audio_checkbox(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    ui.checkbox(on, "Share audio").on_hover_text(
        "Also send what you share plays: a window's app, or for a whole screen every \
         sound except this call. Needs Windows 11.",
    )
}

/// The "hide call-app from my share" toggle, in settings and in the call menu.
pub(super) fn hide_self_checkbox(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    ui.checkbox(on, "Hide call-app from my screen share").on_hover_text(
        "While you share a whole screen and they share theirs, keep this window out of \
         your share so they don't see their own screen mirrored back. It also hides the \
         window from other recorders (e.g. OBS) during that time.",
    )
}

/// Our own id for the avatar color, so it matches what friends see.
fn state_id(app: &App) -> String {
    app.shared.state().my_id.clone().unwrap_or_default()
}

fn empty_contacts(ui: &mut egui::Ui) {
    ui.add_space(10.0);
    ui.vertical_centered(|ui| {
        widgets::icon(ui, Icon::UserPlus, 36.0, theme::TEXT_DISABLED);
        ui.add_space(4.0);
        ui.label(RichText::new("No contacts yet").strong().color(theme::TEXT));
        ui.add(
            egui::Label::new(
                RichText::new(
                    "During a call, press \"Save contact\" to call that friend again later without an invite code.",
                )
                .size(theme::SIZE_SMALL)
                .color(theme::TEXT_WEAK),
            )
            .halign(Align::Center)
            .wrap(),
        );
    });
    ui.add_space(10.0);
}

/// A device dropdown with "System default" first. Returns true if the choice changed.
fn device_combo(
    ui: &mut egui::Ui,
    id: &str,
    label_id: egui::Id,
    label: &str,
    value: &mut Option<String>,
    devices: &[String],
    system_default: Option<&str>,
) -> bool {
    let before = value.clone();
    // Name the current default, which follows Windows when it changes.
    let default_label = match system_default {
        Some(d) => format!("System default ({d})"),
        None => "System default".to_string(),
    };
    let selected = value.clone().unwrap_or_else(|| default_label.clone());
    let resp = egui::ComboBox::from_id_salt(ui.scope_id().with(id))
        .selected_text(selected)
        .truncate()
        .show_ui(ui, |ui| {
            ui.selectable_value(value, None, default_label.as_str());
            for d in devices {
                ui.selectable_value(value, Some(d.clone()), d.as_str());
            }
            // A saved device that is currently unplugged stays selectable.
            if let Some(v) = before.as_ref().filter(|v| !devices.contains(v)) {
                ui.selectable_value(value, Some(v.clone()), format!("{v} (not found)"));
            }
        });
    let shown = value.clone().unwrap_or(default_label);
    // labelled_by links the visible label; the explicit name below also carries the value.
    resp.response.labelled_by(label_id).widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::ComboBox, true, format!("{label}: {shown}"))
    });
    *value != before
}
