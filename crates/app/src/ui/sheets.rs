//! Sheets over the main screen (share picker, add people, rename contact) and the
//! notification toast.

use std::time::{Duration, Instant};

use call_proto::MAX_ROOM_SIZE;
use call_video::{CaptureSource, SourceKind};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Margin, Modifiers, Rect, Response,
    RichText, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use super::call_view::{source_matches_filter, visible_picker_selection};
use super::kit::{self, PAL, Palette, Tone};
use super::settings::{SHARE_AUDIO_HINT, bitrate_choices, codec_choice_label};
use super::widgets::{self, Icon};
use super::{App, ERROR_TTL, NOTICE_TTL};
use crate::call::logic::normalize_target;
use crate::call::{CallInfo, Command, NoticeKind, Phase, UiState};
use crate::config::{SHARE_FPS_CHOICES, ShareCodec, ShareResolution, share_bitrate_hint, share_bitrate_label};

/// The share picker shows a filter box from this many sources.
const PICKER_FILTER_MIN: usize = 6;

impl App {
    /// Pick what to share (or switch it) and the quality to share it at.
    pub(super) fn share_picker(&mut self, ctx: &egui::Context, info: &CallInfo) {
        let pal = &PAL;
        let switching = info.sharing.is_some();
        let screen = ctx.content_rect();
        let width = kit::sheet_width(ctx, 460.0);
        // The list gives up height first so the quality and buttons stay visible.
        let list_h = (screen.height() - 400.0).clamp(80.0, 300.0);
        let enter = ctx.input(|i| i.key_pressed(Key::Enter));
        // Sample focus before widgets run: a single-line field gives up focus on
        // Enter, so checking afterwards would mistake Enter-in-filter for "nothing focused".
        let nothing_focused_before = ctx.memory(|m| m.focused().is_none());
        let list = self.sources.value.clone();
        if self.picker_selected.is_none()
            && let Some(Ok(l)) = &list
        {
            self.picker_selected = l.first().cloned();
        }
        let mut chosen: Option<CaptureSource> = None;
        let mut close = false;
        let title = if switching { "Switch what you share" } else { "Share your screen" };
        let resp = kit::sheet(ctx, pal, "share_picker", width, |ui| {
            close |= kit::sheet_header(ui, pal, title, None);
            match &list {
                None => {
                    ui.horizontal(|ui| {
                        widgets::spinner(ui, 16.0, pal.accent_text);
                        ui.label(kit::weak(pal, "Finding screens and windows…"));
                    });
                }
                Some(Err(e)) => {
                    kit::status(ui, pal.stop_text, Icon::Warning, "Couldn't list your screens and windows. Try Refresh list.")
                        .on_hover_text(e.to_string());
                }
                Some(Ok(sources)) if sources.is_empty() => {
                    kit::hint(ui, pal, "Nothing to share was found. Open the window you want to share, then Refresh list.");
                }
                Some(Ok(sources)) => {
                    if sources.len() >= PICKER_FILTER_MIN || !self.source_filter.is_empty() {
                        ui.horizontal(|ui| {
                            widgets::icon(ui, Icon::Search, 16.0, pal.weak);
                            let has_query = !self.source_filter.is_empty();
                            let w = ui.available_width() - if has_query { 34.0 } else { 0.0 };
                            let f = kit::field(ui, pal, &mut self.source_filter, "Filter screens and windows", w, false, "Filter");
                            // First Esc clears the filter (egui has already dropped
                            // focus by now); the next one closes the sheet.
                            if (f.has_focus() || f.lost_focus())
                                && has_query
                                && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
                            {
                                self.source_filter.clear();
                            }
                            if has_query && kit::round(ui, pal, Icon::Close, Tone::Ghost, 28.0, "Clear filter (Esc)", 0.0).clicked() {
                                self.source_filter.clear();
                            }
                        });
                        ui.add_space(4.0);
                    }
                    let filter = self.source_filter.clone();
                    egui::ScrollArea::vertical().max_height(list_h).auto_shrink([false, true]).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let mut matched_any = false;
                        for (kind, heading) in [(SourceKind::Monitor, "Screens"), (SourceKind::Window, "Windows")] {
                            let items: Vec<&CaptureSource> = sources
                                .iter()
                                .filter(|s| s.kind == kind && source_matches_filter(&s.name, &filter))
                                .collect();
                            if items.is_empty() {
                                continue;
                            }
                            matched_any = true;
                            kit::section(ui, pal, heading);
                            for s in items {
                                let selected = self.picker_selected.as_ref() == Some(s);
                                let row = source_row(ui, pal, s, selected);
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
                            kit::hint(ui, pal, &format!("No screen or window matches \"{}\".", filter.trim()));
                        }
                    });
                }
            }
            ui.add_space(8.0);
            self.picker_quality(ui, pal, info);
            ui.add_space(4.0);
            kit::switch(ui, pal, &mut self.picker_draft.audio, "Share sound").on_hover_text(SHARE_AUDIO_HINT);
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if !self.sources.loading
                    && kit::button(ui, pal, Tone::Ghost, Some(Icon::Refresh), "Refresh list", vec2(0.0, 36.0)).clicked()
                {
                    self.picker_selected = info.sharing_source.clone();
                    self.sources.value = None;
                    self.refresh_sources(ctx);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let pick = match &self.sources.value {
                        Some(Ok(list)) => {
                            visible_picker_selection(self.picker_selected.as_ref(), list, &self.source_filter).cloned()
                        }
                        _ => None,
                    };
                    let label = if switching { "Switch" } else { "Share" };
                    let ok = ui
                        .add_enabled_ui(pick.is_some(), |ui| {
                            kit::button(ui, pal, Tone::Accent, Some(Icon::ShareScreen), label, vec2(108.0, 36.0))
                        })
                        .inner
                        .on_hover_text("Enter")
                        .on_disabled_hover_text("Pick a screen or window first");
                    // Enter on a focused control activates that control; with nothing
                    // focused before this frame it submits the visible selection.
                    if ok.clicked() || (enter && nothing_focused_before && pick.is_some()) {
                        chosen = pick;
                    }
                    if kit::button(ui, pal, Tone::Ghost, None, "Cancel", vec2(0.0, 36.0))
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

    /// Resolution and frame rate as chips; bitrate and codec as menus. Edits the
    /// draft, which only reaches the settings when Share/Switch is pressed.
    fn picker_quality(&mut self, ui: &mut Ui, pal: &Palette, info: &CallInfo) {
        kit::section(ui, pal, "Quality");
        let draft = &mut self.picker_draft;
        // Resolution and frame rate as two separate pills, side by side (they
        // wrap onto two lines only in a very narrow window).
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(14.0, 8.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(kit::weak(pal, "Resolution"));
                let labels: Vec<String> = ShareResolution::ALL.iter().map(|r| r.label().to_string()).collect();
                let on = ShareResolution::ALL.iter().position(|&r| r == draft.resolution);
                if let Some(i) = kit::segmented(ui, pal, "Resolution", &labels, on) {
                    draft.resolution = ShareResolution::ALL[i];
                }
            });
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(kit::weak(pal, "Frame rate"));
                let labels: Vec<String> = SHARE_FPS_CHOICES.iter().map(|f| format!("{f} fps")).collect();
                let on = SHARE_FPS_CHOICES.iter().position(|&f| f == draft.fps);
                if let Some(i) = kit::segmented(ui, pal, "Frame rate", &labels, on) {
                    draft.fps = SHARE_FPS_CHOICES[i];
                }
            });
        });
        ui.add_space(2.0);
        let encodable = call_video::encodable_codecs();
        let common = info.common_decoders();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
            ui.label(kit::weak(pal, "Bitrate")).on_hover_text(share_bitrate_hint());
            egui::ComboBox::from_id_salt("picker_bitrate")
                .width(96.0)
                .selected_text(share_bitrate_label(draft.max_bitrate_kbps))
                .show_ui(ui, |ui| bitrate_choices(ui, &mut draft.max_bitrate_kbps));
            ui.label(kit::weak(pal, "Codec"));
            egui::ComboBox::from_id_salt("picker_codec")
                .width(110.0)
                .selected_text(draft.codec.label())
                .show_ui(ui, |ui| {
                    for c in ShareCodec::ALL {
                        let label = codec_choice_label(c, &encodable, Some(&common));
                        ui.selectable_value(&mut draft.codec, c, label);
                    }
                });
        });
    }

    /// Invite someone into the call by code, ID or from the contacts.
    pub(super) fn invite_sheet(&mut self, ctx: &egui::Context, state: &UiState, info: &CallInfo) {
        let pal = &PAL;
        let screen = ctx.content_rect();
        let width = kit::sheet_width(ctx, 420.0);
        let mut close = false;
        let count = format!("{} / {MAX_ROOM_SIZE}", info.size());
        let contacts = self.shared.config().contacts.clone();
        let resp = kit::sheet(ctx, pal, "invite", width, |ui| {
            close |= kit::sheet_header(ui, pal, "Add people", Some(&count));
            if info.is_full() {
                ui.label(RichText::new("This call is full.").color(pal.warn));
            }
            ui.add_enabled_ui(!info.is_full(), |ui| {
                let mut submit = false;
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 92.0).max(120.0);
                    let te = kit::field(ui, pal, &mut self.invite_input, "Paste a code or ID", w, true, "Invite code");
                    if te.changed() {
                        self.invite_error = None;
                    }
                    submit |= te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    submit |= kit::button(ui, pal, Tone::Accent, None, "Invite", vec2(84.0, 36.0)).clicked();
                });
                if submit {
                    match normalize_target(&self.invite_input) {
                        Ok(t) if state.my_id.as_deref() == Some(t.as_str()) || state.ticket.as_deref() == Some(t.as_str()) => {
                            self.invite_error = Some("That's your own code.".into());
                        }
                        Ok(t) if info.peer(&t).is_some() => {
                            self.invite_error = Some("They're already in this call.".into());
                        }
                        Ok(t) => {
                            let label = self.label_for(&t);
                            self.invite_input.clear();
                            self.invite_error = None;
                            self.send(Command::InvitePeer { target: t, label });
                        }
                        Err(e) => self.invite_error = Some(e.into()),
                    }
                }
                if let Some(e) = &self.invite_error {
                    ui.label(RichText::new(e).size(12.5).color(pal.stop_text));
                }
                let available: Vec<_> = contacts.iter().filter(|c| info.peer(&c.id).is_none()).collect();
                if !available.is_empty() {
                    ui.add_space(6.0);
                    kit::section(ui, pal, "Contacts");
                    egui::ScrollArea::vertical().max_height((screen.height() - 300.0).clamp(80.0, 240.0)).show(ui, |ui| {
                        for c in available {
                            ui.push_id(&c.id, |ui| {
                                ui.horizontal(|ui| {
                                    let (r, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
                                    kit::paint_avatar(ui.painter(), r.center(), 30.0, &c.name, &c.id, 0.0, pal.go_text);
                                    ui.add(egui::Label::new(RichText::new(&c.name).color(pal.text)).truncate());
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if kit::button(ui, pal, Tone::Plain, Some(Icon::UserPlus), "Invite", vec2(0.0, 28.0))
                                            .on_hover_text(format!("Ring {} into this call", c.name))
                                            .clicked()
                                        {
                                            self.send(Command::InvitePeer { target: c.id.clone(), label: c.name.clone() });
                                        }
                                    });
                                });
                            });
                        }
                    });
                }
            });
            ui.add_space(8.0);
            kit::section(ui, pal, "Or send them your code");
            let copied = self.flash.active(ctx, "ticket");
            let (tone, icon, label) = if copied {
                (Tone::Go, Icon::Check, "Copied")
            } else {
                (Tone::Plain, Icon::Copy, "Copy my invite code")
            };
            let w = ui.available_width();
            if ui
                .add_enabled_ui(state.ticket.is_some(), |ui| kit::button(ui, pal, tone, Some(icon), label, vec2(w, 34.0)))
                .inner
                .clicked()
            {
                self.copy_code(ctx, state);
            }
        });
        if resp.should_close() || close {
            self.invite_open = false;
        }
    }

    /// Rename a saved contact. Enter saves, Esc cancels.
    pub(super) fn rename_sheet(&mut self, ctx: &egui::Context) {
        let pal = &PAL;
        let Some((id, mut name)) = self.rename_contact.clone() else {
            return;
        };
        let width = kit::sheet_width(ctx, 360.0);
        let mut close = false;
        let mut save = false;
        let resp = kit::sheet(ctx, pal, "rename_contact", width, |ui| {
            close |= kit::sheet_header(ui, pal, "Rename contact", None);
            let w = ui.available_width();
            let te = kit::field(ui, pal, &mut name, "Name", w, false, "Contact name");
            if std::mem::take(&mut self.rename_focus) {
                te.request_focus();
            }
            save |= te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            ui.label(kit::weak(pal, crate::call::logic::short_id(&id))).on_hover_text(&id);
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let ok = ui
                    .add_enabled_ui(!name.trim().is_empty(), |ui| {
                        kit::button(ui, pal, Tone::Accent, None, "Save", vec2(88.0, 34.0))
                    })
                    .inner;
                save |= ok.clicked();
                if kit::button(ui, pal, Tone::Ghost, None, "Cancel", vec2(0.0, 34.0)).clicked() {
                    close = true;
                }
            });
        });
        if resp.should_close() {
            close = true;
        }
        let trimmed = name.trim().to_string();
        if save && !close && !trimmed.is_empty() {
            self.shared.edit_config(|c| {
                c.upsert_contact(&trimmed, &id);
            });
            // Someone in the call shows the new name right away.
            self.shared.update_call(|c| {
                if let Some(p) = c.peer_mut(&id) {
                    p.name = trimmed.clone();
                }
            });
            close = true;
        }
        self.rename_contact = if close { None } else { Some((id, name)) };
    }

    /// The latest notice as a small card near the bottom. Hover or focus keeps it open.
    pub(super) fn toast(&mut self, ctx: &egui::Context, state: &UiState, lift: f32) {
        let pal = &PAL;
        let Some(n) = &state.notice else { return };
        let busy = state.phase.is_in_call() || matches!(state.phase, Phase::Outgoing { .. } | Phase::Incoming { .. });
        let sticky = n.kind == NoticeKind::Error && !busy;
        let ttl = match n.kind {
            NoticeKind::Info => NOTICE_TTL,
            NoticeKind::Error => ERROR_TTL,
        };
        // Each notice gets a deadline when first shown; hovering pushes it back.
        let deadline = match self.notice_deadline {
            Some((at, d)) if at == n.at => d,
            _ => Instant::now() + ttl,
        };
        if (!sticky && Instant::now() > deadline) || self.dismissed_notice == Some(n.at) {
            return;
        }
        // A failed or dropped call to someone we know how to reach: offer to retry.
        let redial = match (&self.last_peer, &state.phase) {
            (Some(p), Phase::Idle) if n.kind == NoticeKind::Error && n.at >= p.since && n.text.contains(&p.label) => {
                Some((p.target.clone(), p.label.clone()))
            }
            _ => None,
        };
        ctx.request_repaint_after(Duration::from_millis(500));
        let (color, icon) = match n.kind {
            NoticeKind::Info => (pal.accent_text, Icon::Info),
            NoticeKind::Error => (pal.stop_text, Icon::Warning),
        };
        let max_w = (ctx.content_rect().width() - 48.0).clamp(200.0, 460.0);
        let mut focus_inside = false;
        let area = egui::Area::new(egui::Id::unique("toast"))
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, lift))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(pal.raised)
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(CornerRadius::same(pal.radius.min(14)))
                    .inner_margin(Margin { left: 12, right: 6, top: 6, bottom: 6 })
                    .shadow(ui.visuals().popup_shadow)
                    .show(ui, |ui| {
                        ui.set_max_width(max_w);
                        ui.horizontal(|ui| {
                            widgets::icon(ui, icon, 16.0, color);
                            let reserve = 40.0 + if redial.is_some() { 96.0 } else { 0.0 };
                            let text_w = (max_w - reserve).max(100.0);
                            let message = |ui: &mut Ui| {
                                // A pre-laid-out galley is one widget of known size, so the
                                // row centers it next to the icon and the close button.
                                let g = ui.painter().layout(n.text.clone(), FontId::proportional(13.0), pal.text, text_w);
                                let label = ui.add(egui::Label::new(g));
                                label.widget_info(|| {
                                    egui::WidgetInfo::labeled(egui::Role::Label, true, format!("Notification: {}", n.text))
                                });
                            };
                            if n.detail.is_none() {
                                message(ui);
                            } else {
                                ui.vertical(|ui| {
                                    ui.set_max_width(text_w);
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    message(ui);
                                    if let Some(detail) = &n.detail {
                                        let open = self.details_open == Some(n.at);
                                        ui.horizontal(|ui| {
                                            let toggle = ui.link(
                                                RichText::new(if open { "Hide details" } else { "Show details" })
                                                    .size(12.0)
                                                    .color(pal.accent_text),
                                            );
                                            focus_inside |= toggle.has_focus();
                                            if toggle.clicked() {
                                                self.details_open = if open { None } else { Some(n.at) };
                                            }
                                            if open {
                                                let copied = self.flash.active(ui.ctx(), "notice-detail");
                                                let copy = ui.link(
                                                    RichText::new(if copied { "Copied" } else { "Copy" })
                                                        .size(12.0)
                                                        .color(pal.accent_text),
                                                );
                                                focus_inside |= copy.has_focus();
                                                if copy.clicked() {
                                                    ui.ctx().copy_text(detail.clone());
                                                    self.flash.set("notice-detail");
                                                }
                                            }
                                        });
                                        if open {
                                            egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                                                ui.add(
                                                    egui::Label::new(RichText::new(detail.as_str()).monospace().size(11.5).color(pal.weak))
                                                        .wrap()
                                                        .selectable(true),
                                                );
                                            });
                                        }
                                    }
                                });
                            }
                            if let Some((target, label)) = &redial {
                                let again = kit::button(ui, pal, Tone::Go, Some(Icon::Phone), "Again", vec2(0.0, 28.0))
                                    .on_hover_text(format!("Call {label} again"));
                                focus_inside |= again.has_focus();
                                if again.clicked() {
                                    self.dial(target.clone(), label.clone());
                                }
                            }
                            let tip = if sticky { "Dismiss (Esc)" } else { "Dismiss" };
                            let dismiss = kit::round(ui, pal, Icon::Close, Tone::Ghost, 26.0, tip, 0.0);
                            focus_inside |= dismiss.has_focus();
                            if dismiss.clicked() {
                                self.dismissed_notice = Some(n.at);
                            }
                        });
                    });
            });
        // Esc dismisses a sticky error when nothing else wants the key.
        if sticky
            && self.dismissed_notice != Some(n.at)
            && ctx.memory(|m| m.focused().is_none())
            && !self.settings_open
            && self.rename_contact.is_none()
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.dismissed_notice = Some(n.at);
        }
        let deadline = if area.response.contains_pointer() || focus_inside {
            deadline.max(Instant::now() + Duration::from_secs(3))
        } else {
            deadline
        };
        self.notice_deadline = Some((n.at, deadline));
    }
}

