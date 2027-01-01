//! Files that are neither photos nor videos: the row that stands for one in a message, and
//! names cut so that what kind of file it is always shows.

use std::sync::Arc;

use call_proto::chat::{Attachment, AttachmentKind};
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Galley, Rect, Response, Role, Sense, Stroke, StrokeKind, Ui, Vec2,
    WidgetInfo, pos2, vec2,
};

use super::media::{self, CellAction};
use super::text;
use crate::attach::split_extension;
use crate::chat::{AttachmentView, FileState};
use crate::ui::kit::{self, Palette};
use crate::ui::widgets::{self, Icon};

pub const ROW_H: f32 = 52.0;
/// Width of a row where there is room; as wide as a grid of photos.
pub const ROW_W: f32 = 300.0;
const TILE: f32 = 36.0;

/// One line with a file's name. Where it doesn't fit, its middle goes: how it ends says
/// what kind of file it is.
pub fn name_line(p: &egui::Painter, name: &str, size: f32, color: Color32, width: f32) -> Arc<Galley> {
    let font = FontId::proportional(size);
    let whole = p.layout_no_wrap(name.to_owned(), font.clone(), color);
    if whole.size().x <= width {
        return whole;
    }
    let (stem, ext) = split_extension(name);
    let count = stem.chars().count();
    // With `chars` of the stem left, some of them from its end: versions and dates are there.
    let cut = |chars: usize| {
        let end = if ext.is_empty() { 0 } else { (chars / 3).min(6) };
        let start: String = stem.chars().take(chars - end).collect();
        let end: String = stem.chars().skip(count - end).collect();
        p.layout_no_wrap(format!("{}…{}{ext}", start.trim_end(), end.trim_start()), font.clone(), color)
    };
    // The most that fits. Widths of all lengths aren't needed, so it takes a few tries.
    let (mut fits, mut too_long) = (0, count + 1);
    while fits + 1 < too_long {
        let mid = (fits + too_long) / 2;
        if cut(mid).size().x <= width { fits = mid } else { too_long = mid }
    }
    match cut(fits) {
        g if g.size().x <= width => g,
        // Not even the extension.
        _ => p.layout_job(kit::one_line(&format!("…{ext}"), font, color, width)),
    }
}

/// The name to show for an attachment.
pub fn shown_name(meta: &Attachment) -> String {
    match text::one_liner(&meta.name) {
        name if name.is_empty() => text::kind_word(meta.kind).into(),
        name => name,
    }
}

pub fn kind_icon(kind: AttachmentKind) -> Icon {
    match kind {
        AttachmentKind::Image => Icon::Photo,
        AttachmentKind::Video => Icon::Film,
        AttachmentKind::File => Icon::File,
    }
}

/// The line under the name.
fn status(att: &AttachmentView) -> String {
    let size = text::file_size(att.meta.size);
    match &att.state {
        FileState::Ready(_) | FileState::Remote => size,
        FileState::Waiting => format!("Waiting · {size}"),
        FileState::Downloading { received } => {
            format!("{:.0}% of {size}", media::progress(*received, att.meta.size) * 100.0)
        }
        FileState::Failed(_) => format!("Failed · {size}"),
    }
}

