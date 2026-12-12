//! The call screens: the ringing tiles (outgoing and incoming), the in-call board
//! with its floating control pill, the shared-screen stage, full screen and the
//! connection-details overlay.

use std::time::{Duration, Instant};

use call_net::PathKind;
use call_proto::MAX_ROOM_SIZE;
use call_video::CaptureSource;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Margin, Modifiers, Pos2,
    Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2, pos2, vec2,
};

use super::home::{GAP, tile_columns};
use super::kit::{self, PAL, Palette, Tone};
use super::settings::device_entries;
use super::widgets::{self, Icon};
use super::{App, keys, shortcut_text};
use crate::call::logic::{format_duration, join_names, short_id};
use crate::call::{CallInfo, Command, NoticeKind, PeerInfo, PeerStatus, Phase, UiState};
use crate::firewall::{FixOutcome, Status as FwStatus};

/// Incoming calls ignore Enter this long after appearing, so a keypress meant for
/// something else doesn't answer the call.
const ACCEPT_KEY_DELAY: Duration = Duration::from_millis(700);
/// In full screen, the controls hide after the mouse and keyboard rest this long.
const FS_IDLE_HIDE: f32 = 2.5;
/// Width of the hover toolbar on the shared screen, volume slider included.
const HOVER_BAR_W: f32 = 228.0;
/// Height kept under the shared screen for the strip of people.
const PEOPLE_STRIP_H: f32 = 88.0;

/// Largest size that fits `avail` while keeping `img`'s aspect ratio.
pub fn fit_size(img: Vec2, avail: Vec2) -> Vec2 {
    if img.x <= 0.0 || img.y <= 0.0 || avail.x <= 0.0 || avail.y <= 0.0 {
        return Vec2::ZERO;
    }
    let scale = (avail.x / img.x).min(avail.y / img.y);
    img * scale
}

/// How good the link is, from ping and loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Good,
    Fair,
    Poor,
    Unknown,
}

pub fn quality(ping_ms: Option<u32>, loss_pct: f32) -> Quality {
    match ping_ms {
        None => Quality::Unknown,
        Some(p) if p < 150 && loss_pct < 2.0 => Quality::Good,
        Some(p) if p < 300 && loss_pct < 8.0 => Quality::Fair,
        Some(_) => Quality::Poor,
    }
}

/// How long a call stays relayed before the firewall hint can show. Calls start on
/// the relay and usually go direct within a few seconds.
const FIREWALL_HINT_AFTER: Duration = Duration::from_secs(20);

/// What the in-call firewall hint shows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FirewallHint {
    None,
    /// Offer the fix; `blocked` when a firewall rule blocks the app outright.
    Offer { blocked: bool },
    /// The elevated fix is running (the admin prompt may be up).
    Fixing,
    /// The fix worked but the call is still relayed: the cause is elsewhere.
    AllowedStillRelay,
    /// A rule the fix couldn't remove (e.g. group policy) still blocks the app.
    StillBlocked,
    /// The fix failed; offer to retry.
    Failed(String),
}

/// `relayed_long` is false while direct, dismissed, or relayed only briefly.
fn firewall_hint(
    relayed_long: bool,
    check: Option<&Result<FwStatus, String>>,
    fixing: bool,
    fix: Option<&Result<FixOutcome, String>>,
) -> FirewallHint {
    if !relayed_long {
        return FirewallHint::None;
    }
    if fixing {
        return FirewallHint::Fixing;
    }
    match fix {
        Some(Ok(FixOutcome::Done(FwStatus::Blocked))) => return FirewallHint::StillBlocked,
        Some(Ok(FixOutcome::Done(_))) => return FirewallHint::AllowedStillRelay,
        Some(Err(e)) => return FirewallHint::Failed(e.clone()),
        // Declined the admin prompt: keep offering.
        Some(Ok(FixOutcome::Cancelled)) | None => {}
    }
    match check {
        Some(Ok(FwStatus::Blocked)) => FirewallHint::Offer { blocked: true },
        Some(Ok(FwStatus::NoRule)) => FirewallHint::Offer { blocked: false },
        // Allowed, firewall off, not Windows, still checking, or unreadable: the
        // firewall isn't the problem we can fix.
        _ => FirewallHint::None,
    }
}

/// The big ringing card: who, what's happening, and a line under the buttons.
struct BigTile<'a> {
    name: &'a str,
    id: &'a str,
    sub: String,
    note: Option<(String, Color32)>,
    tip: Option<&'a str>,
}

impl App {
    /// Seconds for ripple animations, or `None` with reduced motion. Schedules the
    /// next frame either way (the timer still ticks).
    fn anim_t(&self, ui: &Ui, since: Instant) -> Option<f32> {
        let still = self.reduce_motion();
        ui.ctx()
            .request_repaint_after(Duration::from_millis(if still { 250 } else { 33 }));
        (!still).then(|| since.elapsed().as_secs_f32())
    }

    pub(super) fn outgoing(
        &mut self,
        ui: &mut Ui,
        label: &str,
        peer_id: &str,
        ringing: bool,
        since: Instant,
    ) {
        let pal = &PAL;
        let t = self.anim_t(ui, since).filter(|_| ringing);
        let tile = BigTile {
            name: label,
            id: peer_id,
            sub: format!(
                "{}… {}",
                if ringing { "Ringing" } else { "Connecting" },
                format_duration(since.elapsed())
            ),
            note: (!ringing).then(|| {
                (
                    "Finding a path to your friend. This can take a few seconds.".to_string(),
                    pal.weak,
                )
            }),
            tip: None,
        };
        let cancel = [("Cancel", Icon::HangUp, Tone::Stop, "Esc")];
        if big_tile(ui, pal, &tile, t, &cancel).is_some() {
            self.send(Command::Cancel);
        }
    }

    pub(super) fn incoming(&mut self, ui: &mut Ui, name: &str, peer_id: &str, room: &[String]) {
        let pal = &PAL;
        let since = self.incoming_since.unwrap_or_else(Instant::now);
        let t = self.anim_t(ui, since);
        let is_contact = self.shared.config().is_contact(peer_id);
        let sid = short_id(peer_id);
        let tile = BigTile {
            name,
            id: peer_id,
            sub: if room.is_empty() {
                "is calling you".to_string()
            } else {
                format!("invites you · with {}", join_names(room, 3))
            },
            note: Some(if is_contact {
                (format!("In your contacts · {sid}"), pal.go_text)
            } else {
                (format!("Not in your contacts · {sid}"), pal.weak)
            }),
            tip: Some(peer_id),
        };
        let buttons = [
            ("Decline", Icon::HangUp, Tone::Stop, "Esc"),
            ("Answer", Icon::Phone, Tone::Go, "Enter"),
        ];
        match big_tile(ui, pal, &tile, t, &buttons) {
            Some(0) => self.send(Command::Decline),
            Some(_) => self.send(Command::Accept),
            None => {}
        }
    }

