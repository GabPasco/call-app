//! Home screen (name, invite, join, contacts) and the settings tab.

use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Layout, RichText, Vec2};

use super::{App, theme, widgets};
use crate::call::logic::{normalize_target, short_id};
use crate::call::{Command, Phase, UiState};
use crate::config::{SHARE_FPS_CHOICES, ShareResolution};

const CONTENT_MAX_WIDTH: f32 = 900.0;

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

impl App {
    pub(super) fn home(&mut self, ui: &mut egui::Ui, state: &UiState) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(8.0);
                centered_column(ui, CONTENT_MAX_WIDTH, |ui| {
                    match &state.phase {
                        Phase::Failed { error } => {
                            widgets::card(ui, |ui| {
                                widgets::card_title(ui, "Couldn't connect to the network");
                                ui.label(RichText::new(error).color(theme::RED_HI));
                                widgets::hint(
                                    ui,
                                    "Check your internet connection, then try again.",
                                );
                                if widgets::primary_button(ui, "Retry").clicked() {
                                    self.send(Command::Retry);
                                }
                            });
                            ui.add_space(12.0);
                        }
                        Phase::Starting => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    RichText::new("Connecting to the network…")
                                        .color(theme::TEXT_WEAK),
                                );
                            });
                            ui.add_space(8.0);
                        }
                        _ => {}
                    }

                    let wide = ui.available_width() >= 720.0;
                    if wide {
                        ui.columns(2, |cols| {
                            cols[0].vertical(|ui| self.left_column(ui, state));
                            cols[1].vertical(|ui| self.contacts_card(ui, state));
                        });
                    } else {
                        self.left_column(ui, state);
                        ui.add_space(12.0);
                        self.contacts_card(ui, state);
                    }
                    ui.add_space(16.0);
                });
            });
    }

    fn left_column(&mut self, ui: &mut egui::Ui, state: &UiState) {
        self.name_card(ui);
        ui.add_space(12.0);
        self.invite_card(ui, state);
        ui.add_space(12.0);
        self.join_card(ui, state);
    }

    fn name_card(&mut self, ui: &mut egui::Ui) {
        widgets::card(ui, |ui| {
            widgets::card_title(ui, "Your name");
            widgets::hint(ui, "Shown to the people you call.");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.name_edit)
                    .hint_text("Display name")
                    .char_limit(48)
                    .desired_width(f32::INFINITY),
            );
            if resp.lost_focus() {
                let name = self.name_edit.trim().to_string();
                if name.is_empty() {
                    self.name_edit = self.shared.config().display_name.clone();
                } else if name != self.shared.config().display_name {
                    self.shared.edit_config(|c| c.display_name = name.clone());
                    self.name_edit = name;
                }
            }
        });
    }

    fn invite_card(&mut self, ui: &mut egui::Ui, state: &UiState) {
        widgets::card(ui, |ui| {
            widgets::card_title(ui, "Invite a friend");
            match &state.ticket {
                Some(ticket) => {
                    let copied = self
                        .copied_at
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                    let label = if copied {
                        "Copied ✓"
                    } else {
                        "Copy invite code"
                    };
                    if widgets::primary_button(ui, label).clicked() {
                        ui.ctx().copy_text(ticket.clone());
                        self.copied_at = Some(Instant::now());
                    }
                    if copied {
                        ui.ctx().request_repaint_after(Duration::from_millis(250));
                    }
                    widgets::hint(
                        ui,
                        "Send this code to your friend (Discord, WhatsApp…). They paste it under Join. \
                         Anyone with the code can call you while the app is open.",
                    );
                    let preview: String = ticket.chars().take(42).collect();
                    ui.label(
                        RichText::new(format!("{preview}…"))
                            .monospace()
                            .size(11.5)
                            .color(theme::TEXT_WEAK),
                    )
                    .on_hover_text(ticket.as_str());
                }
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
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

    fn join_card(&mut self, ui: &mut egui::Ui, state: &UiState) {
        widgets::card(ui, |ui| {
            widgets::card_title(ui, "Join");
            widgets::hint(ui, "Paste the invite code your friend sent you.");
            let mut submit = false;
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 90.0).max(120.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.join_input)
                        .hint_text("Invite code")
                        .desired_width(w),
                );
                if resp.changed() {
                    self.join_error = None;
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                let can_call = state.phase == Phase::Idle;
                if ui
                    .add_enabled(
                        can_call,
                        egui::Button::new(RichText::new("Call").strong())
                            .min_size(Vec2::new(76.0, 30.0)),
                    )
                    .clicked()
                {
                    submit = true;
                }
            });
            if submit {
                self.submit_join(state);
            }
            if let Some(e) = &self.join_error {
                ui.label(RichText::new(e).color(theme::RED_HI).size(12.5));
            }
        });
    }

    fn submit_join(&mut self, state: &UiState) {
        match normalize_target(&self.join_input) {
            Err(e) => self.join_error = Some(e.to_string()),
            Ok(target) => {
                if state.ticket.as_deref() == Some(target.as_str())
                    || state.my_id.as_deref() == Some(target.as_str())
                {
                    self.join_error =
                        Some("That's your own invite code. Send it to your friend instead.".into());
                    return;
                }
                if state.phase != Phase::Idle {
                    self.join_error = Some("Not ready to call yet.".into());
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
                self.send(Command::Dial { target, label });
            }
        }
    }

    fn contacts_card(&mut self, ui: &mut egui::Ui, state: &UiState) {
        let contacts = self.shared.config().contacts.clone();
        widgets::card(ui, |ui| {
            widgets::card_title(ui, "Contacts");
            if contacts.is_empty() {
                widgets::hint(
                    ui,
                    "No contacts yet. During a call, press \"Save contact\" to call that friend \
                     again later without an invite code.",
                );
                return;
            }
            let can_call = state.phase == Phase::Idle;
            for c in &contacts {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    widgets::avatar(ui, &c.name, &c.id, 32.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(RichText::new(&c.name).strong());
                        ui.label(
                            RichText::new(short_id(&c.id))
                                .monospace()
                                .size(11.0)
                                .color(theme::TEXT_WEAK),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let confirming = self.confirm_remove.as_deref() == Some(c.id.as_str());
                        if confirming {
                            if widgets::red_button(ui, "Remove", 0.0).clicked() {
                                self.shared.edit_config(|cfg| cfg.remove_contact(&c.id));
                                self.confirm_remove = None;
                            }
                            if widgets::button(ui, "Keep").clicked() {
                                self.confirm_remove = None;
                            }
                        } else {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("✕").color(theme::TEXT_WEAK))
                                        .frame(false),
                                )
                                .on_hover_text("Remove contact")
                                .clicked()
                            {
                                self.confirm_remove = Some(c.id.clone());
                            }
                            ui.add_enabled_ui(can_call, |ui| {
                                if widgets::green_button(ui, "Call", 64.0).clicked() {
                                    self.send(Command::Dial {
                                        target: c.id.clone(),
                                        label: c.name.clone(),
                                    });
                                }
                            });
                        }
                    });
                });
            }
        });
    }

    // ------------------------------------------------------------ settings

    pub(super) fn settings(&mut self, ui: &mut egui::Ui, state: &UiState) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(8.0);
                centered_column(ui, 620.0, |ui| {
                    widgets::card(ui, |ui| {
                        widgets::card_title(ui, "Audio");
                        self.audio_settings(ui);
                    });
                    ui.add_space(12.0);
                    widgets::card(ui, |ui| {
                        widgets::card_title(ui, "Privacy");
                        let mut only = self.shared.config().only_contacts_can_call;
                        if ui
                            .checkbox(&mut only, "Only contacts can call me")
                            .changed()
                        {
                            self.shared.edit_config(|c| c.only_contacts_can_call = only);
                        }
                        widgets::hint(ui, "Calls from anyone else are declined automatically.");
                    });
                    ui.add_space(12.0);
                    widgets::card(ui, |ui| {
                        widgets::card_title(ui, "Screen sharing");
                        self.share_settings(ui);
                    });
                    ui.add_space(12.0);
                    widgets::card(ui, |ui| {
                        widgets::card_title(ui, "Identity");
                        match &state.my_id {
                            Some(id) => {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(id)
                                            .monospace()
                                            .size(12.0)
                                            .color(theme::TEXT_WEAK),
                                    );
                                });
                                if widgets::button(ui, "Copy my id").clicked() {
                                    ui.ctx().copy_text(id.clone());
                                }
                                widgets::hint(
                                    ui,
                                    "Contacts can call you by this id, without an invite code.",
                                );
                            }
                            None => widgets::hint(ui, "Not connected yet."),
                        }
                        widgets::hint(
                            ui,
                            &format!("Settings file: {}", self.shared.store.path().display()),
                        );
                    });
                    ui.add_space(16.0);
                });
            });
    }

    /// Device pickers, noise suppression and volume. Also used from the in-call menu.
    pub(super) fn audio_settings(&mut self, ui: &mut egui::Ui) {
        let (mut input, mut output, mut denoise, mut volume) = {
            let c = self.shared.config();
            (
                c.input_device.clone(),
                c.output_device.clone(),
                c.denoise,
                c.output_volume,
            )
        };

        let (inputs, outputs, error) = match &self.devices.value {
            Some(Ok(d)) => (d.inputs.clone(), d.outputs.clone(), None),
            Some(Err(e)) => (Vec::new(), Vec::new(), Some(e.clone())),
            None => (Vec::new(), Vec::new(), None),
        };

        let mut devices_changed = false;
        egui::Grid::new("audio_settings")
            .num_columns(2)
            .spacing([12.0, 10.0])
            .show(ui, |ui| {
                ui.label("Microphone");
                devices_changed |= device_combo(ui, "mic_combo", &mut input, &inputs);
                ui.end_row();
                ui.label("Speaker");
                devices_changed |= device_combo(ui, "speaker_combo", &mut output, &outputs);
                ui.end_row();
                ui.label("Volume");
                let resp = ui.add(
                    egui::Slider::new(&mut volume, 0.0..=2.0)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                );
                if resp.changed() {
                    self.shared.config().output_volume = volume;
                    self.send(Command::ApplyAudioSettings);
                }
                if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                    self.shared.edit_config(|c| c.output_volume = volume);
                }
                ui.end_row();
            });

        ui.horizontal(|ui| {
            if ui.checkbox(&mut denoise, "Noise suppression").changed() {
                self.shared.edit_config(|c| c.denoise = denoise);
                self.send(Command::ApplyAudioSettings);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.devices.loading {
                    ui.spinner();
                } else if ui.button("Refresh devices").clicked() {
                    let ctx = ui.ctx().clone();
                    self.refresh_devices(&ctx);
                }
            });
        });
        if let Some(e) = error {
            ui.label(
                RichText::new(format!("Couldn't list audio devices: {e}"))
                    .color(theme::RED_HI)
                    .size(12.5),
            );
        }

        if devices_changed {
            self.shared.edit_config(|c| {
                c.input_device = input;
                c.output_device = output;
            });
            self.send(Command::RestartAudio);
        }
    }

    fn share_settings(&mut self, ui: &mut egui::Ui) {
        let (mut res, mut fps) = {
            let c = self.shared.config();
            (c.share_max_resolution, c.share_fps)
        };
        let before = (res, fps);
        egui::Grid::new("share_settings")
            .num_columns(2)
            .spacing([12.0, 10.0])
            .show(ui, |ui| {
                ui.label("Max resolution");
                egui::ComboBox::from_id_salt("share_res")
                    .selected_text(res.label())
                    .show_ui(ui, |ui| {
                        for r in ShareResolution::ALL {
                            ui.selectable_value(&mut res, r, r.label());
                        }
                    });
                ui.end_row();
                ui.label("Frame rate");
                egui::ComboBox::from_id_salt("share_fps")
                    .selected_text(format!("{fps} fps"))
                    .show_ui(ui, |ui| {
                        for f in SHARE_FPS_CHOICES {
                            ui.selectable_value(&mut fps, f, format!("{f} fps"));
                        }
                    });
                ui.end_row();
            });
        widgets::hint(
            ui,
            "Used the next time you start sharing. Lower values help on slow connections.",
        );
        if (res, fps) != before {
            self.shared.edit_config(|c| {
                c.share_max_resolution = res;
                c.share_fps = fps;
            });
        }
    }
}

/// A device dropdown with "System default" first. Returns true if the choice changed.
fn device_combo(
    ui: &mut egui::Ui,
    id: &str,
    value: &mut Option<String>,
    devices: &[String],
) -> bool {
    let before = value.clone();
    let selected = value.clone().unwrap_or_else(|| "System default".into());
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected)
        .truncate()
        .show_ui(ui, |ui| {
            ui.selectable_value(value, None, "System default");
            for d in devices {
                ui.selectable_value(value, Some(d.clone()), d.as_str());
            }
            // A saved device that is currently unplugged stays selectable.
            if let Some(v) = before.as_ref().filter(|v| !devices.contains(v)) {
                ui.selectable_value(value, Some(v.clone()), format!("{v} (not found)"));
            }
        });
    *value != before
}
