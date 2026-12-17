//! The settings sheet: every option of the app in four tabs (General, Audio,
//! Sharing, About), opened from the sliders button or Ctrl+, on any screen
//! (also during a call). Explanations live in tooltips to keep each tab short.

use eframe::egui::{self, RichText, Ui, vec2};

use super::home::NAME_MAX;
use super::kit::{self, Palette, Tone};
use super::widgets::{self, Icon};
use super::{App, keys, shortcut_text};
use crate::call::logic::short_id;
use crate::call::{CallInfo, Command, UiState};
use crate::config::{
    SHARE_BITRATE_CHOICES, SHARE_FPS_CHOICES, ShareCodec, ShareResolution, ThemeMode,
    share_bitrate_hint, share_bitrate_label,
};

/// Width of the labels left of a dropdown or slider.
const LABEL_W: f32 = 112.0;

/// The settings sheet's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Audio,
    Sharing,
    About,
}

impl SettingsTab {
    pub const ALL: [SettingsTab; 4] = [Self::General, Self::Audio, Self::Sharing, Self::About];

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Audio => "Audio",
            Self::Sharing => "Sharing",
            Self::About => "About",
        }
    }
}

impl App {
    /// Open the settings sheet on `tab`.
    pub(super) fn open_settings(&mut self, tab: SettingsTab) {
        self.settings_tab = tab;
        if !self.settings_open {
            self.toggle_settings();
        }
    }

    pub(super) fn toggle_settings(&mut self) {
        self.settings_open = !self.settings_open;
        if self.settings_open {
            self.picker_open = false;
            self.invite_open = false;
            self.rename_contact = None;
        }
    }

