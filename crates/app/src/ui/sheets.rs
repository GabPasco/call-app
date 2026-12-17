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
use super::home::NAME_MAX;
use super::kit::{self, Palette, Tone};
use super::settings::{SHARE_AUDIO_HINT, bitrate_choices, codec_choice_label};
use super::widgets::{self, Icon};
use super::{ActiveSheet, App, ERROR_TTL, NOTICE_TTL};
use crate::call::logic::normalize_target;
use crate::call::{CallInfo, Command, NoticeKind, Phase, UiState};
use crate::config::{SHARE_FPS_CHOICES, ShareCodec, ShareResolution, share_bitrate_hint, share_bitrate_label};

/// The share picker shows a filter box from this many sources.
const PICKER_FILTER_MIN: usize = 6;

impl App {
    /// Pick what to share (or switch it) and the quality to share it at.
    pub(super) fn share_picker(&mut self, ctx: &egui::Context, info: &CallInfo) {
        let pal = kit::palette(ctx);
        let switching = info.sharing.is_some();
        let list_h = (kit::sheet_bounds(ctx).height() - 418.0).clamp(80.0, 260.0);
        let enter = ctx.input(|i| i.key_pressed(Key::Enter));
        // Sample focus before widgets run: a single-line field gives up focus on
        // Enter, so checking afterwards would mistake Enter-in-filter for "nothing focused".
        let focused_before = ctx.memory(|m| m.focused());
        let nothing_focused_before = focused_before.is_none();
        let list = self.sources.value.clone();
        if self.picker_selected.is_none()
            && let Some(Ok(l)) = &list
        {
            self.picker_selected = l.first().cloned();
        }
        let mut chosen: Option<CaptureSource> = None;
        let mut close = false;
        let mut filter_submitted = false;
        let title = if switching { "Switch what you share" } else { "Share your screen" };
        let resp = kit::Sheet::new("share_picker", title)
            .max_width(460.0)
            .with_footer()
            .show_sections(ctx, pal, |s| {
                let width = s.width();
                s.body(|ui| {
                    match &list {
                        None => {
                            kit::loading_row(ui, pal, "Finding screens and windows…");
                        }
                        Some(Err(e)) => {
                            kit::status(ui, pal.stop_text, Icon::Warning, "Couldn't list your screens and windows. Try Refresh.")
                                .on_hover_text(e.to_string());
                        }
                        Some(Ok(sources)) if sources.is_empty() => {
                            kit::hint(ui, pal, "Nothing to share was found. Open the window you want to share, then Refresh.");
                        }
                        Some(Ok(sources)) => {
                            let mut filter_id = None;
                            let mut filter_changed = false;
                            if sources.len() >= PICKER_FILTER_MIN || !self.source_filter.is_empty() {
                                let sf = kit::search_field(
                                    ui,
                                    pal,
                                    &mut self.source_filter,
                                    "Filter screens and windows",
                                    ui.available_width(),
                                    "Filter",
                                    false,
                                );
                                filter_id = Some(sf.response.id);
                                filter_changed = sf.changed();
                                filter_submitted = sf.submitted;
                                if sf.response.has_focus() {
                                    ui.memory_mut(|m| {
                                        m.set_focus_lock_filter(
                                            sf.response.id,
                                            egui::EventFilter {
                                                horizontal_arrows: true,
                                                vertical_arrows: true,
                                                ..Default::default()
                                            },
                                        );
                                    });
                                }
                                ui.add_space(4.0);
                            }
                            let filter = self.source_filter.clone();
                            let row_ids_key = ui.scope_id().with("picker_row_ids");
                            let prev_row_ids = ui.data(|d| d.get_temp::<Vec<egui::Id>>(row_ids_key).unwrap_or_default());
                            // Up / Down arrow keys step through visible sources ONLY when no
                            // ComboBox popup is open and focus is on the list, filter, or nothing.
                            let visible: Vec<&CaptureSource> = sources
                                .iter()
                                .filter(|s| source_matches_filter(&s.name, &filter))
                                .collect();
                            // When typing in the filter hides the previous selection, auto-select
                            // the first visible match so "type to filter -> Enter" works in one step.
                            if filter_changed
                                && visible_picker_selection(self.picker_selected.as_ref(), sources, &filter).is_none()
                                && let Some(first) = visible.first()
                            {
                                self.picker_selected = Some((*first).clone());
                            }
                            let mut arrow_moved = false;
                            if !visible.is_empty()
                                && picker_allows_list_arrows(
                                    egui::Popup::is_any_open(ctx),
                                    focused_before,
                                    filter_id,
                                    &prev_row_ids,
                                )
                            {
                                let step = ui.input_mut(|i| {
                                    if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                                        Some(1isize)
                                    } else if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                                        Some(-1isize)
                                    } else {
                                        None
                                    }
                                });
                                if let Some(d) = step {
                                    self.picker_selected = step_picker_selection(
                                        self.picker_selected.as_ref(),
                                        &visible,
                                        d,
                                    );
                                    arrow_moved = true;
                                }
                            }
                            let mut cur_row_ids = Vec::with_capacity(visible.len());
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
                                        cur_row_ids.push(row.id);
                                        if row.has_focus() {
                                            ui.memory_mut(|m| {
                                                m.set_focus_lock_filter(
                                                    row.id,
                                                    egui::EventFilter {
                                                        vertical_arrows: true,
                                                        ..Default::default()
                                                    },
                                                );
                                            });
                                        }
                                        if row.clicked() || (row.gained_focus() && !arrow_moved) {
                                            self.picker_selected = Some(s.clone());
                                        }
                                        if row.gained_focus() || (arrow_moved && selected) {
                                            row.scroll_to_me(None);
                                        }
                                        if arrow_moved && selected {
                                            row.request_focus();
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
                            ui.data_mut(|d| d.insert_temp(row_ids_key, cur_row_ids));
                        }
                    }
                    kit::divider(ui, pal);
                    self.picker_quality(ui, pal, info);
                    ui.add_space(4.0);
                    kit::switch(ui, pal, &mut self.picker_draft.audio, "Share sound").on_hover_text(SHARE_AUDIO_HINT);
                });
                s.footer(|ui| {
                    ui.horizontal(|ui| {
                        if !self.sources.loading {
                            let refresh_clicked = if share_picker_compact(width) {
                                kit::round(ui, pal, Icon::Refresh, Tone::Ghost, 36.0, "Refresh list", 0.0).clicked()
                            } else {
                                kit::button(ui, pal, Tone::Ghost, Some(Icon::Refresh), "Refresh list", vec2(0.0, 36.0)).clicked()
                            };
                            if refresh_clicked {
                                self.picker_selected = info.sharing_source.clone();
                                self.sources.value = None;
                                self.refresh_sources(ctx);
                            }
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
                            // Enter submits the visible selection when nothing else was focused
                            // or right after pressing Enter in the filter box.
                            if ok.clicked() || ((filter_submitted || (enter && nothing_focused_before)) && pick.is_some()) {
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
        if close && self.active_sheet.is_share_picker() {
            self.active_sheet = ActiveSheet::None;
        }
    }

    /// Resolution and frame rate, each a full-width row (side by side they are
    /// wider than the sheet, even at its widest); bitrate and codec as menus. Edits the
    /// draft, which only reaches the settings when Share/Switch is pressed.
    fn picker_quality(&mut self, ui: &mut Ui, pal: &Palette, info: &CallInfo) {
        kit::section(ui, pal, "Quality");
        let draft = &mut self.picker_draft;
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
        ui.add_space(2.0);
        let encodable = call_video::encodable_codecs();
        let common = info.common_decoders();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            ui.label(kit::weak(pal, "Bitrate")).on_hover_text(share_bitrate_hint());
            let bitrate_shown = share_bitrate_label(draft.max_bitrate_kbps);
            kit::combo(ui, "picker_bitrate", "Max bitrate", &bitrate_shown, Some(86.0), |ui| {
                bitrate_choices(ui, &mut draft.max_bitrate_kbps);
            });
            ui.label(kit::weak(pal, "Codec"));
            let codec_shown = draft.codec.label();
            kit::combo(ui, "picker_codec", "Video codec", codec_shown, Some(94.0), |ui| {
                for c in ShareCodec::ALL {
                    let label = codec_choice_label(c, &encodable, Some(&common));
                    ui.selectable_value(&mut draft.codec, c, label);
                }
            });
        });
    }

    /// Invite someone into the call by code, ID or from the contacts.
    pub(super) fn invite_sheet(&mut self, ctx: &egui::Context, state: &UiState, info: &CallInfo) {
        let pal = kit::palette(ctx);
        let count = format!("{} / {MAX_ROOM_SIZE}", info.size());
        let contacts = self.shared.config().contacts.clone();
        let resp = kit::Sheet::new("invite", "Add people")
            .subtitle(&count)
            .max_width(420.0)
            .with_footer()
            .show_sections(ctx, pal, |s| {
                s.body(|ui| {
                    if info.is_full() {
                        ui.label(RichText::new("This call is full.").color(pal.warn));
                    }
                    ui.add_enabled_ui(!info.is_full(), |ui| {
                        let mut submit = false;
                        ui.horizontal(|ui| {
                            let w = (ui.available_width() - 92.0).max(110.0);
                            let cf = kit::clearable_field(
                                ui,
                                pal,
                                &mut self.invite_input,
                                "Paste a code or ID",
                                w,
                                true,
                                "Invite code",
                                false,
                            );
                            if std::mem::take(&mut self.invite_focus) {
                                cf.response.request_focus();
                            }
                            if cf.changed() {
                                self.invite_error = None;
                            }
                            submit |= cf.submitted;
                            let can_invite = !self.invite_input.trim().is_empty();
                            let ok = ui
                                .add_enabled_ui(can_invite, |ui| {
                                    kit::button(ui, pal, Tone::Accent, None, "Invite", vec2(84.0, 36.0))
                                })
                                .inner;
                            submit |= ok.clicked();
                        });
                        if submit {
                            match check_invite_target(&self.invite_input, state, info) {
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
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 4.0;
                                for c in available {
                                    ui.push_id(&c.id, |ui| {
                                        let row_id = ui.scope_id().with("row");
                                        // Reserve a background slot painted after measuring the row rect (zero 1-frame lag).
                                        let bg_idx = ui.painter().add(egui::Shape::Noop);
                                        let frame = egui::Frame::new()
                                            .inner_margin(Margin::symmetric(6, 4))
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    let (r, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
                                                    kit::paint_avatar(ui.painter(), r.center(), 30.0, &c.name, &c.id, 0.0, pal.go_text);
                                                    // Place Invite button first (right-to-left) so long names truncate
                                                    // instead of pushing the button past the right edge of the sheet.
                                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                        if kit::button(ui, pal, Tone::Plain, Some(Icon::UserPlus), "Invite", vec2(0.0, 28.0))
                                                            .on_hover_text(format!("Ring {} into this call", c.name))
                                                            .clicked()
                                                        {
                                                            self.send(Command::InvitePeer { target: c.id.clone(), label: c.name.clone() });
                                                        }
                                                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                                            ui.add(egui::Label::new(RichText::new(&c.name).color(pal.text)).truncate());
                                                        });
                                                    });
                                                });
                                            });
                                        let hovered = ui.is_enabled() && ui.rect_contains_pointer(frame.response.rect);
                                        let hov = kit::hover_t(ui, row_id, hovered);
                                        if hov > 0.01 {
                                            ui.painter().set(
                                                bg_idx,
                                                egui::Shape::rect_filled(
                                                    frame.response.rect,
                                                    CornerRadius::same(10),
                                                    pal.raised.gamma_multiply(0.65 * hov),
                                                ),
                                            );
                                        }
                                    });
                                }
                            });
                        }
                    });
                });
                s.footer(|ui| {
                    kit::section(ui, pal, "Or send them your code");
                    let copied = self.flash.active(ctx, "ticket");
                    let w = ui.available_width();
                    if ui
                        .add_enabled_ui(state.ticket.is_some(), |ui| {
                            kit::copy_button(ui, pal, copied, "Copy my invite code", vec2(w, 34.0))
                        })
                        .inner
                        .clicked()
                    {
                        self.copy_code(ctx, state);
                    }
                });
            });
        if resp.should_close() && matches!(self.active_sheet, ActiveSheet::Invite) {
            self.active_sheet = ActiveSheet::None;
        }
    }

    /// Rename a saved contact. Enter saves, Esc cancels.
    pub(super) fn rename_sheet(&mut self, ctx: &egui::Context) {
        let pal = kit::palette(ctx);
        let (id, mut name) = match &self.active_sheet {
            ActiveSheet::Rename { id, draft } => (id.clone(), draft.clone()),
            _ => return,
        };
        let mut close = false;
        let mut save = false;
        let resp = kit::Sheet::new("rename_contact", "Rename contact")
            .max_width(360.0)
            .with_footer()
            .show_sections(ctx, pal, |s| {
                s.body(|ui| {
                    ui.horizontal(|ui| {
                        let (av, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
                        let preview = if name.trim().is_empty() { "?" } else { name.as_str() };
                        kit::paint_avatar(ui.painter(), av.center(), 34.0, preview, &id, 0.0, pal.go_text);
                        let w = ui.available_width();
                        let te = kit::field_limited(ui, pal, &mut name, "Name", w, false, "Contact name", Some(NAME_MAX));
                        if std::mem::take(&mut self.rename_focus) {
                            te.request_focus();
                        }
                        if te.lost_focus() && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                            close = true;
                        }
                        save |= te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    });
                    ui.add_space(2.0);
                    ui.label(kit::weak(pal, format!("ID: {}", crate::call::logic::short_id(&id)))).on_hover_text(&id);
                });
                s.footer(|ui| {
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
        if close {
            if matches!(self.active_sheet, ActiveSheet::Rename { .. }) {
                self.active_sheet = ActiveSheet::None;
            }
        } else if let ActiveSheet::Rename { draft, .. } = &mut self.active_sheet {
            *draft = name;
        }
    }

    /// The latest notice as a small card near the bottom. Hover or focus keeps it open.
    pub(super) fn toast(&mut self, ctx: &egui::Context, state: &UiState, lift: f32, can_esc_before: bool) {
        let pal = kit::palette(ctx);
        let Some(n) = &state.notice else { return };
        let busy = state.phase.is_in_call() || matches!(state.phase, Phase::Outgoing { .. } | Phase::Incoming { .. });
        let sticky = n.kind == NoticeKind::Error && !busy;
        let details_expanded = self.details_open == Some(n.at);
        let paused = sticky || details_expanded;
        let ttl = match n.kind {
            NoticeKind::Info => NOTICE_TTL,
            NoticeKind::Error => ERROR_TTL,
        };
        // Each notice gets a deadline when first shown; hovering pushes it back.
        let deadline = match self.notice_deadline {
            Some((at, d)) if at == n.at => d,
            _ => Instant::now() + ttl,
        };
        if (!paused && Instant::now() > deadline) || self.dismissed_notice == Some(n.at) {
            return;
        }
        // A failed or dropped call to someone we know how to reach: offer to retry.
        let redial = match (&self.last_peer, &state.phase) {
            (Some(p), Phase::Idle) if n.kind == NoticeKind::Error && n.at >= p.since && n.text.contains(&p.label) => {
                Some((p.target.clone(), p.label.clone()))
            }
            _ => None,
        };
        let reduce = ctx.global_style().animation_time == 0.0;
        let now = Instant::now();
        let enter_secs = 0.16_f32;
        let exit_dur = Duration::from_millis(220);
        let enter_t = toast_enter_opacity(n.at.elapsed().as_secs_f32(), enter_secs, reduce);
        let remaining = deadline.saturating_duration_since(now);
        let raw_exit_t = if paused || reduce || remaining >= exit_dur {
            1.0
        } else {
            (remaining.as_secs_f32() / exit_dur.as_secs_f32()).clamp(0.0, 1.0)
        };
        // O(1) toast exit/rescue smoothing: resets cleanly on a new notice (`n.at`)
        // without allocating unbounded per-toast animation IDs in egui memory.
        let (exit_t, rescue_animating) =
            step_toast_exit_vis(&mut self.toast_exit_state, n.at, raw_exit_t, now, reduce);
        let opacity = enter_t.min(exit_t);
        let slide_y = 10.0 * (1.0 - enter_t) + 6.0 * (1.0 - exit_t);

        if rescue_animating {
            ctx.request_repaint();
        } else {
            match toast_repaint(enter_t, paused, reduce, remaining, exit_dur) {
                ToastRepaint::Now => ctx.request_repaint(),
                ToastRepaint::After(wait) => ctx.request_repaint_after(wait),
                ToastRepaint::None => {}
            }
        }

        let (color, icon) = match n.kind {
            NoticeKind::Info => (pal.accent_text, Icon::Info),
            NoticeKind::Error => (pal.stop_text, Icon::Warning),
        };
        let max_w = (ctx.content_rect().width() - 48.0).clamp(200.0, 460.0);
        let mut focus_inside = false;
        let area = egui::Area::new(egui::Id::unique("toast"))
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, lift + slide_y))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.multiply_opacity(opacity);
                kit::floating_card(pal, pal.radius.min(14))
                    .fill(pal.surface)
                    .stroke(Stroke::new(1.0, kit::mix(pal.border, color, 0.25)))
                    .inner_margin(Margin { left: 10, right: 6, top: 9, bottom: 9 })
                    .show(ui, |ui| {
                        ui.set_max_width(max_w);
                        // Lay the text out first: a centered row can only center
                        // blocks whose height it knows when it starts.
                        let text_w = toast_text_width(max_w, redial.is_some());
                        let open = details_expanded;
                        let line = |ui: &Ui, text: &str, font: FontId, color: Color32| {
                            ui.painter().layout(text.to_owned(), font, color, text_w)
                        };
                        let message = line(ui, &n.text, FontId::proportional(13.0), pal.text);
                        let detail = n.detail.as_deref().filter(|_| open);
                        let detail_g = detail.map(|d| line(ui, d, FontId::monospace(11.5), pal.weak));
                        let mut text_h = message.size().y;
                        if n.detail.is_some() {
                            let link = line(ui, "Show details", FontId::proportional(12.0), pal.accent_text);
                            text_h += TOAST_LINE_GAP + link.size().y;
                        }
                        if let Some(g) = &detail_g {
                            text_h += TOAST_LINE_GAP + g.size().y.min(TOAST_DETAIL_MAX_H);
                        }
                        let inner_h = std::mem::replace(&mut ui.spacing_mut().interact_size.y, text_h.max(28.0));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().interact_size.y = inner_h;
                            let (badge_r, _) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::hover());
                            ui.painter().circle_filled(badge_r.center(), 12.0, color.gamma_multiply(0.14));
                            widgets::paint_icon(
                                ui.painter(),
                                Rect::from_center_size(badge_r.center(), Vec2::splat(14.0)),
                                icon,
                                color,
                            );
                            let text_size = vec2(if n.detail.is_some() { text_w } else { message.size().x }, text_h);
                            ui.allocate_ui_with_layout(text_size, Layout::top_down(Align::Min), |ui| {
                                ui.spacing_mut().item_spacing.y = TOAST_LINE_GAP;
                                let label = ui.add(egui::Label::new(message));
                                label.widget_info(|| {
                                    egui::WidgetInfo::labeled(egui::Role::Label, true, format!("Notification: {}", n.text))
                                });
                                let Some(detail) = &n.detail else { return };
                                // The links' row is as tall as its text, not as a button.
                                ui.spacing_mut().interact_size.y = 0.0;
                                ui.horizontal(|ui| {
                                    let link = |ui: &mut Ui, text: &str| {
                                        ui.link(RichText::new(text).size(12.0).color(pal.accent_text))
                                    };
                                    let toggle = link(ui, if open { "Hide details" } else { "Show details" });
                                    focus_inside |= toggle.has_focus();
                                    if toggle.clicked() {
                                        self.details_open = if open { None } else { Some(n.at) };
                                    }
                                    if open {
                                        let copied = self.flash.active(ui.ctx(), "notice-detail");
                                        let copy = link(ui, if copied { "Copied" } else { "Copy" });
                                        focus_inside |= copy.has_focus();
                                        if copy.clicked() {
                                            ui.ctx().copy_text(detail.clone());
                                            self.flash.set("notice-detail");
                                        }
                                    }
                                });
                                if let Some(g) = detail_g {
                                    egui::ScrollArea::vertical().max_height(TOAST_DETAIL_MAX_H).show(ui, |ui| {
                                        ui.add(egui::Label::new(g).selectable(true));
                                    });
                                }
                            });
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
        // Esc dismisses a sticky error only when nothing (sheet, field, or menu) was open or focused.
        if sticky
            && can_esc_before
            && self.dismissed_notice != Some(n.at)
            && ctx.memory(|m| m.focused().is_none())
            && !egui::Popup::is_any_open(ctx)
            && !self.active_sheet.is_open()
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.dismissed_notice = Some(n.at);
        }
        let deadline = if area.response.contains_pointer() || focus_inside || details_expanded {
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
    let enabled = ui.is_enabled();
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, enabled, selected, &src.name));
    kit::cursor_hand(ui, &resp);
    if ui.is_rect_visible(rect) {
        let sel_t = kit::bool_t(ui, resp.id.with("sel"), selected, 0.13);
        let hov = kit::hover_t(ui, resp.id, resp.hovered() && enabled && !selected);
        let p = ui.painter();
        let r = CornerRadius::same(pal.radius.min(10));
        let hov_fill = if hov > 0.01 { pal.hover.gamma_multiply(hov) } else { Color32::TRANSPARENT };
        let sel_fill = pal.accent.gamma_multiply(0.14);
        let fill = kit::mix(hov_fill, sel_fill, sel_t);
        let stroke = if sel_t > 0.02 {
            Stroke::new(1.5, pal.accent.gamma_multiply(sel_t))
        } else {
            Stroke::NONE
        };
        p.rect(rect, r, fill, stroke, StrokeKind::Inside);
        let icon = if src.kind == SourceKind::Monitor { Icon::Screen } else { Icon::Window };
        let tint = kit::mix(kit::mix(pal.weak, pal.text, hov), pal.accent_text, sel_t);
        widgets::paint_icon(p, Rect::from_center_size(pos2(rect.left() + 20.0, rect.center().y), Vec2::splat(18.0)), icon, tint);
        let right = if sel_t > 0.05 { 30.0 } else { 10.0 };
        let max_text = (rect.width() - 38.0 - right).max(20.0);
        let g = p.layout_job(kit::one_line(&src.name, egui::FontId::proportional(13.5), pal.text, max_text));
        p.galley(pos2(rect.left() + 38.0, rect.center().y - g.size().y / 2.0), g, pal.text);
        if sel_t > 0.05 {
            let at = Rect::from_center_size(pos2(rect.right() - 18.0, rect.center().y), Vec2::splat(16.0));
            widgets::paint_icon(p, at, Icon::Check, pal.accent_text.gamma_multiply(sel_t));
        }
        if resp.has_focus() {
            kit::focus_ring_inset(ui, pal, rect, r);
        }
    }
    resp.on_hover_text(&src.name)
}

/// Validate an invite input, resolving ticket node IDs so pasting your own
/// ticket or an already-connected peer's ticket is caught cleanly.
fn check_invite_target(
    input: &str,
    state: &UiState,
    info: &CallInfo,
) -> Result<String, &'static str> {
    let t = normalize_target(input)?;
    let resolved = call_net::target_id(&t).ok();
    let is_own = state.my_id.as_deref() == Some(t.as_str())
        || state.ticket.as_deref() == Some(t.as_str())
        || state
            .my_id
            .as_deref()
            .is_some_and(|me| resolved.as_deref() == Some(me));
    if is_own {
        return Err("That's your own code.");
    }
    if info.peer(&t).is_some()
        || resolved.as_deref().is_some_and(|id| info.peer(id).is_some())
    {
        return Err("They're already in this call.");
    }
    Ok(t)
}

