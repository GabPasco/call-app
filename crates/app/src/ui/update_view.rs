//! Update banner on the home screen and the "Updates" settings card.

use eframe::egui::{self, Align, Layout, RichText};

use super::widgets::{Icon, Kind};
use super::{App, theme, widgets};
use crate::update::{Status, current_version};

impl App {
    /// Close the window; `main` starts the installed version after shutdown.
    fn restart_into_update(&self, ctx: &egui::Context) {
        self.updater.request_restart();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// A banner when an update is ready, downloading, or waiting to be installed.
    pub(super) fn update_banner(&mut self, ui: &mut egui::Ui) {
        let status = self.updater.status();
        let version = match &status {
            Status::Available(rel) => &rel.version,
            Status::Downloading { version, .. } | Status::Installed(version) => version,
            _ => return,
        };
        if self.update_dismissed.as_ref() == Some(version) {
            return;
        }
        let version = version.clone();
        widgets::banner(ui, theme::ACCENT.linear_multiply(0.22), |ui| {
            ui.horizontal(|ui| {
                match &status {
                    Status::Downloading { progress, .. } => {
                        widgets::spinner(ui, 16.0, theme::ACCENT_HI);
                        ui.label(
                            RichText::new(format!(
                                "Downloading call-app {version}… {:.0}%",
                                progress * 100.0
                            ))
                            .color(theme::TEXT_WEAK),
                        );
                        return;
                    }
                    Status::Installed(_) => {
                        widgets::icon(ui, Icon::Check, 18.0, theme::GREEN_TEXT);
                        ui.label(
                            RichText::new(format!(
                                "call-app {version} is installed. Restart to start using it."
                            ))
                            .color(theme::TEXT),
                        );
                    }
                    _ => {
                        widgets::icon(ui, Icon::Info, 18.0, theme::ACCENT_HI);
                        ui.label(
                            RichText::new(format!("call-app {version} is available."))
                                .color(theme::TEXT),
                        );
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::btn(ui, Kind::Ghost, None, "Later").clicked() {
                        self.update_dismissed = Some(version.clone());
                    }
                    if matches!(status, Status::Installed(_)) {
                        if widgets::btn(ui, Kind::Primary, None, "Restart now").clicked() {
                            self.restart_into_update(ui.ctx());
                        }
                    } else if widgets::btn(ui, Kind::Primary, None, "Update").clicked() {
                        self.updater.install_available();
                    }
                });
            });
        });
        ui.add_space(theme::GAP);
    }

    pub(super) fn update_settings(&mut self, ui: &mut egui::Ui) {
        let status = self.updater.status();
        ui.label(RichText::new(format!("Version {}", current_version())).color(theme::TEXT));
        ui.add_space(4.0);
        let mut auto = self.shared.config().auto_update;
        if ui
            .checkbox(&mut auto, "Install updates automatically")
            .changed()
        {
            self.shared.edit_config(|c| c.auto_update = auto);
            if auto && !status.is_busy() {
                self.updater.check(true);
            }
        }
        widgets::hint(
            ui,
            "Checks for a new version every few hours and installs it in the background, \
             never during a call. It runs the next time you start the app.",
        );
        ui.add_space(8.0);

        ui.horizontal_wrapped(|ui| match &status {
            Status::Idle => {}
            Status::Checking => {
                widgets::spinner(ui, 14.0, theme::ACCENT_HI);
                widgets::hint(ui, "Checking for updates…");
            }
            Status::UpToDate => {
                widgets::status_line(
                    ui,
                    Icon::Check,
                    theme::GREEN_TEXT,
                    "You're on the latest version.",
                );
            }
            Status::Available(rel) => {
                widgets::status_line(
                    ui,
                    Icon::Info,
                    theme::ACCENT_HI,
                    &format!("Version {} is available.", rel.version),
                );
                if widgets::btn(ui, Kind::Primary, None, "Install update").clicked() {
                    self.updater.install_available();
                }
            }
            Status::Downloading { version, progress } => {
                widgets::spinner(ui, 14.0, theme::ACCENT_HI);
                widgets::hint(
                    ui,
                    &format!("Downloading {version}… {:.0}%", progress * 100.0),
                );
            }
            Status::Installed(version) => {
                widgets::status_line(
                    ui,
                    Icon::Check,
                    theme::GREEN_TEXT,
                    &format!("Version {version} is installed."),
                );
                if widgets::btn(ui, Kind::Primary, None, "Restart now").clicked() {
                    self.restart_into_update(ui.ctx());
                }
            }
            Status::Failed { error, page_url } => {
                ui.vertical(|ui| {
                    widgets::status_line(ui, Icon::Warning, theme::RED_TEXT, "Couldn't update.");
                    ui.add(
                        egui::Label::new(
                            RichText::new(error)
                                .size(theme::SIZE_SMALL)
                                .color(theme::TEXT_WEAK),
                        )
                        .wrap(),
                    );
                    if let Some(url) = page_url {
                        ui.hyperlink_to("Download it from the release page", url);
                    }
                });
            }
        });

        let can_check = !status.is_busy() && !matches!(status, Status::Installed(_));
        ui.add_space(4.0);
        if ui
            .add_enabled_ui(can_check, |ui| {
                widgets::btn(ui, Kind::Secondary, None, "Check for updates")
            })
            .inner
            .clicked()
        {
            self.updater.check(auto);
        }
    }
}