    /// Enter answers (after a short delay), Esc declines.
    pub(super) fn incoming_keys(&mut self, ctx: &egui::Context) {
        let ready = self
            .incoming_since
            .is_none_or(|t| t.elapsed() > ACCEPT_KEY_DELAY);
        if ready && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            self.send(Command::Accept);
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.send(Command::Decline);
        }
    }

    pub(super) fn in_call(&mut self, ui: &mut Ui, state: &UiState, fullscreen: bool) {
        let pal = &PAL;
        let ctx = ui.ctx().clone();
        // Timer, level rings and stats move continuously.
        ctx.request_repaint_after(Duration::from_millis(50));
        let Some(info) = state.call.clone() else {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(pal.bg))
                .show(ui, |ui| {
                    ui.centered_and_justified(|ui| widgets::spinner(ui, 28.0, pal.accent_text));
                });
            return;
        };
        self.track_relay(&ctx, &info);
        self.update_remote_texture(&ctx, &info);
        if fullscreen && info.watched().is_some() && self.remote_video.texture().is_some() {
            self.fullscreen(ui, pal, state, &info);
            return;
        }
        self.fs_controls_rect = None;

        egui::Panel::bottom("call_pill")
            .frame(egui::Frame::new().fill(pal.bg).inner_margin(Margin {
                left: 12,
                right: 12,
                top: 6,
                bottom: 14,
            }))
            .show_separator_line(false)
            .show(ui, |ui| self.control_pill(ui, pal, state, &info));

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(pal.bg).inner_margin(Margin {
                left: 16,
                right: 16,
                top: 12,
                bottom: 4,
            }))
            .show(ui, |ui| {
                self.call_header(ui, pal, state, &info);
                ui.add_space(6.0);
                ui.spacing_mut().item_spacing.y = 6.0;
                self.call_banners(ui, pal, state, &info);
                let board = ui.available_rect_before_wrap();
                if info.watched().is_some() {
                    self.sharer_chips(ui, pal, &info);
                    let avail = ui.available_size();
                    let max_h = (avail.y - PEOPLE_STRIP_H).max(120.0);
                    // The picture and the people under it sit together, centered,
                    // instead of the picture floating in the middle of a tall gap.
                    let h = match self.remote_video.texture() {
                        Some((_, size)) => fit_size(size, vec2(avail.x, max_h)).y.max(80.0),
                        None => max_h,
                    };
                    ui.add_space(((max_h - h) / 2.0).max(0.0));
                    let (area, _) = ui.allocate_exact_size(vec2(avail.x, h), Sense::hover());
                    self.video_stage(ui, pal, area, &info, false);
                    ui.add_space(2.0);
                    egui::ScrollArea::horizontal()
                        .id_salt("people_strip")
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                self.people(ui, pal, state, &info, vec2(96.0, 76.0), None);
                            });
                        });
                } else {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.people_board(ui, pal, state, &info));
                }
                if self.show_stats {
                    let at = Rect::from_min_size(board.min + vec2(8.0, 8.0), vec2(264.0, board.height() - 16.0));
                    let mut child = ui.new_child(UiBuilder::new().max_rect(at));
                    if stats_overlay(&mut child, pal, &info) {
                        self.set_show_stats(false);
                    }
                }
            });
    }

    /// Title, link quality, timer, pin and settings.
    fn call_header(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            let right_w = 192.0;
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() - right_w).max(120.0));
                ui.spacing_mut().item_spacing.y = 0.0;
                let title = info.title();
                ui.add(egui::Label::new(RichText::new(&title).size(19.0).strong().color(pal.text)).truncate().show_tooltip_when_elided(false))
                    .on_hover_text(&title);
                let (color, text, tip) = connection_summary(pal, state, info);
                kit::dot_label(ui, color, &text, pal.weak).on_hover_text(tip);
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let tip = format!("Settings ({})", shortcut_text(&ctx, &keys::SETTINGS));
                if kit::round(ui, pal, Icon::Sliders, Tone::Plain, 34.0, &tip, 0.0).clicked() {
                    self.toggle_settings();
                }
                self.pin_button(ui, pal, 34.0);
                let (tone, verb) = if self.show_stats { (Tone::Accent, "Hide") } else { (Tone::Ghost, "Show") };
                let tip = format!("{verb} connection details ({})", shortcut_text(&ctx, &keys::STATS));
                if kit::round(ui, pal, Icon::Stats, tone, 34.0, &tip, 0.0).clicked() {
                    self.set_show_stats(!self.show_stats);
                }
                ui.label(RichText::new(call_timer(info)).monospace().size(15.0).color(pal.text))
                    .on_hover_text("Time in this call");
            });
        });
    }

    /// Strips for everything in a call that needs attention.
    fn call_banners(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo) {
        let ctx = ui.ctx().clone();
        for join in &info.incoming_joins {
            let is_contact = self.shared.config().is_contact(&join.peer_id);
            let sid = short_id(&join.peer_id);
            let text = if is_contact {
                format!("{} wants to join", join.peer_name)
            } else {
                format!("{} ({sid} · Not in contacts) wants to join", join.peer_name)
            };
            let tip = format!("{} · {sid}", join.peer_name);
            ui.push_id(&join.peer_id, |ui| {
                kit::strip_tip(ui, pal, pal.accent_text, Icon::UserPlus, &text, &tip, |ui| {
                    if kit::button(ui, pal, Tone::Ghost, None, "Decline", vec2(0.0, 26.0)).clicked() {
                        self.send(Command::DeclineJoin(join.peer_id.clone()));
                    }
                    let add = ui
                        .add_enabled_ui(!info.is_full(), |ui| {
                            kit::button(ui, pal, Tone::Go, None, "Let in", vec2(0.0, 26.0))
                        })
                        .inner
                        .on_disabled_hover_text("This call is full");
                    if add.clicked() {
                        self.send(Command::AcceptJoin(join.peer_id.clone()));
                    }
                });
            });
        }
        if let Phase::Reconnecting { deadline } = state.phase {
            let left = deadline.saturating_duration_since(Instant::now()).as_secs();
            kit::strip(ui, pal, pal.warn, Icon::Refresh, &format!("Connection lost. Reconnecting… giving up in {left} s"), |_| {});
        }
        if let Some(src) = &info.sharing {
            let mut text = sharing_text(
                "You're sharing",
                src,
                info.sharing_resolution,
                info.sharing_fps,
                info.sharing_audio,
            );
            if info.is_group() {
                text.push_str(&format!(" · {} watching", info.share_watchers));
            }
            let hover = sharing_hover(text.clone(), info, self.hide_self());
            kit::strip_tip(ui, pal, pal.accent_text, Icon::ShareScreen, &text, &hover, |ui| {
                let stop = kit::button(ui, pal, Tone::Stop, None, "Stop", vec2(0.0, 26.0))
                    .on_hover_text(format!("Stop sharing ({})", shortcut_text(&ctx, &keys::SHARE)));
                if stop.clicked() {
                    self.send(Command::StopShare);
                }
                if kit::button(ui, pal, Tone::Ghost, Some(Icon::Switch), "Switch", vec2(0.0, 26.0))
                    .on_hover_text("Share another screen or window")
                    .clicked()
                {
                    self.open_source_picker(&ctx, info.sharing_source.clone());
                }
                let (icon, tone, tip) = if info.sharing_audio {
                    (Icon::Volume, Tone::Ghost, "Stop sharing sound (the picture keeps going)")
                } else {
                    (Icon::VolumeOff, Tone::Ghost, "Share sound too (the picture keeps going)")
                };
                if kit::round(ui, pal, icon, tone, 26.0, tip, 0.0).clicked() {
                    let next = !info.sharing_audio;
                    self.shared.edit_config(|c| c.share_audio = next);
                    self.send(Command::ApplyShareSettings);
                }
            });
        } else if info.share_starting {
            kit::strip(ui, pal, pal.weak, Icon::ShareScreen, "Starting your screen share…", |ui| {
                widgets::spinner(ui, 14.0, pal.accent_text);
            });
        }
        if info.watched().is_none() {
            let sharers: Vec<&PeerInfo> = info.sharers().collect();
            if let Some(first) = sharers.first() {
                let text = if sharers.len() == 1 {
                    format!("{} is sharing their screen", first.name)
                } else {
                    format!("{} people are sharing their screens", sharers.len())
                };
                let id = first.id.clone();
                kit::strip(ui, pal, pal.accent_text, Icon::Screen, &text, |ui| {
                    if kit::button(ui, pal, Tone::Accent, None, "Watch", vec2(0.0, 26.0)).clicked() {
                        self.send(Command::WatchShare(Some(id)));
                    }
                });
            }
        }
        if let Some(e) = &info.audio_error {
            kit::strip_detail(
                ui,
                pal,
                pal.stop_text,
                Icon::Warning,
                "Your microphone or speaker couldn't start",
                "Try again, or pick another device in Settings.",
                |ui| {
                    if kit::button(ui, pal, Tone::Plain, None, "Try again", vec2(0.0, 26.0))
                        .on_hover_text("Restart audio with the current devices")
                        .clicked()
                    {
                        self.send(Command::RestartAudio);
                    }
                },
            )
            .on_hover_text(e.as_str());
        }
        self.firewall_strip(ui, pal);
    }

    /// Follows how long the call has been relayed and, after a while, reads the
    /// firewall rules in the background (once per relayed stretch).
    fn track_relay(&mut self, ctx: &egui::Context, info: &CallInfo) {
        self.firewall_check.poll();
        self.firewall_fix.poll();
        if info.stats.path != PathKind::Relay {
            self.relay_since = None;
            return;
        }
        if self.relay_since.is_none() {
            self.relay_since = Some(Instant::now());
            // A new relayed stretch: the rules may have changed since the last check.
            if !self.firewall_check.loading {
                self.firewall_check.value = None;
            }
            if !self.firewall_fix.loading {
                self.firewall_fix.value = None;
            }
        }
        if self.relayed_long() && self.firewall_check.value.is_none() && !self.firewall_dismissed {
            self.firewall_check.start(ctx, || {
                let exe = crate::update::exe_path().map_err(|e| format!("{e:#}"))?;
                crate::firewall::status(&exe).map_err(|e| format!("{e:#}"))
            });
        }
    }

    fn relayed_long(&self) -> bool {
        self.relay_since
            .is_some_and(|t| t.elapsed() >= FIREWALL_HINT_AFTER)
    }

    fn firewall_strip(&mut self, ui: &mut Ui, pal: &Palette) {
        let hint = firewall_hint(
            self.relayed_long() && !self.firewall_dismissed,
            self.firewall_check.value.as_ref(),
            self.firewall_fix.loading,
            self.firewall_fix.value.as_ref(),
        );
        let (title, detail, action) = match &hint {
            FirewallHint::None => return,
            FirewallHint::Offer { blocked: true } => (
                "Windows Firewall is blocking call-app",
                "So this call goes through a slower relay server. Allowing it needs \
                 administrator approval."
                    .to_string(),
                Some("Allow"),
            ),
            FirewallHint::Offer { blocked: false } => (
                "This call is going through a relay server",
                "That limits screen-share quality. Allowing call-app in Windows Firewall \
                 can help a direct connection form (needs administrator approval)."
                    .to_string(),
                Some("Allow"),
            ),
            FirewallHint::Fixing => (
                "Updating Windows Firewall…",
                "Approve the administrator prompt to continue.".to_string(),
                None,
            ),
            FirewallHint::AllowedStillRelay => (
                "call-app is allowed in Windows Firewall",
                "If the call stays on the relay, the other person's network or firewall is \
                 the likely cause."
                    .to_string(),
                None,
            ),
            FirewallHint::StillBlocked => (
                "A firewall rule still blocks call-app",
                "It may be set by your organization or another security app.".to_string(),
                None,
            ),
            FirewallHint::Failed(e) => (
                "Couldn't update Windows Firewall",
                e.clone(),
                Some("Try again"),
            ),
        };
        let ctx = ui.ctx().clone();
        let icon = if hint == FirewallHint::Fixing { Icon::Refresh } else { Icon::Warning };
        kit::strip_detail(ui, pal, pal.warn, icon, title, &detail, |ui| {
            if hint == FirewallHint::Fixing {
                widgets::spinner(ui, 16.0, pal.warn);
                return;
            }
            if kit::round(ui, pal, Icon::Close, Tone::Ghost, 26.0, "Dismiss", 0.0).clicked() {
                self.firewall_dismissed = true;
            }
            if let Some(label) = action
                && kit::button(ui, pal, Tone::Accent, None, label, vec2(0.0, 26.0))
                    .on_hover_text("Adds an inbound UDP rule in Windows Firewall for this app only")
                    .clicked()
            {
                self.firewall_fix.value = None;
                self.firewall_fix.start(&ctx, || {
                    let exe = crate::update::exe_path().map_err(|e| format!("{e:#}"))?;
                    crate::firewall::request_allow(&exe).map_err(|e| format!("{e:#}"))
                });
            }
        });
    }

    pub(super) fn update_remote_texture(&mut self, ctx: &egui::Context, info: &CallInfo) {
        let watched_id = info.watched().map(|p| p.id.as_str());
        if watched_id != self.remote_video_peer.as_deref() {
            self.remote_video.clear();
            self.remote_video_peer = watched_id.map(str::to_string);
        }
        if watched_id.is_none() {
            return;
        }
        if let Some(frame) = self.shared.frame.take() {
            self.remote_video.update(ctx, &frame);
        }
    }

    /// Who is sharing, as chips to switch between them, when more than one shares.
    fn sharer_chips(&mut self, ui: &mut Ui, pal: &Palette, info: &CallInfo) {
        let sharers: Vec<&PeerInfo> = info.sharers().collect();
        if sharers.len() < 2 {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(kit::weak(pal, "Watching:"));
            for s in sharers {
                let on = info.watched_share.as_deref() == Some(s.id.as_str());
                if kit::chip(ui, pal, &s.name, on)
                    .on_hover_text(format!("Watch {}'s screen", s.name))
                    .clicked()
                    && !on
                {
                    self.send(Command::WatchShare(Some(s.id.clone())));
                }
            }
        });
    }

    /// The share we watch, fitted into `area`. The picture keeps the frame's rounded
    /// corners (square in full screen). Double-click toggles full screen; hovering
    /// shows the stream size and quick actions.
    fn video_stage(&mut self, ui: &mut Ui, pal: &Palette, area: Rect, info: &CallInfo, fullscreen: bool) {
        let Some(peer) = info.watched().cloned() else {
            return;
        };
        let radius = CornerRadius::same(if fullscreen { 0 } else { pal.radius.min(18) });
        let tex = self.remote_video.texture();
        // Hug the picture so its own rounded edge is the frame: no letterbox bars.
        let rect = match tex {
            Some((_, size)) => {
                let fit = fit_size(size, area.size());
                if fit == Vec2::ZERO { area } else { Rect::from_center_size(area.center(), fit) }
            }
            None => area,
        };
        let resp = ui.interact(rect, ui.scope_id().with("video_stage"), Sense::click());
        let label = format!("{}'s shared screen", peer.name);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, &label));
        let p = ui.painter().clone();
        match tex {
            Some((id, _)) => {
                if fullscreen {
                    p.rect_filled(area, CornerRadius::ZERO, Color32::BLACK);
                }
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                p.add(egui::epaint::RectShape::filled(rect, radius, Color32::WHITE).with_texture(id, uv));
                if !fullscreen {
                    p.rect_stroke(rect, radius, Stroke::new(1.0, pal.border), StrokeKind::Outside);
                }
                if resp.double_clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                }
            }
            None => {
                // Waiting for the first decoded keyframe of the watched share.
                p.rect_filled(area, radius, kit::mix(pal.text, Color32::BLACK, 0.25));
                p.text(
                    area.center() + vec2(0.0, 18.0),
                    Align2::CENTER_CENTER,
                    format!("Waiting for {}'s screen…", peer.name),
                    FontId::proportional(13.0),
                    Color32::from_gray(200),
                );
                let spin = Rect::from_center_size(area.center() - vec2(0.0, 12.0), Vec2::splat(22.0));
                // A child Ui, not `ui.put`: put would move the layout cursor up to the
                // spinner, and the people strip would then be drawn over the stage.
                widgets::spinner(&mut ui.new_child(UiBuilder::new().max_rect(spin)), 22.0, Color32::from_gray(220));
                return;
            }
        }
        if fullscreen || !ui.rect_contains_pointer(rect) {
            return;
        }
        // Stream size, top-left (the stats overlay shows it when open).
        if !self.show_stats
            && let Some((w, h)) = peer.remote_share
        {
            let fps = if info.stats.video_recv_fps > 0 {
                info.stats.video_recv_fps
            } else {
                peer.remote_share_fps
            };
            let mut text = format!("{}'s screen · {w}×{h}", peer.name);
            if fps > 0 {
                text.push_str(&format!(" · {fps} fps"));
            }
            let font = FontId::proportional(12.0);
            let max_w = (rect.width() - 24.0).max(40.0);
            let mut job = egui::text::LayoutJob::simple_singleline(text, font, Color32::WHITE);
            job.wrap = egui::text::TextWrapping::truncate_at_width(max_w);
            let g = p.layout_job(job);
            let tag = Rect::from_min_size(rect.min + vec2(10.0, 10.0), g.size() + vec2(16.0, 8.0));
            p.rect_filled(tag, CornerRadius::same(10), Color32::from_black_alpha(160));
            p.galley(tag.min + vec2(8.0, 4.0), g, Color32::WHITE);
        }
        // Quick actions, top-right; the volume slider goes first on a narrow picture.
        let Some((bar_w, with_slider)) = hover_bar_layout(rect.width()) else {
            return;
        };
        let bar = Rect::from_min_size(rect.right_top() + vec2(-10.0 - bar_w, 10.0), vec2(bar_w, 40.0));
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(bar)
                .layout(Layout::right_to_left(Align::Min)),
        );
        let ctx = ui.ctx().clone();
        egui::Frame::new()
            .fill(pal.surface.gamma_multiply(0.94))
            .stroke(Stroke::new(1.0, pal.border))
            .corner_radius(CornerRadius::same(20))
            .inner_margin(Margin::symmetric(6, 4))
            .show(&mut child, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let mut vol = self.shared.config().share_volume;
                    let muted = vol <= 0.001;
                    let (icon, tip) = if muted {
                        (Icon::VolumeOff, "Unmute the sound they share")
                    } else {
                        (Icon::Volume, "Mute the sound they share")
                    };
                    if kit::round(ui, pal, icon, if muted { Tone::Stop } else { Tone::Ghost }, 30.0, tip, 0.0).clicked() {
                        self.toggle_share_sound_mute();
                        vol = self.shared.config().share_volume;
                    }
                    if with_slider {
                        ui.scope(|ui| {
                            ui.spacing_mut().slider_width = 70.0;
                            let s = ui
                                .add(egui::Slider::new(&mut vol, 0.0..=2.0).show_value(false).trailing_fill(true))
                                .on_hover_text(format!("Shared sound volume: {:.0}%", vol * 100.0));
                            self.apply_volume(&s, |c| c.share_volume = vol);
                        });
                    }
                    if kit::round(ui, pal, Icon::Refresh, Tone::Ghost, 30.0, "Refresh the picture (asks for a fresh frame)", 0.0).clicked() {
                        self.send(Command::RequestKeyframe);
                    }
                    let tip = format!("Stop watching {}'s screen", peer.name);
                    if kit::round(ui, pal, Icon::Close, Tone::Ghost, 30.0, &tip, 0.0).clicked() {
                        self.send(Command::WatchShare(None));
                    }
                    if kit::round(ui, pal, Icon::Fullscreen, Tone::Ghost, 30.0, "Full screen (F11 or double-click)", 0.0).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                    }
                });
            });
    }

    /// Full screen: only the picture, with the controls on mouse movement or a key.
    fn fullscreen(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo) {
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Color32::BLACK))
            .show(ui, |ui| {
                let rect = ui.max_rect();
                self.video_stage(ui, pal, rect, info, true);
                if self.show_stats {
                    let at = Rect::from_min_size(rect.min + vec2(16.0, 16.0), vec2(264.0, rect.height() - 120.0));
                    let mut child = ui.new_child(UiBuilder::new().max_rect(at));
                    if stats_overlay(&mut child, pal, info) {
                        self.set_show_stats(false);
                    }
                }
            });
        let status_rect = self.fullscreen_status(&ctx, pal, state, info);
        // Controls show on mouse movement or any key, and stay while a keyboard
        // user has one focused, a popup or sheet is open, or someone wants in.
        let pointer_idle = ctx.input(|i| i.pointer.time_since_last_movement());
        let key_idle = self.key_activity.elapsed().as_secs_f32();
        let keyboard_last = key_idle < pointer_idle;
        let focused = ctx.memory(|m| m.focused().is_some());
        let over = ctx.pointer_hover_pos().is_some_and(|p| {
            self.fs_controls_rect.is_some_and(|r| r.expand(16.0).contains(p))
                || status_rect.is_some_and(|r| r.expand(16.0).contains(p))
        });
        let show = pointer_idle < FS_IDLE_HIDE
            || key_idle < FS_IDLE_HIDE
            || over
            || (keyboard_last && focused)
            || !info.incoming_joins.is_empty()
            || egui::Popup::is_any_open(&ctx)
            || self.settings_open
            || self.picker_open
            || self.invite_open;
        if !show {
            self.fs_controls_rect = None;
            ctx.set_cursor_icon(egui::CursorIcon::None);
            // Hidden controls shouldn't keep focus (Space would press an invisible button).
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(250));
        let area = egui::Area::new(egui::Id::unique("fs_controls"))
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -24.0))
            .order(egui::Order::Foreground)
            .show(&ctx, |ui| {
                egui::Frame::new()
                    .fill(pal.surface.gamma_multiply(0.95))
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(CornerRadius::same(30))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let d = 44.0;
                            self.mute_button(ui, pal, info, d);
                            self.deafen_button(ui, pal, info, d);
                            self.share_button(ui, pal, state, info, d);
                            let tip = format!("Settings ({})", shortcut_text(&ctx, &keys::SETTINGS));
                            if kit::round(ui, pal, Icon::Sliders, Tone::Plain, d, &tip, 0.0).clicked() {
                                self.toggle_settings();
                            }
                            if kit::round(ui, pal, Icon::Refresh, Tone::Plain, d, "Refresh the picture (asks for a fresh frame)", 0.0).clicked() {
                                self.send(Command::RequestKeyframe);
                            }
                            if kit::round(ui, pal, Icon::ExitFullscreen, Tone::Plain, d, "Exit full screen (Esc)", 0.0).clicked() {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                            }
                            let tip = format!("Leave call ({})", shortcut_text(&ctx, &keys::HANG_UP));
                            if kit::round(ui, pal, Icon::HangUp, Tone::Stop, d, &tip, 0.0).clicked() {
                                self.send(Command::HangUp);
                            }
                        });
                    });
            });
        self.fs_controls_rect = Some(area.response.rect);
    }

    /// Full screen hides the header and strips, so what needs attention
    /// (reconnecting, join requests, sharing, audio trouble, mute) floats at the top.
    fn fullscreen_status(&mut self, ctx: &egui::Context, pal: &Palette, state: &UiState, info: &CallInfo) -> Option<Rect> {
        let reconnect_left = match state.phase {
            Phase::Reconnecting { deadline } => Some(deadline.saturating_duration_since(Instant::now()).as_secs()),
            _ => None,
        };
        let peer_muted = (!info.is_group()).then(|| info.peers.first().filter(|p| p.muted)).flatten();
        let any = reconnect_left.is_some()
            || !info.incoming_joins.is_empty()
            || info.sharing.is_some()
            || info.share_starting
            || info.audio_error.is_some()
            || info.deafened
            || info.muted
            || peer_muted.is_some();
        if !any {
            return None;
        }
        let area = egui::Area::new(egui::Id::unique("fs_status"))
            .anchor(Align2::CENTER_TOP, vec2(0.0, 16.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(pal.surface.gamma_multiply(0.95))
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(CornerRadius::same(20))
                    .inner_margin(Margin::symmetric(14, 6))
                    .show(ui, |ui| {
                        ui.set_max_width((ctx.content_rect().width() - 64.0).max(240.0));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            if let Some(left) = reconnect_left {
                                widgets::spinner(ui, 14.0, pal.warn);
                                ui.label(RichText::new(format!("Reconnecting… {left} s")).strong().color(pal.warn));
                            }
                            for join in &info.incoming_joins {
                                let is_contact = self.shared.config().is_contact(&join.peer_id);
                                let sid = short_id(&join.peer_id);
                                ui.push_id(&join.peer_id, |ui| {
                                    let text = if is_contact {
                                        format!("{} wants to join", join.peer_name)
                                    } else {
                                        format!("{} ({sid} · Not in contacts) wants to join", join.peer_name)
                                    };
                                    widgets::icon(ui, Icon::UserPlus, 15.0, pal.accent_text);
                                    ui.add(egui::Label::new(RichText::new(text).strong().color(pal.text)).truncate().show_tooltip_when_elided(false))
                                        .on_hover_text(format!("{} · {sid}", join.peer_name));
                                    let add = ui
                                        .add_enabled_ui(!info.is_full(), |ui| {
                                            kit::button(ui, pal, Tone::Go, None, "Let in", vec2(0.0, 28.0))
                                        })
                                        .inner
                                        .on_disabled_hover_text("This call is full");
                                    if add.clicked() {
                                        self.send(Command::AcceptJoin(join.peer_id.clone()));
                                    }
                                    if kit::button(ui, pal, Tone::Ghost, None, "Decline", vec2(0.0, 28.0)).clicked() {
                                        self.send(Command::DeclineJoin(join.peer_id.clone()));
                                    }
                                });
                            }
                            if let Some(src) = &info.sharing {
                                widgets::icon(ui, Icon::ShareScreen, 16.0, pal.accent_text);
                                let text = sharing_text("Sharing", src, info.sharing_resolution, info.sharing_fps, info.sharing_audio);
                                ui.add(egui::Label::new(RichText::new(&text).color(pal.text)).truncate().show_tooltip_when_elided(false))
                                    .on_hover_text(sharing_hover(text.clone(), info, self.hide_self()));
                                if kit::button(ui, pal, Tone::Ghost, Some(Icon::Switch), "Switch", vec2(0.0, 28.0))
                                    .on_hover_text("Share another screen or window")
                                    .clicked()
                                {
                                    self.open_source_picker(ctx, info.sharing_source.clone());
                                }
                                if kit::button(ui, pal, Tone::Stop, None, "Stop sharing", vec2(0.0, 28.0))
                                    .on_hover_text(shortcut_text(ctx, &keys::SHARE))
                                    .clicked()
                                {
                                    self.send(Command::StopShare);
                                }
                            } else if info.share_starting {
                                widgets::spinner(ui, 14.0, pal.accent_text);
                                ui.label(RichText::new("Starting screen share…").color(pal.text));
                            }
                            if let Some(e) = &info.audio_error {
                                kit::status(ui, pal.stop_text, Icon::Warning, "Audio unavailable")
                                    .on_hover_text(format!("{e}\nPick another device in Settings."));
                            }
                            if info.deafened {
                                kit::status(ui, pal.stop_text, Icon::HeadphonesOff, "Deafened")
                                    .on_hover_text(shortcut_text(ctx, &keys::DEAFEN));
                            } else if info.muted {
                                kit::status(ui, pal.stop_text, Icon::MicOff, "You're muted")
                                    .on_hover_text(shortcut_text(ctx, &keys::MUTE));
                            }
                            if let Some(peer) = peer_muted {
                                kit::status(ui, pal.weak, Icon::MicOff, &format!("{} is muted", peer.name));
                            }
                        });
                    });
            });
        Some(area.response.rect)
    }

    /// Everyone as big tiles when nobody's screen is on.
    fn people_board(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo) {
        let count = info.peers.len() + 1;
        let (avail_w, avail_h) = (ui.available_width(), ui.available_height());
        // Two people share the board: stacked in a tall window, side by side in a wide one.
        let cols = match count {
            2 if avail_h > avail_w => 1,
            2 => 2,
            _ => tile_columns(avail_w, count),
        };
        let w = ((avail_w - GAP * (cols as f32 - 1.0)) / cols as f32).floor();
        let h = match count {
            2 => ((avail_h - GAP) / (2 / cols) as f32 - 2.0).clamp(110.0, w),
            _ => w * 0.86,
        };
        // Each tile goes in its own cell, so a tall, narrow window can't push the
        // second person off to the right.
        let origin = ui.available_rect_before_wrap().min;
        self.people(ui, pal, state, info, vec2(w, h), Some((origin, cols)));
        let rows = count.div_ceil(cols);
        ui.allocate_exact_size(vec2(avail_w, rows as f32 * (h + GAP) - GAP), Sense::hover());
    }

    /// "You" first, then everyone else, as tiles of `size`: in a grid of `cols`
    /// columns from `origin` when given, else one after another in `ui`'s layout.
    fn people(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        state: &UiState,
        info: &CallInfo,
        size: Vec2,
        grid: Option<(Pos2, usize)>,
    ) {
        let cell = |i: usize| grid.map(|(origin, cols)| grid_cell(origin, cols, size, i));
        let me_name = self.shared.config().display_name.clone();
        let me_id = state.my_id.clone().unwrap_or_else(|| "me".into());
        let level = if info.muted { 0.0 } else { info.input_level };
        let me_note = if info.deafened { "Deafened" } else { "" };
        let me = PersonTile { name: &me_name, id: &me_id, note: me_note, level, muted: info.muted, me: true };
        in_cell(ui, cell(0), |ui| person_tile(ui, pal, size, &me)).on_hover_text("You");
        // Not mid-drag: unmuting after dragging to 0 % restores the level from before.
        let settled = ui.ctx().dragged_id().is_none();
        for (i, peer) in info.peers.iter().enumerate() {
            if settled && peer.volume > 0.01 {
                self.saved_peer_volumes.insert(peer.id.clone(), peer.volume);
            }
            let level = if peer.muted || !peer.is_connected() { 0.0 } else { peer.audio_level };
            let note = peer_status_label(peer.status).unwrap_or_else(|| {
                if peer.remote_share.is_some() {
                    "Sharing screen".into()
                } else if peer.volume <= 0.001 {
                    "Silenced by you".into()
                } else {
                    String::new()
                }
            });
            let tile = PersonTile { name: &peer.name, id: &peer.id, note: &note, level, muted: peer.muted, me: false };
            let resp = in_cell(ui, cell(i + 1), |ui| ui.push_id(&peer.id, |ui| person_tile(ui, pal, size, &tile)).inner)
                .on_hover_text(format!("{} · right-click for volume and more", peer.name));
            self.peer_popup(&resp, pal, peer);
        }
    }

    /// Mute/unmute one person for us with a click, remembering their volume.
    pub(super) fn toggle_peer_mute(&mut self, peer: &PeerInfo) {
        let next = if peer.volume <= 0.001 {
            self.saved_peer_volumes.get(&peer.id).copied().unwrap_or(1.0).max(0.1)
        } else {
            self.saved_peer_volumes.insert(peer.id.clone(), peer.volume);
            0.0
        };
        self.send(Command::SetPeerVolume {
            peer_id: peer.id.clone(),
            volume: next,
        });
    }

    /// Right-click menu on a participant: volume, watch their screen, contact actions.
    fn peer_popup(&mut self, resp: &Response, pal: &Palette, peer: &PeerInfo) {
        let contact = self.shared.config().contact(&peer.id).cloned();
        kit::context_menu(resp, pal)
            .width(250.0)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_min_width(240.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                let status = peer_status_label(peer.status)
                    .unwrap_or_else(|| kit::quality(pal, peer.stats.ping_ms, peer.stats.loss_pct).1);
                kit::menu_person(ui, pal, &peer.name, &peer.id, &format!("{status} · {}", short_id(&peer.id)))
                    .on_hover_text(&peer.id);
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let silent = peer.volume <= 0.001;
                    let (icon, tip) = if silent {
                        (Icon::VolumeOff, format!("Unmute {} for you", peer.name))
                    } else {
                        (Icon::Volume, format!("Mute {} for you", peer.name))
                    };
                    let tone = if silent { Tone::Stop } else { Tone::Ghost };
                    if kit::round(ui, pal, icon, tone, 30.0, &tip, 0.0).clicked() {
                        self.toggle_peer_mute(peer);
                    }
                    let mut v = peer.volume;
                    ui.spacing_mut().slider_width = (ui.available_width() - 52.0).max(60.0);
                    let s = ui
                        .add(egui::Slider::new(&mut v, 0.0..=2.0).show_value(false).trailing_fill(true))
                        .on_hover_text(format!("Volume for {} (only for you)", peer.name));
                    if s.changed() {
                        self.send(Command::SetPeerVolume {
                            peer_id: peer.id.clone(),
                            volume: v,
                        });
                    }
                    ui.label(kit::weak(pal, format!("{:.0}%", v * 100.0)));
                });
                kit::menu_separator(ui, pal);
                if peer.remote_share.is_some() {
                    let watching = self.remote_video_peer.as_deref() == Some(peer.id.as_str());
                    let (label, cmd) = if watching {
                        ("Stop watching", Command::WatchShare(None))
                    } else {
                        ("Watch their screen", Command::WatchShare(Some(peer.id.clone())))
                    };
                    if kit::menu_item(ui, pal, Some(Icon::Screen), label, pal.text).clicked() {
                        self.send(cmd);
                        ui.close();
                    }
                }
                match &contact {
                    Some(c) => {
                        if kit::menu_item(ui, pal, Some(Icon::Edit), "Rename contact", pal.text).clicked() {
                            self.rename_contact = Some((c.id.clone(), c.name.clone()));
                            self.rename_focus = true;
                            ui.close();
                        }
                    }
                    None => {
                        if kit::menu_item(ui, pal, Some(Icon::UserPlus), "Save contact", pal.text)
                            .on_hover_text("Call them later without an invite code")
                            .clicked()
                        {
                            let (name, id) = (peer.name.clone(), peer.id.clone());
                            self.shared.edit_config(|c| {
                                c.upsert_contact(&name, &id);
                            });
                            self.shared.notify(NoticeKind::Info, format!("Saved {name} to your contacts"));
                            ui.close();
                        }
                    }
                }
                if kit::menu_item(ui, pal, Some(Icon::Copy), "Copy ID", pal.text).clicked() {
                    ui.ctx().copy_text(peer.id.clone());
                    self.shared.notify(NoticeKind::Info, format!("Copied {}'s ID", peer.name));
                    ui.close();
                }
            });
    }

    fn mute_button(&mut self, ui: &mut Ui, pal: &Palette, info: &CallInfo, d: f32) -> Response {
        let key = shortcut_text(ui.ctx(), &keys::MUTE);
        let (icon, tone, tip) = if info.muted {
            (Icon::MicOff, Tone::Stop, format!("Unmute ({key})"))
        } else {
            (Icon::Mic, Tone::Plain, format!("Mute ({key})"))
        };
        let level = if info.muted { 0.0 } else { info.input_level };
        let tip = format!("{tip} · right-click to pick a microphone");
        let r = kit::round(ui, pal, icon, tone, d, &tip, level);
        if r.clicked() {
            self.send(Command::SetMuted(!info.muted));
        }
        self.device_menu(&r, pal, true);
        r
    }

    /// Right-click menu on the mic (`input`) or headphones button: pick the device.
    fn device_menu(&mut self, resp: &Response, pal: &Palette, input: bool) {
        let devices = self.devices.clone();
        kit::context_menu(resp, pal)
            .width(280.0)
            .show(|ui| {
                ui.set_min_width(270.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                kit::menu_title(ui, pal, if input { "Microphone" } else { "Speaker" });
                let current = {
                    let c = self.shared.config();
                    if input { c.input_device.clone() } else { c.output_device.clone() }
                };
                let (list, default) = if input {
                    (&devices.inputs, devices.default_input.as_deref())
                } else {
                    (&devices.outputs, devices.default_output.as_deref())
                };
                for (value, label) in device_entries(list, default, current.as_ref()) {
                    let on = value == current;
                    let icon = on.then_some(Icon::Check);
                    let color = if on { pal.accent_text } else { pal.text };
                    if kit::menu_item(ui, pal, icon, &label, color).on_hover_text(&label).clicked() {
                        if !on {
                            self.shared.edit_config(|c| {
                                if input {
                                    c.input_device = value;
                                } else {
                                    c.output_device = value;
                                }
                            });
                            self.send(Command::RestartAudio);
                        }
                        ui.close();
                    }
                }
                kit::menu_separator(ui, pal);
                if kit::menu_item(ui, pal, Some(Icon::Sliders), "Sound settings", pal.text).clicked() {
                    self.open_settings(super::settings::SettingsTab::Audio);
                    ui.close();
                }
            });
    }

    fn deafen_button(&mut self, ui: &mut Ui, pal: &Palette, info: &CallInfo, d: f32) -> Response {
        let key = shortcut_text(ui.ctx(), &keys::DEAFEN);
        let (icon, tone, tip) = if info.deafened {
            (Icon::HeadphonesOff, Tone::Stop, format!("Undeafen ({key})"))
        } else {
            (Icon::Headphones, Tone::Plain, format!("Deafen: hear nobody ({key})"))
        };
        let tip = format!("{tip} · right-click to pick a speaker");
        let r = kit::round(ui, pal, icon, tone, d, &tip, 0.0);
        if r.clicked() {
            self.send(Command::SetDeafened(!info.deafened));
        }
        self.device_menu(&r, pal, false);
        r
    }

    fn share_button(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo, d: f32) -> Response {
        let key = shortcut_text(ui.ctx(), &keys::SHARE);
        let sharing = info.sharing.is_some();
        let (tone, tip) = if sharing {
            (Tone::Accent, format!("Stop sharing ({key})"))
        } else if info.share_starting {
            (Tone::Plain, "Starting your screen share…".to_string())
        } else {
            (Tone::Plain, format!("Share your screen ({key})"))
        };
        let can = state.phase == Phase::InCall && !info.share_starting;
        let r = ui
            .add_enabled_ui(can || sharing, |ui| kit::round(ui, pal, Icon::ShareScreen, tone, d, &tip, 0.0))
            .inner
            .on_disabled_hover_text(if info.share_starting { "Starting your screen share…" } else { "Wait for the call to reconnect" });
        if r.clicked() {
            if sharing {
                self.send(Command::StopShare);
            } else {
                let ctx = ui.ctx().clone();
                self.open_source_picker(&ctx, None);
            }
        }
        r
    }

    fn add_button(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo, d: f32) -> Response {
        let reconnecting = matches!(state.phase, Phase::Reconnecting { .. });
        let tip = format!("Add people ({} / {MAX_ROOM_SIZE})", info.size());
        let r = ui
            .add_enabled_ui(!info.is_full() && !reconnecting, |ui| {
                kit::round(ui, pal, Icon::UserPlus, Tone::Plain, d, &tip, 0.0)
            })
            .inner
            .on_disabled_hover_text(if info.is_full() {
                format!("This call is full ({MAX_ROOM_SIZE} people)")
            } else {
                "Wait for the call to reconnect".to_string()
            });
        if r.clicked() {
            self.open_invite_modal();
        }
        r
    }

    /// The floating controls, centered under the board.
    fn control_pill(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo) {
        let d = 42.0;
        let gap = 8.0;
        let leave_w = 104.0;
        let pad = 8.0;
        let w = 4.0 * d + 4.0 * gap + leave_w + 2.0 * pad;
        ui.horizontal(|ui| {
            ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
            egui::Frame::new()
                .fill(pal.surface)
                .stroke(Stroke::new(1.0, pal.border))
                .corner_radius(CornerRadius::same(((d + 2.0 * pad) / 2.0) as u8))
                .inner_margin(Margin::same(pad as i8))
                .shadow(egui::Shadow {
                    offset: [0, 4],
                    blur: 16,
                    spread: 0,
                    color: Color32::from_black_alpha(28),
                })
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        self.mute_button(ui, pal, info, d);
                        self.deafen_button(ui, pal, info, d);
                        self.share_button(ui, pal, state, info, d);
                        self.add_button(ui, pal, state, info, d);
                        let tip = format!("Leave call ({})", shortcut_text(ui.ctx(), &keys::HANG_UP));
                        if kit::button(ui, pal, Tone::Stop, Some(Icon::HangUp), "Leave", vec2(leave_w, d))
                            .on_hover_text(tip)
                            .clicked()
                        {
                            self.send(Command::HangUp);
                        }
                    });
                });
        });
    }
}

