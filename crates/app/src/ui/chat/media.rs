//! Photos and videos in messages: their textures, the grid they form, and the cell
//! that shows a picture with what can be done with it (download, cancel, play).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use call_proto::chat::{Attachment, AttachmentKind, BlobHash};
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Rect, Response, Role, Sense, Stroke, StrokeKind, TextureId, Ui, Vec2,
    WidgetInfo, pos2, vec2,
};

use super::{file, text};
use crate::attach::{ImageSource, ImageState, ImageStore};
use crate::chat::{AttachmentView, FileState};
use crate::ui::kit::{self, Palette};
use crate::ui::widgets::{self, Icon};

/// Space between the pictures of a grid.
pub const GAP: f32 = 3.0;
/// Largest texture side for a picture in a bubble and for its thumbnail.
pub const BUBBLE_TEX: u32 = 800;
const THUMB_TEX: u32 = 320;

/// Textures for the chat's pictures, with the small preview standing in until the
/// real thing is here.
#[derive(Default)]
pub struct Images {
    store: ImageStore,
    thumbs: HashMap<BlobHash, Arc<[u8]>>,
    /// Pictures for UI tests, which have no files.
    #[cfg(test)]
    pub fake: HashMap<BlobHash, (TextureId, Vec2)>,
}

/// What to draw for an attachment now.
pub enum Picture {
    /// The texture and its size in pixels.
    Ready(TextureId, Vec2),
    /// The same for the small preview, standing in for the file.
    Preview(TextureId, Vec2),
    Loading,
    /// There is a file, but it can't be shown.
    Broken,
}

impl Images {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.store.is_empty() && self.thumbs.is_empty()
    }

    /// The picture of `att`: the file when it's an image we have (textures at most
    /// `max_side`), else its preview.
    pub fn get(&mut self, ctx: &egui::Context, att: &AttachmentView, max_side: u32) -> Picture {
        #[cfg(test)]
        if let Some(&(id, size)) = self.fake.get(&att.meta.hash) {
            return Picture::Ready(id, size);
        }
        let key = hex(&att.meta.hash);
        let mut broken = false;
        if let (AttachmentKind::Image, FileState::Ready(path)) = (att.meta.kind, &att.state) {
            match self.file(ctx, &key, path, max_side) {
                ImageState::Ready { texture, size } => return Picture::Ready(texture, size),
                ImageState::Loading => {}
                ImageState::Failed => broken = true,
            }
        }
        match self.thumb(ctx, &key, &att.meta) {
            Some(ImageState::Ready { texture, size }) => Picture::Preview(texture, size),
            Some(ImageState::Loading) => Picture::Loading,
            _ if broken => Picture::Broken,
            _ => Picture::Loading,
        }
    }

    pub fn file(&mut self, ctx: &egui::Context, key: &str, path: &Path, max_side: u32) -> ImageState {
        self.store.get(ctx, &format!("{key}@{max_side}"), &ImageSource::File(path.to_path_buf()), max_side)
    }

    fn thumb(&mut self, ctx: &egui::Context, key: &str, meta: &Attachment) -> Option<ImageState> {
        if meta.thumb.is_empty() {
            return None;
        }
        let bytes = self.thumbs.entry(meta.hash).or_insert_with(|| meta.thumb.as_slice().into()).clone();
        Some(self.store.get(ctx, &format!("{key}@thumb"), &ImageSource::Bytes(bytes), THUMB_TEX))
    }

    pub fn clear(&mut self) {
        self.store.clear();
        self.thumbs.clear();
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// An attachment's shape as its sender described it; square when that makes no sense.
fn aspect(meta: &Attachment) -> f32 {
    if meta.width == 0 || meta.height == 0 { 1.0 } else { meta.width as f32 / meta.height as f32 }
}

/// Where each of a message's pictures goes in at most `max_w`: one keeps its shape,
/// several form rows of two or three. Relative to the top left; the last value is
/// the size they take.
pub fn grid(items: &[&Attachment], max_w: f32) -> (Vec<Rect>, Vec2) {
    if let [one] = items {
        let a = aspect(one).clamp(0.6, 2.4);
        let w = max_w.min(300.0).min(300.0 * a).max(150.0_f32.min(max_w));
        let size = vec2(w, w / a).floor();
        return (vec![Rect::from_min_size(egui::Pos2::ZERO, size)], size);
    }
    let w = max_w.min(300.0);
    let n = items.len();
    // Rows of three, with rows of two first so that none is left with one.
    let twos = match n % 3 {
        0 => 0,
        1 => 2,
        _ => 1,
    };
    let mut rects = Vec::with_capacity(n);
    let mut y = 0.0;
    while rects.len() < n {
        let cols = if rects.len() < twos * 2 { 2 } else { 3 };
        let cell_w = (w - GAP * (cols as f32 - 1.0)) / cols as f32;
        let cell_h = if cols == 2 { cell_w * 0.8 } else { cell_w }.floor();
        for c in 0..cols.min(n - rects.len()) {
            rects.push(Rect::from_min_size(pos2(c as f32 * (cell_w + GAP), y), vec2(cell_w, cell_h)));
        }
        y += cell_h + GAP;
    }
    (rects, vec2(w, y - GAP))
}

/// The part of a `size` picture that fills `cell` without stretching.
pub fn cover_uv(size: Vec2, cell: Vec2) -> Rect {
    if size.min_elem() <= 0.0 || cell.min_elem() <= 0.0 {
        return Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    }
    let (a, b) = (size.x / size.y, cell.x / cell.y);
    let part = if a > b { vec2(b / a, 1.0) } else { vec2(1.0, a / b) };
    Rect::from_center_size(pos2(0.5, 0.5), part)
}

pub fn paint_picture(p: &egui::Painter, rect: Rect, radius: CornerRadius, texture: TextureId, uv: Rect) {
    p.add(egui::epaint::RectShape::filled(rect, radius, Color32::WHITE).with_texture(texture, uv));
}

/// What a click on a cell does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellAction {
    Open,
    Download,
    Cancel,
}