/// A selectable row in the share picker.
fn source_row(ui: &mut Ui, pal: &Palette, src: &CaptureSource, selected: bool) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 36.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, &src.name));
    let p = ui.painter();
    let r = CornerRadius::same(pal.radius.min(10));
    let fill = if selected {
        pal.accent.gamma_multiply(0.14)
    } else if resp.hovered() {
        pal.hover
    } else {
        Color32::TRANSPARENT
    };
    let stroke = if selected { Stroke::new(1.5, pal.accent) } else { Stroke::NONE };
    p.rect(rect, r, fill, stroke, StrokeKind::Inside);
    let icon = if src.kind == SourceKind::Monitor { Icon::Screen } else { Icon::Window };
    let tint = if selected { pal.accent_text } else { pal.weak };
    widgets::paint_icon(p, Rect::from_center_size(pos2(rect.left() + 20.0, rect.center().y), Vec2::splat(18.0)), icon, tint);
    let right = if selected { 30.0 } else { 10.0 };
    let max_text = (rect.width() - 38.0 - right).max(20.0);
    let mut job = egui::text::LayoutJob::simple_singleline(src.name.clone(), egui::FontId::proportional(13.5), pal.text);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_text);
    let g = p.layout_job(job);
    p.galley(pos2(rect.left() + 38.0, rect.center().y - g.size().y / 2.0), g, pal.text);
    if selected {
        let at = Rect::from_center_size(pos2(rect.right() - 18.0, rect.center().y), Vec2::splat(16.0));
        widgets::paint_icon(p, at, Icon::Check, pal.accent_text);
    }
    if resp.has_focus() {
        kit::focus_ring(ui, pal, rect, r);
    }
    resp.on_hover_text(&src.name)
}