/// Link quality, path and size as one dim line, with an explanation for hover.
fn connection_summary(pal: &Palette, state: &UiState, info: &CallInfo) -> (Color32, String, String) {
    let s = &info.stats;
    let size = if info.is_group() {
        format!(" · {} / {MAX_ROOM_SIZE} people", info.size())
    } else {
        String::new()
    };
    if matches!(state.phase, Phase::Reconnecting { .. }) {
        return (
            pal.warn,
            format!("Reconnecting…{size}"),
            "The connection dropped. Trying to restore it.".into(),
        );
    }
    let ping = s.ping_ms.or((s.rtt_ms > 0).then_some(s.rtt_ms));
    let (color, q) = kit::quality(pal, ping, s.loss_pct);
    let (path, why) = match s.path {
        PathKind::Direct => (" · Direct", "Direct peer-to-peer connection."),
        PathKind::Relay => (
            " · Relay",
            "Going through a relay server. Still end-to-end encrypted, but slower and with \
             limited bandwidth.",
        ),
        PathKind::Unknown => ("", "Finding the best path…"),
    };
    (
        color,
        format!("{q}{path}{size}"),
        format!("{why}\nPacket loss: {:.1} %", s.loss_pct),
    )
}

/// "12:03" since the call started.
pub fn call_timer(info: &CallInfo) -> String {
    format_duration(info.started.elapsed())
}

