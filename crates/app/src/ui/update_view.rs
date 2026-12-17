//! The "Updates" section of the settings sheet. The home screen's one-line
//! update strip lives in `home.rs`.

use eframe::egui::{self, RichText, Ui};

use super::App;
use super::kit::{self, Palette, Tone};
use super::widgets::{self, Icon};
use crate::config::UpdateChannel;
use crate::update::{Status, current_version};

impl App {
    /// Close the window; `main` starts the installed version after shutdown.
    pub(super) fn restart_into_update(&self, ctx: &egui::Context) {
        self.updater.request_restart();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    pub(super) fn update_settings(&mut self, ui: &mut Ui, pal: &Palette) {
        let status = self.updater.status();
        let current = current_version();
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("Version {current}")).color(pal.text));
            if !current.pre.is_empty() {
                kit::dot_label(ui, pal.warn, "Beta", pal.warn);
            }
        });

        let mut channel = self.shared.config().update_channel;
        let prev_channel = channel;
        let can_switch = !matches!(status, Status::Downloading { .. });
        let channel_hint = match channel {
            UpdateChannel::Stable if !current.pre.is_empty() => {
                "Stable releases only. You'll switch back to stable when a newer stable version ships."
            }
            UpdateChannel::Stable => "Only stable releases.",
            UpdateChannel::Beta => {
                "Includes pre-releases so you can test new changes before they go to stable."
            }
        };
        super::settings::responsive_row(ui, pal, "Update channel", 112.0, 148.0, |ui| {
            let labels: Vec<String> = UpdateChannel::ALL.iter().map(|c| c.label().to_string()).collect();
            let on = UpdateChannel::ALL.iter().position(|&c| c == channel);
            ui.add_enabled_ui(can_switch, |ui| {
                if let Some(i) = kit::segmented_tip(
                    ui,
                    pal,
                    "Update channel",
                    &labels,
                    on,
                    channel_hint,
                    Some("Can't switch while an update downloads."),
                ) {
                    channel = UpdateChannel::ALL[i];
                }
            });
        });
        if channel != prev_channel {
            self.shared.edit_config(|c| c.update_channel = channel);
            self.update_dismissed = None;
            self.updater.on_channel_changed();
        }
        let mut auto = self.shared.config().auto_update;
        if kit::switch(ui, pal, &mut auto, "Install updates automatically")
            .on_hover_text(
                "Checks every few hours and installs in the background, never during a call. \
                 The new version runs the next time you start the app.",
            )
            .changed()
        {
            self.shared.edit_config(|c| c.auto_update = auto);
            if auto && !status.is_busy() {
                self.updater.check(true);
            }
        }

        match &status {
            Status::Idle => {}
            Status::Checking => {
                ui.horizontal(|ui| {
                    widgets::spinner(ui, 14.0, pal.accent_text);
                    ui.label(kit::weak(pal, "Checking for updates…"));
                });
            }
            Status::UpToDate => {
                kit::status(ui, pal.go_text, Icon::Check, "You're on the latest version.");
            }
            Status::Available(rel) => {
                kit::status(ui, pal.accent_text, Icon::Info, &format!("Version {} is available.", rel.version));
                if kit::button(ui, pal, Tone::Accent, None, "Install update", egui::vec2(0.0, 32.0)).clicked() {
                    // Undo an earlier "Later", so Home shows when it's ready to restart.
                    self.update_dismissed = None;
                    self.updater.install_available();
                }
            }
            Status::Downloading { version, progress } => {
                ui.horizontal(|ui| {
                    widgets::spinner(ui, 14.0, pal.accent_text);
                    ui.label(kit::weak(pal, format!("Downloading {version}… {:.0}%", progress * 100.0)));
                });
                kit::progress_bar(ui, pal, "update_dl", *progress);
            }
            Status::Installed(version) => {
                kit::status(ui, pal.go_text, Icon::Check, &format!("Version {version} is installed."));
                if kit::button(ui, pal, Tone::Accent, None, "Restart now", egui::vec2(0.0, 32.0)).clicked() {
                    self.restart_into_update(ui.ctx());
                }
            }
            Status::Failed { error, page_url } => {
                kit::status(ui, pal.stop_text, Icon::Warning, "Couldn't update.");
                kit::hint(ui, pal, error);
                if let Some(url) = page_url {
                    ui.hyperlink_to("Download it from the release page", url);
                }
            }
        }

        let can_check = !status.is_busy() && !matches!(status, Status::Installed(_));
        if ui
            .add_enabled_ui(can_check, |ui| {
                kit::button(ui, pal, Tone::Plain, Some(Icon::Refresh), "Check for updates", egui::vec2(0.0, 32.0))
            })
            .inner
            .clicked()
        {
            self.updater.check(auto);
        }
    }
}