    pub(super) fn settings_sheet(&mut self, ctx: &egui::Context, state: &UiState) {
        let pal = kit::palette(ctx);
        let width = kit::sheet_width(ctx, 460.0);
        let max_h = (kit::sheet_bounds(ctx).height() - 150.0).max(160.0);
        let call = state.call.clone().filter(|_| state.phase.is_in_call());
        let mut close = false;
        let resp = kit::sheet(ctx, pal, "settings", width, |ui| {
            close |= kit::sheet_header(ui, pal, "Settings", Some("Saved automatically"));
            let labels: Vec<String> = SettingsTab::ALL.iter().map(|t| t.label().to_string()).collect();
            let current = SettingsTab::ALL.iter().position(|&t| t == self.settings_tab).unwrap_or(0);
            if let Some(i) = kit::tabs(ui, pal, "Settings section", &labels, current) {
                let next = SettingsTab::ALL[i];
                if next != self.settings_tab {
                    if self.settings_tab == SettingsTab::General {
                        self.commit_name();
                    }
                    self.settings_tab = next;
                    self.settings_tab_switched_at = Some(ctx.input(|i| i.time));
                }
            }
            ui.add_space(8.0);
            // A thin bar that stays visible, so a tab that scrolls says so.
            ui.spacing_mut().scroll = egui::style::ScrollStyle::thin();
            // Same height on every tab, so the sheet doesn't jump when switching.
            egui::ScrollArea::vertical()
                .id_salt(self.settings_tab.label())
                .max_height(max_h)
                .min_scrolled_height(max_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Only fade tab content when switching tabs inside an already-open sheet;
                    // driven by egui's frame clock (`input.time`) for frame accuracy and testability.
                    if let Some(at) = self.settings_tab_switched_at {
                        if !kit::motion_on(ui) {
                            self.settings_tab_switched_at = None;
                        } else {
                            let now = ctx.input(|i| i.time);
                            let raw = ((now - at) as f32 / 0.12).clamp(0.0, 1.0);
                            if raw < 1.0 {
                                ctx.request_repaint();
                                ui.multiply_opacity(0.25 + 0.75 * kit::ease_out_cubic(raw));
                            } else {
                                self.settings_tab_switched_at = None;
                            }
                        }
                    }
                    // Inner breathing room so focus rings on left-aligned controls never clip.
                    egui::Frame::new().inner_margin(egui::Margin::symmetric(5, 4)).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        match self.settings_tab {
                            SettingsTab::General => {
                                self.you_section(ui, pal, state);
                                gap(ui, pal);
                                kit::section(ui, pal, "Appearance");
                                self.appearance_settings(ui, pal);
                                gap(ui, pal);
                                kit::section(ui, pal, "Calls & window");
                                self.window_settings(ui, pal);
                                gap(ui, pal);
                                kit::section(ui, pal, "Startup");
                                self.startup_settings(ui, pal);
                            }
                            SettingsTab::Audio => {
                                self.audio_settings(ui, pal, call.as_ref());
                                gap(ui, pal);
                                kit::section(ui, pal, "Sounds");
                                self.sound_settings(ui, pal);
                            }
                            SettingsTab::Sharing => self.share_settings(ui, pal, call.as_ref()),
                            SettingsTab::About => {
                                kit::section(ui, pal, "Updates");
                                self.update_settings(ui, pal);
                                gap(ui, pal);
                                kit::section(ui, pal, "Diagnostics");
                                self.diagnostics_settings(ui, pal);
                                gap(ui, pal);
                                kit::section(ui, pal, "Keyboard shortcuts");
                                shortcuts_list(ui, pal);
                            }
                        }
                    });
                });
        });
        if resp.should_close() || close {
            self.settings_open = false;
            self.settings_tab_switched_at = None;
        }
    }

    /// Call every frame: keeps the sheet's name field in step with the saved
    /// name when the sheet opens, and saves an edit however the sheet closes
    /// (Esc and Ctrl+, close it before the field sees it lose focus).
    pub(super) fn sync_settings_name(&mut self) {
        if self.settings_open && !self.settings_shown {
            self.name_edit = self.shared.config().display_name.clone();
            self.editing_name = false;
            self.settings_tab_switched_at = None;
        } else if !self.settings_open && self.settings_shown {
            self.commit_name();
            self.settings_tab_switched_at = None;
        }
        self.settings_shown = self.settings_open;
    }

    /// Name and the id contacts call us by.
    fn you_section(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState) {
        kit::section(ui, pal, "You");
        kit::row(ui, pal, "Name", LABEL_W, |ui| {
            let w = ui.available_width();
            let te = kit::field_limited(ui, pal, &mut self.name_edit, "Your name", w, false, "Your name", Some(NAME_MAX))
                .on_hover_text("What friends see when you call them.");
            if te.lost_focus() {
                // Esc reverts the edit without saving or closing Settings (matching Home).
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    self.name_edit = self.shared.config().display_name.clone();
                } else {
                    self.commit_name();
                }
            }
        });
        responsive_row(ui, pal, "Your ID", LABEL_W, 192.0, |ui| {
            ui.horizontal(|ui| match &state.my_id {
                Some(id) => {
                    ui.label(RichText::new(short_id(id)).monospace().color(pal.text)).on_hover_text(id);
                    let copied = self.flash.active(ui.ctx(), "id");
                    let (tone, icon, label) = if copied {
                        (Tone::Go, Icon::Check, "Copied")
                    } else {
                        (Tone::Plain, Icon::Copy, "Copy")
                    };
                    if kit::button(ui, pal, tone, Some(icon), label, vec2(copy_button_w(ui, "Copy"), 30.0))
                        .on_hover_text("Saved contacts can call you with your ID, without an invite code.")
                        .clicked()
                    {
                        ui.ctx().copy_text(id.clone());
                        self.flash.set("id");
                    }
                }
                None => {
                    ui.label(kit::weak(pal, "Shows up once you're online."));
                }
            });
        });
    }

    /// Devices, volumes and noise suppression; per-person volumes in a call.
    fn audio_settings(&mut self, ui: &mut Ui, pal: &Palette, call: Option<&CallInfo>) {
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
        // Remember the level to restore after a mute, but not mid-drag: dragging
        // down to 0 % then unmuting brings back the level from before the drag.
        let settled = ui.ctx().dragged_id().is_none();
        if settled && volume > 0.01 {
            self.saved_voice_volume = volume;
        }
        if settled && share_volume > 0.01 {
            self.saved_share_volume = share_volume;
        }
        // Cheap Arc clone of the watcher's snapshot; it updates on hot-plug by itself.
        let devices = self.devices.clone();
        let mut devices_changed = false;
        kit::section(ui, pal, "Devices");
        kit::row(ui, pal, "Microphone", LABEL_W, |ui| {
            ui.spacing_mut().combo_width = ui.available_width();
            devices_changed |= device_combo(ui, "mic_combo", "Microphone", &mut input, &devices.inputs, devices.default_input.as_deref());
        });
        if let Some(info) = call {
            kit::row(ui, pal, "Mic level", LABEL_W, |ui| {
                let meter_r = kit::meter(ui, pal, info.input_level, info.muted).on_hover_text(if info.muted {
                    "Live microphone level (you're muted, so nobody hears it)."
                } else {
                    "Live microphone level."
                });
                // Keep the meter animating at 20 fps while speech or decay is active (even when muted).
                if info.input_level >= 0.02 || kit::level_active(ui, meter_r.id) {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
                }
            });
        }
        kit::row(ui, pal, "Speaker", LABEL_W, |ui| {
            ui.spacing_mut().combo_width = ui.available_width();
            devices_changed |= device_combo(ui, "speaker_combo", "Speaker", &mut output, &devices.outputs, devices.default_output.as_deref());
        });
        if kit::switch(ui, pal, &mut denoise, "Noise suppression")
            .on_hover_text("Removes steady background noise like fans and keyboards from your microphone.")
            .changed()
        {
            self.shared.edit_config(|c| c.denoise = denoise);
            self.send(Command::ApplyAudioSettings);
        }
        if self.devices_gen == 0 {
            ui.horizontal(|ui| {
                widgets::spinner(ui, 14.0, pal.accent_text);
                ui.label(kit::weak(pal, "Looking for devices…"));
            });
        } else if kit::button(ui, pal, Tone::Plain, Some(Icon::Refresh), "Refresh devices", vec2(0.0, 30.0))
            .on_hover_text("Devices you plug in show up on their own; this checks again now.")
            .clicked()
        {
            self.refresh_devices();
        }
        if devices_changed {
            self.shared.edit_config(|c| {
                c.input_device = input;
                c.output_device = output;
            });
            self.send(Command::RestartAudio);
        }

        gap(ui, pal);
        kit::section(ui, pal, "Volume");
        kit::row(ui, pal, "Call volume", LABEL_W, |ui| {
            let muted = volume <= 0.001;
            let (icon, tip) = if muted {
                (Icon::VolumeOff, "Restore call volume")
            } else {
                (Icon::Volume, "Mute call volume")
            };
            if kit::round(ui, pal, icon, if muted { Tone::Stop } else { Tone::Ghost }, 28.0, tip, 0.0).clicked() {
                volume = if muted { self.saved_voice_volume.max(0.1) } else { 0.0 };
                self.shared.edit_config(|c| c.output_volume = volume);
                self.send(Command::ApplyAudioSettings);
            }
            let resp = volume_slider(ui, "Call volume", &mut volume);
            self.apply_volume(&resp, |c| c.output_volume = volume);
        });
        kit::row(ui, pal, "Shared sound", LABEL_W, |ui| {
            let muted = share_volume <= 0.001;
            let (icon, tip) = if muted {
                (Icon::VolumeOff, "Restore the sound friends share")
            } else {
                (Icon::Volume, "Mute the sound friends share")
            };
            if kit::round(ui, pal, icon, if muted { Tone::Stop } else { Tone::Ghost }, 28.0, tip, 0.0).clicked() {
                self.toggle_share_sound_mute();
                share_volume = self.shared.config().share_volume;
            }
            let resp = volume_slider(ui, "Shared sound volume", &mut share_volume)
                .on_hover_text("Volume of the sound a friend shares along with their screen.");
            self.apply_volume(&resp, |c| c.share_volume = share_volume);
        });

        // Per-person playback volume (0–200 %) while in a call.
        if let Some(info) = call
            && !info.peers.is_empty()
        {
            ui.add_space(4.0);
            ui.label(RichText::new(if info.is_group() { "People in this call" } else { "Their volume" }).strong().color(pal.text));
            for p in &info.peers {
                if settled && p.volume > 0.01 {
                    self.saved_peer_volumes.insert(p.id.clone(), p.volume);
                }
                ui.push_id(&p.id, |ui| {
                    kit::row(ui, pal, &p.name, LABEL_W, |ui| {
                        let mut vol = p.volume;
                        let muted = vol <= 0.001;
                        let (icon, tip) = if muted {
                            (Icon::VolumeOff, format!("Unmute {}", p.name))
                        } else {
                            (Icon::Volume, format!("Mute {} for you", p.name))
                        };
                        if kit::round(ui, pal, icon, if muted { Tone::Stop } else { Tone::Ghost }, 28.0, &tip, 0.0).clicked() {
                            self.toggle_peer_mute(p);
                        }
                        if volume_slider(ui, &format!("{} volume", p.name), &mut vol).changed() {
                            self.send(Command::SetPeerVolume { peer_id: p.id.clone(), volume: vol });
                        }
                    });
                });
            }
        }
    }

    /// Mute or unmute the sound friends share, remembering the volume.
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
    pub(super) fn apply_volume(&self, resp: &egui::Response, set: impl Fn(&mut crate::config::Config)) {
        if resp.changed() {
            set(&mut self.shared.config());
            self.send(Command::ApplyAudioSettings);
        }
        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
            self.shared.edit_config(set);
        }
    }

    /// Screen-share quality and sound. Applies live while sharing.
    fn share_settings(&mut self, ui: &mut Ui, pal: &Palette, call: Option<&CallInfo>) {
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
        // The same pills as the share picker; stack label above when narrow so 4K never clips.
        kit::section(ui, pal, "Quality");
        responsive_row(ui, pal, "Max resolution", LABEL_W, 212.0, |ui| {
            let labels: Vec<String> = ShareResolution::ALL.iter().map(|r| r.label().to_string()).collect();
            let on = ShareResolution::ALL.iter().position(|&r| r == res);
            if let Some(i) = kit::segmented(ui, pal, "Max resolution", &labels, on) {
                res = ShareResolution::ALL[i];
            }
        });
        responsive_row(ui, pal, "Frame rate", LABEL_W, 176.0, |ui| {
            let labels: Vec<String> = SHARE_FPS_CHOICES.iter().map(|f| format!("{f} fps")).collect();
            let on = SHARE_FPS_CHOICES.iter().position(|&f| f == fps);
            if let Some(i) = kit::segmented(ui, pal, "Frame rate", &labels, on) {
                fps = SHARE_FPS_CHOICES[i];
            }
        });
        kit::row(ui, pal, "Max bitrate", LABEL_W, |ui| {
            combo(ui, "share_bitrate", "Max bitrate", &share_bitrate_label(max_bitrate), |ui| {
                bitrate_choices(ui, &mut max_bitrate);
            })
            .on_hover_text(share_bitrate_hint());
        });
        kit::row(ui, pal, "Video codec", LABEL_W, |ui| {
            let shown = codec_choice_label(codec, &encodable, peer_decoders);
            combo(ui, "share_codec", "Video codec", &shown, |ui| {
                for c in ShareCodec::ALL {
                    ui.selectable_value(&mut codec, c, codec_choice_label(c, &encodable, peer_decoders));
                }
            })
            .on_hover_text("Auto picks the best codec both sides support (AV1 → HEVC → H.264).");
        });
        let enc_note = if hw {
            let names: Vec<&str> = encodable.iter().map(|c| c.name()).collect();
            format!("Hardware encoding available on this PC: {}.", names.join(", "))
        } else {
            format!(
                "No hardware video encoder found, so sharing uses software H.264 (up to {} fps).",
                call_video::SOFTWARE_MAX_FPS
            )
        };
        kit::hint(ui, pal, &enc_note);
        gap(ui, pal);
        kit::section(ui, pal, "Options");
        kit::switch(ui, pal, &mut audio, "Share sound").on_hover_text(SHARE_AUDIO_HINT);
        kit::switch(ui, pal, &mut hide, "Hide call-app from my screen share").on_hover_text(HIDE_SELF_HINT);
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

    fn window_settings(&mut self, ui: &mut Ui, pal: &Palette) {
        let ctx = ui.ctx().clone();
        let mut pin = self.always_on_top;
        if kit::switch(ui, pal, &mut pin, "Always on top").on_hover_text("Keeps the window floating above other apps.").changed() {
            self.set_always_on_top(&ctx, pin);
        }
        let mut stats = self.show_stats;
        let tip = format!(
            "Path, ping, loss, bitrate and frame rate over the call ({}).",
            shortcut_text(&ctx, &keys::STATS)
        );
        if kit::switch(ui, pal, &mut stats, "Show connection details in calls").on_hover_text(tip).changed() {
            self.set_show_stats(stats);
        }
        let mut only = self.shared.config().only_contacts_can_call;
        if kit::switch(ui, pal, &mut only, "Only contacts can call me")
            .on_hover_text("Calls from anyone else are declined automatically, even with your invite code.")
            .changed()
        {
            self.shared.edit_config(|c| c.only_contacts_can_call = only);
        }
        let mut reduce = self.shared.config().reduce_motion;
        if kit::switch(ui, pal, &mut reduce, "Reduce motion")
            .on_hover_text("Replaces the ringing ripples and interface animations with still visuals.")
            .changed()
        {
            self.shared.edit_config(|c| c.reduce_motion = reduce);
            ctx.request_repaint();
        }
    }

    /// Light, dark, or the OS's choice.
    fn appearance_settings(&mut self, ui: &mut Ui, pal: &Palette) {
        let ctx = ui.ctx().clone();
        responsive_row(ui, pal, "Theme", LABEL_W, 176.0, |ui| {
            let theme = self.shared.config().theme;
            let labels: Vec<String> = ThemeMode::ALL.iter().map(|t| t.label().to_string()).collect();
            let on = ThemeMode::ALL.iter().position(|&t| t == theme);
            if let Some(i) = kit::segmented_tip(
                ui,
                pal,
                "Theme",
                &labels,
                on,
                "System follows your computer's light or dark mode, also when it changes.",
                None,
            ) && ThemeMode::ALL[i] != theme
            {
                // `App::ui` hands the new preference to egui on the next pass.
                self.shared.edit_config(|c| c.theme = ThemeMode::ALL[i]);
                ctx.request_repaint();
            }
        });
    }

    /// Launch at sign-in and close to tray.
    fn startup_settings(&mut self, ui: &mut Ui, pal: &Palette) {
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
            // Nothing will start the app here, whatever the config says.
            State::Unsupported => (
                false,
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
        let launch_hint = if self.shared.config().close_to_tray {
            "Starts hidden in the tray, so contacts can reach you right away."
        } else {
            "Opens the window when you sign in, so contacts can reach you right away."
        };
        let changed = ui
            .add_enabled_ui(editable, |ui| {
                kit::switch(ui, pal, &mut launch, "Start call-app when I sign in")
                    .on_hover_text(launch_hint)
                    .on_disabled_hover_text(note.as_deref().unwrap_or(launch_hint))
            })
            .inner
            .changed();
        if changed {
            self.shared.edit_config(|c| c.launch_at_startup = launch);
            autostart::sync(launch, profile);
            let s = autostart::state(profile);
            ui.data_mut(|d| d.insert_temp(id, (s, now)));
        }
        if let Some(note) = note {
            kit::status(ui, pal.warn, Icon::Info, &note);
        }
        let mut tray = self.shared.config().close_to_tray;
        let tray_supported = cfg!(windows);
        let changed = ui
            .add_enabled_ui(tray_supported, |ui| {
                kit::switch(ui, pal, &mut tray, "Keep running in the tray when closed")
                    .on_hover_text(
                        "Closing the window keeps call-app reachable for incoming calls. Quit from the tray icon.",
                    )
                    .on_disabled_hover_text("Not available on this platform yet.")
            })
            .inner
            .changed();
        if changed {
            self.shared.edit_config(|c| c.close_to_tray = tray);
        }
        if !tray_supported {
            kit::hint(ui, pal, "Not available on this platform yet.");
        } else if self.tray_failed {
            kit::status(ui, pal.warn, Icon::Warning, "Couldn't create the tray icon; closing the window will quit.");
        }
    }

    fn sound_settings(&mut self, ui: &mut Ui, pal: &Palette) {
        let (mut ring, mut cues) = {
            let c = self.shared.config();
            (c.ringtone_enabled, c.sounds_enabled)
        };
        if kit::switch(ui, pal, &mut ring, "Ringtone for incoming calls").changed() {
            self.shared.edit_config(|c| c.ringtone_enabled = ring);
        }
        if kit::switch(ui, pal, &mut cues, "Sound effects")
            .on_hover_text(
                "Dialing, connected and ended, sharing started and stopped, mute and deafen, connection lost \
                 and back. Played at the call volume, and skipped while you're deafened.",
            )
            .changed()
        {
            self.shared.edit_config(|c| c.sounds_enabled = cues);
        }
    }

    fn diagnostics_settings(&mut self, ui: &mut Ui, pal: &Palette) {
        let mut logging = self.shared.config().call_logging;
        if kit::switch(ui, pal, &mut logging, "Save call diagnostic logs")
            .on_hover_text("Small per-call files with audio, screen-share and network stats. Never records audio or video.")
            .changed()
        {
            self.shared.edit_config(|c| c.call_logging = logging);
        }
        if self.shared.log_config.force_disabled {
            kit::status(ui, pal.warn, Icon::Info, "Disabled for this run via --no-call-log.");
        }
        let log_dir = self.shared.log_config.dir.display().to_string();
        let settings_file = self.shared.store.path().display().to_string();
        ui.horizontal_wrapped(|ui| {
            copy_path_button(ui, pal, &mut self.flash, "log_dir", "Copy log folder path", &log_dir);
            copy_path_button(ui, pal, &mut self.flash, "settings_file", "Copy settings file path", &settings_file);
        });
    }
}

/// A button that copies `path` (shown on hover), flashing "Copied".
fn copy_path_button(ui: &mut Ui, pal: &Palette, flash: &mut super::Flash, key: &'static str, label: &str, path: &str) {
    let copied = flash.active(ui.ctx(), key);
    let w = copy_button_w(ui, label);
    let (tone, icon, label) = if copied { (Tone::Go, Icon::Check, "Copied") } else { (Tone::Plain, Icon::Copy, label) };
    if kit::button(ui, pal, tone, Some(icon), label, vec2(w, 30.0)).on_hover_text(path).clicked() {
        ui.ctx().copy_text(path.to_string());
        flash.set(key);
    }
}

/// Width that fits a 30 px copy button with `label` or "Copied", so it
/// doesn't jump while the confirmation flashes.
fn copy_button_w(ui: &Ui, label: &str) -> f32 {
    kit::button_width(ui, true, label, 30.0).max(kit::button_width(ui, true, "Copied", 30.0))
}

pub(super) const SHARE_AUDIO_HINT: &str = "Also send what you share plays: a window's app, or for a whole screen every sound except this call. Needs Windows 11.";
const HIDE_SELF_HINT: &str = "While you share a whole screen and they share theirs, keeps this window out of your share so they don't see their own screen mirrored back (also hides it from recorders like OBS meanwhile).";

fn gap(ui: &mut Ui, pal: &Palette) {
    kit::divider(ui, pal);
}

/// True when `avail_w` is too narrow for `label_w` + gap + `min_control_w` side by side.
pub(super) fn should_stack_row(avail_w: f32, label_w: f32, min_control_w: f32) -> bool {
    avail_w - label_w - 8.0 < min_control_w
}

/// Like `kit::row`, but stacks the label cleanly above the control when the window
/// is narrow (e.g. `WINDOW_MIN = 380 px`) so wide segmented pills never clip.
pub(super) fn responsive_row<R>(
    ui: &mut Ui,
    pal: &Palette,
    label: &str,
    label_w: f32,
    min_control_w: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    if should_stack_row(ui.available_width(), label_w, min_control_w) {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.label(kit::weak(pal, label));
            add(ui)
        })
        .inner
    } else {
        kit::row(ui, pal, label, label_w, add)
    }
}