/// One file of a message, filling `rect`.
pub fn row(ui: &mut Ui, pal: &Palette, rect: Rect, radius: CornerRadius, att: &AttachmentView, id: egui::Id) -> Response {
    let resp = ui.interact(rect, id, Sense::click());
    let name = shown_name(&att.meta);
    let status = status(att);
    let action = media::cell_action(&att.state);
    resp.widget_info(|| {
        let verb = match action {
            CellAction::Open => "Save",
            CellAction::Download => "Download",
            CellAction::Cancel => "Cancel downloading",
        };
        WidgetInfo::labeled(Role::Button, true, format!("{verb} {name}, {status}"))
    });
    kit::cursor_hand(ui, &resp);
    let hov = kit::hover_t(ui, id, resp.hovered() || resp.has_focus());
    let p = ui.painter();
    p.rect_filled(rect, radius, pal.text.gamma_multiply(0.05 + 0.05 * hov));

    let pad = (ROW_H - TILE) / 2.0;
    let tile = Rect::from_min_size(rect.min + Vec2::splat(pad), Vec2::splat(TILE));
    let icon = match &att.state {
        FileState::Ready(_) => Icon::File,
        FileState::Remote => Icon::Download,
        FileState::Waiting if hov < 0.5 => Icon::Clock,
        FileState::Waiting | FileState::Downloading { .. } => Icon::Close,
        FileState::Failed(_) => Icon::Refresh,
    };
    // Coral where a click brings the file here, quiet otherwise.
    let (fill, ink) = match action {
        CellAction::Download => (pal.accent, pal.on_accent),
        _ => (pal.text.gamma_multiply(0.09), pal.text),
    };
    p.rect_filled(tile, 10.0, fill);
    let mut icon_d = 20.0;
    if let FileState::Downloading { received } = &att.state {
        media::ring(p, tile.center(), TILE / 2.0 - 4.0, media::progress(*received, att.meta.size), pal.accent_text);
        icon_d = 12.0;
    }
    widgets::paint_icon(p, Rect::from_center_size(tile.center(), Vec2::splat(icon_d)), icon, ink);

    let x = tile.right() + 10.0;
    let mut right = rect.right() - 10.0;
    if action == CellAction::Open {
        // What a click does, faint until the pointer is here.
        let r = Rect::from_center_size(pos2(right - 8.0, rect.center().y), Vec2::splat(15.0));
        widgets::paint_icon(p, r, Icon::Download, kit::mix(pal.weak, pal.text, hov));
        right -= 26.0;
    }
    let top = name_line(p, &name, 13.5, pal.text, right - x);
    let color = if matches!(att.state, FileState::Failed(_)) { pal.stop_text } else { pal.weak };
    let bottom = p.layout_job(kit::one_line(&status, FontId::proportional(11.5), color, right - x));
    let y = rect.center().y - (top.size().y + bottom.size().y) / 2.0;
    let top_h = top.size().y;
    p.galley(pos2(x, y), top, pal.text);
    p.galley(pos2(x, y + top_h), bottom, color);
    if resp.has_focus() {
        p.rect_stroke(rect, radius, Stroke::new(2.0, pal.focus), StrokeKind::Inside);
    }
    let tip = media::state_tip(&att.state).unwrap_or_else(|| "Click to save it".into());
    resp.on_hover_text(format!("{name}\n{tip}"))
}

/// Left and right of the name in a chip: the icon, and the remove button in the corner.
const CHIP_PADS: [f32; 2] = [40.0, 30.0];
const CHIP_NAME: f32 = 12.5;

/// As wide as its name, within reason.
pub fn chip_width(p: &egui::Painter, name: &str) -> f32 {
    let g = p.layout_no_wrap(name.to_owned(), FontId::proportional(CHIP_NAME), Color32::PLACEHOLDER);
    (CHIP_PADS[0] + g.size().x.ceil() + CHIP_PADS[1]).clamp(124.0, 236.0)
}

/// A file going with the message being written, in the composer. `bytes`: its size.
pub fn chip(ui: &mut Ui, pal: &Palette, rect: Rect, name: &str, bytes: u64) {
    let p = ui.painter();
    let icon = Rect::from_center_size(pos2(rect.left() + 22.0, rect.center().y), Vec2::splat(22.0));
    widgets::paint_icon(p, icon, Icon::File, pal.weak);
    let x = rect.left() + CHIP_PADS[0];
    let w = rect.right() - CHIP_PADS[1] - x;
    let top = name_line(p, name, CHIP_NAME, pal.text, w);
    let size = if bytes > 0 { text::file_size(bytes) } else { "File".into() };
    let bottom = p.layout_job(kit::one_line(&size, FontId::proportional(11.0), pal.weak, w));
    let y = rect.center().y - (top.size().y + bottom.size().y) / 2.0;
    let top_h = top.size().y;
    p.galley(pos2(x, y), top, pal.text);
    p.galley(pos2(x, y + top_h), bottom, pal.weak);
}

