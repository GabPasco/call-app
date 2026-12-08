//! Outgoing / incoming call screens, the in-call view, source picker and stats overlay.

use std::time::{Duration, Instant};

use call_net::PathKind;
use call_video::{CaptureSource, SourceKind};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Key, Layout, Margin, Modifiers, Rect, RichText,
    Role, Sense, Stroke, StrokeKind, UiBuilder, Vec2, WidgetInfo, pos2,
};

use super::widgets::{Icon, Kind, ROUND_SLOT, RoundBtn};
use super::{App, CallSettingsTab, keys, shortcut_text, theme, widgets};
use crate::call::logic::{format_duration, short_id};
use crate::call::{CallInfo, Command, NoticeKind, Phase, UiState};
use crate::firewall::{FixOutcome, Status as FwStatus};
use crate::config::{
    SHARE_BITRATE_CHOICES, SHARE_FPS_CHOICES, ShareCodec, ShareResolution, share_bitrate_hint,
    share_bitrate_label,
};

/// Incoming calls ignore Enter this long after appearing, so a keypress meant for
/// something else doesn't answer the call.
const ACCEPT_KEY_DELAY: Duration = Duration::from_millis(700);
/// In full screen, the controls hide after the mouse and keyboard rest this long.
const CONTROLS_IDLE_HIDE: f32 = 2.5;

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

fn connection_pill(ui: &mut egui::Ui, info: &CallInfo, reconnecting: bool) {
    if reconnecting {
        widgets::pill(ui, theme::AMBER, "Reconnecting");
        return;
    }
    let s = &info.stats;
    let ping = s.ping_ms.or((s.rtt_ms > 0).then_some(s.rtt_ms));
    let (color, word) = match quality(ping, s.loss_pct) {
        Quality::Good => (theme::GREEN_TEXT, "Good connection"),
        Quality::Fair => (theme::AMBER, "Fair connection"),
        Quality::Poor => (theme::RED_TEXT, "Poor connection"),
        Quality::Unknown => (theme::TEXT_WEAK, "Measuring connection"),
    };
    let ping_text = ping.map(|p| format!(" · {p} ms")).unwrap_or_default();
    let path_text = path_label(s.path).map(|(l, _)| format!(" · {l}")).unwrap_or_default();
    let path = match s.path {
        PathKind::Direct => "Direct peer-to-peer connection.",
        PathKind::Relay => {
            "Going through a relay server. Still end-to-end encrypted, but slower and \
             with limited bandwidth."
        }
        PathKind::Unknown => "Finding the best path…",
    };
    widgets::pill(ui, color, &format!("{word}{ping_text}{path_text}"))
        .on_hover_text(format!("{path}\nPacket loss: {:.1} %", s.loss_pct));
}

