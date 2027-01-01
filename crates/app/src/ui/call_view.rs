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

use super::home::GAP;
use super::kit::{self, Palette, Tone};
use super::settings::device_entries;
use super::widgets::{self, Icon};
use super::{App, keys, shortcut_text};
use crate::call::logic::{format_duration, join_names, short_id};
use crate::call::{CallInfo, Command, NoticeKind, PeerInfo, PeerStatus, Phase, UiState};
use crate::firewall::{FixOutcome, Status as FwStatus};

/// Incoming calls ignore Enter this long after appearing, so a keypress meant for
/// something else doesn't answer the call.
const ACCEPT_KEY_DELAY: Duration = Duration::from_millis(700);
/// After typing, such as a chat message the call came in on, `Enter` only answers
/// once the keys have rested this long.
const ACCEPT_TYPING_PAUSE: Duration = Duration::from_millis(1500);
/// In full screen, the controls hide after the mouse and keyboard rest this long.
const FS_IDLE_HIDE: f32 = 2.5;
/// Width of the Leave button with its name on it.
const LEAVE_W: f32 = 104.0;
/// Width of the hover toolbar on the shared screen, volume slider included.
const HOVER_BAR_W: f32 = 228.0;
/// The shared-screen stage while the first frame decodes. Video overlays (this,
/// the stream tag, the full-screen backdrop) stay dark in both themes: they sit
/// on or stand in for the picture, not the board.
const STAGE_WAIT_FILL: Color32 = Color32::from_rgb(0x20, 0x1b, 0x18);
/// Height of each compact tile in the people strip under a watched screen.
const PEOPLE_STRIP_TILE_H: f32 = 76.0;
/// Inner padding around the people strip so tile focus rings never clip.
const PEOPLE_STRIP_PAD: f32 = 5.0;
/// Height kept under the shared screen for the strip of people:
/// 6 px item_spacing + 2 px gap + 10 px vertical frame margin + 76 px tile + 14 px scrollbar clearance.
const PEOPLE_STRIP_H: f32 = 6.0 + 2.0 + 2.0 * PEOPLE_STRIP_PAD + PEOPLE_STRIP_TILE_H + 14.0;