pub fn cell_action(state: &FileState) -> CellAction {
    match state {
        FileState::Ready(_) => CellAction::Open,
        FileState::Remote | FileState::Failed(_) => CellAction::Download,
        FileState::Waiting | FileState::Downloading { .. } => CellAction::Cancel,
    }
}

/// What to know about an attachment that isn't here.
pub fn state_tip(state: &FileState) -> Option<String> {
    Some(match state {
        FileState::Ready(_) => return None,
        FileState::Remote => "Download".into(),
        FileState::Waiting => {
            "Waiting for someone who has it to be online. Downloads also pause during a call. Click to cancel.".into()
        }
        FileState::Downloading { .. } => "Downloading. Click to cancel.".into(),
        FileState::Failed(e) => format!("{}\nClick to try again.", text::one_liner(e)),
    })
}

/// How much of a download is here, `0..=1`.
pub fn progress(received: u64, size: u64) -> f32 {
    (received as f64 / size.max(1) as f64).clamp(0.0, 1.0) as f32
}

/// One picture or video of a message, filling `rect`.
pub fn cell(
    ui: &mut Ui,
    pal: &Palette,
    images: &mut Images,
    rect: Rect,
    radius: CornerRadius,
    att: &AttachmentView,
    id: egui::Id,
) -> Response {
    let resp = ui.interact(rect, id, Sense::click());
    let action = cell_action(&att.state);
    let kind = text::kind_word(att.meta.kind);
    let label = match action {
        CellAction::Open => format!("Open {}", kind.to_lowercase()),
        CellAction::Download => format!("Download {}", kind.to_lowercase()),
        CellAction::Cancel => format!("Cancel downloading {}", kind.to_lowercase()),
    };
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, &label));
    kit::cursor_hand(ui, &resp);
    let p = ui.painter();
    // Stands in for the picture while it loads.
    p.rect_filled(rect, radius, pal.raised);
    let picture = images.get(ui.ctx(), att, BUBBLE_TEX);
    match picture {
        Picture::Ready(tex, size) | Picture::Preview(tex, size) => paint_picture(p, rect, radius, tex, cover_uv(size, rect.size())),
        Picture::Loading | Picture::Broken => {
            let icon = file::kind_icon(att.meta.kind);
            if action == CellAction::Open && att.meta.kind == AttachmentKind::Image {
                let r = Rect::from_center_size(rect.center(), Vec2::splat(28.0));
                let icon = if matches!(picture, Picture::Broken) { Icon::Warning } else { icon };
                widgets::paint_icon(p, r, icon, pal.weak.gamma_multiply(0.7));
            }
        }
    }
    let hov = kit::hover_t(ui, id, resp.hovered() || resp.has_focus());
    if hov > 0.01 {
        p.rect_filled(rect, radius, Color32::from_black_alpha((28.0 * hov) as u8));
    }
    match &att.state {
        FileState::Ready(_) if att.meta.kind == AttachmentKind::Video => disc(ui, rect, Icon::Play, None, hov),
        FileState::Ready(_) => {}
        FileState::Remote => disc(ui, rect, Icon::Download, None, hov),
        FileState::Waiting => disc(ui, rect, if hov > 0.5 { Icon::Close } else { Icon::Clock }, None, hov),
        FileState::Downloading { received } => {
            disc(ui, rect, Icon::Close, Some(progress(*received, att.meta.size)), hov);
        }
        FileState::Failed(_) => disc(ui, rect, Icon::Refresh, None, hov),
    }
    if let Some(line) = tag_text(att, rect.width()) {
        tag(ui, pos2(rect.left() + 6.0, rect.top() + 6.0), &line);
    }
    if resp.has_focus() {
        p.rect_stroke(rect, radius, Stroke::new(2.0, pal.focus), StrokeKind::Inside);
    }
    match state_tip(&att.state) {
        Some(t) => resp.on_hover_text(t),
        None => resp,
    }
}