/// Cell `i` of a grid of `size` tiles, `cols` wide, starting at `origin`.
fn grid_cell(origin: Pos2, cols: usize, size: Vec2, i: usize) -> Rect {
    let (row, col) = (i / cols.max(1), i % cols.max(1));
    Rect::from_min_size(origin + vec2(col as f32 * (size.x + GAP), row as f32 * (size.y + GAP)), size)
}

/// Run `add` in `cell` (without moving `ui`'s cursor) or, with no cell, in `ui`.
fn in_cell<R>(ui: &mut Ui, cell: Option<Rect>, add: impl FnOnce(&mut Ui) -> R) -> R {
    match cell {
        Some(r) => add(&mut ui.new_child(UiBuilder::new().max_rect(r))),
        None => add(ui),
    }
}

/// The shared screen's hover toolbar for a picture this wide: `(width, with
/// volume slider)`, or `None` when even the buttons alone wouldn't fit.
fn hover_bar_layout(stage_w: f32) -> Option<(f32, bool)> {
    if stage_w >= HOVER_BAR_W + 80.0 {
        Some((HOVER_BAR_W, true))
    } else if stage_w >= HOVER_BAR_W - 74.0 + 20.0 {
        Some((HOVER_BAR_W - 74.0, false))
    } else {
        None
    }
}