/// True when the share picker is narrow enough that Refresh should use a compact icon button.
fn share_picker_compact(sheet_w: f32) -> bool {
    sheet_w < 340.0
}

/// True when Up/Down arrows inside the share picker should step through the source list
/// rather than being left for an open ComboBox popup or another focused control.
fn picker_allows_list_arrows(
    popup_open: bool,
    focused: Option<egui::Id>,
    filter_id: Option<egui::Id>,
    row_ids: &[egui::Id],
) -> bool {
    if popup_open {
        return false;
    }
    match focused {
        None => true,
        Some(id) => filter_id == Some(id) || row_ids.contains(&id),
    }
}

/// O(1) toast exit/hover-rescue visibility smoother: tracks a single notice at a time,
/// resets to `1.0` when `notice_at` changes, follows fade-out directly, and glides smoothly
/// back up to `1.0` over ~120 ms when pointer hover rescues a fading toast.
fn step_toast_exit_vis(
    slot: &mut Option<(Instant, f32, Instant)>,
    notice_at: Instant,
    raw_exit_t: f32,
    now: Instant,
    reduce: bool,
) -> (f32, bool) {
    if reduce {
        *slot = Some((notice_at, raw_exit_t, now));
        return (raw_exit_t, false);
    }
    let prev = match *slot {
        Some((at, vis, last)) if at == notice_at => (vis, last),
        _ => (1.0, now),
    };
    let (vis, animating) = if raw_exit_t < prev.0 {
        // Fading out: follow the countdown directly.
        (raw_exit_t, false)
    } else if raw_exit_t > prev.0 {
        // Rescued by hover: glide back up to 1.0 over 120 ms.
        let dt = now.saturating_duration_since(prev.1).as_secs_f32().clamp(0.0, 0.25);
        let next = (prev.0 + dt / 0.12).min(raw_exit_t);
        (next, next < raw_exit_t)
    } else {
        (raw_exit_t, false)
    };
    *slot = Some((notice_at, vis, now));
    (vis, animating)
}