/// Short connection-path label and its color; `None` while the path is still unknown.
fn path_label(path: PathKind) -> Option<(&'static str, egui::Color32)> {
    match path {
        PathKind::Direct => Some(("Direct", theme::GREEN_TEXT)),
        PathKind::Relay => Some(("Relay", theme::AMBER)),
        PathKind::Unknown => None,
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

impl App {
    pub(super) fn outgoing(
        &mut self,
        ui: &mut egui::Ui,
        label: &str,
        peer_id: &str,
        ringing: bool,
        since: Instant,
    ) {
        let still = self.reduce_motion();
        ui.ctx()
            .request_repaint_after(Duration::from_millis(if still { 250 } else { 33 }));
        // Short windows get a smaller avatar so Cancel always stays on screen;
        // the scroll area is a last resort for very short ones.
        let h = ui.available_height();
        let compact = h < 560.0;
        let d = if compact { 72.0 } else { 104.0 };
        let block = d * 1.9 + 210.0;
        let top = ((h - block) * 0.4).max(8.0);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(top);
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(d * 1.9), Sense::hover());
                    let t = (!still).then(|| ui.input(|i| i.time) as f32);
                    if ringing {
                        widgets::paint_ripples(
                            ui.painter(),
                            rect.center(),
                            d / 2.0,
                            t,
                            theme::ACCENT_HI,
                        );
                    }
                    widgets::paint_avatar(ui.painter(), rect.center(), d, label, peer_id, 0.0);

                    // Long names are cut with an ellipsis; hovering shows the full name.
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Calling {label}"))
                                .size(theme::SIZE_TITLE)
                                .strong()
                                .color(theme::TEXT),
                        )
                        .truncate(),
                    );
                    let status = if ringing { "Ringing" } else { "Connecting" };
                    ui.label(
                        RichText::new(format!("{status} · {}", format_duration(since.elapsed())))
                            .color(theme::TEXT_WEAK),
                    );
                    if !ringing {
                        widgets::hint(
                            ui,
                            "Finding a path to your friend. This can take a few seconds.",
                        );
                    }
                    ui.add_space(if compact { 16.0 } else { 28.0 });
                    let cancel = widgets::btn_sized(
                        ui,
                        Kind::Danger,
                        Some(Icon::HangUp),
                        "Cancel",
                        Vec2::new(160.0, 42.0),
                    )
                    .on_hover_text("Esc");
                    if cancel.clicked() {
                        self.send(Command::Cancel);
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let w = 120.0;
                        ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
                        widgets::kbd(ui, "Esc");
                        widgets::hint(ui, "to cancel");
                    });
                });
            });
    }

    pub(super) fn incoming_modal(&mut self, ctx: &egui::Context, peer_name: &str, peer_id: &str) {
        let still = self.reduce_motion();
        ctx.request_repaint_after(Duration::from_millis(if still { 250 } else { 33 }));
        let since = self.incoming_since.unwrap_or_else(Instant::now);
        let is_contact = self.shared.config().is_contact(peer_id);
        let mut decision: Option<bool> = None;

        egui::Modal::new(egui::Id::unique("incoming_call"))
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::BORDER_HI))
                    .corner_radius(CornerRadius::same(18))
                    .inner_margin(Margin::same(28))
                    .shadow(ctx.global_style().visuals.window_shadow),
            )
            .show(ctx, |ui| {
                ui.set_width(340.0);
                ui.vertical_centered(|ui| {
                    let d = 84.0;
                    let (rect, _) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), d * 1.6),
                        Sense::hover(),
                    );
                    let t = (!still).then(|| ui.input(|i| i.time) as f32);
                    widgets::paint_ripples(
                        ui.painter(),
                        rect.center(),
                        d / 2.0,
                        t,
                        theme::GREEN_TEXT,
                    );
                    widgets::paint_avatar(ui.painter(), rect.center(), d, peer_name, peer_id, 0.0);

                    ui.label(
                        RichText::new(peer_name)
                            .size(22.0)
                            .strong()
                            .color(theme::TEXT),
                    );
                    ui.label(RichText::new("is calling you").color(theme::TEXT_WEAK));
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let w = 200.0;
                        ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
                        if is_contact {
                            widgets::status_line(
                                ui,
                                Icon::Check,
                                theme::GREEN_TEXT,
                                "In your contacts",
                            );
                        } else {
                            widgets::status_line(
                                ui,
                                Icon::Info,
                                theme::TEXT_WEAK,
                                "Not in your contacts",
                            );
                        }
                    });
                    ui.label(
                        RichText::new(short_id(peer_id))
                            .monospace()
                            .size(11.5)
                            .color(theme::TEXT_WEAK),
                    )
                    .on_hover_text(peer_id);
                    ui.add_space(20.0);
                    ui.horizontal(|ui| {
                        let bw = 148.0;
                        let total = 2.0 * bw + ui.spacing().item_spacing.x;
                        ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
                        let size = Vec2::new(bw, 42.0);
                        if widgets::btn_sized(ui, Kind::Danger, Some(Icon::HangUp), "Decline", size)
                            .on_hover_text("Esc")
                            .clicked()
                        {
                            decision = Some(false);
                        }
                        if widgets::btn_sized(ui, Kind::Success, Some(Icon::Phone), "Accept", size)
                            .on_hover_text("Enter")
                            .clicked()
                        {
                            decision = Some(true);
                        }
                    });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let w = 250.0;
                        ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
                        widgets::kbd(ui, "Enter");
                        widgets::hint(ui, "accept");
                        ui.add_space(6.0);
                        widgets::kbd(ui, "Esc");
                        widgets::hint(ui, "decline");
                    });
                });
            });

        // Keyboard answers. Clicking outside the dialog does nothing on purpose.
        if decision.is_none() {
            ctx.input_mut(|i| {
                if i.consume_key(Modifiers::NONE, Key::Escape) {
                    decision = Some(false);
                } else if since.elapsed() > ACCEPT_KEY_DELAY
                    && i.consume_key(Modifiers::NONE, Key::Enter)
                {
                    decision = Some(true);
                }
            });
        }
        match decision {
            Some(true) => self.send(Command::Accept),
            Some(false) => self.send(Command::Decline),
            None => {}
        }
    }

    pub(super) fn in_call(&mut self, ui: &mut egui::Ui, state: &UiState, fullscreen: bool) {
        let ctx = ui.ctx().clone();
        // Timer, level rings and stats move continuously.
        ctx.request_repaint_after(Duration::from_millis(50));
        let Some(info) = state.call.clone() else {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.centered_and_justified(|ui| widgets::spinner(ui, 28.0, theme::ACCENT_HI));
            });
            return;
        };
        let reconnecting = matches!(state.phase, Phase::Reconnecting { .. });
        self.track_relay(&ctx, &info);
        self.update_remote_texture(&ctx, &info);
        let fullscreen = fullscreen && self.remote_video.texture().is_some();

        if fullscreen {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(Color32::BLACK))
                .show(ui, |ui| {
                    self.remote_view(ui, &info, true);
                });
            self.fullscreen_status(&ctx, state, &info);
            // Controls show on mouse movement or any key, and stay while a keyboard
            // user has one focused or a popup (Audio) is open.
            let pointer_idle = ctx.input(|i| i.pointer.time_since_last_movement());
            let key_idle = self.key_activity.elapsed().as_secs_f32();
            let keyboard_last = key_idle < pointer_idle;
            let focused = ctx.memory(|m| m.focused().is_some());
            let over_controls = ctx.pointer_hover_pos().is_some_and(|p| {
                self.fs_controls_rect
                    .is_some_and(|r| r.expand(12.0).contains(p))
            });
            let show = pointer_idle < CONTROLS_IDLE_HIDE
                || over_controls
                || key_idle < CONTROLS_IDLE_HIDE
                || (keyboard_last && focused)
                || egui::Popup::is_any_open(&ctx)
                || self.call_settings_open
                || self.picker_open;
            if show {
                ctx.request_repaint_after(Duration::from_millis(250));
                let area = egui::Area::new(egui::Id::unique("fs_controls"))
                    .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
                    .order(egui::Order::Foreground)
                    .show(&ctx, |ui| {
                        egui::Frame::new()
                            .fill(theme::SURFACE.gamma_multiply(0.92))
                            .stroke(Stroke::new(1.0, theme::BORDER))
                            .corner_radius(CornerRadius::same(20))
                            .inner_margin(Margin::symmetric(16, 10))
                            .show(ui, |ui| self.call_controls(ui, &info, reconnecting, true));
                    });
                self.fs_controls_rect = Some(area.response.rect);
            } else {
                self.fs_controls_rect = None;
                ctx.set_cursor_icon(egui::CursorIcon::None);
                // Hidden controls shouldn't keep focus (Space would press an invisible button).
                if let Some(id) = ctx.memory(|m| m.focused()) {
                    ctx.memory_mut(|m| m.surrender_focus(id));
                }
            }
        } else {
            egui::Panel::bottom("call_controls")
                .frame(
                    egui::Frame::new()
                        .fill(theme::SURFACE)
                        .stroke(Stroke::new(1.0, theme::BORDER))
                        .inner_margin(Margin::symmetric(16, 12)),
                )
                .show_separator_line(false)
                .show(ui, |ui| self.call_controls(ui, &info, reconnecting, false));

            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin {
                    left: 20,
                    right: 20,
                    top: 4,
                    bottom: 16,
                }))
                .show(ui, |ui| {
                    self.call_header(ui, &info, reconnecting);
                    ui.add_space(8.0);
                    self.call_banners(ui, state, &info);
                    self.remote_view(ui, &info, false);
                });
        }

        if self.call_settings_open {
            self.call_settings_panel(&ctx, state, &info, reconnecting, fullscreen);
        } else {
            self.call_settings_rect = None;
        }

        if self.picker_open {
            self.source_picker(&ctx, &info);
        }
    }

    /// Full screen hides the header and banners, so the states that need
    /// attention (reconnecting, sharing, audio trouble, mute, deafen) float at the top.
    fn fullscreen_status(&mut self, ctx: &egui::Context, state: &UiState, info: &CallInfo) {
        let reconnect_left = match state.phase {
            Phase::Reconnecting { deadline } => {
                Some(deadline.saturating_duration_since(Instant::now()).as_secs())
            }
            _ => None,
        };
        let any = reconnect_left.is_some()
            || info.sharing.is_some()
            || info.share_starting
            || info.audio_error.is_some()
            || info.deafened
            || info.muted
            || info.peer_muted;
        if !any {
            return;
        }
        egui::Area::new(egui::Id::unique("fs_status"))
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 16.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme::SURFACE.gamma_multiply(0.92))
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .corner_radius(CornerRadius::same(18))
                    .inner_margin(Margin::symmetric(14, 6))
                    .show(ui, |ui| {
                        ui.set_max_width((ctx.content_rect().width() - 64.0).max(240.0));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            if let Some(left) = reconnect_left {
                                widgets::spinner(ui, 14.0, theme::AMBER);
                                ui.label(
                                    RichText::new(format!("Reconnecting… {left} s"))
                                        .strong()
                                        .color(theme::AMBER),
                                );
                            }
                            if let Some(src) = &info.sharing {
                                widgets::icon(ui, Icon::ShareScreen, 16.0, theme::RED_TEXT);
                                let text = sharing_text(
                                    "Sharing",
                                    src,
                                    info.sharing_resolution,
                                    info.sharing_fps,
                                    info.sharing_audio,
                                );
                                ui.add(
                                    egui::Label::new(RichText::new(&text).color(theme::TEXT))
                                        .truncate(),
                                )
                                .on_hover_text(sharing_hover(text, info, self.hide_self()));
                                if widgets::btn(ui, Kind::Secondary, Some(Icon::Switch), "Switch")
                                    .on_hover_text("Switch to another screen or window")
                                    .clicked()
                                {
                                    self.open_source_picker(ctx, info.sharing_source.clone());
                                }
                                let stop = widgets::btn(ui, Kind::Danger, None, "Stop sharing")
                                    .on_hover_text(shortcut_text(ctx, &keys::SHARE));
                                if stop.clicked() {
                                    self.send(Command::StopShare);
                                }
                            } else if info.share_starting {
                                widgets::spinner(ui, 14.0, theme::ACCENT_HI);
                                ui.label("Starting screen share…");
                            }
                            if let Some(e) = &info.audio_error {
                                widgets::status_line(
                                    ui,
                                    Icon::Warning,
                                    theme::RED_TEXT,
                                    "Audio unavailable",
                                )
                                .on_hover_text(format!("{e}\nPick another device under Settings."));
                            }
                            if info.deafened {
                                widgets::status_line(
                                    ui,
                                    Icon::HeadphonesOff,
                                    theme::RED_TEXT,
                                    "Deafened",
                                )
                                .on_hover_text(shortcut_text(ctx, &keys::DEAFEN));
                            } else if info.muted {
                                widgets::status_line(
                                    ui,
                                    Icon::MicOff,
                                    theme::RED_TEXT,
                                    "You're muted",
                                )
                                .on_hover_text(shortcut_text(ctx, &keys::MUTE));
                            }
                            if info.peer_muted {
                                widgets::status_line(
                                    ui,
                                    Icon::MicOff,
                                    theme::TEXT_WEAK,
                                    &format!("{} is muted", info.peer_name),
                                );
                            }
                        });
                    });
            });
    }

    fn update_remote_texture(&mut self, ctx: &egui::Context, info: &CallInfo) {
        if info.remote_share.is_none() {
            self.remote_video.clear();
            return;
        }
        if let Some(frame) = self.shared.frame.take() {
            self.remote_video.update(ctx, &frame);
        }
    }

    fn call_header(&mut self, ui: &mut egui::Ui, info: &CallInfo, reconnecting: bool) {
        let narrow = ui.available_width() < 720.0;
        let status = |ui: &mut egui::Ui| {
            connection_pill(ui, info, reconnecting);
            if info.deafened {
                widgets::icon_pill(ui, Icon::HeadphonesOff, theme::RED_TEXT, "Deafened");
            }
            if info.peer_muted {
                widgets::icon_pill(ui, Icon::MicOff, theme::RED_TEXT, "Muted");
            }
        };
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(48.0), Sense::hover());
            widgets::paint_avatar(
                ui.painter(),
                rect.center(),
                40.0,
                &info.peer_name,
                &info.peer_id,
                info.output_level.sqrt(),
            );
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() * 0.4).clamp(120.0, 280.0));
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.add_space(3.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(&info.peer_name)
                            .size(18.0)
                            .strong()
                            .color(theme::TEXT),
                    )
                    .truncate(),
                )
                .on_hover_text(&info.peer_name);
                ui.label(
                    RichText::new(format_duration(info.started.elapsed()))
                        .monospace()
                        .color(theme::TEXT_WEAK),
                );
            });
            ui.add_space(8.0);
            if !narrow {
                status(ui);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let pin_kind = if self.always_on_top {
                    Kind::Primary
                } else {
                    Kind::Secondary
                };
                let pin_tip = if self.always_on_top {
                    "Unpin window (stop keeping on top)"
                } else {
                    "Keep window on top"
                };
                if widgets::icon_btn(ui, pin_kind, Icon::Pin, pin_tip).clicked() {
                    let ctx = ui.ctx().clone();
                    self.set_always_on_top(&ctx, !self.always_on_top);
                }

                let save = |ui: &mut egui::Ui| {
                    if narrow {
                        widgets::icon_btn(ui, Kind::Secondary, Icon::UserPlus, "Save contact")
                    } else {
                        widgets::btn(ui, Kind::Secondary, Some(Icon::UserPlus), "Save contact")
                    }
                };
                if self.shared.config().is_contact(&info.peer_id) {
                    widgets::status_line(ui, Icon::Check, theme::TEXT_WEAK, "In contacts");
                } else if save(ui)
                    .on_hover_text("Save contact: call them later without an invite code")
                    .clicked()
                {
                    let (name, id) = (info.peer_name.clone(), info.peer_id.clone());
                    self.shared.edit_config(|c| {
                        c.upsert_contact(&name, &id);
                    });
                    self.shared
                        .notify(NoticeKind::Info, format!("Saved {name} to your contacts"));
                }
            });
        });
        if narrow {
            ui.horizontal_wrapped(|ui| {
                ui.add_space(4.0);
                status(ui);
            });
        }
    }

    fn call_banners(&mut self, ui: &mut egui::Ui, state: &UiState, info: &CallInfo) {
        if let Phase::Reconnecting { deadline } = state.phase {
            let left = deadline.saturating_duration_since(Instant::now()).as_secs();
            widgets::banner(ui, theme::AMBER.linear_multiply(0.22), |ui| {
                ui.horizontal(|ui| {
                    widgets::spinner(ui, 16.0, theme::AMBER);
                    ui.label(
                        RichText::new("Connection lost. Reconnecting…")
                            .strong()
                            .color(theme::TEXT),
                    );
                    widgets::hint(ui, &format!("giving up in {left} s"));
                });
            });
            ui.add_space(8.0);
        }
        if let Some(src) = &info.sharing {
            widgets::banner(ui, theme::RED.linear_multiply(0.9), |ui| {
                // Lay out the right-hand actions first so the truncated title gets
                // the exact remaining width and never clips buttons on narrow windows.
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let ctx = ui.ctx().clone();
                    let stop = egui::Button::new(
                        RichText::new("Stop sharing").strong().color(theme::RED),
                    )
                    .fill(Color32::WHITE)
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(0.0, 28.0));
                    if ui
                        .add(stop)
                        .on_hover_text(shortcut_text(&ctx, &keys::SHARE))
                        .clicked()
                    {
                        self.send(Command::StopShare);
                    }
                    let switch = egui::Button::new(
                        RichText::new("Switch").strong().color(Color32::WHITE),
                    )
                    .fill(Color32::from_black_alpha(64))
                    .stroke(Stroke::new(1.0, Color32::from_white_alpha(80)))
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(0.0, 28.0));
                    if ui
                        .add(switch)
                        .on_hover_text("Switch to another screen or window")
                        .clicked()
                    {
                        self.open_source_picker(&ctx, info.sharing_source.clone());
                    }
                    let sound_label = if info.sharing_audio {
                        "Sound on"
                    } else {
                        "Sound off"
                    };
                    let sound_tip = if info.sharing_audio {
                        "Stop sharing audio (video keeps running)"
                    } else {
                        "Share audio along with your screen (video keeps running)"
                    };
                    let sound = egui::Button::new(
                        RichText::new(sound_label).color(Color32::WHITE),
                    )
                    .fill(Color32::from_black_alpha(if info.sharing_audio {
                        80
                    } else {
                        40
                    }))
                    .stroke(Stroke::new(1.0, Color32::from_white_alpha(80)))
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(0.0, 28.0));
                    if ui.add(sound).on_hover_text(sound_tip).clicked() {
                        let next = !info.sharing_audio;
                        self.shared.edit_config(|c| c.share_audio = next);
                        self.send(Command::ApplyShareSettings);
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        widgets::icon(ui, Icon::ShareScreen, 18.0, Color32::WHITE);
                        let text = sharing_text(
                            "You're sharing",
                            src,
                            info.sharing_resolution,
                            info.sharing_fps,
                            info.sharing_audio,
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(&text).strong().color(Color32::WHITE),
                            )
                            .truncate(),
                        )
                        .on_hover_text(sharing_hover(text, info, self.hide_self()));
                    });
                });
            });
            ui.add_space(8.0);
        } else if info.share_starting {
            widgets::banner(ui, theme::SURFACE_HI, |ui| {
                ui.horizontal(|ui| {
                    widgets::spinner(ui, 16.0, theme::ACCENT_HI);
                    ui.label("Starting screen share…");
                });
            });
            ui.add_space(8.0);
        }
        if let Some(e) = &info.audio_error {
            widgets::banner(ui, theme::RED.linear_multiply(0.18), |ui| {
                ui.horizontal(|ui| {
                    widgets::icon(ui, Icon::Warning, 18.0, theme::RED_TEXT);
                    let retry_w = 120.0;
                    ui.vertical(|ui| {
                        ui.set_max_width((ui.available_width() - retry_w).max(160.0));
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.add(
                            egui::Label::new(
                                RichText::new("Your microphone or speaker couldn't start")
                                    .color(theme::TEXT),
                            )
                            .wrap(),
                        )
                        .on_hover_text(e.as_str());
                        widgets::hint(
                            ui,
                            "Try again, or pick another device under Settings below.",
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::btn(ui, Kind::Secondary, None, "Try again")
                            .on_hover_text("Restart audio with the current devices")
                            .clicked()
                        {
                            self.send(Command::RestartAudio);
                        }
                    });
                });
            });
            ui.add_space(8.0);
        }
        self.firewall_banner(ui);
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

    fn firewall_banner(&mut self, ui: &mut egui::Ui) {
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
                Some("Allow in firewall"),
            ),
            FirewallHint::Offer { blocked: false } => (
                "This call is going through a relay server",
                "That limits screen-share quality. Allowing call-app in Windows Firewall \
                 can help a direct connection form (needs administrator approval)."
                    .to_string(),
                Some("Allow in firewall"),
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
        widgets::banner(ui, theme::AMBER.linear_multiply(0.22), |ui| {
            ui.horizontal(|ui| {
                if hint == FirewallHint::Fixing {
                    widgets::spinner(ui, 16.0, theme::AMBER);
                } else {
                    widgets::icon(ui, Icon::Warning, 18.0, theme::AMBER);
                }
                let buttons_w = if action.is_some() { 190.0 } else { 44.0 };
                ui.vertical(|ui| {
                    ui.set_max_width((ui.available_width() - buttons_w).max(160.0));
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.add(
                        egui::Label::new(RichText::new(title).strong().color(theme::TEXT)).wrap(),
                    );
                    widgets::hint(ui, &detail);
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if hint != FirewallHint::Fixing
                        && widgets::icon_btn(ui, Kind::Ghost, Icon::Close, "Dismiss").clicked()
                    {
                        self.firewall_dismissed = true;
                    }
                    if let Some(label) = action
                        && widgets::btn(ui, Kind::Primary, None, label)
                            .on_hover_text("Adds an inbound UDP rule for this app only")
                            .clicked()
                    {
                        self.firewall_fix.value = None;
                        self.firewall_fix.start(&ctx, || {
                            let exe = crate::update::exe_path().map_err(|e| format!("{e:#}"))?;
                            crate::firewall::request_allow(&exe).map_err(|e| format!("{e:#}"))
                        });
                    }
                });
            });
        });
        ui.add_space(8.0);
    }

    fn remote_view(&mut self, ui: &mut egui::Ui, info: &CallInfo, fullscreen: bool) {
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        let radius = if fullscreen {
            CornerRadius::ZERO
        } else {
            CornerRadius::same(theme::RADIUS)
        };
        ui.painter().rect_filled(rect, radius, theme::SURFACE);

        if let (Some((tex_id, tex_size)), Some(_)) = (self.remote_video.texture(), info.remote_share) {
            let size = fit_size(
                tex_size,
                rect.size() - Vec2::splat(if fullscreen { 0.0 } else { 8.0 }),
            );
            let img_rect = Rect::from_center_size(rect.center(), size);
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            ui.painter().rect_filled(
                rect.shrink(if fullscreen { 0.0 } else { 1.0 }),
                radius,
                Color32::BLACK,
            );
            ui.painter().image(tex_id, img_rect, uv, Color32::WHITE);
            resp.widget_info(|| {
                WidgetInfo::labeled(
                    Role::Image,
                    true,
                    format!("{}'s shared screen", info.peer_name),
                )
            });
            if resp.double_clicked() {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
            }

            // Hover toolbar: stream info pill on the left, quick share sound / refresh / pin / full screen on the right.
            if ui.rect_contains_pointer(rect) {
                let ctx = ui.ctx().clone();
                if !self.show_stats
                    && let Some((w, h)) = info.remote_share
                {
                    let fps = if info.stats.video_recv_fps > 0 {
                        info.stats.video_recv_fps
                    } else {
                        info.remote_share_fps
                    };
                    let badge = if fps > 0 {
                        format!("{w}×{h} · {fps} fps")
                    } else {
                        format!("{w}×{h}")
                    };
                    let badge_rect = Rect::from_min_size(
                        rect.left_top() + Vec2::new(12.0, 12.0),
                        Vec2::new(220.0, 32.0),
                    );
                    let mut child = ui.new_child(UiBuilder::new().max_rect(badge_rect));
                    egui::Frame::new()
                        .fill(theme::SURFACE.gamma_multiply(0.85))
                        .stroke(Stroke::new(1.0, theme::BORDER))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(10, 5))
                        .show(&mut child, |ui| {
                            ui.label(
                                RichText::new(badge)
                                    .monospace()
                                    .size(theme::SIZE_SMALL)
                                    .color(theme::TEXT),
                            );
                        });
                }

                let bar_w = (rect.width() - 24.0).clamp(160.0, 360.0);
                let at = Rect::from_min_size(
                    rect.right_top() + Vec2::new(-bar_w - 12.0, 12.0),
                    Vec2::new(bar_w, theme::CONTROL_H + 12.0),
                );
                let mut child = ui.new_child(
                    UiBuilder::new()
                        .max_rect(at)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                egui::Frame::new()
                    .fill(theme::SURFACE.gamma_multiply(0.88))
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(8, 5))
                    .show(&mut child, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            // Quick screen-share sound mute & mini slider.
                            let mut share_vol = self.shared.config().share_volume;
                            let muted = share_vol <= 0.001;
                            let sound_icon = if muted {
                                Icon::VolumeOff
                            } else {
                                Icon::Volume
                            };
                            let sound_tip = if muted {
                                "Unmute screen share sound"
                            } else {
                                "Mute screen share sound"
                            };
                            if widgets::icon_btn(ui, Kind::Ghost, sound_icon, sound_tip).clicked() {
                                self.toggle_share_sound_mute();
                                share_vol = self.shared.config().share_volume;
                            }
                            ui.scope(|ui| {
                                ui.spacing_mut().slider_width = 76.0;
                                let s = super::home::volume_slider(ui, &mut share_vol)
                                    .on_hover_text("Screen share sound volume");
                                self.apply_volume(&s, |c| c.share_volume = share_vol);
                            });

                            if widgets::icon_btn(
                                ui,
                                Kind::Secondary,
                                Icon::Refresh,
                                "Refresh video stream",
                            )
                            .clicked()
                            {
                                self.send(Command::RequestKeyframe);
                            }

                            let pin_kind = if self.always_on_top {
                                Kind::Primary
                            } else {
                                Kind::Secondary
                            };
                            let pin_tip = if self.always_on_top {
                                "Unpin window"
                            } else {
                                "Keep window on top"
                            };
                            if widgets::icon_btn(ui, pin_kind, Icon::Pin, pin_tip).clicked() {
                                self.set_always_on_top(&ctx, !self.always_on_top);
                            }

                            let (icon, label) = if fullscreen {
                                (Icon::ExitFullscreen, "Exit full screen (Esc)")
                            } else {
                                (Icon::Fullscreen, "Full screen (F11 or double-click)")
                            };
                            if widgets::icon_btn(ui, Kind::Secondary, icon, label).clicked() {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(
                                    !fullscreen,
                                ));
                            }
                        });
                    });
            }
        } else {
            let c = rect.center() - Vec2::new(0.0, 20.0);
            let d = (rect.height() * 0.3).clamp(56.0, 128.0);
            let p = ui.painter();
            widgets::paint_avatar(
                p,
                c,
                d,
                &info.peer_name,
                &info.peer_id,
                info.output_level.sqrt(),
            );
            if info.peer_muted {
                // Badge on the avatar's lower right.
                let b = c + Vec2::splat(d * 0.36);
                p.circle_filled(b, 15.0, theme::RED);
                p.circle_stroke(b, 15.0, Stroke::new(3.0, theme::SURFACE));
                widgets::paint_icon(
                    p,
                    Rect::from_center_size(b, Vec2::splat(16.0)),
                    Icon::MicOff,
                    Color32::WHITE,
                );
            }
            p.text(
                c + Vec2::new(0.0, d / 2.0 + 14.0),
                Align2::CENTER_TOP,
                &info.peer_name,
                egui::FontId::proportional(17.0),
                theme::TEXT,
            );
            let caption =
                remote_placeholder_caption(info.remote_share.is_some(), info.sharing.is_some());
            p.text(
                c + Vec2::new(0.0, d / 2.0 + 40.0),
                Align2::CENTER_TOP,
                caption,
                egui::FontId::proportional(13.0),
                theme::TEXT_WEAK,
            );
        }
        if !fullscreen {
            ui.painter().rect_stroke(
                rect,
                radius,
                Stroke::new(1.0, theme::BORDER),
                StrokeKind::Inside,
            );
        }

        if self.show_stats {
            let overlay = Rect::from_min_size(
                rect.left_top() + Vec2::new(12.0, 12.0),
                Vec2::new(264.0, 0.0),
            );
            let mut child =
                ui.new_child(UiBuilder::new().max_rect(overlay.with_max_y(rect.bottom())));
            stats_overlay(&mut child, info);
        }
    }

    fn call_controls(
        &mut self,
        ui: &mut egui::Ui,
        info: &CallInfo,
        reconnecting: bool,
        compact: bool,
    ) {
        let ctx = ui.ctx().clone();
        let tip =
            |what: &str, s: &egui::KeyboardShortcut| format!("{what} ({})", shortcut_text(&ctx, s));
        let tight = ui.available_width() < 660.0;
        let gap = if tight { 4.0 } else { 8.0 };
        let hang_gap = if tight { 12.0 } else { 20.0 };
        let has_video = self.remote_video.texture().is_some();
        let n = if has_video { 6.0 } else { 5.0 };
        let total = n * ROUND_SLOT + (n - 1.0) * gap + hang_gap + ROUND_SLOT;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            if !compact {
                ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
            }

            let (cap, icon) = if info.muted {
                ("Unmute", Icon::MicOff)
            } else {
                ("Mute", Icon::Mic)
            };
            let mut mic = RoundBtn::new(icon, cap);
            mic = if info.muted {
                mic.kind(Kind::Danger)
            } else {
                mic.level(info.input_level)
            };
            let mic = mic.show(ui).on_hover_text(if info.muted {
                tip("Unmute your microphone", &keys::MUTE)
            } else {
                tip(
                    "Mute your microphone. The ring shows your mic level",
                    &keys::MUTE,
                )
            });
            if mic.clicked() {
                self.send(Command::SetMuted(!info.muted));
            }

            let (deaf_cap, deaf_icon) = if info.deafened {
                ("Undeafen", Icon::HeadphonesOff)
            } else {
                ("Deafen", Icon::Headphones)
            };
            let mut deaf = RoundBtn::new(deaf_icon, deaf_cap);
            if info.deafened {
                deaf = deaf.kind(Kind::Danger);
            }
            let deaf = deaf.show(ui).on_hover_text(if info.deafened {
                tip("Hear the call again and restore your mic", &keys::DEAFEN)
            } else {
                tip(
                    "Mute incoming sound and your microphone at once",
                    &keys::DEAFEN,
                )
            });
            if deaf.clicked() {
                self.send(Command::SetDeafened(!info.deafened));
            }

            let sharing = info.sharing.is_some();
            let can_share = sharing || (!reconnecting && !info.share_starting);
            let share = ui
                .add_enabled_ui(can_share, |ui| {
                    RoundBtn::new(
                        Icon::ShareScreen,
                        if sharing { "Stop share" } else { "Share" },
                    )
                    .on(sharing)
                    .show(ui)
                })
                .inner
                .on_hover_text(tip(
                    if sharing {
                        "Stop sharing"
                    } else {
                        "Share a screen or window"
                    },
                    &keys::SHARE,
                ))
                .on_disabled_hover_text(if reconnecting {
                    "Wait for the call to reconnect"
                } else {
                    "Starting…"
                });
            if share.clicked() {
                if sharing {
                    self.send(Command::StopShare);
                } else {
                    self.open_source_picker(&ctx, None);
                }
            }

            let stats = RoundBtn::new(Icon::Stats, "Stats")
                .on(self.show_stats)
                .show(ui)
                .on_hover_text(tip("Connection details", &keys::STATS));
            if stats.clicked() {
                self.set_show_stats(!self.show_stats);
            }

            if has_video {
                let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                let (icon, cap) = if fullscreen {
                    (Icon::ExitFullscreen, "Exit full")
                } else {
                    (Icon::Fullscreen, "Full screen")
                };
                let fs = RoundBtn::new(icon, cap)
                    .on(fullscreen)
                    .show(ui)
                    .on_hover_text(tip(
                        if fullscreen {
                            "Exit full screen"
                        } else {
                            "Watch their screen full screen"
                        },
                        &keys::FULLSCREEN,
                    ));
                if fs.clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                }
            }

            let settings = RoundBtn::new(Icon::Sliders, "Settings")
                .on(self.call_settings_open)
                .show(ui)
                .on_hover_text(tip(
                    "Audio, screen sharing and call settings",
                    &keys::SETTINGS,
                ));
            self.settings_btn_rect = Some(settings.rect);
            if settings.clicked() {
                self.call_settings_open = !self.call_settings_open;
                if self.call_settings_open {
                    self.picker_open = false;
                }
            }

            ui.add_space(hang_gap - gap);
            let hang = RoundBtn::new(Icon::HangUp, "Hang up")
                .kind(Kind::Danger)
                .width(68.0)
                .show(ui)
                .on_hover_text(tip("End the call", &keys::HANG_UP));
            if hang.clicked() {
                self.send(Command::HangUp);
            }
        });
    }

    /// Tabbed in-call settings panel: Audio, Screen share (live-applied), and Call options.
    fn call_settings_panel(
        &mut self,
        ctx: &egui::Context,
        state: &UiState,
        info: &CallInfo,
        reconnecting: bool,
        fullscreen: bool,
    ) {
        let screen = ctx.content_rect();
        let panel_w = (screen.width() - 32.0).clamp(320.0, 480.0);
        let max_body_h = (screen.height() - 220.0).clamp(180.0, 440.0);
        let lift = if fullscreen { -116.0 } else { -102.0 };
        let popup_open_before = egui::Popup::is_any_open(ctx);
        let mut close = false;

        let area = egui::Area::new(egui::Id::unique("call_settings_panel"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, lift))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::BORDER_HI))
                    .corner_radius(CornerRadius::same(16))
                    .inner_margin(Margin::same(16))
                    .shadow(ui.visuals().window_shadow)
                    .show(ui, |ui| {
                        ui.set_width(panel_w);
                        ui.horizontal(|ui| {
                            for (tab, label) in [
                                (CallSettingsTab::Audio, "Audio"),
                                (CallSettingsTab::Share, "Screen share"),
                                (CallSettingsTab::Call, "Call"),
                            ] {
                                if super::tab_button(ui, label, self.call_settings_tab == tab)
                                    .clicked()
                                {
                                    self.call_settings_tab = tab;
                                }
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if widgets::icon_btn(ui, Kind::Ghost, Icon::Close, "Close (Esc)")
                                    .clicked()
                                {
                                    close = true;
                                }
                            });
                        });
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(8.0);

                        egui::ScrollArea::vertical()
                            .max_height(max_body_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| match self.call_settings_tab {
                                CallSettingsTab::Audio => {
                                    if info.deafened {
                                        widgets::status_line(
                                            ui,
                                            Icon::HeadphonesOff,
                                            theme::AMBER,
                                            "Deafened: incoming audio and mic are muted.",
                                        );
                                        ui.add_space(6.0);
                                    }
                                    self.audio_settings(ui, Some(info));
                                }
                                CallSettingsTab::Share => {
                                    self.share_settings(ui, Some(info));
                                    ui.add_space(10.0);
                                    if let Some(src) = &info.sharing {
                                        let mut summary = sharing_text(
                                            "Active:",
                                            src,
                                            info.sharing_resolution,
                                            info.sharing_fps,
                                            info.sharing_audio,
                                        );
                                        if let Some(enc) = &info.stats.video_encoder {
                                            summary.push_str(&format!(" · {enc}"));
                                        }
                                        widgets::status_line(
                                            ui,
                                            Icon::Check,
                                            theme::GREEN_TEXT,
                                            &summary,
                                        );
                                        widgets::hint(
                                            ui,
                                            "Changes above apply immediately to your active share.",
                                        );
                                        ui.add_space(6.0);
                                        ui.horizontal(|ui| {
                                            if widgets::btn(
                                                ui,
                                                Kind::Secondary,
                                                Some(Icon::Switch),
                                                "Switch screen…",
                                            )
                                            .clicked()
                                            {
                                                self.open_source_picker(
                                                    ctx,
                                                    info.sharing_source.clone(),
                                                );
                                            }
                                            if widgets::btn(ui, Kind::Danger, None, "Stop sharing")
                                                .clicked()
                                            {
                                                self.send(Command::StopShare);
                                            }
                                        });
                                    } else {
                                        let can_share = !reconnecting && !info.share_starting;
                                        ui.add_enabled_ui(can_share, |ui| {
                                            if widgets::btn(
                                                ui,
                                                Kind::Primary,
                                                Some(Icon::ShareScreen),
                                                "Choose screen to share…",
                                            )
                                            .clicked()
                                            {
                                                self.open_source_picker(ctx, None);
                                            }
                                        });
                                    }
                                }
                                CallSettingsTab::Call => {
                                    self.call_tab_settings(ui, state, info);
                                }
                            });
                    });
            });

        let panel_rect = area.response.rect;
        self.call_settings_rect = Some(panel_rect);

        // Close on click outside, unless a ComboBox popup was/is open this frame
        // or the click landed on the Settings toggle button itself.
        if !close
            && !popup_open_before
            && !egui::Popup::is_any_open(ctx)
            && ctx.input(|i| i.pointer.any_pressed())
            && let Some(pos) = ctx.input(|i| i.pointer.press_origin())
            && !panel_rect.contains(pos)
            && !self.settings_btn_rect.is_some_and(|r| r.contains(pos))
        {
            close = true;
        }
        if close {
            self.call_settings_open = false;
        }
    }

    fn call_tab_settings(&mut self, ui: &mut egui::Ui, state: &UiState, info: &CallInfo) {
        let ctx = ui.ctx().clone();
        ui.label(RichText::new("Peer").strong().color(theme::TEXT));
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(short_id(&info.peer_id))
                    .monospace()
                    .color(theme::TEXT_WEAK),
            )
            .on_hover_text(&info.peer_id);
            let copied = self.flash.active(&ctx, "peer-id");
            let (kind, icon, label) = if copied {
                (Kind::Success, Icon::Check, "Copied")
            } else {
                (Kind::Secondary, Icon::Copy, "Copy peer id")
            };
            if widgets::btn(ui, kind, Some(icon), label).clicked() {
                ctx.copy_text(info.peer_id.clone());
                self.flash.set("peer-id");
            }
        });

        let saved_contact = self.shared.config().contact(&info.peer_id).cloned();
        if let Some(contact) = saved_contact {
            let needs_init = self
                .contact_name_edit
                .as_ref()
                .is_none_or(|(id, _)| id != &info.peer_id);
            if needs_init {
                self.contact_name_edit = Some((info.peer_id.clone(), contact.name.clone()));
            }
            ui.add_space(4.0);
            if let Some((_, draft)) = self.contact_name_edit.as_mut() {
                let mut save_name = false;
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Contact name").color(theme::TEXT_WEAK));
                    let resp = ui.add(
                        egui::TextEdit::singleline(draft)
                            .char_limit(48)
                            .desired_width(180.0),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        save_name = true;
                    }
                    let dirty = !draft.trim().is_empty() && draft.trim() != contact.name;
                    if ui
                        .add_enabled_ui(dirty, |ui| widgets::btn(ui, Kind::Primary, None, "Save"))
                        .inner
                        .clicked()
                    {
                        save_name = true;
                    }
                });
                if save_name {
                    let trimmed = draft.trim().to_string();
                    if !trimmed.is_empty() {
                        let id = info.peer_id.clone();
                        self.shared.edit_config(|c| {
                            c.upsert_contact(&trimmed, &id);
                        });
                        self.shared.update_call(|c| c.peer_name = trimmed.clone());
                        *draft = trimmed;
                        self.flash.set("contact-rename");
                    }
                }
                if self.flash.active(&ctx, "contact-rename") {
                    widgets::status_line(ui, Icon::Check, theme::GREEN_TEXT, "Contact renamed");
                }
            }
        } else {
            ui.add_space(4.0);
            if widgets::btn(ui, Kind::Secondary, Some(Icon::UserPlus), "Save contact").clicked() {
                let (name, id) = (info.peer_name.clone(), info.peer_id.clone());
                self.shared.edit_config(|c| {
                    c.upsert_contact(&name, &id);
                });
                self.shared
                    .notify(NoticeKind::Info, format!("Saved {name} to your contacts"));
            }
        }

        if let Some(my_id) = &state.my_id {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Your id").color(theme::TEXT_WEAK));
                ui.label(
                    RichText::new(short_id(my_id))
                        .monospace()
                        .color(theme::TEXT_WEAK),
                )
                .on_hover_text(my_id);
                let copied = self.flash.active(&ctx, "my-id-call");
                let (kind, icon, label) = if copied {
                    (Kind::Success, Icon::Check, "Copied")
                } else {
                    (Kind::Secondary, Icon::Copy, "Copy")
                };
                if widgets::btn(ui, kind, Some(icon), label).clicked() {
                    ctx.copy_text(my_id.clone());
                    self.flash.set("my-id-call");
                }
            });
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        ui.label(RichText::new("Preferences").strong().color(theme::TEXT));
        ui.add_space(2.0);
        let mut pin = self.always_on_top;
        if ui
            .checkbox(&mut pin, "Always on top")
            .on_hover_text("Keep the call window floating above other windows.")
            .changed()
        {
            self.set_always_on_top(&ctx, pin);
        }
        let mut stats = self.show_stats;
        if ui
            .checkbox(&mut stats, "Show connection stats")
            .on_hover_text("Display ping, loss, bitrate and FPS over the call view.")
            .changed()
        {
            self.set_show_stats(stats);
        }
        let mut reduce = self.shared.config().reduce_motion;
        if ui.checkbox(&mut reduce, "Reduce motion").changed() {
            self.shared.edit_config(|c| c.reduce_motion = reduce);
        }
        let mut cues = self.shared.config().sounds_enabled;
        if ui
            .checkbox(&mut cues, "Sound effects")
            .on_hover_text("Sounds for screen sharing, mute and deafen, and the call ending.")
            .changed()
        {
            self.shared.edit_config(|c| c.sounds_enabled = cues);
        }
        let mut hide = self.hide_self();
        if super::home::hide_self_checkbox(ui, &mut hide).changed() {
            self.shared.edit_config(|c| c.hide_self_from_share = hide);
        }
        let mut only = self.shared.config().only_contacts_can_call;
        if ui.checkbox(&mut only, "Only contacts can call me").changed() {
            self.shared
                .edit_config(|c| c.only_contacts_can_call = only);
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        ui.label(RichText::new("Shortcuts").strong().color(theme::TEXT));
        ui.add_space(4.0);
        egui::Grid::new("in_call_shortcuts")
            .num_columns(2)
            .spacing([14.0, 6.0])
            .show(ui, |ui| {
                let rows = [
                    (shortcut_text(&ctx, &keys::MUTE), "Mute / unmute"),
                    (shortcut_text(&ctx, &keys::DEAFEN), "Deafen / undeafen"),
                    (shortcut_text(&ctx, &keys::SHARE), "Share / stop sharing"),
                    (shortcut_text(&ctx, &keys::STATS), "Toggle stats"),
                    (shortcut_text(&ctx, &keys::SETTINGS), "Toggle this panel"),
                    (shortcut_text(&ctx, &keys::FULLSCREEN), "Full screen"),
                    (shortcut_text(&ctx, &keys::HANG_UP), "Hang up"),
                ];
                for (k, what) in rows {
                    widgets::kbd(ui, &k);
                    ui.label(RichText::new(what).size(theme::SIZE_SMALL).color(theme::TEXT));
                    ui.end_row();
                }
            });
    }

    fn source_picker(&mut self, ctx: &egui::Context, info: &CallInfo) {
        let mut chosen: Option<CaptureSource> = None;
        let mut close = false;
        let enter = ctx.input(|i| i.key_pressed(Key::Enter));
        // Sample focus before widgets run: TextEdit::singleline surrenders focus on
        // Enter, so checking afterwards would mistake Enter-in-filter for "nothing focused".
        let nothing_focused_before = ctx.memory(|m| m.focused().is_none());
        let switching = info.sharing.is_some();
        let resp = egui::Modal::new(egui::Id::unique("source_picker")).show(ctx, |ui| {
            // Fit small windows: the list gives up height first so the quality
            // controls and Share/Cancel row always stay visible.
            let screen = ctx.content_rect();
            ui.set_width((screen.width() - 80.0).clamp(320.0, 520.0));
            let list_h = (screen.height() - 370.0).clamp(110.0, 320.0);
            let title = if switching {
                "Switch shared screen"
            } else {
                "Share your screen"
            };
            ui.label(RichText::new(title).size(20.0).strong().color(theme::TEXT));
            widgets::hint(
                ui,
                "Pick a screen or window and choose your quality settings below.",
            );
            ui.add_space(8.0);
            match &self.sources.value {
                None => {
                    ui.horizontal(|ui| {
                        widgets::spinner(ui, 16.0, theme::ACCENT_HI);
                        ui.label(
                            RichText::new("Looking for screens and windows…")
                                .color(theme::TEXT_WEAK),
                        );
                    });
                }
                Some(Err(e)) => {
                    widgets::status_line(
                        ui,
                        Icon::Warning,
                        theme::RED_TEXT,
                        "Couldn't list your screens and windows. Try Refresh list.",
                    )
                    .on_hover_text(e.to_string());
                }
                Some(Ok(list)) if list.is_empty() => {
                    widgets::hint(
                        ui,
                        "Nothing to share was found. Open the window you want to share, then Refresh.",
                    );
                }
                Some(Ok(list)) => {
                    if list.len() >= 6 || !self.source_filter.is_empty() {
                        ui.horizontal(|ui| {
                            widgets::icon(ui, Icon::Search, 16.0, theme::TEXT_WEAK);
                            let has_query = !self.source_filter.is_empty();
                            let clear_w = if has_query {
                                theme::CONTROL_H + ui.spacing().item_spacing.x
                            } else {
                                0.0
                            };
                            let filter_resp = ui.add(
                                egui::TextEdit::singleline(&mut self.source_filter)
                                    .hint_text("Filter screens and windows")
                                    .desired_width(ui.available_width() - clear_w),
                            );
                            if filter_resp.has_focus()
                                && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
                            {
                                self.source_filter.clear();
                            }
                            if has_query
                                && widgets::icon_btn(
                                    ui,
                                    Kind::Ghost,
                                    Icon::Close,
                                    "Clear filter (Esc)",
                                )
                                .clicked()
                            {
                                self.source_filter.clear();
                            }
                        });
                        ui.add_space(4.0);
                    }

                    let filter = self.source_filter.clone();
                    let mut matched_any = false;
                    egui::ScrollArea::vertical()
                        .max_height(list_h)
                        .show(ui, |ui| {
                            for (kind, heading) in [
                                (SourceKind::Monitor, "Screens"),
                                (SourceKind::Window, "Windows"),
                            ] {
                                let items: Vec<&CaptureSource> = list
                                    .iter()
                                    .filter(|s| {
                                        s.kind == kind && source_matches_filter(&s.name, &filter)
                                    })
                                    .collect();
                                if items.is_empty() {
                                    continue;
                                }
                                matched_any = true;
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(heading.to_uppercase())
                                        .size(11.5)
                                        .strong()
                                        .color(theme::TEXT_WEAK),
                                );
                                let icon = if kind == SourceKind::Monitor {
                                    Icon::Screen
                                } else {
                                    Icon::Window
                                };
                                for s in items {
                                    let selected = self.picker_selected.as_ref() == Some(s);
                                    let row = source_row(ui, icon, &s.name, selected);
                                    if row.clicked() || row.gained_focus() {
                                        self.picker_selected = Some(s.clone());
                                    }
                                    if row.gained_focus() {
                                        row.scroll_to_me(None);
                                    }
                                    if row.double_clicked() || (row.has_focus() && enter) {
                                        chosen = Some(s.clone());
                                    }
                                }
                            }
                            if !matched_any {
                                widgets::hint(
                                    ui,
                                    &format!(
                                        "No screen or window matches \"{}\".",
                                        self.source_filter.trim()
                                    ),
                                );
                            }
                        });
                }
            }

            ui.add_space(10.0);
            self.picker_quality_bar(ui, info);

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if !self.sources.loading
                    && widgets::btn(ui, Kind::Ghost, None, "Refresh list").clicked()
                {
                    self.picker_selected = info.sharing_source.clone();
                    self.sources.value = None;
                    let ctx = ui.ctx().clone();
                    self.refresh_sources(&ctx);
                }
                super::home::share_audio_checkbox(ui, &mut self.picker_draft.audio);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let pick = match &self.sources.value {
                        Some(Ok(list)) => visible_picker_selection(
                            self.picker_selected.as_ref(),
                            list,
                            &self.source_filter,
                        )
                        .cloned(),
                        _ => None,
                    };
                    let action_label = if switching { "Switch" } else { "Share" };
                    let share = ui
                        .add_enabled_ui(pick.is_some(), |ui| {
                            widgets::btn(
                                ui,
                                Kind::Primary,
                                Some(Icon::ShareScreen),
                                action_label,
                            )
                        })
                        .inner
                        .on_hover_text("Enter")
                        .on_disabled_hover_text("Pick a screen or window first");
                    // Enter on a focused control activates/unfocuses that control; with
                    // nothing focused before this frame it submits the visible selection.
                    if share.clicked() || (enter && nothing_focused_before && pick.is_some()) {
                        chosen = pick;
                    }
                    if widgets::btn(ui, Kind::Secondary, None, "Cancel")
                        .on_hover_text("Esc")
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
        });
        if resp.should_close() {
            close = true;
        }
        if close {
            chosen = None;
        }
        if let Some(src) = chosen {
            let draft = self.picker_draft;
            self.shared.edit_config(|c| draft.apply_to(c));
            self.send(Command::StartShare(src));
            close = true;
        }
        if close {
            self.picker_open = false;
        }
    }

    /// Compact quality selectors inside the screen-share source picker.
    /// Edits `self.picker_draft`; committed only when the user presses Share/Switch.
    fn picker_quality_bar(&mut self, ui: &mut egui::Ui, info: &CallInfo) {
        let draft = &mut self.picker_draft;
        let encodable = call_video::encodable_codecs();
        egui::Frame::new()
            .fill(theme::SURFACE_HI)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .corner_radius(CornerRadius::same(theme::RADIUS_SM))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                    ui.label(
                        RichText::new("Resolution")
                            .size(theme::SIZE_SMALL)
                            .color(theme::TEXT_WEAK),
                    );
                    egui::ComboBox::from_id_salt("picker_res")
                        .width(76.0)
                        .selected_text(draft.resolution.label())
                        .show_ui(ui, |ui| {
                            for r in ShareResolution::ALL {
                                ui.selectable_value(&mut draft.resolution, r, r.label());
                            }
                        });

                    ui.label(
                        RichText::new("FPS")
                            .size(theme::SIZE_SMALL)
                            .color(theme::TEXT_WEAK),
                    );
                    egui::ComboBox::from_id_salt("picker_fps")
                        .width(78.0)
                        .selected_text(format!("{} fps", draft.fps))
                        .show_ui(ui, |ui| {
                            for f in SHARE_FPS_CHOICES {
                                ui.selectable_value(&mut draft.fps, f, format!("{f} fps"));
                            }
                        });

                    ui.label(
                        RichText::new("Bitrate")
                            .size(theme::SIZE_SMALL)
                            .color(theme::TEXT_WEAK),
                    )
                    .on_hover_text(share_bitrate_hint());
                    egui::ComboBox::from_id_salt("picker_br")
                        .width(86.0)
                        .selected_text(share_bitrate_label(draft.max_bitrate_kbps))
                        .show_ui(ui, |ui| {
                            for choice in SHARE_BITRATE_CHOICES {
                                ui.selectable_value(
                                    &mut draft.max_bitrate_kbps,
                                    choice,
                                    share_bitrate_label(choice),
                                );
                            }
                            if let Some(cur) = draft.max_bitrate_kbps
                                && !SHARE_BITRATE_CHOICES.contains(&Some(cur))
                            {
                                ui.selectable_value(
                                    &mut draft.max_bitrate_kbps,
                                    Some(cur),
                                    share_bitrate_label(Some(cur)),
                                );
                            }
                        });

                    ui.label(
                        RichText::new("Codec")
                            .size(theme::SIZE_SMALL)
                            .color(theme::TEXT_WEAK),
                    );
                    egui::ComboBox::from_id_salt("picker_codec")
                        .width(96.0)
                        .selected_text(draft.codec.label())
                        .show_ui(ui, |ui| {
                            for c in ShareCodec::ALL {
                                let label = super::home::codec_choice_label(
                                    c,
                                    &encodable,
                                    Some(&info.peer_decoders),
                                );
                                ui.selectable_value(&mut draft.codec, c, label);
                            }
                        });
                });
            });
    }
}