/// One line of text centered on `center`, cut with an ellipsis past `max_w`.
fn paint_line(p: &egui::Painter, center: Pos2, text: &str, font: FontId, color: Color32, max_w: f32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w.max(20.0));
    let g = p.layout_job(job);
    p.galley(center - g.size() / 2.0, g, color);
}

/// A big centered card for the ringing screens, with buttons under it.
/// Returns the index of the clicked button.
fn big_tile(
    ui: &mut Ui,
    pal: &Palette,
    tile: &BigTile,
    t: Option<f32>,
    buttons: &[(&str, Icon, Tone, &str)],
) -> Option<usize> {
    let area = ui.available_rect_before_wrap();
    let w = (area.width() - 8.0).min(320.0);
    let h = (area.height() - 130.0).clamp(200.0, 330.0);
    let top = area.top() + ((area.height() - 100.0 - h) / 2.0).max(0.0);
    let card = Rect::from_min_size(pos2(area.center().x - w / 2.0, top), vec2(w, h));
    if let Some(tip) = tile.tip {
        ui.interact(card, ui.scope_id().with("big_tile"), Sense::hover())
            .on_hover_text(tip);
    }
    let p = ui.painter();
    let tint = widgets::avatar_color(tile.id);
    p.rect(
        card,
        CornerRadius::same(pal.radius),
        kit::mix(pal.surface, tint, 0.16),
        Stroke::new(1.0, pal.border),
        StrokeKind::Inside,
    );
    let d = (h * 0.3).clamp(72.0, 100.0);
    let c = pos2(card.center().x, card.top() + h * 0.4);
    widgets::paint_ripples(p, c, d / 2.0, t, kit::mix(tint, pal.text, 0.2));
    kit::paint_avatar(p, c, d, tile.name, tile.id, 0.0, pal.go_text);
    paint_line(p, pos2(c.x, card.bottom() - 62.0), tile.name, FontId::proportional(22.0), pal.text, w - 32.0);
    paint_line(p, pos2(c.x, card.bottom() - 34.0), &tile.sub, FontId::proportional(13.0), pal.weak, w - 32.0);

    let bw = 128.0;
    let total = buttons.len() as f32 * bw + (buttons.len().saturating_sub(1)) as f32 * GAP;
    let mut x = card.center().x - total / 2.0;
    let mut clicked = None;
    for (i, (label, icon, tone, key)) in buttons.iter().enumerate() {
        let r = Rect::from_min_size(pos2(x, card.bottom() + 18.0), vec2(bw, 44.0));
        let resp = ui.put(r, |ui: &mut Ui| kit::button(ui, pal, *tone, Some(*icon), label, vec2(bw, 44.0)));
        if resp.on_hover_text(*key).clicked() {
            clicked = Some(i);
        }
        x += bw + GAP;
    }
    if let Some((note, color)) = &tile.note {
        let y = card.bottom() + 18.0 + 44.0 + 20.0;
        paint_line(ui.painter(), pos2(card.center().x, y), note, FontId::proportional(12.5), *color, area.width() - 16.0);
    }
    clicked
}

