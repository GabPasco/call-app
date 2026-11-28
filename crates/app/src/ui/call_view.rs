//! Outgoing / incoming call screens, the in-call view, source picker and stats overlay.

use std::time::{Duration, Instant};

use call_net::PathKind;
use call_video::{CaptureSource, SourceKind};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Layout, Margin, Rect, RichText, Sense, Stroke,
    UiBuilder, Vec2,
};

use super::{App, theme, widgets};
use crate::call::logic::{format_duration, short_id};
use crate::call::{CallInfo, Command, Phase, UiState};

/// Largest size that fits `avail` while keeping `img`'s aspect ratio.
pub fn fit_size(img: Vec2, avail: Vec2) -> Vec2 {
    if img.x <= 0.0 || img.y <= 0.0 || avail.x <= 0.0 || avail.y <= 0.0 {
        return Vec2::ZERO;
    }
    let scale = (avail.x / img.x).min(avail.y / img.y);
    img * scale
}

fn connection_text(info: &CallInfo, reconnecting: bool) -> (Color32, String) {
    if reconnecting {
        return (theme::AMBER, "Reconnecting".into());
    }
    let ping = info
        .stats
        .ping_ms
        .or((info.stats.rtt_ms > 0).then_some(info.stats.rtt_ms));
    let ping = ping.map(|p| format!(" · {p} ms")).unwrap_or_default();
    match info.stats.path {
        PathKind::Direct => (theme::GREEN, format!("Direct{ping}")),
        PathKind::Relay => (theme::AMBER, format!("Relayed{ping}")),
        PathKind::Unknown => (theme::TEXT_WEAK, format!("Connecting{ping}")),
    }
}

