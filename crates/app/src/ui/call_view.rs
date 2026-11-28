//! Outgoing / incoming call screens, the in-call view, source picker and stats overlay.

use std::time::{Duration, Instant};

use call_net::PathKind;
use call_video::{CaptureSource, SourceKind};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Key, Layout, Margin, Modifiers, PopupCloseBehavior,
    Rect, RectAlign, RichText, Role, Sense, Stroke, StrokeKind, UiBuilder, Vec2, WidgetInfo, pos2,
};

use super::widgets::{Icon, Kind, ROUND_SLOT, RoundBtn};
use super::{App, keys, shortcut_text, theme, widgets};
use crate::call::logic::{format_duration, short_id};
use crate::call::{CallInfo, Command, NoticeKind, Phase, UiState};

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
    let path = match s.path {
        PathKind::Direct => "Direct peer-to-peer connection.",
        PathKind::Relay => "Going through a relay server. Still end-to-end encrypted, but slower.",
        PathKind::Unknown => "Finding the best path…",
    };
    widgets::pill(ui, color, &format!("{word}{ping_text}"))
        .on_hover_text(format!("{path}\nPacket loss: {:.1} %", s.loss_pct));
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
        self.update_remote_texture(&ctx, &info);
        let fullscreen = fullscreen && self.remote_tex.is_some();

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

        if self.picker_open {
            self.source_picker(&ctx);
        }
    }

    /// Full screen hides the header and banners, so the states that need
    /// attention (reconnecting, sharing, audio trouble, mute) float at the top.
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
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(sharing_text(
                                            "Sharing",
                                            src,
                                            info.sharing_audio,
                                        ))
                                        .color(theme::TEXT),
                                    )
                                    .truncate(),
                                );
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
                                .on_hover_text(format!("{e}\nPick another device under Audio."));
                            }
                            if info.muted {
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
            self.remote_tex = None;
            return;
        }
        let Some(frame) = self.shared.frame.take() else {
            return;
        };
        let (w, h) = (frame.width as usize, frame.height as usize);
        let max_side = ctx.input(|i| i.max_texture_side);
        if w == 0 || h == 0 || w > max_side || h > max_side || frame.rgba.len() != w * h * 4 {
            tracing::warn!(
                "dropping malformed frame {w}x{h} ({} bytes)",
                frame.rgba.len()
            );
            return;
        }
        let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &frame.rgba);
        match &mut self.remote_tex {
            Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
            None => {
                self.remote_tex =
                    Some(ctx.load_texture("remote-screen", img, egui::TextureOptions::LINEAR))
            }
        }
    }

    fn call_header(&mut self, ui: &mut egui::Ui, info: &CallInfo, reconnecting: bool) {
        let narrow = ui.available_width() < 720.0;
        let status = |ui: &mut egui::Ui| {
            connection_pill(ui, info, reconnecting);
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
                ui.horizontal(|ui| {
                    widgets::icon(ui, Icon::ShareScreen, 18.0, Color32::WHITE);
                    ui.add(
                        egui::Label::new(
                            RichText::new(sharing_text("You're sharing", src, info.sharing_audio))
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .truncate(),
                    );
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
                        widgets::hint(ui, "Try again, or pick another device under Audio below.");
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
    }

    fn remote_view(&mut self, ui: &mut egui::Ui, info: &CallInfo, fullscreen: bool) {
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        let radius = if fullscreen {
            CornerRadius::ZERO
        } else {
            CornerRadius::same(theme::RADIUS)
        };
        ui.painter().rect_filled(rect, radius, theme::SURFACE);

        if let (Some(tex), Some(_)) = (&self.remote_tex, info.remote_share) {
            let size = fit_size(
                tex.size_vec2(),
                rect.size() - Vec2::splat(if fullscreen { 0.0 } else { 8.0 }),
            );
            let img_rect = Rect::from_center_size(rect.center(), size);
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            ui.painter().rect_filled(
                rect.shrink(if fullscreen { 0.0 } else { 1.0 }),
                radius,
                Color32::BLACK,
            );
            ui.painter().image(tex.id(), img_rect, uv, Color32::WHITE);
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

            // Hover toolbar: full screen toggle.
            if ui.rect_contains_pointer(rect) {
                let size = Vec2::splat(theme::CONTROL_H);
                let at =
                    Rect::from_min_size(rect.right_top() + Vec2::new(-size.x - 12.0, 12.0), size);
                let mut child = ui.new_child(UiBuilder::new().max_rect(at));
                let (icon, label) = if fullscreen {
                    (Icon::ExitFullscreen, "Exit full screen (Esc)")
                } else {
                    (Icon::Fullscreen, "Full screen (F11 or double-click)")
                };
                if widgets::icon_btn(&mut child, Kind::Secondary, icon, label).clicked() {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                }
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
            let caption = if info.remote_share.is_some() {
                "Their screen share is starting…".to_string()
            } else {
                "Their screen appears here when they share it".to_string()
            };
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
        let gap = 8.0;
        let hang_gap = 20.0;
        let has_video = self.remote_tex.is_some();
        let n = if has_video { 5.0 } else { 4.0 };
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

            let sharing = info.sharing.is_some();
            let can_share = sharing || (!reconnecting && !info.share_starting);
            let share = ui
                .add_enabled_ui(can_share, |ui| {
                    RoundBtn::new(
                        Icon::ShareScreen,
                        if sharing {
                            "Stop sharing"
                        } else {
                            "Share screen"
                        },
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
                    self.open_source_picker(&ctx);
                }
            }

            let stats = RoundBtn::new(Icon::Stats, "Stats")
                .on(self.show_stats)
                .show(ui)
                .on_hover_text(tip("Connection details", &keys::STATS));
            if stats.clicked() {
                self.show_stats = !self.show_stats;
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

            let audio = RoundBtn::new(Icon::Sliders, "Audio")
                .show(ui)
                .on_hover_text("Microphone, speaker and volume");
            egui::Popup::menu(&audio)
                .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
                .align(RectAlign::TOP)
                .gap(8.0)
                .show(|ui| {
                    ui.set_min_width(440.0);
                    ui.label(RichText::new("Audio").size(theme::SIZE_H2).strong());
                    ui.add_space(4.0);
                    self.audio_settings(ui);
                });

            ui.add_space(hang_gap - gap);
            let hang = RoundBtn::new(Icon::HangUp, "Hang up")
                .kind(Kind::Danger)
                .width(72.0)
                .show(ui)
                .on_hover_text(tip("End the call", &keys::HANG_UP));
            if hang.clicked() {
                self.send(Command::HangUp);
            }
        });
    }

    fn source_picker(&mut self, ctx: &egui::Context) {
        let mut chosen: Option<CaptureSource> = None;
        let mut close = false;
        let enter = ctx.input(|i| i.key_pressed(Key::Enter));
        let resp = egui::Modal::new(egui::Id::unique("source_picker")).show(ctx, |ui| {
            // Fit small windows: the list gives up height first so the
            // Share/Cancel row always stays visible.
            let screen = ctx.content_rect();
            ui.set_width((screen.width() - 96.0).clamp(280.0, 480.0));
            let list_h = (screen.height() - 300.0).clamp(120.0, 380.0);
            ui.label(RichText::new("Share your screen").size(20.0).strong().color(theme::TEXT));
            widgets::hint(ui, "Pick what your friend will see, then press Share. You can stop at any time.");
            ui.add_space(8.0);
            match &self.sources.value {
                None => {
                    ui.horizontal(|ui| {
                        widgets::spinner(ui, 16.0, theme::ACCENT_HI);
                        ui.label(RichText::new("Looking for screens and windows…").color(theme::TEXT_WEAK));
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
                    widgets::hint(ui, "Nothing to share was found. Open the window you want to share, then Refresh.");
                }
                Some(Ok(list)) => {
                    egui::ScrollArea::vertical().max_height(list_h).show(ui, |ui| {
                        for (kind, title) in [(SourceKind::Monitor, "Screens"), (SourceKind::Window, "Windows")] {
                            let items: Vec<&CaptureSource> = list.iter().filter(|s| s.kind == kind).collect();
                            if items.is_empty() {
                                continue;
                            }
                            ui.add_space(4.0);
                            ui.label(RichText::new(title.to_uppercase()).size(11.5).strong().color(theme::TEXT_WEAK));
                            let icon = if kind == SourceKind::Monitor { Icon::Screen } else { Icon::Window };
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
                    });
                }
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if !self.sources.loading && widgets::btn(ui, Kind::Ghost, None, "Refresh list").clicked() {
                    self.picker_selected = None;
                    self.sources.value = None;
                    let ctx = ui.ctx().clone();
                    self.refresh_sources(&ctx);
                }
                let mut audio = self.shared.config().share_audio;
                if super::home::share_audio_checkbox(ui, &mut audio).changed() {
                    self.shared.edit_config(|c| c.share_audio = audio);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let pick = self.picker_selected.clone();
                    let share = ui
                        .add_enabled_ui(pick.is_some(), |ui| {
                            widgets::btn(ui, Kind::Primary, Some(Icon::ShareScreen), "Share")
                        })
                        .inner
                        .on_hover_text("Enter")
                        .on_disabled_hover_text("Pick a screen or window first");
                    // Enter on a focused button activates that button; with nothing
                    // focused it means "Share".
                    let nothing_focused = ui.ctx().memory(|m| m.focused().is_none());
                    if share.clicked() || (enter && nothing_focused && pick.is_some()) {
                        chosen = pick;
                    }
                    if widgets::btn(ui, Kind::Secondary, None, "Cancel").on_hover_text("Esc").clicked() {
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
            self.send(Command::StartShare(src));
            close = true;
        }
        if close {
            self.picker_open = false;
        }
    }
}

/// "Sharing Firefox", or "Sharing Firefox with sound".
fn sharing_text(prefix: &str, src: &str, audio: bool) -> String {
    if audio {
        format!("{prefix} {src} with sound")
    } else {
        format!("{prefix} {src}")
    }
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
            let path = match s.path {
                PathKind::Direct => "direct",
                PathKind::Relay => "relayed",
                PathKind::Unknown => "unknown",
            };
            let ping = s
                .ping_ms
                .map(|p| format!("{p} ms"))
                .unwrap_or_else(|| "–".into());
            let rows: Vec<(&str, String)> = vec![
                ("Path", path.into()),
                ("RTT (QUIC / ping)", format!("{} ms / {ping}", s.rtt_ms)),
                ("Packet loss", format!("{:.1} %", s.loss_pct)),
                (
                    "Up / down",
                    format!("{} / {} kbps", s.sent_kbps, s.recv_kbps),
                ),
                ("Jitter buffer", format!("{} ms", s.jitter_buffer_ms)),
                (
                    "Audio lost / late",
                    format!("{} / {}", s.packets_lost, s.packets_late),
                ),
                (
                    "Video out",
                    format!("{} kbps · {} fps", s.video_send_kbps, s.video_send_fps),
                ),
                (
                    "Video target",
                    format!("{} kbps · {} fps", s.video_target_kbps, s.video_target_fps),
                ),
                (
                    "Video in",
                    format!("{} kbps · {} fps", s.video_recv_kbps, s.video_recv_fps),
                ),
                ("Frames dropped", s.frames_dropped.to_string()),
            ];
            // Short windows: scroll instead of spilling past the video area.
            let max_h = (ui.available_height() - 28.0).max(80.0);
            egui::ScrollArea::vertical()
                .max_height(max_h)
                .auto_shrink([false, true])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .show(ui, |ui| {
                    egui::Grid::new("stats_grid")
                        .num_columns(2)
                        .spacing([10.0, 3.0])
                        .show(ui, |ui| {
                            for (k, v) in rows {
                                ui.label(RichText::new(k).size(12.0).color(theme::TEXT_WEAK));
                                ui.label(
                                    RichText::new(v).size(12.0).monospace().color(theme::TEXT),
                                );
                                ui.end_row();
                            }
                        });
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