/// A dropdown filling the rest of a row, named for screen readers.
fn combo(ui: &mut Ui, id: &str, name: &str, shown: &str, add: impl FnOnce(&mut Ui)) -> egui::Response {
    let enabled = ui.is_enabled();
    let resp = egui::ComboBox::from_id_salt(ui.scope_id().with(id))
        .width(ui.available_width())
        .selected_text(shown)
        .show_ui(ui, add)
        .response;
    let label = format!("{name}: {shown}");
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, enabled, &label));
    resp
}

/// The bitrate presets, plus a custom value from the config file if there is one.
pub(super) fn bitrate_choices(ui: &mut Ui, value: &mut Option<u32>) {
    for choice in SHARE_BITRATE_CHOICES {
        ui.selectable_value(value, choice, share_bitrate_label(choice));
    }
    if let Some(cur) = *value
        && !SHARE_BITRATE_CHOICES.contains(&Some(cur))
    {
        ui.selectable_value(value, Some(cur), share_bitrate_label(Some(cur)));
    }
}

/// Every shortcut, as key caps and what they do.
fn shortcuts_list(ui: &mut Ui, pal: &Palette) {
    let ctx = ui.ctx().clone();
    let rows: Vec<(Vec<String>, &str)> = vec![
        (vec![shortcut_text(&ctx, &keys::MUTE)], "Mute or unmute"),
        (vec![shortcut_text(&ctx, &keys::DEAFEN)], "Deafen or undeafen"),
        (vec![shortcut_text(&ctx, &keys::SHARE)], "Share your screen or stop"),
        (vec![shortcut_text(&ctx, &keys::HANG_UP)], "Leave the call"),
        (vec![shortcut_text(&ctx, &keys::STATS)], "Show connection details"),
        (vec![shortcut_text(&ctx, &keys::FULLSCREEN)], "Full screen while watching a share"),
        (vec![shortcut_text(&ctx, &keys::SETTINGS)], "Open or close settings"),
        (vec!["Enter".into(), "Esc".into()], "Answer or decline an incoming call"),
        (vec!["Esc".into()], "Cancel a call you're making, close a sheet, leave full screen"),
    ];
    egui::Grid::new("shortcuts").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        for (caps, what) in rows {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (i, k) in caps.iter().enumerate() {
                    if i > 0 {
                        ui.label(kit::weak(pal, "/"));
                    }
                    kit::kbd(ui, pal, k);
                }
            });
            ui.add(egui::Label::new(RichText::new(what).size(13.0).color(pal.text)).wrap());
            ui.end_row();
        }
    });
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