/// Step the share picker selection by `delta` (+1 down, -1 up) across `visible` items.
fn step_picker_selection(
    current: Option<&CaptureSource>,
    visible: &[&CaptureSource],
    delta: isize,
) -> Option<CaptureSource> {
    if visible.is_empty() {
        return None;
    }
    let cur = current.and_then(|sel| visible.iter().position(|s| *s == sel));
    let next = match cur {
        Some(idx) => (idx as isize + delta).rem_euclid(visible.len() as isize) as usize,
        None if delta > 0 => 0,
        None => visible.len() - 1,
    };
    Some(visible[next].clone())
}

/// Entrance opacity for a toast (`0.25..=1.0` so frame 0 never flashes blank).
fn toast_enter_opacity(elapsed_secs: f32, enter_secs: f32, reduce: bool) -> f32 {
    if reduce || enter_secs <= 0.0 {
        return 1.0;
    }
    let raw = (elapsed_secs / enter_secs).clamp(0.0, 1.0);
    if raw < 1.0 {
        0.25 + 0.75 * kit::ease_out_cubic(raw)
    } else {
        1.0
    }
}

/// Available text width inside a toast of `max_w`, accounting for the badge, close
/// button, frame margins, item gaps, and optional redial button.
const TOAST_CHROME_W: f32 = 86.0;
const TOAST_REDIAL_W: f32 = 96.0;
/// Between a toast's message, its details link and the details.
const TOAST_LINE_GAP: f32 = 3.0;
/// Expanded details scroll past this height.
const TOAST_DETAIL_MAX_H: f32 = 120.0;