impl App {
    pub(super) fn outgoing(
        &mut self,
        ui: &mut egui::Ui,
        label: &str,
        ringing: bool,
        since: Instant,
    ) {
        ui.ctx().request_repaint_after(Duration::from_millis(250));
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.22).max(16.0));
            widgets::avatar(ui, label, label, 96.0);
            ui.add_space(16.0);
            ui.label(
                RichText::new(format!("Calling {label}…"))
                    .size(22.0)
                    .strong()
                    .color(theme::TEXT),
            );
            let status = if ringing {
                "Ringing — waiting for them to answer"
            } else {
                "Connecting…"
            };
            let dots = ".".repeat(1 + (since.elapsed().as_millis() / 500 % 3) as usize);
            ui.label(RichText::new(format!("{status} {dots}")).color(theme::TEXT_WEAK));
            ui.add_space(28.0);
            if widgets::red_button(ui, "Cancel", 140.0).clicked() {
                self.send(Command::Cancel);
            }
        });
    }

    pub(super) fn incoming_modal(&mut self, ctx: &egui::Context, peer_name: &str, peer_id: &str) {
        egui::Modal::new(egui::Id::unique("incoming_call"))
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .corner_radius(CornerRadius::same(16))
                    .inner_margin(Margin::same(28)),
            )
            .show(ctx, |ui| {
                ui.set_width(320.0);
                ui.vertical_centered(|ui| {
                    widgets::avatar(ui, peer_name, peer_id, 80.0);
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(peer_name)
                            .size(21.0)
                            .strong()
                            .color(theme::TEXT),
                    );
                    ui.label(RichText::new("is calling you").color(theme::TEXT_WEAK));
                    ui.label(
                        RichText::new(short_id(peer_id))
                            .monospace()
                            .size(11.5)
                            .color(theme::TEXT_WEAK),
                    );
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        let total = 2.0 * 130.0 + ui.spacing().item_spacing.x;
                        ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
                        if widgets::red_button(ui, "Decline", 130.0).clicked() {
                            self.send(Command::Decline);
                        }
                        if widgets::green_button(ui, "Accept", 130.0).clicked() {
                            self.send(Command::Accept);
                        }
                    });
                });
            });
    }

    pub(super) fn in_call(&mut self, ui: &mut egui::Ui, state: &UiState) {
        let ctx = ui.ctx().clone();
        // Timer, level meter and stats move continuously.
        ctx.request_repaint_after(Duration::from_millis(50));
        let Some(info) = state.call.clone() else {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.spinner();
            });
            return;
        };
        let reconnecting = matches!(state.phase, Phase::Reconnecting { .. });
        self.update_remote_texture(&ctx, &info);

        egui::Panel::bottom("call_controls")
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .inner_margin(Margin::symmetric(16, 12)),
            )
            .show_separator_line(false)
            .show(ui, |ui| self.call_controls(ui, &info, reconnecting));

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(16, 8)),
            )
            .show(ui, |ui| {
                self.call_header(ui, &info, reconnecting);
                ui.add_space(4.0);
                self.call_banners(ui, state, &info);
                self.remote_view(ui, &info);
            });

        if self.picker_open {
            self.source_picker(&ctx);
        }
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
        ui.horizontal(|ui| {
            widgets::avatar(ui, &info.peer_name, &info.peer_id, 40.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(
                    RichText::new(&info.peer_name)
                        .size(18.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.label(
                    RichText::new(format_duration(info.started.elapsed())).color(theme::TEXT_WEAK),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (color, text) = connection_text(info, reconnecting);
                widgets::pill(ui, color, &text).on_hover_text(match info.stats.path {
                    PathKind::Direct => "Peer-to-peer connection",
                    PathKind::Relay => "Going through a relay server (still end-to-end encrypted)",
                    PathKind::Unknown => "Finding the best path",
                });
                if info.peer_muted {
                    widgets::pill(ui, theme::RED, &format!("{} is muted", info.peer_name));
                }
            });
        });
    }

    fn call_banners(&mut self, ui: &mut egui::Ui, state: &UiState, info: &CallInfo) {
        if let Phase::Reconnecting { deadline } = state.phase {
            let left = deadline.saturating_duration_since(Instant::now()).as_secs();
            widgets::banner(ui, theme::AMBER.linear_multiply(0.35), |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(format!("Connection lost. Reconnecting… ({left} s)"))
                            .color(Color32::WHITE),
                    );
                });
            });
            ui.add_space(6.0);
        }
        if let Some(src) = &info.sharing {
            widgets::banner(ui, theme::RED, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("●  You are sharing {src}"))
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let stop = egui::Button::new(
                            RichText::new("Stop sharing").strong().color(theme::RED),
                        )
                        .fill(Color32::WHITE)
                        .corner_radius(CornerRadius::same(6));
                        if ui.add(stop).clicked() {
                            self.send(Command::StopShare);
                        }
                    });
                });
            });
            ui.add_space(6.0);
        } else if info.share_starting {
            widgets::banner(ui, theme::SURFACE_HI, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Starting screen share…");
                });
            });
            ui.add_space(6.0);
        }
        if let Some(e) = &info.audio_error {
            widgets::banner(ui, theme::SURFACE_HI, |ui| {
                ui.label(RichText::new(format!("Audio unavailable: {e}")).color(theme::RED_HI));
                widgets::hint(
                    ui,
                    "Pick another microphone or speaker from the Audio menu below.",
                );
            });
            ui.add_space(6.0);
        }
    }

    fn remote_view(&mut self, ui: &mut egui::Ui, info: &CallInfo) {
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(theme::RADIUS), theme::SURFACE);

        if let (Some(tex), Some(_)) = (&self.remote_tex, info.remote_share) {
            let size = fit_size(tex.size_vec2(), rect.size() - Vec2::splat(8.0));
            let img_rect = Rect::from_center_size(rect.center(), size);
            let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            ui.painter().rect_filled(
                rect.shrink(1.0),
                CornerRadius::same(theme::RADIUS),
                Color32::BLACK,
            );
            ui.painter().image(tex.id(), img_rect, uv, Color32::WHITE);
            if resp.double_clicked() {
                let full = ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false));
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(!full));
            }
            resp.on_hover_text("Double-click for full screen");
        } else {
            let c = rect.center();
            let p = ui.painter();
            let d = (rect.height() * 0.28).clamp(48.0, 120.0);
            p.circle_filled(
                c - Vec2::new(0.0, 16.0),
                d / 2.0,
                widgets::avatar_color(&info.peer_id),
            );
            let initial = info
                .peer_name
                .chars()
                .next()
                .map(|ch| ch.to_uppercase().to_string())
                .unwrap_or_default();
            p.text(
                c - Vec2::new(0.0, 16.0),
                Align2::CENTER_CENTER,
                initial,
                egui::FontId::proportional(d * 0.45),
                Color32::WHITE,
            );
            let caption = if info.remote_share.is_some() {
                format!(
                    "{} is sharing their screen — waiting for video…",
                    info.peer_name
                )
            } else {
                format!(
                    "{}'s screen will appear here when they share it",
                    info.peer_name
                )
            };
            p.text(
                c + Vec2::new(0.0, d / 2.0 + 8.0),
                Align2::CENTER_TOP,
                caption,
                egui::FontId::proportional(13.0),
                theme::TEXT_WEAK,
            );
        }
        widgets::outline(ui, rect);

        if self.show_stats {
            let overlay = Rect::from_min_size(
                rect.right_top() + Vec2::new(-262.0, 10.0),
                Vec2::new(252.0, 0.0),
            );
            let mut child =
                ui.new_child(UiBuilder::new().max_rect(overlay.with_max_y(rect.bottom())));
            stats_overlay(&mut child, info);
        }
    }

    fn call_controls(&mut self, ui: &mut egui::Ui, info: &CallInfo, reconnecting: bool) {
        ui.horizontal(|ui| {
            {
                // Mute + level meter.
                let (label, fill) = if info.muted {
                    ("🔇  Unmute", theme::RED.linear_multiply(0.85))
                } else {
                    ("🎤  Mute", theme::SURFACE_HI)
                };
                let btn = egui::Button::new(RichText::new(label).color(Color32::WHITE))
                    .fill(fill)
                    .min_size(Vec2::new(110.0, 36.0));
                if ui.add(btn).on_hover_text("Ctrl+M").clicked() {
                    self.send(Command::SetMuted(!info.muted));
                }
                ui.vertical(|ui| {
                    ui.add_space(8.0);
                    ui.spacing_mut().item_spacing.y = 4.0;
                    widgets::level_meter(ui, info.input_level, 90.0, info.muted);
                    widgets::level_meter(ui, info.output_level, 90.0, false);
                })
                .response
                .on_hover_text("Top: your microphone. Bottom: what you hear.");
                ui.menu_button("Audio ▾", |ui| {
                    ui.set_min_width(420.0);
                    self.audio_settings(ui);
                });
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if widgets::red_button(ui, "Hang up", 110.0).clicked() {
                    self.send(Command::HangUp);
                }
                if !self.shared.config().is_contact(&info.peer_id)
                    && widgets::button(ui, "Save contact")
                        .on_hover_text("Call them later without a code")
                        .clicked()
                {
                    let (name, id) = (info.peer_name.clone(), info.peer_id.clone());
                    self.shared.edit_config(|c| {
                        c.upsert_contact(&name, &id);
                    });
                    self.shared.notify(
                        crate::call::NoticeKind::Info,
                        format!("Saved {name} to your contacts"),
                    );
                }
                ui.toggle_value(&mut self.show_stats, "Stats");
                let can_share = !reconnecting && !info.share_starting;
                if info.sharing.is_some() {
                    if widgets::button(ui, "Stop sharing").clicked() {
                        self.send(Command::StopShare);
                    }
                } else if ui
                    .add_enabled(
                        can_share,
                        egui::Button::new("🖥  Share screen").min_size(Vec2::new(0.0, 34.0)),
                    )
                    .clicked()
                {
                    self.picker_open = true;
                    self.sources.value = None;
                    let ctx = ui.ctx().clone();
                    self.refresh_sources(&ctx);
                }
            });
        });
    }

    fn source_picker(&mut self, ctx: &egui::Context) {
        let mut chosen: Option<CaptureSource> = None;
        let mut close = false;
        let resp = egui::Modal::new(egui::Id::unique("source_picker")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.label(RichText::new("Share your screen").size(18.0).strong());
            widgets::hint(
                ui,
                "Pick what your friend will see. You can stop at any time.",
            );
            ui.add_space(6.0);
            match &self.sources.value {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Looking for screens and windows…");
                    });
                }
                Some(Err(e)) => {
                    ui.label(
                        RichText::new(format!("Couldn't list screens: {e}")).color(theme::RED_HI),
                    );
                }
                Some(Ok(list)) if list.is_empty() => {
                    ui.label("Nothing to share was found.");
                }
                Some(Ok(list)) => {
                    egui::ScrollArea::vertical()
                        .max_height(360.0)
                        .show(ui, |ui| {
                            for (kind, title) in [
                                (SourceKind::Monitor, "Screens"),
                                (SourceKind::Window, "Windows"),
                            ] {
                                let items: Vec<&CaptureSource> =
                                    list.iter().filter(|s| s.kind == kind).collect();
                                if items.is_empty() {
                                    continue;
                                }
                                ui.add_space(4.0);
                                ui.label(RichText::new(title).size(12.5).color(theme::TEXT_WEAK));
                                for s in items {
                                    let icon = if kind == SourceKind::Monitor {
                                        "🖥"
                                    } else {
                                        "🗔"
                                    };
                                    let btn = egui::Button::new(format!("{icon}  {}", s.name))
                                        .truncate()
                                        .min_size(Vec2::new(ui.available_width(), 34.0));
                                    if ui.add(btn).clicked() {
                                        chosen = Some(s.clone());
                                    }
                                }
                            }
                        });
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if widgets::button(ui, "Cancel").clicked() {
                    close = true;
                }
                if !self.sources.loading && widgets::button(ui, "Refresh").clicked() {
                    self.sources.value = None;
                    let ctx = ui.ctx().clone();
                    self.refresh_sources(&ctx);
                }
            });
        });
        if resp.should_close() {
            close = true;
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

fn stats_overlay(ui: &mut egui::Ui, info: &CallInfo) {
    let s = &info.stats;
    egui::Frame::new()
        .fill(Color32::from_black_alpha(200))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(232.0);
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
            egui::Grid::new("stats_grid")
                .num_columns(2)
                .spacing([10.0, 2.0])
                .show(ui, |ui| {
                    for (k, v) in rows {
                        ui.label(RichText::new(k).size(11.5).color(theme::TEXT_WEAK));
                        ui.label(
                            RichText::new(v)
                                .size(11.5)
                                .monospace()
                                .color(Color32::WHITE),
                        );
                        ui.end_row();
                    }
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
}
