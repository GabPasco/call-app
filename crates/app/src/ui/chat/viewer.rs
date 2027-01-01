//! Photos and videos over the whole window, one at a time.

use std::path::{Path, PathBuf};
use std::time::Duration;

use call_proto::chat::{AttachmentKind, BlobHash, MessageId};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Key, Layout, Margin, Modifiers, Pos2, Rect, RichText, Sense, Ui,
    UiBuilder, Vec2, WidgetInfo, pos2, vec2,
};
use eframe::egui_wgpu::RenderState;

use super::media::{self, CellAction, Picture};
use super::text;
use crate::attach::ClipPlayer;
use crate::chat::{AttachmentView, ChatCommand, Conversation, ConversationId, FileState, Message, MessageBody};
use crate::ui::call_view::fit_size;
use crate::ui::kit::{self, Palette, Tone};
use crate::ui::video::RemoteVideo;
use crate::ui::widgets::{self, Icon};
use crate::ui::{ActiveSheet, App};

/// Largest texture side for a picture here.
pub const VIEWER_TEX: u32 = 2560;
/// Room for the toolbar over the picture and the player's bar under it.
const BAR_H: f32 = 62.0;

/// An attachment: the message and its place in it.
type Item = (MessageId, usize);

struct Clip {
    hash: BlobHash,
    player: ClipPlayer,
    /// Where the seek bar is being dragged to.
    seeking: Option<f32>,
}

pub struct Viewer {
    conversation: Option<ConversationId>,
    item: Item,
    clip: Option<Clip>,
    /// Made with the first video and kept: setting it up costs a shader.
    video: Option<RemoteVideo>,
    volume: f32,
    /// What Unmute goes back to.
    last_volume: f32,
}

impl Default for Viewer {
    fn default() -> Self {
        Self { conversation: None, item: ([0; 16], 0), clip: None, video: None, volume: 1.0, last_volume: 1.0 }
    }
}

impl Viewer {
    pub fn show(&mut self, conversation: ConversationId, message: MessageId, index: usize) {
        self.conversation = Some(conversation);
        self.item = (message, index);
    }

    pub fn close(&mut self) {
        self.conversation = None;
        self.stop();
    }

    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.conversation.is_some()
    }

    fn stop(&mut self) {
        if self.clip.take().is_some()
            && let Some(v) = &mut self.video
        {
            v.clear();
        }
    }

    /// Nobody can see it (the window went to the tray).
    pub fn pause(&self) {
        if let Some(c) = self.clip.as_ref().filter(|c| c.player.is_playing()) {
            c.player.set_playing(false);
        }
    }

    /// Where the open clip is, its picture's size, and whether it's going.
    #[cfg(test)]
    pub fn playing(&self) -> Option<(std::time::Duration, Vec2, bool)> {
        let player = &self.clip.as_ref()?.player;
        assert_eq!(player.error(), None);
        let (_, size) = self.video.as_ref()?.texture()?;
        Some((player.position(), size, player.is_playing()))
    }

    /// Have the clip of `att` open, and its newest frame ready to draw.
    fn play(&mut self, ctx: &egui::Context, att: &AttachmentView, path: &Path, device: Option<String>, rs: &Option<RenderState>) {
        if self.clip.as_ref().is_none_or(|c| c.hash != att.meta.hash) {
            self.stop();
            let player = ClipPlayer::open(ctx, path, device);
            player.set_volume(self.volume);
            self.clip = Some(Clip { hash: att.meta.hash, player, seeking: None });
        }
        let Some(clip) = &self.clip else { return };
        if let Some(frame) = clip.player.take_frame() {
            self.video.get_or_insert_with(|| RemoteVideo::new(rs.clone())).update(ctx, &frame);
        }
    }
}

/// Every photo and video of the loaded messages, oldest first.
fn items(conv: &Conversation) -> Vec<Item> {
    conv.messages
        .iter()
        .flat_map(|m| {
            let n = match &m.body {
                MessageBody::User { attachments, .. } => attachments.len(),
                MessageBody::System(_) => 0,
            };
            (0..n).map(|i| (m.id, i))
        })
        .collect()
}