fn toast_text_width(max_w: f32, has_redial: bool) -> f32 {
    let reserve = TOAST_CHROME_W + if has_redial { TOAST_REDIAL_W } else { 0.0 };
    (max_w - reserve).max(80.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToastRepaint {
    None,
    Now,
    After(Duration),
}

fn toast_repaint(
    enter_t: f32,
    paused: bool,
    reduce: bool,
    remaining: Duration,
    exit_dur: Duration,
) -> ToastRepaint {
    if enter_t < 1.0 || (!paused && !reduce && remaining <= exit_dur) {
        ToastRepaint::Now
    } else if !paused {
        let wait = if reduce {
            remaining
        } else {
            remaining.saturating_sub(exit_dur)
        };
        ToastRepaint::After(wait.max(Duration::from_millis(16)))
    } else {
        ToastRepaint::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_text_fits_inside_window_min_with_and_without_redial() {
        // At WINDOW_MIN (380 px), max_w = 380 - 48 = 332 px.
        let max_w = (kit::WINDOW_MIN.x - 48.0).clamp(200.0, 460.0);
        let w_plain = toast_text_width(max_w, false);
        assert!(w_plain + TOAST_CHROME_W <= max_w + 0.1);
        let w_redial = toast_text_width(max_w, true);
        assert!(w_redial + TOAST_CHROME_W + TOAST_REDIAL_W <= max_w + 0.1);
        assert!(w_redial >= 80.0);
    }

    #[test]
    fn toast_repaint_is_idle_for_sticky_and_avoids_exit_spin_under_reduce_motion() {
        let exit = Duration::from_millis(220);
        // Settled sticky error toast schedules zero repaints.
        assert_eq!(toast_repaint(1.0, true, false, Duration::from_secs(5), exit), ToastRepaint::None);
        // Non-sticky normal mode sleeps until the fade-out window, then repaints.
        assert_eq!(
            toast_repaint(1.0, false, false, Duration::from_secs(2), exit),
            ToastRepaint::After(Duration::from_millis(1780))
        );
        assert_eq!(
            toast_repaint(1.0, false, false, Duration::from_millis(100), exit),
            ToastRepaint::Now
        );
        // Under Reduce Motion, even inside the last 220 ms it sleeps straight to expiry.
        assert_eq!(
            toast_repaint(1.0, false, true, Duration::from_millis(100), exit),
            ToastRepaint::After(Duration::from_millis(100))
        );
    }

    #[test]
    fn sequential_toasts_do_not_inherit_stale_zero_exit_opacity() {
        let mut slot = None;
        let t1 = Instant::now();
        let t2 = t1 + Duration::from_millis(1);
        // First toast fades down to 0.05.
        let (v1, anim1) = step_toast_exit_vis(&mut slot, t1, 0.05, t1 + Duration::from_millis(200), false);
        assert!((v1 - 0.05).abs() < 1e-4 && !anim1);
        // Hover rescues first toast smoothly back toward 1.0 over 120 ms.
        let (rescued, anim_r) = step_toast_exit_vis(&mut slot, t1, 1.0, t1 + Duration::from_millis(260), false);
        assert!(rescued > 0.4 && rescued < 1.0 && anim_r);
        // A brand-new toast (`t2`) resets cleanly to 1.0 with O(1) state, so combined
        // opacity starts cleanly at the 0.25 entrance floor.
        let (exit_new, anim_new) = step_toast_exit_vis(&mut slot, t2, 1.0, t2, false);
        let enter_new = toast_enter_opacity(0.0, 0.16, false);
        assert_eq!(exit_new, 1.0);
        assert!(!anim_new);
        assert!(enter_new.min(exit_new) >= 0.25);
    }

    #[test]
    fn share_picker_bottom_row_and_combos_fit_window_min() {
        // At WINDOW_MIN (380x480), sheet_width = 304 px.
        let min_sheet_w = (kit::WINDOW_MIN.x - 40.0 - 36.0).clamp(260.0, 460.0);
        assert!(share_picker_compact(min_sheet_w));
        // Compact Refresh (36) + Cancel (~76) + Share (108) + 2 gaps (16) = 236 <= 304.
        assert!(36.0 + 76.0 + 108.0 + 16.0 <= min_sheet_w);
        // Bitrate label (~42) + combo (86) + Codec label (~38) + combo (94) + 3 gaps (18) = 278 <= 304.
        assert!(42.0 + 86.0 + 38.0 + 94.0 + 18.0 <= min_sheet_w);
        // Wider sheet shows full "Refresh list" button.
        assert!(!share_picker_compact(460.0));
    }

    #[test]
    fn share_picker_arrows_yield_to_open_popups_and_other_controls() {
        let filter = egui::Id::unique("f");
        let row = egui::Id::unique("r");
        let combo = egui::Id::unique("c");
        assert!(picker_allows_list_arrows(false, None, Some(filter), &[row]));
        assert!(picker_allows_list_arrows(false, Some(filter), Some(filter), &[row]));
        assert!(picker_allows_list_arrows(false, Some(row), Some(filter), &[row]));
        // Open ComboBox popup or focus on a control below the list must NOT steal arrows.
        assert!(!picker_allows_list_arrows(true, None, Some(filter), &[row]));
        assert!(!picker_allows_list_arrows(true, Some(row), Some(filter), &[row]));
        assert!(!picker_allows_list_arrows(false, Some(combo), Some(filter), &[row]));
    }

    #[test]
    fn picker_arrow_selection_wraps_filtered_list_cleanly() {
        let a = CaptureSource { id: 1, name: "Monitor 1".into(), kind: SourceKind::Monitor };
        let b = CaptureSource { id: 2, name: "Firefox".into(), kind: SourceKind::Window };
        let c = CaptureSource { id: 3, name: "Code".into(), kind: SourceKind::Window };
        let visible = [&a, &b, &c];
        // No selection + Down picks first; + Up picks last.
        assert_eq!(step_picker_selection(None, &visible, 1), Some(a.clone()));
        assert_eq!(step_picker_selection(None, &visible, -1), Some(c.clone()));
        // Stepping down wraps cleanly back to first; up wraps to last.
        assert_eq!(step_picker_selection(Some(&a), &visible, 1), Some(b.clone()));
        assert_eq!(step_picker_selection(Some(&c), &visible, 1), Some(a.clone()));
        assert_eq!(step_picker_selection(Some(&a), &visible, -1), Some(c.clone()));
        // Selection filtered out + Down jumps to first visible match.
        let filtered = [&b, &c];
        assert_eq!(step_picker_selection(Some(&a), &filtered, 1), Some(b.clone()));
    }

    #[test]
    fn picker_filter_keeps_focus_on_horizontal_and_vertical_arrows() {
        let ctx = egui::Context::default();
        let mut query = String::from("Monitor");

        let run_step = |query: &mut String, key: Option<Key>, time: f64| -> (egui::Id, Option<egui::Id>) {
            let mut raw = egui::RawInput { time: Some(time), ..Default::default() };
            if let Some(k) = key {
                raw.events.push(egui::Event::Key {
                    key: k,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                });
            }
            let mut field_id = egui::Id::NULL;
            let mut out = ctx.run_ui(raw, |ui| {
                let sf = kit::search_field(ui, &kit::LIGHT, query, "Filter screens and windows", 200.0, "Filter", false);
                field_id = sf.response.id;
                if sf.response.has_focus() {
                    ui.memory_mut(|m| {
                        m.set_focus_lock_filter(
                            sf.response.id,
                            egui::EventFilter {
                                horizontal_arrows: true,
                                vertical_arrows: true,
                                ..Default::default()
                            },
                        );
                    });
                }
            });
            out.textures_delta.clear();
            (field_id, ctx.memory(|m| m.focused()))
        };

        let (field_id, _) = run_step(&mut query, None, 1.0);
        ctx.memory_mut(|m| m.request_focus(field_id));
        let (_, focused) = run_step(&mut query, None, 1.1);
        assert_eq!(focused, Some(field_id));

        // Left/Right move the text caret; Down steps the list — none should eject focus to the Clear button.
        for (i, k) in [Key::ArrowLeft, Key::ArrowRight, Key::ArrowDown].into_iter().enumerate() {
            let (_, focused_after) = run_step(&mut query, Some(k), 1.2 + i as f64 * 0.1);
            assert_eq!(focused_after, Some(field_id), "{k:?} stole focus from picker filter");
        }
    }

    #[test]
    fn sheet_clearable_fields_clear_on_first_esc_and_close_on_second() {
        for use_search in [true, false] {
            let ctx = egui::Context::default();
            kit::apply(&ctx);
            ctx.all_styles_mut(|s| s.animation_time = 0.0);
            let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(460.0, 600.0));
            let mut text = String::from("abc");

            let step = |text: &mut String, esc: bool, time: f64| -> (egui::Id, bool) {
                let mut raw = egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                };
                if esc {
                    raw.events.push(egui::Event::Key {
                        key: Key::Escape,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    });
                }
                let mut id = egui::Id::NULL;
                let mut closed = false;
                let mut out = ctx.run_ui(raw, |ui| {
                    let r = kit::Sheet::new(if use_search { "esc_search" } else { "esc_invite" }, "Sheet")
                        .show_sections(ui.ctx(), &kit::LIGHT, |s| {
                            s.body(|ui| {
                                let cf = if use_search {
                                    kit::search_field(ui, &kit::LIGHT, text, "Filter", 200.0, "Filter", false)
                                } else {
                                    kit::clearable_field(ui, &kit::LIGHT, text, "Code", 200.0, true, "Code", false)
                                };
                                id = cf.response.id;
                            });
                        });
                    closed = r.should_close();
                });
                out.textures_delta.clear();
                (id, closed)
            };

            let (field_id, closed) = step(&mut text, false, 1.0);
            assert!(!closed);
            ctx.memory_mut(|m| m.request_focus(field_id));
            let (_, closed) = step(&mut text, false, 1.1);
            assert!(!closed);

            // First Esc clears text and keeps the sheet open.
            let (_, closed) = step(&mut text, true, 1.2);
            assert!(text.is_empty(), "first Esc should clear text (use_search={use_search})");
            assert!(!closed, "first Esc should not close sheet (use_search={use_search})");

            // Second Esc with empty focused field passes through and closes the sheet.
            ctx.memory_mut(|m| m.request_focus(field_id));
            let (_, closed) = step(&mut text, false, 1.25);
            assert!(!closed);
            let (_, closed) = step(&mut text, true, 1.3);
            assert!(closed, "second Esc should close sheet (use_search={use_search})");
        }
    }

    #[tokio::test]
    async fn invite_target_rejects_own_and_in_call_peer_tickets() {
        let me_node = call_net::Node::bind_local(Some([42u8; 32])).await.unwrap();
        let (me_id, me_ticket) = (me_node.id(), me_node.ticket().await.unwrap());
        me_node.shutdown().await;

        let bob_node = call_net::Node::bind_local(Some([43u8; 32])).await.unwrap();
        let (bob_id, bob_ticket) = (bob_node.id(), bob_node.ticket().await.unwrap());
        bob_node.shutdown().await;

        let carol_node = call_net::Node::bind_local(Some([44u8; 32])).await.unwrap();
        let (_, carol_ticket) = (carol_node.id(), carol_node.ticket().await.unwrap());
        carol_node.shutdown().await;

        let state = UiState {
            phase: Phase::InCall,
            my_id: Some(me_id.clone()),
            ticket: Some("different-refreshed-ticket".into()),
            ..Default::default()
        };
        let info = CallInfo::new("Bob".into(), bob_id.clone(), false);

        assert_eq!(check_invite_target(&me_id, &state, &info), Err("That's your own code."));
        assert_eq!(check_invite_target(&me_ticket, &state, &info), Err("That's your own code."));
        assert_eq!(check_invite_target(&bob_id, &state, &info), Err("They're already in this call."));
        assert_eq!(check_invite_target(&bob_ticket, &state, &info), Err("They're already in this call."));
        assert_eq!(check_invite_target(&carol_ticket, &state, &info), Ok(carol_ticket));
    }
}