/// What a person tile shows.
struct PersonTile<'a> {
    name: &'a str,
    id: &'a str,
    note: &'a str,
    level: f32,
    muted: bool,
    me: bool,
}

/// A person in the call, glowing while they speak.
fn person_tile(ui: &mut Ui, pal: &Palette, size: Vec2, t: &PersonTile) -> Response {
    let sense = if t.me { Sense::hover() } else { Sense::click() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let label = if t.me { format!("{} (you)", t.name) } else { t.name.to_string() };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, !t.me, &label));
    let p = ui.painter();
    let r = CornerRadius::same(pal.radius.min(20));
    let tint = widgets::avatar_color(t.id);
    let speaking = t.level > 0.05;
    let hovered = resp.hovered() && !t.me;
    let fill = kit::mix(pal.surface, tint, if hovered { 0.22 } else { 0.12 });
    let stroke = if speaking {
        Stroke::new(3.0, pal.go.gamma_multiply(0.45 + 0.55 * t.level.sqrt()))
    } else {
        Stroke::new(1.0, pal.border)
    };
    p.rect(rect, r, fill, stroke, StrokeKind::Inside);
    let small = size.y < 100.0;
    let d = (size.y * if small { 0.42 } else { 0.4 }).clamp(28.0, 110.0);
    let c = pos2(rect.center().x, rect.top() + size.y * if small { 0.38 } else { 0.42 });
    kit::paint_avatar(p, c, d, t.name, t.id, 0.0, pal.go_text);
    if t.muted {
        kit::badge(p, pal, c + Vec2::splat(d * 0.36), (d * 0.36).max(16.0), Icon::MicOff, pal.stop);
    }
    let font = FontId::proportional(if small { 11.5 } else { 14.5 });
    let y = c.y + d / 2.0 + if small { 10.0 } else { 18.0 };
    paint_line(p, pos2(rect.center().x, y), &label, font, pal.text, rect.width() - 16.0);
    if !small && !t.note.is_empty() {
        paint_line(p, pos2(rect.center().x, y + 20.0), t.note, FontId::proportional(12.0), pal.weak, rect.width() - 16.0);
    }
    if resp.has_focus() {
        kit::focus_ring(ui, pal, rect, r);
    }
    resp
}