/// A 0–200 % gain slider with an accessible label.
pub(super) fn volume_slider(ui: &mut Ui, label: &str, value: &mut f32) -> egui::Response {
    // Fill the row, leaving room for the "200%" value box (a wider row would
    // stretch the sheet).
    let font = egui::TextStyle::Body.resolve(ui.style());
    let text_w = ui.painter().layout_no_wrap("200%".to_owned(), font, egui::Color32::PLACEHOLDER).size().x;
    let sp = ui.spacing();
    let value_w = (text_w + 2.0 * sp.button_padding.x).max(sp.interact_size.x) + sp.item_spacing.x;
    ui.spacing_mut().slider_width = (ui.available_width() - value_w - 2.0).max(60.0);
    let resp = ui.add(
        egui::Slider::new(value, 0.0..=2.0)
            .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
            .custom_parser(|s| s.trim().trim_end_matches('%').trim().parse::<f64>().ok().map(|v| v / 100.0)),
    );
    let pct = (*value * 100.0).round() as f64;
    resp.widget_info(|| egui::WidgetInfo::slider(ui.is_enabled(), pct, label));
    resp
}

/// A device dropdown with "System default" first. Returns true if the choice changed.
fn device_combo(
    ui: &mut Ui,
    id: &str,
    label: &str,
    value: &mut Option<String>,
    devices: &[String],
    system_default: Option<&str>,
) -> bool {
    let before = value.clone();
    let entries = device_entries(devices, system_default, before.as_ref());
    let selected = entry_label(&entries, &before);
    let resp = egui::ComboBox::from_id_salt(ui.scope_id().with(id))
        .selected_text(selected.clone())
        .truncate()
        .show_ui(ui, |ui| {
            for (v, label) in entries.iter().cloned() {
                ui.selectable_value(value, v, label);
            }
        });
    // The box cuts long device names: hover shows the whole one.
    resp.response.clone().on_hover_text(&selected);
    let enabled = ui.is_enabled();
    let shown = entry_label(&entries, value);
    resp.response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, enabled, format!("{label}: {shown}")));
    *value != before
}