fn attachment(msg: &Message, i: usize) -> Option<&AttachmentView> {
    match &msg.body {
        MessageBody::User { attachments, .. } => attachments.get(i),
        MessageBody::System(_) => None,
    }
}

/// The size a preview is shown at: as wide as its sender says the picture is, in the
/// preview's own shape.
fn preview_size(preview: Vec2, width: u32) -> Vec2 {
    if width == 0 || preview.x <= 0.0 { preview } else { preview * (width as f32 / preview.x) }
}

/// Where a picture of `size` pixels goes in `area`: whole, and a small one not blown up.
fn place(size: Vec2, area: Rect, pixels_per_point: f32) -> Rect {
    let natural = size / pixels_per_point.max(0.1);
    let fitted = fit_size(size, area.size());
    let shown = if fitted.x > 2.0 * natural.x { natural * 2.0 } else { fitted };
    Rect::from_center_size(area.center(), shown)
}

impl App {
    pub(super) fn media_viewer(&mut self, ctx: &egui::Context) {
        let pal = kit::palette(ctx);
        let chat = self.shared.chat.snapshot();
        let conv = self.chat.viewer.conversation.as_ref().and_then(|id| chat.conversation(id)).cloned();
        let all = conv.as_ref().map(|c| items(c)).unwrap_or_default();
        let at = all.iter().position(|i| *i == self.chat.viewer.item);
        // Deleted while it was open.
        let (Some(conv), Some(at)) = (conv, at) else {
            self.active_sheet = ActiveSheet::None;
            return;
        };
        let (id, index) = all[at];
        let Some(msg) = conv.messages.iter().find(|m| m.id == id) else { return };
        let Some(att) = attachment(msg, index) else { return };

        let bounds = kit::sheet_bounds(ctx);
        let modal_id = egui::Id::unique("media_viewer");
        let t = kit::reveal_t(ctx, modal_id.with("reveal"), 0.14);
        let area = egui::Modal::default_area(modal_id)
            .anchor(egui::Align2::LEFT_TOP, bounds.min.to_vec2())
            .constrain_to(bounds);
        let mut go: isize = 0;
        let mut close = false;
        let resp = egui::Modal::new(modal_id)
            .area(area)
            .frame(egui::Frame::NONE)
            // Dark in both themes: pictures look best without a bright edge.
            .backdrop_color(Color32::from_black_alpha((255.0 * t) as u8))
            .show(ctx, |ui| {
                ui.multiply_opacity(t);
                let (rect, back) = ui.allocate_exact_size(bounds.size(), Sense::click());
                close |= back.clicked();
                self.viewer_picture(ui, pal, rect, att);
                close |= self.viewer_toolbar(ui, pal, rect, msg, att, (at, all.len()));
                go = step_buttons(ui, pal, rect, at, all.len());
            });
        let free = ctx.memory(|m| m.focused()).is_none();
        let keys = |key| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key));
        if free {
            if keys(Key::ArrowLeft) {
                go = -1;
            }
            if keys(Key::ArrowRight) {
                go = 1;
            }
            if self.chat.viewer.clip.is_some() && keys(Key::Space) {
                self.toggle_clip();
            }
        }
        if let Some(next) = at.checked_add_signed(go).and_then(|i| all.get(i)).filter(|_| go != 0) {
            self.chat.viewer.item = *next;
            self.chat.viewer.stop();
            ctx.request_repaint();
        }
        if (resp.should_close() || close) && self.active_sheet == ActiveSheet::Media {
            self.active_sheet = ActiveSheet::None;
            self.chat.viewer.close();
            ctx.request_repaint();
        }
    }

    fn toggle_clip(&self) {
        if let Some(c) = &self.chat.viewer.clip {
            c.player.set_playing(!c.player.is_playing());
        }
    }

    fn viewer_picture(&mut self, ui: &mut Ui, pal: &Palette, rect: Rect, att: &AttachmentView) {
        let ctx = ui.ctx().clone();
        let video = att.meta.kind == AttachmentKind::Video;
        let side = if rect.width() >= 640.0 { 64.0 } else { 10.0 };
        let bottom = if video { BAR_H + 12.0 } else { 16.0 };
        let area = Rect::from_min_max(rect.min + vec2(side, BAR_H), rect.max - vec2(side, bottom));
        let mut problem = None;
        if let (true, FileState::Ready(path)) = (video, &att.state) {
            let device = self.shared.config().output_device.clone();
            let rs = self.chat.render_state.clone();
            self.chat.viewer.play(&ctx, att, path, device, &rs);
            problem = self.chat.viewer.clip.as_ref().and_then(|c| c.player.error());
        } else {
            self.chat.viewer.stop();
        }
        let frame = self.chat.viewer.video.as_ref().filter(|_| self.chat.viewer.clip.is_some()).and_then(|v| v.texture());
        let picture = match frame {
            Some((tex, size)) => Picture::Ready(tex, size),
            None => self.chat.images.get(&ctx, att, VIEWER_TEX),
        };
        let full = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        let shown = match picture {
            Picture::Ready(tex, size) | Picture::Preview(tex, size) => {
                let size = if matches!(picture, Picture::Preview(..)) { preview_size(size, att.meta.width) } else { size };
                let r = place(size, area, ctx.pixels_per_point());
                media::paint_picture(ui.painter(), r, CornerRadius::same(6), tex, full);
                r
            }
            Picture::Loading => {
                let r = Rect::from_center_size(area.center(), Vec2::splat(32.0));
                widgets::spinner(&mut ui.new_child(UiBuilder::new().max_rect(r)), 32.0, Color32::WHITE);
                Rect::from_center_size(area.center(), Vec2::splat(120.0))
            }
            Picture::Broken => {
                problem.get_or_insert("This picture can't be shown.".to_string());
                area
            }
        };
        // Clicks on the picture don't close the viewer; on a clip they pause it.
        let click = ui.interact(shown, ui.scope_id().with("picture"), Sense::click());
        let name = text::one_liner(&att.meta.name);
        click.widget_info(|| WidgetInfo::labeled(egui::Role::Image, true, &name));
        match &att.state {
            FileState::Ready(_) if video => {
                if click.clicked() {
                    self.toggle_clip();
                }
                self.clip_controls(ui, pal, rect, att.meta.duration_ms);
            }
            FileState::Ready(_) => {}
            state => {
                let h = 38.0;
                let (label, icon, cmd) = match media::cell_action(state) {
                    CellAction::Cancel => ("Cancel download", Icon::Close, ChatCommand::CancelDownload(att.meta.hash)),
                    _ => ("Download", Icon::Download, ChatCommand::Download(att.meta.hash)),
                };
                let w = kit::button_width(ui, true, label, h);
                let r = Rect::from_center_size(shown.center(), vec2(w, h));
                let mut child = ui.new_child(UiBuilder::new().id_salt("download").max_rect(r));
                if kit::button(&mut child, pal, Tone::Plain, Some(icon), label, vec2(0.0, h)).clicked() {
                    self.send_chat(cmd);
                }
                let line = match state {
                    FileState::Downloading { received } => {
                        let done = media::progress(*received, att.meta.size) * 100.0;
                        Some(format!("{done:.0}% of {}", text::file_size(att.meta.size)))
                    }
                    FileState::Waiting => Some("Waiting for someone who has it to be online".into()),
                    FileState::Failed(e) => Some(text::one_liner(e)),
                    _ => Some(text::file_size(att.meta.size)),
                };
                if let Some(line) = line {
                    notice_line(ui, pos2(rect.center().x, r.bottom() + 20.0), &line, area.width());
                }
            }
        }
        if let Some(why) = problem {
            notice_line(ui, area.center(), &format!("{why}\nUse Save as to open it in another app."), area.width());
        }
    }

    /// Play/pause, seek, time and volume, under the clip.
    fn clip_controls(&mut self, ui: &mut Ui, pal: &Palette, rect: Rect, length_ms: u64) {
        let w = (rect.width() - 24.0).min(560.0);
        let r = Rect::from_min_size(pos2(rect.center().x - w / 2.0, rect.bottom() - BAR_H), vec2(w, 50.0));
        let mut ui = ui.new_child(UiBuilder::new().id_salt("clip_bar").max_rect(r));
        // A click between the controls isn't one on the backdrop.
        ui.interact(r, ui.scope_id().with("bar"), Sense::click());
        let Viewer { clip: Some(clip), volume, last_volume, .. } = &mut self.chat.viewer else { return };
        kit::floating_pill(pal, 25).inner_margin(Margin::symmetric(8, 6)).show(&mut ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let playing = clip.player.is_playing();
                let (icon, tip) = match playing {
                    true => (Icon::Pause, "Pause (Space)"),
                    false if clip.player.ended() => (Icon::Play, "Play again (Space)"),
                    false => (Icon::Play, "Play (Space)"),
                };
                if kit::round(ui, pal, icon, Tone::Accent, 36.0, tip, 0.0).clicked() {
                    clip.player.set_playing(!playing);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let muted = *volume <= 0.001;
                    if w >= 430.0 {
                        ui.spacing_mut().slider_width = 74.0;
                        let s = ui.add(egui::Slider::new(volume, 0.0..=1.0).show_value(false).trailing_fill(true));
                        let pct = (*volume * 100.0).round() as f64;
                        s.widget_info(|| WidgetInfo::slider(true, pct, "Volume"));
                        if s.changed() {
                            clip.player.set_volume(*volume);
                        }
                    }
                    let (icon, tip) = if muted { (Icon::VolumeOff, "Unmute") } else { (Icon::Volume, "Mute") };
                    if kit::round(ui, pal, icon, Tone::Ghost, 32.0, tip, 0.0).clicked() {
                        *volume = if muted { *last_volume } else { 0.0 };
                        clip.player.set_volume(*volume);
                    }
                    if *volume > 0.01 {
                        *last_volume = *volume;
                    }
                    // Until the file is open, its sender's word for how long it is.
                    let total = match clip.player.duration() {
                        Duration::ZERO => length_ms as f32 / 1000.0,
                        d => d.as_secs_f32(),
                    };
                    let now = clip.seeking.unwrap_or_else(|| clip.player.position().as_secs_f32()).min(total);
                    let time = |s: f32| text::clip_length((s.max(0.0) * 1000.0) as u64);
                    let label = format!("{} / {}", time(now), time(total));
                    ui.label(RichText::new(label).monospace().size(12.0).color(pal.text));
                    ui.spacing_mut().slider_width = (ui.available_width() - 4.0).max(40.0);
                    let mut to = now;
                    let s = ui.add_enabled(
                        total > 0.0,
                        egui::Slider::new(&mut to, 0.0..=total.max(0.1)).show_value(false).trailing_fill(true),
                    );
                    s.widget_info(|| WidgetInfo::slider(total > 0.0, now as f64, "Position in the video, in seconds"));
                    // The picture follows once the handle is let go.
                    if s.changed() {
                        clip.seeking = Some(to);
                    }
                    if !s.dragged()
                        && let Some(to) = clip.seeking.take()
                    {
                        clip.player.seek(Duration::from_secs_f32(to.max(0.0)));
                    }
                });
            });
        });
        if clip.player.is_playing() {
            // Frames repaint by themselves; this keeps the time going without any.
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
    }

    /// Who sent it, and what to do with it. True to close.
    fn viewer_toolbar(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        rect: Rect,
        msg: &Message,
        att: &AttachmentView,
        (at, count): (usize, usize),
    ) -> bool {
        let bar = Rect::from_min_size(rect.min + vec2(12.0, 8.0), vec2(rect.width() - 24.0, 46.0));
        let layout = Layout::right_to_left(Align::Center);
        let mut ui = ui.new_child(UiBuilder::new().id_salt("viewer_bar").max_rect(bar).layout(layout));
        let ctx = ui.ctx().clone();
        let mut close = false;
        let pill = kit::floating_pill(pal, 22).inner_margin(Margin::symmetric(6, 5)).show(&mut ui, |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            close = kit::round(ui, pal, Icon::Close, Tone::Ghost, 34.0, "Close (Esc)", 0.0).clicked();
            if let FileState::Ready(path) = &att.state {
                let path: PathBuf = path.clone();
                let busy = self.chat.file_job.loading;
                ui.add_enabled_ui(!busy, |ui| {
                    if kit::round(ui, pal, Icon::Copy, Tone::Ghost, 34.0, "Copy", 0.0).clicked() {
                        self.copy_file(&ctx, path.clone());
                    }
                    if kit::round(ui, pal, Icon::Download, Tone::Ghost, 34.0, "Save as…", 0.0).clicked() {
                        self.save_file(&ctx, path, att.meta.name.clone());
                    }
                });
            }
        });
        let w = pill.response.rect.left() - bar.left() - 12.0;
        let who = if msg.mine { "You".into() } else { text::one_liner(&msg.author_name) };
        let day = text::day_label(text::local_day(msg.sent_at_ms), text::local_day(text::now_ms()));
        let mut when = format!("{day}, {}", text::time_of_day(msg.sent_at_ms));
        if count > 1 {
            when = format!("{} of {count} · {when}", at + 1);
        }
        let p = ui.painter();
        let dim = Color32::from_white_alpha(190);
        let who = p.layout_job(kit::one_line(&who, FontId::proportional(15.0), Color32::WHITE, w));
        let when = p.layout_job(kit::one_line(&when, FontId::proportional(12.0), dim, w));
        let y = bar.center().y - (who.size().y + when.size().y) / 2.0;
        let who_h = who.size().y;
        p.galley(pos2(bar.left() + 4.0, y), who, Color32::WHITE);
        p.galley(pos2(bar.left() + 4.0, y + who_h), when, dim);
        close
    }
}