fn source_matches_filter(name: &str, filter: &str) -> bool {
    let needle = filter.trim().to_lowercase();
    needle.is_empty() || name.to_lowercase().contains(&needle)
}

/// Returns `selected` only if it is present in `list` and matches `filter`.
fn visible_picker_selection<'a>(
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

/// A full-width clickable row with an icon, for the source picker.
fn source_row(ui: &mut egui::Ui, icon: Icon, name: &str, selected: bool) -> egui::Response {
    let size = Vec2::new(ui.available_width(), 40.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, selected, name));
    let hot = resp.hovered() || resp.has_focus();
    let p = ui.painter();
    let radius = CornerRadius::same(theme::RADIUS_SM);
    let fill = if selected {
        theme::ACCENT.linear_multiply(0.28)
    } else if hot {
        theme::SURFACE_HOVER
    } else {
        theme::SURFACE_HI
    };
    p.rect_filled(rect, radius, fill);
    if selected {
        p.rect_stroke(
            rect,
            radius,
            Stroke::new(1.5, theme::ACCENT_HI),
            StrokeKind::Inside,
        );
    }
    let ir = Rect::from_center_size(pos2(rect.left() + 22.0, rect.center().y), Vec2::splat(18.0));
    widgets::paint_icon(
        p,
        ir,
        icon,
        if hot || selected {
            theme::TEXT
        } else {
            theme::TEXT_WEAK
        },
    );
    if selected {
        let cr = Rect::from_center_size(
            pos2(rect.right() - 20.0, rect.center().y),
            Vec2::splat(16.0),
        );
        widgets::paint_icon(p, cr, Icon::Check, theme::ACCENT_HI);
    }
    let max_w = rect.width() - 76.0;
    // Long window titles stay on one line.
    let mut job = egui::text::LayoutJob::simple_singleline(
        name.to_string(),
        egui::FontId::proportional(14.5),
        theme::TEXT,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w);
    let galley = p.layout_job(job);
    p.galley(
        pos2(rect.left() + 42.0, rect.center().y - galley.size().y / 2.0),
        galley,
        theme::TEXT,
    );
    if resp.has_focus() {
        widgets::focus_ring(ui, rect, radius);
    }
    resp.on_hover_text(name)
}