/// Returns true when its close button was clicked.
fn stats_overlay(ui: &mut Ui, pal: &Palette, info: &CallInfo) -> bool {
    let s = &info.stats;
    let mut close = false;
    egui::Frame::new()
        .fill(pal.surface.gamma_multiply(0.97))
        .stroke(Stroke::new(1.0, pal.border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(12))
        .shadow(ui.visuals().popup_shadow)
        .show(ui, |ui| {
            ui.set_width(240.0);
            ui.horizontal(|ui| {
                widgets::icon(ui, Icon::Stats, 16.0, pal.accent_text);
                ui.label(RichText::new("Connection details").size(14.0).strong().color(pal.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let tip = format!("Hide ({})", shortcut_text(ui.ctx(), &keys::STATS));
                    close = kit::round(ui, pal, Icon::Close, Tone::Ghost, 24.0, &tip, 0.0).clicked();
                });
            });
            ui.add_space(2.0);
            let (path, path_color) = match s.path {
                PathKind::Direct => ("Direct (P2P)", pal.go_text),
                PathKind::Relay => ("Relay server", pal.warn),
                PathKind::Unknown => ("Detecting…", pal.weak),
            };
            let sections = stats_sections(info);
            // Short windows: scroll instead of spilling past the board.
            let max_h = (ui.available_height() - 28.0).max(80.0);
            egui::ScrollArea::vertical()
                .max_height(max_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (i, (title, rows)) in sections.into_iter().enumerate() {
                        if let Some(title) = title {
                            ui.add_space(6.0);
                            ui.label(RichText::new(title).size(12.0).strong().color(pal.text));
                        }
                        egui::Grid::new(("stats_grid", i))
                            .num_columns(2)
                            .min_col_width(90.0)
                            .spacing([10.0, 3.0])
                            .show(ui, |ui| {
                                if i == 0 {
                                    ui.label(RichText::new("Path").size(12.0).color(pal.weak));
                                    ui.label(RichText::new(path).size(12.0).monospace().strong().color(path_color));
                                    ui.end_row();
                                }
                                for (k, v) in rows {
                                    ui.label(RichText::new(k).size(12.0).color(pal.weak));
                                    ui.label(RichText::new(v).size(12.0).monospace().color(pal.text));
                                    ui.end_row();
                                }
                            });
                    }
                });
        });
    close
}

type StatsRows = Vec<(String, String)>;

/// The stats overlay's rows: the connection first, then one titled section per share
/// that is running, and per-peer rows when in a group call.
fn stats_sections(info: &CallInfo) -> Vec<(Option<&'static str>, StatsRows)> {
    let s = &info.stats;
    let ping = s
        .ping_ms
        .map(|p| format!("{p} ms"))
        .unwrap_or_else(|| "–".into());
    let row = |k: &str, v: String| (k.to_string(), v);
    let mut sections = vec![(
        None,
        vec![
            row("RTT (QUIC / ping)", format!("{} ms / {ping}", s.rtt_ms)),
            row("Packet loss", format!("{:.1} %", s.loss_pct)),
            row("Up / down", format!("{} / {} kbps", s.sent_kbps, s.recv_kbps)),
            row("Jitter buffer", format!("{} ms", s.jitter_buffer_ms)),
            row(
                "Audio lost / late",
                format!("{} / {}", s.packets_lost, s.packets_late),
            ),
        ],
    )];
    if info.sharing.is_some() {
        sections.push((
            Some("Your share"),
            vec![
                row(
                    "Video out",
                    format!("{} kbps · {} fps", s.video_send_kbps, s.video_send_fps),
                ),
                row(
                    "Target",
                    format!("{} kbps · {} fps", s.video_target_kbps, s.video_target_fps),
                ),
                row(
                    "Encoder",
                    s.video_encoder.clone().unwrap_or_else(|| "–".into()),
                ),
                row("Watchers", info.share_watchers.to_string()),
                row("Frames dropped", s.frames_dropped.to_string()),
            ],
        ));
    }
    if let Some(watched) = info.watched()
        && let Some((w, h)) = watched.remote_share
    {
        let size = if watched.remote_share_fps > 0 {
            format!("{w}×{h} · {} fps", watched.remote_share_fps)
        } else {
            format!("{w}×{h}")
        };
        let mut rows = vec![
            row(
                "Video in",
                format!("{} kbps · {} fps", s.video_recv_kbps, s.video_recv_fps),
            ),
            row("Sent as", size),
        ];
        if info.is_group() {
            rows.insert(0, row("Sharer", watched.name.clone()));
        }
        sections.push((Some("Their share"), rows));
    }
    if info.is_group() {
        let peer_rows = info
            .peers
            .iter()
            .map(|p| {
                let summary = match peer_status_label(p.status) {
                    Some(st) => st,
                    None => {
                        let path = match p.stats.path {
                            PathKind::Direct => "direct",
                            PathKind::Relay => "relay",
                            PathKind::Unknown => "…",
                        };
                        let rtt = p.stats.ping_ms.unwrap_or(p.stats.rtt_ms);
                        format!(
                            "{path} · {rtt} ms · {:.1}% · {}/{}k",
                            p.stats.loss_pct, p.stats.sent_kbps, p.stats.recv_kbps
                        )
                    }
                };
                (p.name.clone(), summary)
            })
            .collect();
        sections.push((Some("Peers"), peer_rows));
    }
    sections
}

pub(super) fn source_matches_filter(name: &str, filter: &str) -> bool {
    let needle = filter.trim().to_lowercase();
    needle.is_empty() || name.to_lowercase().contains(&needle)
}

/// Returns `selected` only if it is present in `list` and matches `filter`.
pub(super) fn visible_picker_selection<'a>(
    selected: Option<&'a CaptureSource>,
    list: &[CaptureSource],
    filter: &str,
) -> Option<&'a CaptureSource> {
    let sel = selected?;
    list.iter()
        .any(|s| s == sel && source_matches_filter(&s.name, filter))
        .then_some(sel)
}

/// "You're sharing Firefox · 1920×1080 · 60 fps with sound".
fn sharing_text(
    prefix: &str,
    src: &str,
    resolution: Option<(u32, u32)>,
    fps: u32,
    audio: bool,
) -> String {
    let mut text = format!("{prefix} {src}");
    if let Some((w, h)) = resolution {
        text.push_str(&format!(" · {w}×{h}"));
    }
    if fps > 0 {
        text.push_str(&format!(" · {fps} fps"));
    }
    if audio {
        text.push_str(" with sound");
    }
    text
}

/// Short status text for a peer that is not yet connected (or reconnecting).
fn peer_status_label(status: PeerStatus) -> Option<String> {
    match status {
        PeerStatus::Inviting => Some("Inviting…".into()),
        PeerStatus::Ringing => Some("Ringing…".into()),
        PeerStatus::Connecting => Some("Connecting…".into()),
        PeerStatus::Connected => None,
        PeerStatus::Reconnecting { deadline } => {
            let left = deadline.saturating_duration_since(Instant::now()).as_secs();
            Some(format!("Reconnecting… {left} s"))
        }
    }
}