/// The arrows at the sides: -1, 0 or 1.
fn step_buttons(ui: &mut Ui, pal: &Palette, rect: Rect, at: usize, count: usize) -> isize {
    let mut go = 0;
    let d = 40.0;
    for (show, x, icon, tip, step) in [
        (at > 0, rect.left() + 12.0 + d / 2.0, Icon::Back, "Previous (Left arrow)", -1),
        (at + 1 < count, rect.right() - 12.0 - d / 2.0, Icon::Forward, "Next (Right arrow)", 1),
    ] {
        if show {
            let r = Rect::from_center_size(pos2(x, rect.center().y), Vec2::splat(d));
            let mut child = ui.new_child(UiBuilder::new().id_salt(tip).max_rect(r));
            if kit::round(&mut child, pal, icon, Tone::Plain, d, tip, 0.0).clicked() {
                go = step;
            }
        }
    }
    go
}

/// White text on a dark card in the middle of the viewer.
fn notice_line(ui: &Ui, center: Pos2, line: &str, width: f32) {
    let p = ui.painter();
    let g = p.layout(line.to_owned(), FontId::proportional(13.0), Color32::WHITE, (width - 40.0).clamp(80.0, 360.0));
    let r = Rect::from_center_size(center, g.size() + vec2(24.0, 12.0));
    p.rect_filled(r, 12.0, Color32::from_black_alpha(190));
    p.galley(r.min + vec2(12.0, 6.0), g, Color32::WHITE);
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_fit_whole_and_small_ones_stay_small() {
        let area = Rect::from_min_size(pos2(10.0, 20.0), vec2(400.0, 300.0));
        let big = place(vec2(4000.0, 1000.0), area, 1.0);
        assert_eq!(big.size(), vec2(400.0, 100.0));
        assert_eq!(big.center(), area.center());
        let tall = place(vec2(1000.0, 4000.0), area, 2.0);
        assert_eq!(tall.size(), vec2(75.0, 300.0));
        assert_eq!(place(vec2(32.0, 32.0), area, 1.0).size(), vec2(64.0, 64.0));
        // A preview grows to the width it stands for and keeps its shape.
        assert_eq!(preview_size(vec2(320.0, 160.0), 3200), vec2(3200.0, 1600.0));
        assert_eq!(preview_size(vec2(320.0, 160.0), 0), vec2(320.0, 160.0));
    }
}