fn stats_overlay(ui: &mut egui::Ui, info: &CallInfo) {
    let s = &info.stats;
    egui::Frame::new()
        .fill(theme::SURFACE_HI.gamma_multiply(0.97))
        .stroke(Stroke::new(1.0, theme::BORDER_HI))
        .corner_radius(CornerRadius::same(theme::RADIUS))
        .inner_margin(Margin::same(14))
        .shadow(ui.visuals().popup_shadow)
        .show(ui, |ui| {
            ui.set_width(250.0);
            ui.horizontal(|ui| {
                widgets::icon(ui, Icon::Stats, 16.0, theme::ACCENT_HI);
                ui.label(
                    RichText::new("Connection details")
                        .size(theme::SIZE_H2)
                        .strong()
                        .color(theme::TEXT),
                );
            });
            ui.add_space(4.0);
            let (path, path_color) = match s.path {
                PathKind::Direct => ("Direct (P2P)", theme::GREEN_TEXT),
                PathKind::Relay => ("Relay server", theme::AMBER),
                PathKind::Unknown => ("Detecting…", theme::TEXT_WEAK),
            };
            let sections = stats_sections(info);
            // Short windows: scroll instead of spilling past the video area.
            let max_h = (ui.available_height() - 28.0).max(80.0);
            egui::ScrollArea::vertical()
                .max_height(max_h)
                .auto_shrink([false, true])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .show(ui, |ui| {
                    for (i, (title, rows)) in sections.into_iter().enumerate() {
                        if let Some(title) = title {
                            ui.add_space(6.0);
                            ui.label(RichText::new(title).size(12.0).strong().color(theme::TEXT));
                        }
                        egui::Grid::new(("stats_grid", i))
                            .num_columns(2)
                            .min_col_width(96.0)
                            .spacing([10.0, 3.0])
                            .show(ui, |ui| {
                                if i == 0 {
                                    ui.label(
                                        RichText::new("Path").size(12.0).color(theme::TEXT_WEAK),
                                    );
                                    ui.label(
                                        RichText::new(path)
                                            .size(12.0)
                                            .monospace()
                                            .strong()
                                            .color(path_color),
                                    );
                                    ui.end_row();
                                }
                                for (k, v) in rows {
                                    ui.label(RichText::new(k).size(12.0).color(theme::TEXT_WEAK));
                                    ui.label(
                                        RichText::new(v).size(12.0).monospace().color(theme::TEXT),
                                    );
                                    ui.end_row();
                                }
                            });
                    }
                });
        });
}