/// Maximum height reserved for the watched video stage above the people strip.
fn watched_stage_max_height(avail_y: f32) -> f32 {
    (avail_y - PEOPLE_STRIP_H).max(80.0)
}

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
    /// next frame at 30 fps while animating, or 250 ms only when `has_timer` is true.
    fn anim_t(&self, ui: &Ui, since: Instant, has_timer: bool) -> Option<f32> {
        let still = self.reduce_motion();
        if !still {
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        } else if has_timer {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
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
        let pal = kit::palette(ui.ctx());
        let t = self.anim_t(ui, since, true);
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
        if big_tile(ui, pal, &tile, t, ringing, &cancel).is_some() {
            self.send(Command::Cancel);
        }
    }

    pub(super) fn incoming(&mut self, ui: &mut Ui, name: &str, peer_id: &str, room: &[String]) {
        let pal = kit::palette(ui.ctx());
        let since = self.incoming_since.unwrap_or_else(Instant::now);
        let t = self.anim_t(ui, since, false);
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
        match big_tile(ui, pal, &tile, t, true, &buttons) {
            Some(0) => self.send(Command::Decline),
            Some(_) => self.send(Command::Accept),
            None => {}
        }
    }

    /// Enter answers (after a short delay, when no button like "Decline" has focus);
    /// Esc declines.
    pub(super) fn incoming_keys(&mut self, ctx: &egui::Context) {
        let typed = self.typed_at.map(|t| t.elapsed());
        let ready = self
            .incoming_since
            .is_some_and(|t| answer_key_ready(t.elapsed(), typed));
        let nothing_focused = ctx.memory(|m| m.focused().is_none());
        if incoming_enter_accepts(ready, nothing_focused)
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter))
        {
            self.send(Command::Accept);
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.send(Command::Decline);
        }
    }

    pub(super) fn in_call(&mut self, ui: &mut Ui, state: &UiState, fullscreen: bool) {
        let pal = kit::palette(ui.ctx());
        let ctx = ui.ctx().clone();
        let Some(info) = state.call.clone() else {
            ctx.request_repaint_after(Duration::from_millis(50));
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

        // The chat sits beside the call when there's room, else over the board: the
        // header, the notices and the controls always stay.
        let chat = self.chat_visible(state);
        let beside = chat && super::chat::beside_call(ctx.content_rect().width());
        if beside {
            egui::Panel::right("call_chat")
                .exact_size(super::chat::CALL_SIDE_W)
                .resizable(false)
                .show_separator_line(false)
                .frame(egui::Frame::new().fill(pal.bg))
                .show(ui, |ui| {
                    let edge = ui.max_rect();
                    self.chat_page(ui, state);
                    ui.painter().vline(edge.left() + 0.5, edge.y_range(), Stroke::new(1.0, pal.border));
                });
        }

        let mut any_level_active = false;
        egui::Panel::bottom("call_pill")
            .frame(egui::Frame::new().fill(pal.bg).inner_margin(Margin {
                left: 12,
                right: 12,
                top: 6,
                bottom: 14,
            }))
            .show_separator_line(false)
            .show(ui, |ui| {
                any_level_active |= self.control_pill(ui, pal, state, &info);
            });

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
                if chat && !beside {
                    self.chat_over_board(ui, pal, state, &info, fullscreen);
                } else if info.watched().is_some() {
                    self.sharer_chips(ui, pal, &info);
                    let avail = ui.available_size();
                    let max_h = watched_stage_max_height(avail.y);
                    // The picture and the people under it sit together, centered,
                    // instead of the picture floating in the middle of a tall gap.
                    let h = match self.remote_video.texture() {
                        Some((_, size)) => fit_size(size, vec2(avail.x, max_h)).y.clamp(80.0, max_h),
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
                            egui::Frame::new()
                                .inner_margin(Margin::same(PEOPLE_STRIP_PAD as i8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        any_level_active |= self.people(
                                            ui,
                                            pal,
                                            state,
                                            &info,
                                            vec2(96.0, PEOPLE_STRIP_TILE_H),
                                            None,
                                        );
                                    });
                                });
                        });
                } else {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Frame::new().inner_margin(Margin::same(5)).show(ui, |ui| {
                                any_level_active |= self.people_board(ui, pal, state, &info);
                            });
                        });
                }
                if self.show_stats {
                    let at = Rect::from_min_size(board.min + vec2(8.0, 8.0), vec2(264.0, board.height() - 16.0));
                    if stats_overlay_area(&ctx, pal, &info, at) {
                        self.set_show_stats(false);
                    }
                }
            });

        // Drive live rings at 20 fps while audio or pending animations are active;
        // back off to 250 ms during quiet calls (decoded video frames already trigger
        // their own repaints, and Settings' mic meter schedules its own 50 ms tick).
        let any_pending = info.peers.iter().any(|p| !p.is_connected());
        let fast_tick = any_level_active || (any_pending && kit::motion_on(ui));
        ctx.request_repaint_after(Duration::from_millis(if fast_tick { 50 } else { 250 }));
    }

    /// In a narrow window the chat takes the board's place, under a small picture of
    /// the share being watched when the window is tall enough for both.
    fn chat_over_board(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo, fullscreen: bool) {
        // To the edges of the window, past the panel's margin.
        let mut area = ui.available_rect_before_wrap().expand2(vec2(16.0, 4.0));
        if info.watched().is_some() && !fullscreen && area.height() >= 470.0 {
            let h = (area.height() * 0.32).min(220.0);
            let stage = Rect::from_min_size(area.min + vec2(16.0, 4.0), vec2(area.width() - 32.0, h));
            self.video_stage(ui, pal, stage, info, false);
            area.min.y = stage.bottom() + 8.0;
        }
        let mut child = ui.new_child(egui::UiBuilder::new().id_salt("call_chat").max_rect(area));
        child.set_clip_rect(area);
        child.painter().hline(area.x_range(), area.top() + 0.5, Stroke::new(1.0, pal.border));
        self.chat_page(&mut child, state);
    }

    /// Title, link quality, timer, pin and settings.
    fn call_header(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            let right_w = 208.0;
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() - right_w).max(110.0));
                ui.spacing_mut().item_spacing.y = 0.0;
                let title = info.title();
                ui.add(egui::Label::new(RichText::new(&title).size(19.0).strong().color(pal.text)).truncate().show_tooltip_when_elided(false))
                    .on_hover_text(&title);
                let (color, text, tip) = connection_summary(pal, state, info);
                let reconnecting = matches!(state.phase, Phase::Reconnecting { .. });
                kit::dot_label_pulsing(ui, color, &text, pal.weak, reconnecting).on_hover_text(tip);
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
                egui::Frame::new()
                    .fill(pal.raised)
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(9, 4))
                    .show(ui, |ui| {
                        ui.label(RichText::new(call_timer(info)).monospace().size(13.5).color(pal.text));
                    })
                    .response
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
                } else {
                    kit::paint_shadow(&p, rect, radius, 6, 22, 34);
                }
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                p.add(egui::epaint::RectShape::filled(rect, radius, Color32::WHITE).with_texture(id, uv));
                if !fullscreen {
                    p.rect_stroke(rect, radius, Stroke::new(1.0, pal.border), StrokeKind::Outside);
                    if resp.has_focus() {
                        kit::focus_ring(ui, pal, rect, radius);
                    }
                }
                if resp.double_clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                }
            }
            None => {
                // Waiting for the first decoded keyframe of the watched share.
                if !fullscreen {
                    kit::paint_shadow(&p, area, radius, 6, 22, 30);
                }
                // Stays dark in both themes: it stands in for the (dark-framed) picture.
                p.rect_filled(area, radius, STAGE_WAIT_FILL);
                if pal.dark {
                    // Separate it from the charcoal board it would otherwise melt into.
                    p.rect_stroke(area, radius, Stroke::new(1.0, pal.border), StrokeKind::Inside);
                }
                paint_line(
                    &p,
                    area.center() + vec2(0.0, 18.0),
                    &format!("Waiting for {}'s screen…", peer.name),
                    FontId::proportional(13.0),
                    Color32::from_gray(200),
                    area.width() - 24.0,
                );
                let spin = Rect::from_center_size(area.center() - vec2(0.0, 12.0), Vec2::splat(22.0));
                // A child Ui, not `ui.put`: put would move the layout cursor up to the
                // spinner, and the people strip would then be drawn over the stage.
                widgets::spinner(&mut ui.new_child(UiBuilder::new().max_rect(spin)), 22.0, Color32::from_gray(220));
                return;
            }
        }
        if fullscreen {
            return;
        }
        let vol_slider_key = ui.scope_id().with("stage_vol_id");
        let hud_ids_key = ui.scope_id().with("stage_hud_ids");
        let last_vol_id = ui.data(|d| d.get_temp::<egui::Id>(vol_slider_key));
        let dragging_vol = ui.ctx().dragged_id().is_some_and(|d| Some(d) == last_vol_id)
            || ui.ctx().drag_stopped_id().is_some_and(|d| Some(d) == last_vol_id);
        let focused = ui.ctx().memory(|m| m.focused());
        let last_hud_ids = ui.data(|d| d.get_temp::<[Option<egui::Id>; 5]>(hud_ids_key).unwrap_or([None; 5]));
        let stage_active = video_hud_active(
            ui.rect_contains_pointer(rect),
            dragging_vol,
            resp.has_focus(),
            focused,
            &last_hud_ids,
        );
        let hud_vis = kit::bool_t(ui, ui.scope_id().with("video_hud"), stage_active, 0.14);
        if hud_vis <= 0.01 {
            return;
        }
        // Stream size, top-left (capped so it never runs under the top-right toolbar).
        if !self.show_stats
            && let Some((w, h)) = peer.remote_share
            && let Some(max_w) = stream_tag_max_width(rect.width())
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
            let g = p.layout_job(kit::one_line(&text, FontId::proportional(12.0), Color32::WHITE, max_w));
            let tag = Rect::from_min_size(rect.min + vec2(10.0, 10.0), g.size() + vec2(16.0, 8.0));
            p.rect_filled(tag, CornerRadius::same(10), Color32::from_black_alpha((165.0 * hud_vis) as u8));
            p.galley(tag.min + vec2(8.0, 4.0), g, Color32::WHITE.gamma_multiply(hud_vis));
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
        child.multiply_opacity(hud_vis);
        let ctx = ui.ctx().clone();
        let mut hud_ids = [None; 5];
        kit::floating_pill(pal, 20)
            .inner_margin(Margin::symmetric(6, 4))
            .show(&mut child, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let mut vol = self.shared.config().share_volume;
                    if ui.ctx().dragged_id().is_none() && vol > 0.01 {
                        self.saved_share_volume = vol;
                    }
                    let muted = vol <= 0.001;
                    let (icon, tip) = if muted {
                        (Icon::VolumeOff, "Unmute the sound they share")
                    } else {
                        (Icon::Volume, "Mute the sound they share")
                    };
                    let mute_r = kit::round(ui, pal, icon, if muted { Tone::Stop } else { Tone::Ghost }, 30.0, tip, 0.0);
                    hud_ids[0] = Some(mute_r.id);
                    if stage_active && mute_r.clicked() {
                        self.toggle_share_sound_mute();
                        vol = self.shared.config().share_volume;
                    }
                    if with_slider {
                        ui.scope(|ui| {
                            ui.spacing_mut().slider_width = 70.0;
                            let s = ui
                                .add(egui::Slider::new(&mut vol, 0.0..=2.0).show_value(false).trailing_fill(true))
                                .on_hover_text(format!("Shared sound volume: {:.0}%", vol * 100.0));
                            s.widget_info(|| {
                                egui::WidgetInfo::slider(
                                    ui.is_enabled(),
                                    (vol * 100.0).round() as f64,
                                    "Shared sound volume",
                                )
                            });
                            hud_ids[1] = Some(s.id);
                            ui.data_mut(|d| d.insert_temp(vol_slider_key, s.id));
                            if stage_active || s.dragged() || s.drag_stopped() {
                                self.apply_volume(&s, |c| c.share_volume = vol);
                                if !s.dragged() && vol > 0.01 {
                                    self.saved_share_volume = vol;
                                }
                            }
                        });
                    }
                    let ref_r = kit::round(ui, pal, Icon::Refresh, Tone::Ghost, 30.0, "Refresh the picture (asks for a fresh frame)", 0.0);
                    hud_ids[2] = Some(ref_r.id);
                    if stage_active && ref_r.clicked() {
                        self.send(Command::RequestKeyframe);
                    }
                    let tip = format!("Stop watching {}'s screen", peer.name);
                    let close_r = kit::round(ui, pal, Icon::Close, Tone::Ghost, 30.0, &tip, 0.0);
                    hud_ids[3] = Some(close_r.id);
                    if stage_active && close_r.clicked() {
                        self.send(Command::WatchShare(None));
                    }
                    let fs_r = kit::round(ui, pal, Icon::Fullscreen, Tone::Ghost, 30.0, "Full screen (F11 or double-click)", 0.0);
                    hud_ids[4] = Some(fs_r.id);
                    if stage_active && fs_r.clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                    }
                });
            });
        ui.data_mut(|d| d.insert_temp(hud_ids_key, hud_ids));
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
                    if stats_overlay_area(&ctx, pal, info, at) {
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
            || self.active_sheet.is_open();
        let vis = kit::bool_t(ui, egui::Id::unique("fs_controls_vis"), show, 0.18);
        if !show && vis <= 0.01 {
            self.fs_controls_rect = None;
            ctx.set_cursor_icon(egui::CursorIcon::None);
            // Hidden controls shouldn't keep focus (Space would press an invisible button).
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
            if matches!(state.phase, Phase::Reconnecting { .. }) || self.show_stats {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
            return;
        }
        // Only schedule the 250 ms idle poll when a countdown or live overlay needs it
        // (not continuously while an open settings/picker/invite sheet holds controls up).
        let needs_tick = pointer_idle < FS_IDLE_HIDE
            || key_idle < FS_IDLE_HIDE
            || matches!(state.phase, Phase::Reconnecting { .. })
            || self.show_stats;
        if needs_tick {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let slide_y = -24.0 + 10.0 * (1.0 - vis);
        let area = egui::Area::new(egui::Id::unique("fs_controls"))
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, slide_y))
            .order(egui::Order::Foreground)
            .interactable(show)
            .show(&ctx, |ui| {
                ui.multiply_opacity(vis);
                kit::floating_pill(pal, 30)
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
                            let unread = self.shared.chat.snapshot().unread();
                            let r = kit::round(ui, pal, Icon::Chat, Tone::Plain, d, "Chats (leaves full screen)", 0.0);
                            kit::count_badge(ui.painter(), pal, r.rect.center() + vec2(15.0, -15.0), unread);
                            if r.clicked() {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                                if !self.chat_visible(state) {
                                    self.toggle_chats(state);
                                }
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
        let reveal = kit::reveal_t(ctx, egui::Id::unique("fs_status_reveal"), 0.14);
        let area = egui::Area::new(egui::Id::unique("fs_status"))
            .anchor(Align2::CENTER_TOP, vec2(0.0, 16.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.multiply_opacity(reveal);
                kit::floating_pill(pal, 20)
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
    /// Returns true while any tile's live audio ring is non-zero.
    fn people_board(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo) -> bool {
        let count = info.peers.len() + 1;
        let avail = ui.available_size();
        let (cols, tile) = board_grid(avail, count);
        let rows = count.div_ceil(cols) as f32;
        let used = rows * (tile.y + GAP) - GAP;
        // Each tile goes in its own cell, so a tall, narrow window can't push the
        // second person off to the right. The grid sits in the middle of the board.
        let top = ((avail.y - used) / 2.0).max(0.0).floor();
        let origin = ui.available_rect_before_wrap().min + vec2(0.0, top);
        let active = self.people(ui, pal, state, info, tile, Some((origin, cols)));
        ui.allocate_exact_size(vec2(avail.x, top + used), Sense::hover());
        active
    }

    /// "You" first, then everyone else, as tiles of `size`: in a grid of `cols`
    /// columns from `origin` when given, else one after another in `ui`'s layout.
    /// Returns true while any tile's smoothed audio level is non-zero.
    fn people(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        state: &UiState,
        info: &CallInfo,
        size: Vec2,
        grid: Option<(Pos2, usize)>,
    ) -> bool {
        let cell = |i: usize| grid.map(|(origin, cols)| grid_cell(origin, cols, size, i));
        let me_name = self.shared.config().display_name.clone();
        let me_id = state.my_id.clone().unwrap_or_else(|| "me".into());
        let level = if info.muted { 0.0 } else { info.input_level };
        let me_note = if info.deafened { "Deafened" } else { "" };
        let me = PersonTile {
            name: &me_name,
            id: &me_id,
            note: me_note,
            level,
            muted: info.muted,
            me: true,
            sharing: info.sharing.is_some(),
            pending: false,
        };
        let (me_resp, mut any_active) = in_cell(ui, cell(0), |ui| person_tile(ui, pal, size, &me));
        me_resp.on_hover_text("You");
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
            let tile = PersonTile {
                name: &peer.name,
                id: &peer.id,
                note: &note,
                level,
                muted: peer.muted,
                me: false,
                sharing: peer.remote_share.is_some(),
                pending: !peer.is_connected(),
            };
            let (resp, active) = in_cell(ui, cell(i + 1), |ui| {
                ui.push_id(&peer.id, |ui| person_tile(ui, pal, size, &tile)).inner
            });
            any_active |= active;
            let resp = resp.on_hover_text(format!("{} · click or right-click for volume and more", peer.name));
            self.peer_popup(&resp, pal, peer);
        }
        any_active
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

    /// Click or right-click menu on a participant: volume, watch their screen, contact actions.
    fn peer_popup(&mut self, resp: &Response, pal: &Palette, peer: &PeerInfo) {
        let contact = self.shared.config().contact(&peer.id).cloned();
        kit::show_tile_menu(resp, pal, 250.0, |ui| {
            let status = peer_status_label(peer.status)
                .unwrap_or_else(|| kit::quality(pal, peer.stats.ping_ms, peer.stats.loss_pct).1);
            kit::menu_person(ui, pal, &peer.name, &peer.id, &format!("{status} · {}", short_id(&peer.id)))
                .on_hover_text(&peer.id);
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                ui.spacing_mut().item_spacing.x = 8.0;
                let mut v = peer.volume;
                let vc = kit::volume_control(
                    ui,
                    pal,
                    &mut v,
                    &format!("{} volume", peer.name),
                    &format!("Mute {} for you", peer.name),
                    &format!("Unmute {} for you", peer.name),
                    kit::VolumeStyle::Compact,
                );
                if vc.mute_clicked {
                    self.toggle_peer_mute(peer);
                }
                let slider = vc
                    .slider
                    .on_hover_text(format!("Volume for {} (only for you)", peer.name));
                if slider.changed() {
                    self.send(Command::SetPeerVolume {
                        peer_id: peer.id.clone(),
                        volume: v,
                    });
                }
            });
            kit::menu_separator(ui, pal);
            if kit::menu_item(ui, pal, Some(Icon::Chat), "Message", pal.text).clicked() {
                self.open_chat(true, crate::chat::ConversationId::Direct(peer.id.clone()));
                ui.close();
            }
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
                        self.open_rename_contact(c.id.clone(), c.name.clone());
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
        kit::show_context_menu(resp, pal, 280.0, |ui| {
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
            egui::ScrollArea::vertical()
                .max_height(260.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (value, label) in device_entries(list, default, current.as_ref()) {
                        let on = value == current;
                        let icon = on.then_some(Icon::Check);
                        let color = if on { pal.accent_text } else { pal.text };
                        if kit::menu_item(ui, pal, icon, &label, color).clicked() {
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
                });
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
        if info.share_starting {
            let spin = Rect::from_center_size(r.rect.center(), Vec2::splat(d - 6.0));
            widgets::spinner(&mut ui.new_child(UiBuilder::new().max_rect(spin)), d - 6.0, pal.accent_text);
        }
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
    /// Returns true when the mic button has a non-zero live input level.
    fn control_pill(&mut self, ui: &mut Ui, pal: &Palette, state: &UiState, info: &CallInfo) -> bool {
        let d = 42.0;
        let gap = 8.0;
        let sep_w = 1.0 + 2.0 * gap;
        let pad = 8.0;
        let buttons = 5.0 * d + 4.0 * gap + sep_w + 2.0 * pad;
        // A narrow window leaves no room for the word.
        let compact = ui.available_width() < buttons + LEAVE_W;
        let leave_w = if compact { d } else { LEAVE_W };
        let w = buttons + leave_w;
        let mut mic_active = false;
        ui.horizontal(|ui| {
            ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
            kit::floating_pill(pal, ((d + 2.0 * pad) / 2.0) as u8)
                .fill(pal.surface)
                .inner_margin(Margin::same(pad as i8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        let mic_r = self.mute_button(ui, pal, info, d);
                        mic_active = (!info.muted && info.input_level >= 0.02)
                            || kit::level_active(ui, mic_r.id);
                        self.deafen_button(ui, pal, info, d);
                        self.share_button(ui, pal, state, info, d);
                        self.add_button(ui, pal, state, info, d);
                        self.chats_button(ui, pal, state, d, Tone::Plain);
                        // Visual separator before the destructive Leave button.
                        let (sep_r, _) = ui.allocate_exact_size(vec2(1.0, d - 14.0), Sense::hover());
                        ui.painter().vline(
                            sep_r.center().x,
                            sep_r.top()..=sep_r.bottom(),
                            Stroke::new(1.0, pal.border),
                        );
                        let tip = format!("Leave call ({})", shortcut_text(ui.ctx(), &keys::HANG_UP));
                        let leave = if compact {
                            kit::round(ui, pal, Icon::HangUp, Tone::Stop, d, &tip, 0.0)
                        } else {
                            kit::button(ui, pal, Tone::Stop, Some(Icon::HangUp), "Leave", vec2(leave_w, d))
                                .on_hover_text(tip)
                        };
                        if leave.clicked() {
                            self.send(Command::HangUp);
                        }
                    });
                });
        });
        mic_active
    }
}

/// Link quality, path and size as one dim line, with an explanation for hover.
fn connection_summary(pal: &Palette, state: &UiState, info: &CallInfo) -> (Color32, String, String) {
    let s = &info.stats;
    let size = if info.is_group() {
        format!(" · {} / {MAX_ROOM_SIZE}", info.size())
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
    let people = if info.is_group() {
        format!("\n{} of {MAX_ROOM_SIZE} people in this call", info.size())
    } else {
        String::new()
    };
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
        format!("{why}\nPacket loss: {:.1} %{people}", s.loss_pct),
    )
}

/// "12:03" since the call started.
pub fn call_timer(info: &CallInfo) -> String {
    format_duration(info.started.elapsed())
}

/// Smallest tile on the people board: the name and a status note still fit.
const BOARD_TILE_MIN: Vec2 = vec2(118.0, 110.0);

/// Columns and tile size that fill a board of `avail` with `count` people. One
/// rule for every call size, so someone joining or leaving resizes the tiles a
/// little instead of swapping to a different look. When they can't all fit, the
/// tiles keep their smallest height and the board scrolls.
fn board_grid(avail: Vec2, count: usize) -> (usize, Vec2) {
    // A tile wider than this for its height only adds empty sides, so it
    // doesn't count as better filled.
    const MAX_ASPECT: f32 = 2.4;
    let tile = |cols: usize| {
        let rows = count.div_ceil(cols) as f32;
        let w = ((avail.x - GAP * (cols as f32 - 1.0)) / cols as f32).floor();
        // 2 px spare, so rounding can't bring up a scrollbar.
        let h = ((avail.y - 2.0 - GAP * (rows - 1.0)) / rows).floor();
        vec2(w, h.min(w))
    };
    let widest = (1..=count.clamp(1, 4)).rev().find(|&c| tile(c).x >= BOARD_TILE_MIN.x).unwrap_or(1);
    let area = |t: Vec2| t.x.min(t.y * MAX_ASPECT) * t.y;
    (1..=widest)
        .map(|c| (c, tile(c)))
        .filter(|(_, t)| t.y >= BOARD_TILE_MIN.y)
        .max_by(|a, b| area(a.1).total_cmp(&area(b.1)))
        .unwrap_or_else(|| (widest, vec2(tile(widest).x, BOARD_TILE_MIN.y)))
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

/// Max text width for the top-left stream tag so it never overlaps the top-right
/// hover toolbar; returns `None` when too little horizontal room remains.
fn stream_tag_max_width(stage_w: f32) -> Option<f32> {
    let bar_reserve = hover_bar_layout(stage_w).map_or(0.0, |(w, _)| w + 16.0);
    // 10 px left inset + 16 px tag horizontal padding + 10 px right inset.
    let avail = stage_w - 36.0 - bar_reserve;
    (avail >= 80.0).then_some(avail)
}

/// `ringing` for long enough, and the last typing long enough ago, that `Enter` is
/// meant for the call.
fn answer_key_ready(ringing: Duration, since_typed: Option<Duration>) -> bool {
    ringing > ACCEPT_KEY_DELAY && since_typed.is_none_or(|t| t > ACCEPT_TYPING_PAUSE)
}

/// Bare `Enter` answers an incoming call only after `ACCEPT_KEY_DELAY` and when no
/// specific button (such as "Decline") currently holds keyboard focus.
fn incoming_enter_accepts(elapsed_ready: bool, nothing_focused: bool) -> bool {
    elapsed_ready && nothing_focused
}

/// True when the windowed video-stage hover toolbar should stay visible & interactive.
fn video_hud_active(
    pointer_in_stage: bool,
    dragging_vol: bool,
    stage_focused: bool,
    focused_id: Option<egui::Id>,
    hud_ids: &[Option<egui::Id>],
) -> bool {
    let hud_focused = focused_id.is_some_and(|f| hud_ids.contains(&Some(f)));
    pointer_in_stage || dragging_vol || stage_focused || hud_focused
}

/// One line of text centered on `center`, cut with an ellipsis past `max_w`.
fn paint_line(p: &egui::Painter, center: Pos2, text: &str, font: FontId, color: Color32, max_w: f32) {
    let g = p.layout_job(kit::one_line(text, font, color, max_w.max(20.0)));
    p.galley(center - g.size() / 2.0, g, color);
}

/// A big centered card for the ringing screens, with buttons under it.
/// Returns the index of the clicked button.
fn big_tile(
    ui: &mut Ui,
    pal: &Palette,
    tile: &BigTile,
    t: Option<f32>,
    ringing: bool,
    buttons: &[(&str, Icon, Tone, &str)],
) -> Option<usize> {
    let reveal = kit::reveal_t(ui.ctx(), ui.scope_id().with("big_tile_reveal"), 0.18);
    let area = ui.available_rect_before_wrap();
    let w = (area.width() - 8.0).min(320.0);
    let h = (area.height() - 130.0).clamp(200.0, 330.0);
    let top = area.top() + ((area.height() - 100.0 - h) / 2.0).max(0.0) + 8.0 * (1.0 - reveal);
    let card = Rect::from_min_size(pos2(area.center().x - w / 2.0, top), vec2(w, h));
    if let Some(tip) = tile.tip {
        ui.interact(card, ui.scope_id().with("big_tile"), Sense::hover())
            .on_hover_text(tip);
    }
    ui.scope(|ui| {
        ui.multiply_opacity(reveal);
        let p = ui.painter();
        let tint = widgets::avatar_color(tile.id);
        let r = CornerRadius::same(pal.radius);
        kit::paint_shadow(p, card, r, 8, 28, 34);
        p.rect(
            card,
            r,
            kit::mix(pal.surface, tint, 0.16),
            Stroke::new(1.0, pal.border),
            StrokeKind::Inside,
        );
        let d = (h * 0.3).clamp(72.0, 100.0);
        let c = pos2(card.center().x, card.top() + h * 0.4);
        let ring_c = kit::mix(tint, pal.text, 0.2);
        if ringing {
            widgets::paint_ripples(p, c, d / 2.0, t, ring_c);
        } else {
            widgets::paint_pulse_halo(p, c, d / 2.0, t, ring_c);
        }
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
    })
    .inner
}

/// What a person tile shows.
struct PersonTile<'a> {
    name: &'a str,
    id: &'a str,
    note: &'a str,
    level: f32,
    muted: bool,
    me: bool,
    sharing: bool,
    pending: bool,
}

/// Vertical geometry of a [`person_tile`]: avatar center & diameter, name center Y,
/// and note center Y (`None`: no room for one) — all strictly inside `rect`.
/// It never depends on whether there is a note: the note hangs below the
/// centered avatar and name, so a tile doesn't jump when a status such as
/// "Inviting…" comes or goes, and tiles side by side line up.
#[derive(Debug, Clone, Copy)]
struct PersonTileLayout {
    avatar_center: Pos2,
    avatar_d: f32,
    name_y: f32,
    name_font: f32,
    note_y: Option<f32>,
    small: bool,
}

fn person_tile_layout(rect: Rect) -> PersonTileLayout {
    let h = rect.height();
    let small = h < 100.0;
    let name_font = if small { 11.5 } else if h < 126.0 { 13.5 } else { 14.5 };
    let note_gap = if h < 126.0 { 15.0 } else { 19.0 };
    let name_gap = if small { 10.0 } else if h < 126.0 { 12.0 } else { 17.0 };
    let pad_y = if small { 8.0 } else { 10.0 };
    let max_d = (h - 2.0 * pad_y - name_gap - name_font).max(24.0);
    let avatar_d = (h * if small { 0.42 } else { 0.38 }).clamp(26.0, 108.0).min(max_d);
    let total_h = avatar_d + name_gap + name_font;
    let top = rect.center().y - total_h / 2.0;
    let avatar_center = pos2(rect.center().x, top + avatar_d / 2.0);
    let name_y = top + avatar_d + name_gap + name_font / 2.0;
    let note_y = (!small).then_some(name_y + note_gap);
    PersonTileLayout {
        avatar_center,
        avatar_d,
        name_y,
        name_font,
        note_y,
        small,
    }
}

/// A person in the call, glowing smoothly while they speak.
/// Returns `(response, level_active)` so `in_call` knows when to back off its tick rate.
fn person_tile(ui: &mut Ui, pal: &Palette, size: Vec2, t: &PersonTile) -> (Response, bool) {
    let sense = if t.me { Sense::hover() } else { Sense::click() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let label = if t.me { format!("{} (you)", t.name) } else { t.name.to_string() };
    resp.widget_info(|| {
        let role = if t.me { egui::Role::Label } else { egui::Role::Button };
        egui::WidgetInfo::labeled(role, true, &label)
    });
    if !t.me {
        kit::cursor_hand(ui, &resp);
    }
    let hov = if t.me {
        0.0
    } else {
        kit::hover_t(ui, resp.id, resp.hovered() || resp.has_focus())
    };
    let press = if t.me {
        0.0
    } else {
        kit::press_t(ui, resp.id, resp.is_pointer_button_down_on())
    };
    let shift = if kit::motion_on(ui) { press * 1.0 - hov * 0.6 } else { 0.0 };
    let draw_rect = rect.translate(vec2(0.0, shift));

    let smooth_lvl = kit::smooth_level(ui, resp.id, t.level);
    let speak_amt = ((smooth_lvl - 0.025) / 0.975).clamp(0.0, 1.0).sqrt();

    let p = ui.painter();
    let r = CornerRadius::same(pal.radius.min(20));
    let tint = widgets::avatar_color(t.id);
    if hov > 0.01 {
        kit::paint_shadow(p, draw_rect, r, 4, 14, (20.0 * hov * (1.0 - 0.5 * press)) as u8);
    }
    let base_tint = if t.pending { 0.06 } else { 0.12 };
    let fill = kit::mix(pal.surface, tint, base_tint + 0.10 * hov + 0.03 * press);
    let border_c = kit::mix(
        kit::mix(pal.border, kit::mix(tint, pal.text, 0.2), hov),
        pal.go,
        speak_amt,
    );
    let stroke_w = 1.0 + 0.5 * hov + 2.0 * speak_amt;
    p.rect(draw_rect, r, fill, Stroke::new(stroke_w, border_c), StrokeKind::Inside);

    let lay = person_tile_layout(draw_rect);
    let (c, d) = (lay.avatar_center, lay.avatar_d);
    if t.pending {
        let anim = kit::motion_on(ui).then(|| ui.input(|i| i.time) as f32);
        widgets::paint_pulse_halo(p, c, d / 2.0, anim, pal.weak);
    }
    kit::paint_avatar(p, c, d, t.name, t.id, smooth_lvl, pal.go);
    if t.muted {
        kit::badge(p, pal, c + Vec2::splat(d * 0.36), (d * 0.36).max(16.0), Icon::MicOff, pal.stop);
    }
    if t.sharing {
        let bd = if lay.small { 18.0 } else { 24.0 };
        let bc = pos2(draw_rect.right() - bd / 2.0 - 8.0, draw_rect.top() + bd / 2.0 + 8.0);
        kit::badge(p, pal, bc, bd, Icon::Screen, pal.accent);
    }
    paint_line(
        p,
        pos2(draw_rect.center().x, lay.name_y),
        &label,
        FontId::proportional(lay.name_font),
        pal.text,
        draw_rect.width() - 16.0,
    );
    if let Some(ny) = lay.note_y.filter(|_| !t.note.is_empty()) {
        paint_line(p, pos2(draw_rect.center().x, ny), t.note, FontId::proportional(11.5), pal.weak, draw_rect.width() - 16.0);
    }
    if resp.has_focus() {
        kit::focus_ring(ui, pal, draw_rect, r);
    }
    (resp, smooth_lvl > 0.0 || t.level >= 0.02)
}

/// Renders [`stats_overlay`] inside its own foreground `Area` so clicks, double-clicks,
/// and hover tooltips never bleed through to the video stage or tiles behind it.
fn stats_overlay_area(ctx: &egui::Context, pal: &Palette, info: &CallInfo, at: Rect) -> bool {
    egui::Area::new(egui::Id::unique("stats_overlay"))
        .fixed_pos(at.min)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| stats_overlay(ui, pal, info, at.height()))
        .inner
}

/// Returns true when its close button was clicked.
fn stats_overlay(ui: &mut Ui, pal: &Palette, info: &CallInfo, max_h: f32) -> bool {
    let reveal = kit::reveal_t(ui.ctx(), egui::Id::unique("stats_overlay_reveal"), 0.14);
    ui.multiply_opacity(reveal);
    let s = &info.stats;
    let mut close = false;
    kit::floating_card(pal, 14).show(ui, |ui| {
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
            let scroll_h = (max_h - 56.0).max(80.0);
            egui::ScrollArea::vertical()
                .max_height(scroll_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (i, (title, rows)) in sections.into_iter().enumerate() {
                        if let Some(title) = title {
                            kit::divider(ui, pal);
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
                                    ui.allocate_ui_with_layout(
                                        vec2(96.0, 16.0),
                                        Layout::left_to_right(Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(RichText::new(k).size(12.0).color(pal.weak))
                                                    .truncate(),
                                            );
                                        },
                                    );
                                    ui.add(
                                        egui::Label::new(RichText::new(v).size(12.0).monospace().color(pal.text)).truncate(),
                                    );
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
    fn stream_tag_leaves_room_for_hover_toolbar() {
        // Default 468 px window (~436 px stage): both toolbar and tag fit cleanly without overlap.
        let tag_w = stream_tag_max_width(436.0).expect("tag fits at default width");
        assert!(tag_w + 36.0 + HOVER_BAR_W + 16.0 <= 436.0 + 0.1);
        // Min 380 px window (~348 px stage): tag fits or yields cleanly, never overlaps toolbar.
        if let Some(w) = stream_tag_max_width(348.0) {
            let bar_w = hover_bar_layout(348.0).unwrap().0;
            assert!(w + 36.0 + bar_w + 16.0 <= 348.0 + 0.1);
        }
        // Very narrow stage where toolbar takes almost all space: tag hides.
        assert_eq!(stream_tag_max_width(240.0), None);
        // Tiny stage where toolbar itself is hidden: tag uses remaining width.
        assert!(stream_tag_max_width(140.0).is_some());
    }

    #[test]
    fn person_tile_layout_keeps_avatar_name_and_note_inside_rect() {
        for h in [76.0_f32, 100.0, 110.0, 116.0, 130.0, 200.0] {
            let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(140.0, h));
            let lay = person_tile_layout(rect);
            let avatar_top = lay.avatar_center.y - lay.avatar_d / 2.0;
            let avatar_bot = lay.avatar_center.y + lay.avatar_d / 2.0;
            assert!(avatar_top >= rect.top() + 4.0, "h={h} avatar top clipped");
            assert!(lay.name_y - lay.name_font / 2.0 > avatar_bot, "h={h} name overlaps avatar");
            assert!(lay.name_y + lay.name_font / 2.0 <= rect.bottom() - 4.0, "h={h} name clipped");
            assert_eq!(lay.note_y.is_some(), h >= 100.0, "h={h}");
            if let Some(ny) = lay.note_y {
                assert!(ny > lay.name_y, "h={h} note above name");
                assert!(ny + 6.0 <= rect.bottom() - 4.0, "h={h} note spills past bottom: ny={ny} bot={}", rect.bottom());
            }
        }
    }

    #[test]
    fn enter_does_not_answer_in_the_middle_of_typing() {
        let ms = Duration::from_millis;
        assert!(answer_key_ready(ms(800), None));
        assert!(!answer_key_ready(ms(300), None), "the call just came in");
        assert!(!answer_key_ready(ms(5000), Some(ms(200))), "still typing, unaware of it");
        assert!(answer_key_ready(ms(5000), Some(ms(1600))));
    }

    #[test]
    fn incoming_enter_does_not_steal_focus_from_decline_button() {
        assert!(incoming_enter_accepts(true, true));
        assert!(!incoming_enter_accepts(false, true));
        // Focused "Decline" button: bare Enter must NOT fire Accept.
        assert!(!incoming_enter_accepts(true, false));
    }

    #[test]
    fn video_hud_stays_visible_on_tab_into_toolbar_under_reduce_motion() {
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let stage_rect = Rect::from_min_size(pos2(10.0, 10.0), vec2(420.0, 240.0));
        let hud_ids_key = egui::Id::unique("test_video_hud_ids");

        let run_step = |raw: egui::RawInput| -> (egui::Id, Option<egui::Id>, bool) {
            let mut stage_id = egui::Id::NULL;
            let mut mute_id = None;
            let mut active = false;
            let mut out = ctx.run_ui(raw, |ui| {
                let resp = ui.interact(stage_rect, ui.scope_id().with("stage"), Sense::click());
                stage_id = resp.id;
                let focused = ui.ctx().memory(|m| m.focused());
                let last_ids = ui.data(|d| d.get_temp::<[Option<egui::Id>; 5]>(hud_ids_key).unwrap_or([None; 5]));
                active = video_hud_active(false, false, resp.has_focus(), focused, &last_ids);
                let hud_vis = kit::bool_t(ui, ui.scope_id().with("hud"), active, 0.14);
                if hud_vis > 0.01 {
                    let r = kit::round(ui, &kit::LIGHT, Icon::Volume, Tone::Ghost, 30.0, "Mute", 0.0);
                    mute_id = Some(r.id);
                    ui.data_mut(|d| d.insert_temp(hud_ids_key, [Some(r.id), None, None, None, None]));
                }
            });
            out.textures_delta.clear();
            (stage_id, mute_id, active)
        };

        // Pass 1: focus stage -> HUD renders and records mute button's ID.
        let (stage_id, _, _) = run_step(egui::RawInput { time: Some(1.0), ..Default::default() });
        ctx.memory_mut(|m| m.request_focus(stage_id));
        let (_, mute_id, active) = run_step(egui::RawInput { time: Some(1.1), ..Default::default() });
        assert!(active);
        let mute_id = mute_id.expect("HUD should render while stage has focus");

        // Pass 2: Tab moves focus from stage to mute button under reduce_motion (0 s anim).
        // HUD MUST remain active immediately with zero 1-frame disappearance!
        ctx.memory_mut(|m| m.request_focus(mute_id));
        let (_, mute_after, active_after) = run_step(egui::RawInput { time: Some(1.2), ..Default::default() });
        assert!(active_after, "HUD disappeared on Tab-in under reduce_motion");
        assert_eq!(mute_after, Some(mute_id));
    }

    #[test]
    fn video_hud_stays_active_on_slider_release_outside_stage() {
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let stage_rect = Rect::from_min_size(pos2(10.0, 10.0), vec2(420.0, 240.0));
        let slider_key = egui::Id::unique("test_stage_vol_id");
        let mut vol = 1.0_f32;

        let run_pass = |raw: egui::RawInput, vol: &mut f32| -> (Rect, bool, bool) {
            let mut slider_rect = Rect::NOTHING;
            let mut active = false;
            let mut stopped = false;
            let mut out = ctx.run_ui(raw, |ui| {
                let last_id = ui.data(|d| d.get_temp::<egui::Id>(slider_key));
                let dragging_vol = ui.ctx().dragged_id().is_some_and(|d| Some(d) == last_id)
                    || ui.ctx().drag_stopped_id().is_some_and(|d| Some(d) == last_id);
                active = video_hud_active(ui.rect_contains_pointer(stage_rect), dragging_vol, false, None, &[None; 5]);
                let hud_vis = kit::bool_t(ui, ui.scope_id().with("hud_drag"), active, 0.14);
                if hud_vis > 0.01 {
                    let s = ui.put(
                        Rect::from_min_size(pos2(300.0, 20.0), vec2(80.0, 24.0)),
                        egui::Slider::new(vol, 0.0..=2.0).show_value(false),
                    );
                    slider_rect = s.rect;
                    stopped = s.drag_stopped();
                    ui.data_mut(|d| d.insert_temp(slider_key, s.id));
                }
            });
            out.textures_delta.clear();
            (slider_rect, active, stopped)
        };

        // Hover stage so HUD appears and we learn slider rect.
        let (slider_rect, active, _) = run_pass(
            egui::RawInput {
                time: Some(1.0),
                events: vec![egui::Event::PointerMoved(stage_rect.center())],
                ..Default::default()
            },
            &mut vol,
        );
        assert!(active);
        let grab = slider_rect.center();

        // Press slider, then drag outside stage_rect.
        let _ = run_pass(
            egui::RawInput {
                time: Some(1.1),
                events: vec![
                    egui::Event::PointerMoved(grab),
                    egui::Event::PointerButton {
                        pos: grab,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            &mut vol,
        );
        let outside = pos2(stage_rect.right() + 60.0, stage_rect.top() - 20.0);
        let (_, active_drag, _) = run_pass(
            egui::RawInput {
                time: Some(1.2),
                events: vec![egui::Event::PointerMoved(outside)],
                ..Default::default()
            },
            &mut vol,
        );
        assert!(active_drag);

        // Release outside stage_rect under reduce_motion: HUD must stay alive for the release
        // frame so `s.drag_stopped()` runs and persists the new volume.
        let (_, active_release, stopped) = run_pass(
            egui::RawInput {
                time: Some(1.3),
                events: vec![egui::Event::PointerButton {
                    pos: outside,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            },
            &mut vol,
        );
        assert!(active_release, "HUD vanished on release outside stage under reduce_motion");
        assert!(stopped, "slider drag_stopped() must fire on release frame to persist volume");
    }

    #[test]
    fn people_strip_budget_fits_tile_padding_and_scrollbar() {
        let strip_no_bar = 6.0 + 2.0 + 2.0 * PEOPLE_STRIP_PAD + PEOPLE_STRIP_TILE_H;
        assert!(PEOPLE_STRIP_H >= strip_no_bar + 12.0, "PEOPLE_STRIP_H={PEOPLE_STRIP_H} clips strip/scrollbar");
        // Typical 480 px tall window with header + pill (~340 px avail): stage + full strip fit without clipping.
        let avail_y = 340.0;
        let max_h = watched_stage_max_height(avail_y);
        assert!(max_h + PEOPLE_STRIP_H <= avail_y + 0.1);
        // Tight height clamps video gracefully at 80 px.
        assert_eq!(watched_stage_max_height(140.0), 80.0);
    }

    #[test]
    fn board_fills_the_window_for_any_number_of_people() {
        // The board in a default window, a tall one, a wide one and the smallest.
        for avail in [vec2(426.0, 440.0), vec2(391.0, 720.0), vec2(1200.0, 600.0), vec2(338.0, 300.0)] {
            for count in 2..=MAX_ROOM_SIZE {
                let (cols, t) = board_grid(avail, count);
                let rows = count.div_ceil(cols) as f32;
                assert!(t.x >= BOARD_TILE_MIN.x && t.y >= BOARD_TILE_MIN.y, "{count} at {avail:?}: {t:?}");
                assert!(cols as f32 * (t.x + GAP) - GAP <= avail.x, "{count} at {avail:?}: too wide");
                let used = rows * (t.y + GAP) - GAP;
                assert!(used <= avail.y || t.y == BOARD_TILE_MIN.y, "{count} at {avail:?}: scrolls for no reason");
            }
        }
        // Two people: stacked in a tall window, side by side in a wide one.
        let default = vec2(426.0, 440.0);
        assert_eq!(board_grid(default, 2).0, 1);
        assert_eq!(board_grid(vec2(1200.0, 600.0), 2).0, 2);
        // Inviting a third keeps the column and the board full, not tiny tiles on top.
        let (cols, t) = board_grid(default, 3);
        assert_eq!(cols, 1);
        assert!(3.0 * t.y + 2.0 * GAP > default.y - 8.0, "{t:?}");
        assert_eq!(board_grid(default, 4).0, 2);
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
        let pal = &kit::LIGHT;
        let in_call = UiState { phase: Phase::InCall, ..Default::default() };
        let mut info = CallInfo::new("Bob".into(), "peer".into(), false);
        info.stats.ping_ms = Some(40);
        info.stats.path = PathKind::Relay;
        let (_, text, tip) = connection_summary(pal, &in_call, &info);
        assert_eq!(text, "Good · 40 ms · Relay");
        assert!(tip.contains("relay server"));
        info.peers.push(PeerInfo::new("carol".into(), "Carol".into(), PeerStatus::Ringing));
        let (_, text, tip) = connection_summary(pal, &in_call, &info);
        assert!(text.ends_with(&format!("· 3 / {MAX_ROOM_SIZE}")), "{text}");
        assert!(tip.contains(&format!("3 of {MAX_ROOM_SIZE} people")), "{tip}");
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

    #[test]
    fn peer_popup_renders_compact_volume_control_and_menu_actions() {
        use std::sync::Arc;
        use crate::call::{ControllerHandle, Shared};
        use crate::call_log::CallLogConfig;
        use crate::config::{Config, ConfigStore};
        use crate::update::Updater;

        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let dir = std::env::temp_dir().join("call-app-call-view-tests");
        let config = Config {
            display_name: "Tester".into(),
            close_to_tray: false,
            reduce_motion: true,
            ..Default::default()
        };
        let log = CallLogConfig {
            dir: dir.clone(),
            profile: None,
            force_disabled: true,
        };
        let shared = Shared::new(config, ConfigStore::at(dir.join("config.toml")), log, Arc::new(|| {}));
        let peer = PeerInfo::new("peer-bob".into(), "Bob".into(), PeerStatus::Connected);
        let ctx = egui::Context::default();
        kit::apply(&ctx);
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let updater = Updater::new(rt.handle(), shared.clone());
        let mut app = App::new(ControllerHandle::detached(shared), updater, &ctx, "call-app".into(), None);

        let screen = Rect::from_min_size(Pos2::ZERO, kit::WINDOW_SIZE);
        let tile_rect = Rect::from_min_size(pos2(20.0, 20.0), vec2(140.0, 120.0));
        let mut t = 0.0;
        let mut run = |app: &mut App, events: Vec<egui::Event>| -> Vec<(String, Rect)> {
            t += 0.1;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let pal = kit::palette(ui.ctx());
                    let resp = ui.put(tile_rect, |ui: &mut Ui| {
                        ui.allocate_exact_size(tile_rect.size(), Sense::click()).1
                    });
                    app.peer_popup(&resp, pal, &peer);
                },
            );
            out.textures_delta.clear();
            fn walk(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
                match shape {
                    egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                    egui::Shape::Text(t) if !t.galley.text().trim().is_empty() => {
                        out.push((t.galley.text().to_string(), t.galley.rect.translate(t.pos.to_vec2())));
                    }
                    _ => {}
                }
            }
            let mut texts = Vec::new();
            for s in &out.shapes {
                walk(&s.shape, &mut texts);
            }
            texts
        };

        // Initial closed pass, then left-click tile to open tile_menu.
        run(&mut app, Vec::new());
        for pressed in [true, false] {
            run(
                &mut app,
                vec![
                    egui::Event::PointerMoved(tile_rect.center()),
                    egui::Event::PointerButton {
                        pos: tile_rect.center(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
        }
        let texts = run(&mut app, Vec::new());
        assert!(texts.iter().any(|(s, _)| s == "100%"), "compact volume readout missing: {texts:?}");
        assert!(texts.iter().any(|(s, _)| s == "Save contact"), "Save contact item missing: {texts:?}");
        assert!(texts.iter().any(|(s, _)| s == "Copy ID"), "Copy ID item missing: {texts:?}");
        for (label, r) in &texts {
            assert!(r.right() <= screen.right(), "{label:?} overflowed screen: {r:?}");
        }
    }
}