/// The small line on a cell: a clip's length, and a size while there's a download.
fn tag_text(att: &AttachmentView, width: f32) -> Option<String> {
    let length = (att.meta.kind == AttachmentKind::Video).then(|| text::clip_length(att.meta.duration_ms));
    let size = match &att.state {
        FileState::Ready(_) => None,
        FileState::Downloading { received } => {
            Some(format!("{:.0}%", progress(*received, att.meta.size) * 100.0))
        }
        FileState::Failed(_) => Some("Failed".to_string()),
        _ => Some(text::file_size(att.meta.size)),
    };
    match (length, size) {
        (Some(l), Some(s)) if width >= 130.0 => Some(format!("{l} · {s}")),
        (l, s) => s.or(l),
    }
}

/// White text on a dark pill, readable over any picture in both themes.
pub fn tag(ui: &Ui, at: egui::Pos2, line: &str) -> Rect {
    let p = ui.painter();
    let g = p.layout_no_wrap(line.to_owned(), FontId::proportional(11.0), Color32::WHITE);
    let r = Rect::from_min_size(at, g.size() + vec2(12.0, 5.0));
    p.rect_filled(r, CornerRadius::same(9), Color32::from_black_alpha(150));
    p.galley(r.min + vec2(6.0, 2.5), g, Color32::WHITE);
    r
}

/// The round button in the middle of a cell, with a progress ring around it.
fn disc(ui: &Ui, rect: Rect, icon: Icon, progress: Option<f32>, hov: f32) {
    let p = ui.painter();
    let d = (rect.size().min_elem() * 0.5).clamp(28.0, 46.0);
    let c = rect.center();
    p.circle_filled(c, d / 2.0, Color32::from_black_alpha((150.0 + 50.0 * hov) as u8));
    widgets::paint_icon(p, Rect::from_center_size(c, Vec2::splat(d * 0.42)), icon, Color32::WHITE);
    if let Some(done) = progress {
        ring(p, c, d / 2.0 - 3.0, done, Color32::WHITE);
    }
}