/// Where a message's attachments go in at most `max_w`, in their order: photos and videos
/// as a grid, files as rows under it. Relative to the top left; the last value is the size
/// they take.
pub fn arrange(items: &[&Attachment], max_w: f32) -> (Vec<Rect>, Vec2) {
    let is_file = |a: &Attachment| a.kind == AttachmentKind::File;
    let pictures: Vec<&Attachment> = items.iter().copied().filter(|a| !is_file(a)).collect();
    if pictures.len() == items.len() {
        return media::grid(items, max_w);
    }
    let w = max_w.min(ROW_W);
    let (mut cells, mut y) = (Vec::new(), 0.0);
    if !pictures.is_empty() {
        let (rects, size) = media::grid(&pictures, w);
        cells = rects;
        if let [one] = cells.as_mut_slice() {
            // As wide as the rows; a tall one is cropped rather than left standing alone.
            *one = Rect::from_min_size(one.min, vec2(w, size.y.min(w)));
        }
        y = cells.iter().map(|r| r.bottom()).fold(0.0, f32::max) + media::GAP;
    }
    let mut cells = cells.into_iter();
    let rects = items
        .iter()
        .filter_map(|a| {
            if !is_file(a) {
                return cells.next();
            }
            let r = Rect::from_min_size(pos2(0.0, y), vec2(w, ROW_H));
            y = r.bottom() + media::GAP;
            Some(r)
        })
        .collect();
    (rects, vec2(w, y - media::GAP))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::chat::demo;

    fn ctx() -> egui::Context {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(Default::default(), |_| {});
        out.textures_delta.clear();
        ctx
    }

    #[test]
    fn a_cut_name_keeps_its_extension() {
        let ctx = ctx();
        let p = ctx.debug_painter();
        let line = |name: &str, w: f32| {
            let g = name_line(&p, name, 13.5, Color32::WHITE, w);
            assert!(g.size().x <= w, "{name} at {w}: {}", g.size().x);
            g.text().to_string()
        };
        assert_eq!(line("notes.pdf", 200.0), "notes.pdf");
        for w in [60.0, 90.0, 140.0, 200.0] {
            let cut = line("holiday-photo.jpg and then a good deal more.exe", w);
            assert!(cut.contains('…') && cut.ends_with(".exe"), "{cut} at {w}");
        }
        let cut = line("holiday-photo.jpg and then a good deal more.exe", 200.0);
        assert!(cut.starts_with("holiday-photo") && cut.ends_with("more.exe"), "{cut}");
        // Windows runs some with long extensions too.
        assert!(line("holiday-photo-of-us.jpg.settingcontent-ms", 190.0).ends_with(".settingcontent-ms"));
        // Without one, the start is what there is.
        assert!(line(&"word ".repeat(30), 100.0).starts_with("word"));
        line(&format!("a.{}", "W".repeat(20)), 30.0);
        line("", 30.0);
    }

    #[test]
    fn files_go_in_rows_under_the_photos() {
        let photo = demo::photo(1, 900, 1600, demo::ready()).meta;
        let file = demo::file(2, "a.pdf", 5, demo::ready()).meta;
        for w in [180.0, 300.0, 430.0] {
            for items in [vec![&file], vec![&file, &photo, &file], vec![&photo, &file, &photo, &photo], vec![&file; 10]] {
                let (rects, size) = arrange(&items, w);
                assert_eq!(rects.len(), items.len());
                let bounds = Rect::from_min_size(egui::Pos2::ZERO, size).expand(0.5);
                let lowest = |kind| {
                    items.iter().zip(&rects).filter(move |(a, _)| a.kind == kind).map(|(_, r)| r)
                };
                for (i, r) in rects.iter().enumerate() {
                    assert!(bounds.contains_rect(*r), "{r:?} outside {size:?}");
                    assert!(rects[..i].iter().all(|o| !o.shrink(0.5).intersects(r.shrink(0.5))));
                }
                for f in lowest(AttachmentKind::File) {
                    assert_eq!((f.width(), f.height()), (w.min(ROW_W), ROW_H));
                    assert!(lowest(AttachmentKind::Image).all(|p| p.bottom() < f.top()));
                }
                let end = rects.iter().map(|r| r.bottom()).fold(0.0, f32::max);
                assert!((end - size.y).abs() < 0.5, "{end} {size:?}");
            }
        }
    }
}