type StatsRows = Vec<(&'static str, String)>;

/// The stats overlay's rows: the connection first, then one titled section per share
/// that is running. Both people can share at once, so each direction gets its own.
fn stats_sections(info: &CallInfo) -> Vec<(Option<&'static str>, StatsRows)> {
    let s = &info.stats;
    let ping = s
        .ping_ms
        .map(|p| format!("{p} ms"))
        .unwrap_or_else(|| "–".into());
    let mut sections = vec![(
        None,
        vec![
            ("RTT (QUIC / ping)", format!("{} ms / {ping}", s.rtt_ms)),
            ("Packet loss", format!("{:.1} %", s.loss_pct)),
            ("Up / down", format!("{} / {} kbps", s.sent_kbps, s.recv_kbps)),
            ("Jitter buffer", format!("{} ms", s.jitter_buffer_ms)),
            (
                "Audio lost / late",
                format!("{} / {}", s.packets_lost, s.packets_late),
            ),
        ],
    )];
    if info.sharing.is_some() {
        sections.push((
            Some("Your share"),
            vec![
                (
                    "Video out",
                    format!("{} kbps · {} fps", s.video_send_kbps, s.video_send_fps),
                ),
                (
                    "Target",
                    format!("{} kbps · {} fps", s.video_target_kbps, s.video_target_fps),
                ),
                (
                    "Encoder",
                    s.video_encoder.clone().unwrap_or_else(|| "–".into()),
                ),
                ("Frames dropped", s.frames_dropped.to_string()),
            ],
        ));
    }
    if let Some((w, h)) = info.remote_share {
        let size = if info.remote_share_fps > 0 {
            format!("{w}×{h} · {} fps", info.remote_share_fps)
        } else {
            format!("{w}×{h}")
        };
        sections.push((
            Some("Their share"),
            vec![
                (
                    "Video in",
                    format!("{} kbps · {} fps", s.video_recv_kbps, s.video_recv_fps),
                ),
                ("Sent as", size),
            ],
        ));
    }
    sections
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

/// Caption under the peer's avatar while no picture of theirs is on screen.
fn remote_placeholder_caption(remote_share: bool, sharing: bool) -> &'static str {
    match (remote_share, sharing) {
        (true, _) => "Their screen share is starting…",
        (false, true) => "You're sharing. Their screen appears here if they share too",
        (false, false) => "Their screen appears here when they share it",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        info.remote_share = Some((2560, 1440));
        info.remote_share_fps = 60;
        let sections = stats_sections(&info);
        assert_eq!(
            titles(&info),
            vec![None, Some("Your share"), Some("Their share")]
        );
        let theirs = &sections[2].1;
        assert!(theirs.contains(&("Sent as", "2560×1440 · 60 fps".to_string())));

        // Stopping ours keeps theirs.
        info.sharing = None;
        assert_eq!(titles(&info), vec![None, Some("Their share")]);
    }

    #[test]
    fn placeholder_caption_follows_both_shares() {
        assert_eq!(
            remote_placeholder_caption(false, false),
            "Their screen appears here when they share it"
        );
        assert!(remote_placeholder_caption(false, true).starts_with("You're sharing"));
        assert!(remote_placeholder_caption(true, true).contains("starting"));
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