/// A circle filled clockwise from the top as far as `done` (`0..=1`).
pub fn ring(p: &egui::Painter, center: egui::Pos2, r: f32, done: f32, color: Color32) {
    p.circle_stroke(center, r, Stroke::new(2.5, color.gamma_multiply(0.25)));
    let n = 2 + (done * 40.0) as usize;
    let pts = (0..=n)
        .map(|i| {
            let a = std::f32::consts::TAU * done * i as f32 / n as f32;
            center + vec2(a.sin(), -a.cos()) * r
        })
        .collect();
    p.line(pts, Stroke::new(2.5, color));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn att(w: u32, h: u32) -> Attachment {
        Attachment {
            kind: AttachmentKind::Image,
            hash: [0; 32],
            size: 1,
            name: "a.png".into(),
            width: w,
            height: h,
            duration_ms: 0,
            thumb: vec![],
        }
    }

    #[test]
    fn grids_are_tidy_for_every_count() {
        let a = att(100, 100);
        for n in 2..=call_proto::chat::MAX_ATTACHMENTS {
            let items = vec![&a; n];
            for w in [180.0, 260.0, 400.0] {
                let (rects, size) = grid(&items, w);
                assert_eq!(rects.len(), n);
                let bounds = Rect::from_min_size(egui::Pos2::ZERO, size).expand(0.5);
                for (i, r) in rects.iter().enumerate() {
                    assert!(bounds.contains_rect(*r), "{n} at {w}: {r:?} outside {size:?}");
                    assert!(rects[..i].iter().all(|o| !o.shrink(0.5).intersects(r.shrink(0.5))));
                }
                // Every row reaches the right edge: no holes.
                for r in &rects {
                    let right = rects.iter().filter(|o| o.top() == r.top()).map(|o| o.right()).fold(0.0, f32::max);
                    assert!((right - size.x).abs() < 1.0, "{n} at {w}: row ends at {right}");
                }
            }
        }
    }

    #[test]
    fn a_single_picture_keeps_its_shape_within_reason() {
        let (_, s) = grid(&[&att(1600, 900)], 260.0);
        assert!((s.x / s.y - 16.0 / 9.0).abs() < 0.03 && s.x <= 260.0);
        for (w, h) in [(1, 60_000), (60_000, 1), (0, 0), (u32::MAX, u32::MAX)] {
            let (_, s) = grid(&[&att(w, h)], 260.0);
            assert!(s.x >= 150.0 && s.x <= 260.0 && s.y >= 60.0 && s.y <= 500.0, "{w}x{h}: {s:?}");
        }
    }

    #[test]
    fn cropping_is_centered_and_never_stretches() {
        let uv = cover_uv(vec2(200.0, 100.0), vec2(50.0, 50.0));
        assert!((uv.width() - 0.5).abs() < 1e-5 && uv.height() == 1.0 && uv.center() == pos2(0.5, 0.5));
        assert_eq!(cover_uv(Vec2::ZERO, vec2(5.0, 5.0)).size(), vec2(1.0, 1.0));
    }

    #[test]
    fn a_cell_does_what_its_state_calls_for() {
        assert_eq!(cell_action(&FileState::Remote), CellAction::Download);
        assert_eq!(cell_action(&FileState::Failed("x".into())), CellAction::Download);
        assert_eq!(cell_action(&FileState::Waiting), CellAction::Cancel);
        assert_eq!(cell_action(&FileState::Downloading { received: 1 }), CellAction::Cancel);
        assert_eq!(cell_action(&FileState::Ready("x".into())), CellAction::Open);
        // A peer's size can be anything.
        assert_eq!(progress(5, 0), 1.0);
        assert_eq!(progress(u64::MAX, 1), 1.0);
    }
}