/// Tooltip for "You're sharing …", noting when our window is kept out of the share.
fn sharing_hover(text: String, info: &CallInfo, enabled: bool) -> String {
    if super::self_capture::wanted(enabled, true, Some(info)) {
        format!(
            "{text}\ncall-app's window is hidden from your share while it shows their \
             screen, so they don't see their own screen mirrored back."
        )
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use call_video::SourceKind;

    #[test]
    fn firewall_hint_states() {
        let blocked = Ok(FwStatus::Blocked);
        let no_rule = Ok(FwStatus::NoRule);
        let allowed = Ok(FwStatus::Allowed);
        // Direct, dismissed, or only briefly relayed: nothing.
        assert_eq!(firewall_hint(false, Some(&blocked), false, None), FirewallHint::None);
        // Still checking, or the firewall isn't the cause.
        assert_eq!(firewall_hint(true, None, false, None), FirewallHint::None);
        assert_eq!(firewall_hint(true, Some(&allowed), false, None), FirewallHint::None);
        let unreadable = Err("COM error".to_string());
        assert_eq!(firewall_hint(true, Some(&unreadable), false, None), FirewallHint::None);
        assert_eq!(
            firewall_hint(true, Some(&blocked), false, None),
            FirewallHint::Offer { blocked: true }
        );
        assert_eq!(
            firewall_hint(true, Some(&no_rule), false, None),
            FirewallHint::Offer { blocked: false }
        );
        // While fixing, then after each outcome.
        assert_eq!(firewall_hint(true, Some(&blocked), true, None), FirewallHint::Fixing);
        let cancelled = Ok(FixOutcome::Cancelled);
        assert_eq!(
            firewall_hint(true, Some(&blocked), false, Some(&cancelled)),
            FirewallHint::Offer { blocked: true }
        );
        let done = Ok(FixOutcome::Done(FwStatus::Allowed));
        assert_eq!(
            firewall_hint(true, Some(&blocked), false, Some(&done)),
            FirewallHint::AllowedStillRelay
        );
        let still = Ok(FixOutcome::Done(FwStatus::Blocked));
        assert_eq!(
            firewall_hint(true, Some(&blocked), false, Some(&still)),
            FirewallHint::StillBlocked
        );
        let failed = Err("netsh failed".to_string());
        assert_eq!(
            firewall_hint(true, Some(&blocked), false, Some(&failed)),
            FirewallHint::Failed("netsh failed".into())
        );
        // Going direct hides everything, even a finished fix.
        assert_eq!(firewall_hint(false, Some(&blocked), false, Some(&done)), FirewallHint::None);
    }

    #[test]
    fn hover_bar_drops_the_slider_then_hides_on_small_pictures() {
        assert_eq!(hover_bar_layout(432.0), Some((HOVER_BAR_W, true)));
        let (w, slider) = hover_bar_layout(220.0).unwrap();
        assert!(!slider && w + 20.0 <= 220.0);
        assert_eq!(hover_bar_layout(120.0), None);
    }

    #[test]
    fn grid_cells_wrap_into_rows() {
        let size = vec2(100.0, 80.0);
        let o = pos2(10.0, 20.0);
        // One column (a tall window): the second person goes under the first.
        assert_eq!(grid_cell(o, 1, size, 1).min, pos2(10.0, 20.0 + 80.0 + GAP));
        // Two columns: side by side, then a new row.
        assert_eq!(grid_cell(o, 2, size, 1).min, pos2(10.0 + 100.0 + GAP, 20.0));
        assert_eq!(grid_cell(o, 2, size, 2).min, pos2(10.0, 20.0 + 80.0 + GAP));
    }

    #[test]
    fn fit_keeps_aspect() {
        let s = fit_size(Vec2::new(1920.0, 1080.0), Vec2::new(960.0, 960.0));
        assert_eq!(s, Vec2::new(960.0, 540.0));
        let s = fit_size(Vec2::new(1080.0, 1920.0), Vec2::new(960.0, 960.0));
        assert_eq!(s, Vec2::new(540.0, 960.0));
        // Upscales small images too.
        let s = fit_size(Vec2::new(320.0, 240.0), Vec2::new(640.0, 600.0));
        assert_eq!(s, Vec2::new(640.0, 480.0));
        assert_eq!(fit_size(Vec2::ZERO, Vec2::new(10.0, 10.0)), Vec2::ZERO);
        assert_eq!(
            fit_size(Vec2::new(10.0, 10.0), Vec2::new(-1.0, 10.0)),
            Vec2::ZERO
        );
    }

    #[test]
    fn quality_levels() {
        assert_eq!(quality(None, 0.0), Quality::Unknown);
        assert_eq!(quality(Some(40), 0.5), Quality::Good);
        assert_eq!(quality(Some(40), 4.0), Quality::Fair);
        assert_eq!(quality(Some(200), 0.0), Quality::Fair);
        assert_eq!(quality(Some(400), 0.0), Quality::Poor);
        assert_eq!(quality(Some(40), 12.0), Quality::Poor);
    }

    #[test]
    fn connection_line_names_path_and_group_size() {
        let pal = &PAL;
        let in_call = UiState { phase: Phase::InCall, ..Default::default() };
        let mut info = CallInfo::new("Bob".into(), "peer".into(), false);
        info.stats.ping_ms = Some(40);
        info.stats.path = PathKind::Relay;
        let (_, text, tip) = connection_summary(pal, &in_call, &info);
        assert_eq!(text, "Good · 40 ms · Relay");
        assert!(tip.contains("relay server"));
        info.peers.push(PeerInfo::new("carol".into(), "Carol".into(), PeerStatus::Ringing));
        let (_, text, _) = connection_summary(pal, &in_call, &info);
        assert!(text.ends_with(&format!("3 / {MAX_ROOM_SIZE} people")), "{text}");
        let reconnecting = UiState {
            phase: Phase::Reconnecting { deadline: Instant::now() },
            ..Default::default()
        };
        let (color, text, _) = connection_summary(pal, &reconnecting, &info);
        assert_eq!(color, pal.warn);
        assert!(text.starts_with("Reconnecting"));
    }

    #[test]
    fn sharing_banner_text() {
        assert_eq!(
            sharing_text("Sharing", "Monitor 1", Some((1920, 1080)), 60, true),
            "Sharing Monitor 1 · 1920×1080 · 60 fps with sound"
        );
        assert_eq!(
            sharing_text("Sharing", "Firefox", None, 0, false),
            "Sharing Firefox"
        );
    }

    #[test]
    fn stats_show_a_section_per_running_share() {
        let titles = |info: &CallInfo| -> Vec<Option<&'static str>> {
            stats_sections(info).into_iter().map(|(t, _)| t).collect()
        };
        let mut info = CallInfo::new("Bob".into(), "peer".into(), false);
        assert_eq!(titles(&info), vec![None]);

        info.sharing = Some("Monitor 1".into());
        assert_eq!(titles(&info), vec![None, Some("Your share")]);

        // Both share at once: both directions are listed.
        info.peers[0].remote_share = Some((2560, 1440));
        info.peers[0].remote_share_fps = 60;
        info.watched_share = Some("peer".into());
        info.share_watchers = 1;
        let sections = stats_sections(&info);
        assert_eq!(
            titles(&info),
            vec![None, Some("Your share"), Some("Their share")]
        );
        let ours = &sections[1].1;
        assert!(ours.contains(&("Watchers".to_string(), "1".to_string())));
        let theirs = &sections[2].1;
        assert!(theirs.contains(&("Sent as".to_string(), "2560×1440 · 60 fps".to_string())));

        // Stopping ours keeps theirs.
        info.sharing = None;
        assert_eq!(titles(&info), vec![None, Some("Their share")]);

        // Group call adds per-peer rows.
        info.peers
            .push(PeerInfo::new("carol".into(), "Carol".into(), PeerStatus::Ringing));
        let group_sections = stats_sections(&info);
        assert_eq!(
            titles(&info),
            vec![None, Some("Their share"), Some("Peers")]
        );
        let peers_rows = &group_sections[2].1;
        assert_eq!(peers_rows.len(), 2);
        assert_eq!(peers_rows[1], ("Carol".to_string(), "Ringing…".to_string()));
    }

    #[test]
    fn picker_hides_filtered_out_selection() {
        let mon = CaptureSource {
            id: 1,
            name: "Monitor 1".into(),
            kind: SourceKind::Monitor,
        };
        let win = CaptureSource {
            id: 2,
            name: "Firefox".into(),
            kind: SourceKind::Window,
        };
        let list = [mon.clone(), win.clone()];
        assert_eq!(visible_picker_selection(Some(&mon), &list, ""), Some(&mon));
        assert_eq!(
            visible_picker_selection(Some(&mon), &list, "mon"),
            Some(&mon)
        );
        // Filtering to another source or no matches hides the old selection.
        assert_eq!(visible_picker_selection(Some(&mon), &list, "fire"), None);
        assert_eq!(visible_picker_selection(Some(&mon), &list, "zzz"), None);
    }

    #[test]
    fn picker_draft_only_commits_when_applied() {
        use crate::config::ShareResolution;
        let mut cfg = crate::config::Config::default();
        let mut draft = super::super::PickerDraft::from_config(&cfg);
        draft.fps = 60;
        draft.resolution = ShareResolution::P1440;
        draft.audio = !cfg.share_audio;
        // Cancelling drops the draft without modifying config.
        assert_eq!(cfg.share_fps, 30);
        assert_eq!(cfg.share_max_resolution, ShareResolution::P1080);
        // Confirming applies the draft to config.
        draft.apply_to(&mut cfg);
        assert_eq!(cfg.share_fps, 60);
        assert_eq!(cfg.share_max_resolution, ShareResolution::P1440);
        assert_eq!(cfg.share_audio, draft.audio);
    }
}