/// The label `device_entries` gives `value` (so an unplugged device reads
/// "… (not found)").
fn entry_label(entries: &[(Option<String>, String)], value: &Option<String>) -> String {
    entries.iter().find(|(v, _)| v == value).map(|(_, l)| l.clone()).unwrap_or_default()
}

/// "System default", named after the current default (which follows Windows).
fn default_device_label(system_default: Option<&str>) -> String {
    match system_default {
        Some(d) => format!("System default ({d})"),
        None => "System default".to_string(),
    }
}

/// The device choices as `(value, label)`: "System default" (`None`) first, then
/// every device, then the saved one (`current`) if it is unplugged right now, so
/// it stays selectable.
pub(super) fn device_entries(
    devices: &[String],
    system_default: Option<&str>,
    current: Option<&String>,
) -> Vec<(Option<String>, String)> {
    let mut out = vec![(None, default_device_label(system_default))];
    out.extend(devices.iter().map(|d| (Some(d.clone()), d.clone())));
    if let Some(v) = current.filter(|v| !devices.contains(v)) {
        out.push((Some(v.clone()), format!("{v} (not found)")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use call_video::VideoCodec;

    #[test]
    fn settings_tabs_are_listed_once_with_distinct_labels() {
        let labels: std::collections::HashSet<_> = SettingsTab::ALL.iter().map(|t| t.label()).collect();
        assert_eq!(labels.len(), SettingsTab::ALL.len());
        assert_eq!(SettingsTab::ALL[0], SettingsTab::default());
    }

    #[test]
    fn device_entries_keep_default_first_and_an_unplugged_choice() {
        let devices = vec!["Mic A".to_string(), "Mic B".to_string()];
        let plain = device_entries(&devices, Some("Mic A"), None);
        assert_eq!(plain.len(), 3);
        assert_eq!(plain[0], (None, "System default (Mic A)".to_string()));
        assert_eq!(plain[2].0.as_deref(), Some("Mic B"));
        let gone = "Headset".to_string();
        let with_gone = device_entries(&devices, None, Some(&gone));
        assert_eq!(with_gone[0].1, "System default");
        assert_eq!(with_gone.last().unwrap(), &(Some(gone.clone()), "Headset (not found)".to_string()));
        // A saved device that is plugged in isn't listed twice.
        let b = "Mic B".to_string();
        assert_eq!(device_entries(&devices, None, Some(&b)).len(), 3);
        // The closed box names the choice the same way the list does.
        assert_eq!(entry_label(&with_gone, &Some(gone)), "Headset (not found)");
        assert_eq!(entry_label(&plain, &None), "System default (Mic A)");
    }

    #[test]
    fn codec_labels_explain_unusable_choices() {
        let here = [VideoCodec::H264, VideoCodec::Hevc];
        assert_eq!(codec_choice_label(ShareCodec::Auto, &here, None), ShareCodec::Auto.label());
        assert_eq!(codec_choice_label(ShareCodec::H264, &here, None), ShareCodec::H264.label());
        assert!(codec_choice_label(ShareCodec::Av1, &here, None).ends_with("(not on this PC)"));
        let peer = [VideoCodec::H264];
        assert!(codec_choice_label(ShareCodec::Hevc, &here, Some(&peer)).ends_with("(peer unsupported)"));
    }

    #[test]
    fn wide_segmented_rows_stack_at_window_min_and_inline_when_wide() {
        // At WINDOW_MIN (380 px), sheet_width = 380 - 40 - 36 = 304 px.
        let min_sheet_w = (kit::WINDOW_MIN.x - 40.0 - 36.0).clamp(260.0, 460.0);
        // Max resolution needs ~212 px and Your ID needs ~192 px, so both stack at 304 px.
        assert!(should_stack_row(min_sheet_w, LABEL_W, 212.0));
        assert!(should_stack_row(min_sheet_w, LABEL_W, 192.0));
        // At full 460 px sheet width, both fit comfortably side by side.
        assert!(!should_stack_row(460.0, LABEL_W, 212.0));
        assert!(!should_stack_row(460.0, LABEL_W, 192.0));
    }
}
