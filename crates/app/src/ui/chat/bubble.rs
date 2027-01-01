//! One message: laid out relative to its row's top left, then painted. Split so the
//! list can measure a message without drawing it.

use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use call_proto::chat::{Attachment, AttachmentKind, BlobHash, MessageId, ReplyRef};
use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::text_selection::LabelSelectionState;
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Galley, Pos2, Rect, Role, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
    WidgetInfo, pos2, vec2,
};

use super::media::{self, CellAction, Images};
use super::thread::Row;
use super::{file, text};
use crate::chat::{AttachmentView, Conversation, ConversationId, Delivery, FileState, Message, MessageBody};
use crate::ui::kit::{self, Palette, Tone};
use crate::ui::widgets::{self, Icon};

/// Room on both sides of the list.
pub const SIDE: f32 = 14.0;
/// Widest a bubble gets in a big window.
const MAX_W: f32 = 440.0;
const PAD: Vec2 = vec2(11.0, 7.0);
/// Padding around pictures and files, tighter than around text.
const MEDIA_PAD: f32 = 4.0;
const AVATAR_D: f32 = 28.0;
/// Next to a bubble, for the reply button that shows on hover.
const ACTION_W: f32 = 36.0;
const RADIUS: u8 = 16;
/// Corners where bubbles of one person meet.
const JOINED_RADIUS: u8 = 6;
const QUOTE_H: f32 = 42.0;
const TEXT_SIZE: f32 = 14.0;

/// What everything in a conversation is drawn with.
pub struct Look<'a> {
    pub pal: &'a Palette,
    pub conv: &'a Conversation,
    pub my_id: &'a str,
}

impl Look<'_> {
    fn group(&self) -> bool {
        matches!(self.conv.id, ConversationId::Group(_))
    }

    /// Who a quote is from.
    pub fn author_name(&self, id: &str) -> String {
        if id == self.my_id {
            return "You".into();
        }
        let member = self.conv.members.iter().find(|m| m.id == id).map(|m| m.name.as_str());
        let past = || self.conv.messages.iter().find(|m| m.author == id).map(|m| m.author_name.as_str());
        text::one_liner(member.or_else(past).unwrap_or("Someone"))
    }
}

/// A person's color as text on a bubble.
pub fn name_color(pal: &Palette, id: &str) -> Color32 {
    let c = widgets::avatar_color(id);
    if pal.dark { kit::mix(c, Color32::WHITE, 0.5) } else { kit::mix(c, Color32::BLACK, 0.2) }
}

/// Ours are tinted with the accent; others' with the color of their avatar, as their
/// tile is at home and in a call.
pub fn bubble_fill(pal: &Palette, mine: bool, author: &str) -> Color32 {
    let (tint, t) = match (mine, pal.dark) {
        (true, false) => (pal.accent, 0.15),
        (true, true) => (pal.accent, 0.26),
        (false, false) => (widgets::avatar_color(author), 0.10),
        (false, true) => (widgets::avatar_color(author), 0.17),
    };
    kit::mix(pal.surface, tint, t)
}

type Line = (Pos2, Arc<Galley>);

struct Link {
    bytes: Range<usize>,
    chars: Range<usize>,
}

/// A message's text as it's shown, and the links in it.
pub struct Body {
    text: String,
    links: Vec<Link>,
}

impl Body {
    fn new(msg: &Message) -> Self {
        let text = match &msg.body {
            MessageBody::User { text, .. } => text::clean(text.trim_end()).into_owned(),
            MessageBody::System(line) => text::one_liner(line),
        };
        let (mut bytes, mut chars) = (0, 0);
        let links = text::find_links(&text)
            .into_iter()
            .map(|r| {
                let start = chars + text[bytes..r.start].chars().count();
                chars = start + text[r.clone()].chars().count();
                bytes = r.end;
                Link { bytes: r, chars: start..chars }
            })
            .collect();
        Self { text, links }
    }

    fn url(&self, link: &Link) -> String {
        self.text[link.bytes.clone()].to_string()
    }
}

/// The bodies of a conversation's messages seen so far: what a message says doesn't
/// change, so it's gone through once instead of every frame.
#[derive(Default)]
pub struct Bodies(HashMap<MessageId, Body>);

impl Bodies {
    pub fn of(&mut self, msg: &Message) -> &Body {
        self.0.entry(msg.id).or_insert_with(|| Body::new(msg))
    }
}

struct Quote {
    rect: Rect,
    name: Line,
    body: Line,
    icon: Option<(Rect, Icon)>,
    color: Color32,
    id: MessageId,
}

struct Meta {
    rect: Rect,
    time: Arc<Galley>,
    icon: Option<Icon>,
    /// Drawn on the picture instead of on the bubble.
    on_picture: bool,
}

struct Bubble {
    rect: Rect,
    avatar: Option<Pos2>,
    name: Option<Line>,
    quote: Option<Quote>,
    /// Where each attachment goes.
    media: Vec<Rect>,
    text: Option<Line>,
    meta: Meta,
}

pub struct Layout {
    pub height: f32,
    day: Option<Line>,
    system: Option<Line>,
    bubble: Option<Bubble>,
}

/// Place everything in a message's row, `width` wide.
pub fn lay_out(p: &egui::Painter, look: &Look, msg: &Message, body: &Body, row: &Row, width: f32) -> Layout {
    let pal = look.pal;
    let mut y = 0.0;
    let day = row.day.as_ref().map(|d| {
        let g = p.layout_no_wrap(d.clone(), FontId::proportional(11.5), pal.weak);
        let at = pos2((width - g.size().x) / 2.0, 14.0);
        y = at.y + g.size().y + 8.0;
        (at, g)
    });
    let (attachments, reply_to) = match &msg.body {
        MessageBody::User { attachments, reply_to, .. } => (attachments, reply_to),
        MessageBody::System(_) => {
            let job = centered(&body.text, FontId::proportional(12.0), pal.weak, width - 48.0);
            let g = p.layout_job(job);
            let h = g.size().y;
            return Layout { height: y + h + 14.0, day, system: Some((pos2(width / 2.0, y + 7.0), g)), bubble: None };
        }
    };
    let theirs_in_group = look.group() && !msg.mine;
    let gutter = if theirs_in_group { AVATAR_D + 8.0 } else { 0.0 };
    y += if row.first { 8.0 } else { 3.0 };

    let max_bubble = (width - gutter - ACTION_W).min(MAX_W);
    let max_inner = max_bubble - 2.0 * PAD.x;
    let refs: Vec<_> = attachments.iter().map(|a| &a.meta).collect();
    let shown = (!refs.is_empty()).then(|| file::arrange(&refs, max_bubble - 2.0 * MEDIA_PAD));
    // Text under pictures and files is as wide as they are.
    let max_inner = shown.as_ref().map_or(max_inner, |(_, s)| s.x + 2.0 * (MEDIA_PAD - PAD.x));

    let text_g = (!body.text.is_empty()).then(|| p.layout_job(text_job(pal, body, max_inner)));
    let name = (theirs_in_group && row.first).then(|| {
        let color = name_color(pal, &msg.author);
        p.layout_job(kit::one_line(&text::one_liner(&msg.author_name), FontId::proportional(12.5), color, max_inner))
    });

    let mut when = text::time_of_day(msg.sent_at_ms);
    let icon = match msg.delivery {
        _ if !msg.mine => None,
        Delivery::Waiting => Some(Icon::Clock),
        Delivery::Partial { delivered, total } => {
            when = format!("{when} · {delivered}/{total}");
            Some(Icon::Check)
        }
        Delivery::Delivered => Some(Icon::Check),
    };
    let only_pictures = refs.iter().all(|a| a.kind != AttachmentKind::File);
    let on_picture = text_g.is_none() && shown.is_some() && only_pictures;
    let time = p.layout_no_wrap(when, FontId::proportional(10.5), Color32::PLACEHOLDER);
    let meta_size = vec2(time.size().x + if icon.is_some() { 15.0 } else { 0.0 }, time.size().y);

    // The time goes after the last line of text when it fits there.
    let mut inner_w: f32 = name.as_ref().map_or(0.0, |g| g.size().x);
    let mut meta_on_own_line = false;
    if let Some(g) = &text_g {
        let last = g.rows.last().map_or(0.0, |r| r.rect().right());
        let joined = last + 10.0 + meta_size.x;
        meta_on_own_line = joined > max_inner;
        inner_w = inner_w.max(g.size().x).max(if meta_on_own_line { meta_size.x } else { joined });
    } else if shown.is_none() {
        inner_w = inner_w.max(meta_size.x);
    }
    let quote_parts = reply_to.as_ref().map(|r| quote_lines(p, look, r, max_inner - 20.0));
    if let Some((n, b, icon)) = &quote_parts {
        let w = n.size().x.max(b.size().x + if icon.is_some() { 18.0 } else { 0.0 });
        inner_w = inner_w.max((w + 20.0).max(120.0_f32.min(max_inner)));
    }
    if let Some((_, s)) = &shown {
        inner_w = s.x + 2.0 * (MEDIA_PAD - PAD.x);
    }
    let bubble_w = (inner_w + 2.0 * PAD.x).ceil();
    let left = if msg.mine { width - bubble_w } else { gutter };
    let top = y;
    let x = left + PAD.x;
    y += PAD.y;
    let name = name.map(|g| {
        let at = pos2(x, y);
        y += g.size().y + 2.0;
        (at, g)
    });
    let quote = quote_parts.zip(reply_to.as_ref()).map(|((n, b, icon), r)| {
        let rect = Rect::from_min_size(pos2(x, y + 1.0), vec2(inner_w, QUOTE_H));
        y += QUOTE_H + 6.0;
        let tx = rect.left() + 11.0;
        let by = rect.bottom() - 5.0 - b.size().y;
        let icon_r = Rect::from_center_size(pos2(tx + 6.5, by + b.size().y / 2.0), Vec2::splat(13.0));
        Quote {
            rect,
            name: (pos2(tx, rect.top() + 4.0), n),
            body: (pos2(tx + if icon.is_some() { 18.0 } else { 0.0 }, by), b),
            icon: icon.map(|i| (icon_r, i)),
            color: if r.author == look.my_id { pal.accent_text } else { name_color(pal, &r.author) },
            id: r.id,
        }
    });
    let mut cells = Vec::new();
    if let Some((rects, size)) = shown {
        if name.is_none() && quote.is_none() {
            y = top + MEDIA_PAD;
        }
        let at = vec2(left + MEDIA_PAD, y);
        cells = rects.into_iter().map(|r| r.translate(at)).collect();
        y += size.y + if text_g.is_some() { 6.0 } else { MEDIA_PAD };
        // Under files there is no picture to put the time on.
        meta_on_own_line |= text_g.is_none() && !on_picture;
    }
    let text = text_g.map(|g| {
        let at = pos2(x, y);
        y += g.size().y;
        (at, g)
    });
    let right = left + bubble_w;
    let meta_rect = if on_picture {
        Rect::from_min_size(pos2(right - MEDIA_PAD - 12.0 - meta_size.x, y - MEDIA_PAD - 10.0 - meta_size.y), meta_size)
    } else {
        if meta_on_own_line {
            y += meta_size.y + 1.0;
        }
        Rect::from_min_size(pos2(right - PAD.x - meta_size.x, y - meta_size.y), meta_size)
    };
    if !on_picture {
        y += PAD.y;
    }
    let rect = Rect::from_min_max(pos2(left, top), pos2(right, y));
    let avatar = (theirs_in_group && row.last).then(|| pos2(AVATAR_D / 2.0, rect.bottom() - AVATAR_D / 2.0));
    let meta = Meta { rect: meta_rect, time, icon, on_picture };
    Layout {
        height: y,
        day,
        system: None,
        bubble: Some(Bubble { rect, avatar, name, quote, media: cells, text, meta }),
    }
}

fn centered(text: &str, font: FontId, color: Color32, width: f32) -> LayoutJob {
    let mut job = LayoutJob::simple(text.to_owned(), font, color, width.max(40.0));
    job.halign = egui::Align::Center;
    job
}

fn text_job(pal: &Palette, body: &Body, width: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = width.max(20.0);
    let plain = TextFormat::simple(FontId::proportional(TEXT_SIZE), pal.text);
    let mut link_format = TextFormat::simple(FontId::proportional(TEXT_SIZE), pal.accent_text);
    link_format.underline = Stroke::new(1.0, pal.accent_text.gamma_multiply(0.6));
    let mut at = 0;
    for link in &body.links {
        job.append(&body.text[at..link.bytes.start], 0.0, plain.clone());
        job.append(&body.text[link.bytes.clone()], 0.0, link_format.clone());
        at = link.bytes.end;
    }
    job.append(&body.text[at..], 0.0, plain);
    job
}

/// The name and the excerpt of a quoted message, and an icon for its attachment.
pub fn quote_lines(
    p: &egui::Painter,
    look: &Look,
    reply: &ReplyRef,
    width: f32,
) -> (Arc<Galley>, Arc<Galley>, Option<Icon>) {
    let pal = look.pal;
    let color = if reply.author == look.my_id { pal.accent_text } else { name_color(pal, &reply.author) };
    let name = p.layout_job(kit::one_line(
        &look.author_name(&reply.author),
        FontId::proportional(12.0),
        color,
        width,
    ));
    let icon = reply.attachment.map(file::kind_icon);
    let excerpt = text::one_liner(&reply.excerpt);
    let line = match reply.attachment {
        Some(kind) if excerpt.is_empty() => text::kind_word(kind).to_string(),
        _ => excerpt,
    };
    let w = width - if icon.is_some() { 18.0 } else { 0.0 };
    let body = match reply.attachment {
        // Most likely its name.
        Some(AttachmentKind::File) => file::name_line(p, &line, 12.5, pal.weak, w),
        _ => p.layout_job(kit::one_line(&line, FontId::proportional(12.5), pal.weak, w)),
    };
    (name, body, icon)
}

/// What the user asked for in a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Reply(MessageId),
    JumpTo(MessageId),
    /// Show an attachment (by index) in the viewer.
    View(MessageId, usize),
    Download(BlobHash),
    CancelDownload(BlobHash),
    SaveAs(PathBuf, Attachment),
    CopyFile(PathBuf, Attachment),
    CopyText(String),
    OpenLink(String),
    Delete(MessageId),
}

/// State shared by the messages on screen.
pub struct Paint<'a> {
    pub images: &'a mut Images,
    pub acts: &'a mut Vec<Act>,
    /// The message whose "Delete" was clicked once.
    pub confirm_delete: &'a mut Option<MessageId>,
    /// Some message's menu is open.
    pub menu_open: bool,
    /// A file is being saved or copied; another has to wait.
    pub file_busy: bool,
    /// Messages that are loaded, so quotes of others aren't offered as links.
    pub loaded: &'a dyn Fn(&MessageId) -> bool,
}

/// Draw a laid-out message with its row's top left at `origin`. `glow` (0..1) lights
/// it up after a jump.
#[allow(clippy::too_many_arguments)]
pub fn paint(
    ui: &mut Ui,
    look: &Look,
    px: &mut Paint,
    msg: &Message,
    body: &Body,
    row: &Row,
    layout: Layout,
    origin: Pos2,
    width: f32,
    glow: f32,
) {
    let pal = look.pal;
    let at = origin.to_vec2();
    if let Some((pos, g)) = layout.day {
        let r = Rect::from_min_size(pos + at, g.size());
        ui.painter().rect_filled(r.expand2(vec2(10.0, 3.0)), 10.0, pal.raised.gamma_multiply(0.7));
        ui.painter().galley(r.min, g, pal.weak);
    }
    if let Some((pos, g)) = layout.system {
        ui.painter().galley(pos + at, g, pal.weak);
    }
    let Some(b) = layout.bubble else { return };
    let attachments = match &msg.body {
        MessageBody::User { attachments, .. } => attachments,
        MessageBody::System(_) => return,
    };
    let rect = b.rect.translate(at);
    let id = ui.scope_id();

    // Under everything else, so text and pictures on it get their own clicks.
    let mut resp = ui.interact(rect, id.with("bubble"), Sense::click());
    let who = if msg.mine { "You".to_string() } else { text::one_liner(&msg.author_name) };
    resp.widget_info(|| {
        let what = if body.text.is_empty() {
            text::attachments_label(attachments)
        } else {
            body.text.clone()
        };
        WidgetInfo::labeled(Role::Label, true, format!("{who}, {}: {what}", text::time_of_day(msg.sent_at_ms)))
    });

    let p = ui.painter().clone();
    let small = |joined: bool| if joined { JOINED_RADIUS } else { RADIUS };
    let radius = if msg.mine {
        CornerRadius { nw: RADIUS, sw: RADIUS, ne: small(!row.first), se: small(!row.last) }
    } else {
        CornerRadius { ne: RADIUS, se: RADIUS, nw: small(!row.first), sw: small(!row.last) }
    };
    let fill = bubble_fill(pal, msg.mine, &msg.author);
    let edge = if msg.mine { kit::mix(pal.border, pal.accent, 0.25) } else { pal.border };
    p.rect(rect, radius, fill, Stroke::new(1.0, edge), StrokeKind::Inside);
    if glow > 0.01 {
        let c = pal.accent_text.gamma_multiply(glow);
        p.rect_stroke(rect, radius, Stroke::new(2.0, c), StrokeKind::Outside);
    }
    if resp.has_focus() {
        kit::focus_ring_inset(ui, pal, rect, radius);
    }
    if let Some(c) = b.avatar {
        kit::paint_avatar(&p, c + at, AVATAR_D, &msg.author_name, &msg.author, 0.0, pal.go_text);
        ui.interact(Rect::from_center_size(c + at, Vec2::splat(AVATAR_D)), id.with("avatar"), Sense::hover())
            .on_hover_text(&who);
    }
    if let Some((pos, g)) = b.name {
        p.galley(pos + at, g, pal.text);
    }
    if let Some(q) = b.quote {
        let r = q.rect.translate(at);
        let can_jump = (px.loaded)(&q.id);
        let sense = if can_jump { Sense::click() } else { Sense::hover() };
        let qr = ui.interact(r, id.with("quote"), sense);
        qr.widget_info(|| WidgetInfo::labeled(Role::Button, can_jump, format!("Show the quoted message from {}", q.name.1.text())));
        let hov = if can_jump { kit::hover_t(ui, qr.id, qr.hovered() || qr.has_focus()) } else { 0.0 };
        paint_quote(&p, pal, r, q.color, hov);
        p.galley(q.name.0 + at, q.name.1, pal.text);
        p.galley(q.body.0 + at, q.body.1, pal.weak);
        if let Some((ir, icon)) = q.icon {
            widgets::paint_icon(&p, ir.translate(at), icon, pal.weak);
        }
        if can_jump {
            kit::cursor_hand(ui, &qr);
            if qr.clicked() {
                px.acts.push(Act::JumpTo(q.id));
            }
        } else {
            qr.on_hover_text("The original isn't loaded here.");
        }
    }

    // The attachment the menu is about: the one right-clicked, else the first.
    let target_id = id.with("menu_target");
    for (i, (r, att)) in b.media.iter().zip(attachments).enumerate() {
        let (r, radius, id) = (r.translate(at), cell_radius(&b.media, i), id.with(("cell", i)));
        let is_file = att.meta.kind == AttachmentKind::File;
        let cr = if is_file {
            file::row(ui, pal, r, radius, att, id)
        } else {
            media::cell(ui, pal, px.images, r, radius, att, id)
        };
        if cr.clicked() {
            px.acts.push(match (media::cell_action(&att.state), &att.state) {
                // Files aren't opened from here: what they do is for the user to judge.
                (CellAction::Open, FileState::Ready(path)) if is_file => Act::SaveAs(path.clone(), att.meta.clone()),
                (CellAction::Open, _) => Act::View(msg.id, i),
                (CellAction::Download, _) => Act::Download(att.meta.hash),
                (CellAction::Cancel, _) => Act::CancelDownload(att.meta.hash),
            });
        }
        if cr.secondary_clicked() {
            ui.data_mut(|d| d.insert_temp(target_id, i));
            resp |= cr;
        }
    }
    if let Some((pos, g)) = b.text {
        let pos = pos + at;
        let sense = Sense::click_and_drag() - Sense::FOCUSABLE;
        let tr = ui.interact(Rect::from_min_size(pos, g.size()), id.with("text"), sense);
        let over = tr.hover_pos().and_then(|m| link_at(&g, &body.links, m - pos));
        LabelSelectionState::label_text_selection(ui, &tr, pos, g, pal.text, Stroke::NONE);
        if let Some(link) = over {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            if tr.clicked() {
                px.acts.push(Act::OpenLink(body.url(link)));
            }
        }
        if tr.secondary_clicked() {
            resp |= tr;
        }
    }
    paint_meta(ui, look, msg, &b.meta, at, id);

    // Reply shows next to the bubble when the pointer or the keyboard is on the message.
    if !look.conv.left {
        let strip = Rect::from_min_max(pos2(origin.x, rect.top()), pos2(origin.x + width, rect.bottom()));
        let reply_focused = ui.data(|d| d.get_temp::<egui::Id>(id.with("reply_id"))).is_some_and(|i| {
            ui.memory(|m| m.has_focus(i))
        });
        let over = ui.rect_contains_pointer(strip) && ui.ctx().dragged_id().is_none();
        let t = kit::bool_t(ui, id.with("hover"), over || resp.has_focus() || reply_focused, 0.1);
        if t > 0.02 {
            let cx = if msg.mine { rect.left() - 18.0 } else { rect.right() + 18.0 };
            let r = Rect::from_center_size(pos2(cx, rect.center().y), Vec2::splat(26.0));
            let mut child = ui.new_child(UiBuilder::new().id_salt("reply").max_rect(r));
            child.multiply_opacity(t);
            let rr = kit::round(&mut child, pal, Icon::Reply, Tone::Ghost, 26.0, "Reply", 0.0);
            ui.data_mut(|d| d.insert_temp(id.with("reply_id"), rr.id));
            if rr.clicked() {
                px.acts.push(Act::Reply(msg.id));
            }
        }
    }
    menu(look, px, msg, body, attachments, &resp, target_id);
}

/// The corners of the attachments follow the bubble's; where they meet they're tight.
fn cell_radius(cells: &[Rect], i: usize) -> CornerRadius {
    let all = cells.iter().copied().reduce(Rect::union).unwrap_or(Rect::NOTHING);
    let r = cells[i];
    let (l, t) = ((r.left() - all.left()).abs() < 1.0, (r.top() - all.top()).abs() < 1.0);
    let (rt, b) = ((r.right() - all.right()).abs() < 1.0, (r.bottom() - all.bottom()).abs() < 1.0);
    let c = |outer: bool| if outer { RADIUS - MEDIA_PAD as u8 } else { 3 };
    CornerRadius { nw: c(l && t), ne: c(rt && t), sw: c(l && b), se: c(rt && b) }
}

/// The tinted box with a bar on its left that a quoted message sits in.
pub fn paint_quote(p: &egui::Painter, pal: &Palette, r: Rect, color: Color32, hov: f32) {
    let radius = CornerRadius::same(7);
    p.rect_filled(r, radius, kit::mix(color, pal.surface, 0.2).gamma_multiply(0.10 + 0.08 * hov));
    let bar = Rect::from_min_size(r.min, vec2(3.0, r.height()));
    p.rect_filled(bar, CornerRadius { nw: 7, sw: 7, ne: 0, se: 0 }, color);
}

fn link_at<'a>(g: &Galley, links: &'a [Link], at: Vec2) -> Option<&'a Link> {
    let inside = g.rows.iter().any(|r| r.rect().contains(at.to_pos2()));
    let i = g.cursor_from_pos(at).index.0;
    links.iter().find(|l| inside && l.chars.contains(&i))
}

fn paint_meta(ui: &Ui, look: &Look, msg: &Message, meta: &Meta, at: Vec2, id: egui::Id) {
    let pal = look.pal;
    let r = meta.rect.translate(at);
    let p = ui.painter();
    let color = if meta.on_picture { Color32::WHITE } else { pal.weak };
    if meta.on_picture {
        p.rect_filled(r.expand2(vec2(6.0, 2.5)), 9.0, Color32::from_black_alpha(150));
    }
    p.galley(r.min, meta.time.clone(), color);
    if let Some(icon) = meta.icon {
        let c = pos2(r.right() - 5.5, r.center().y);
        // A check only turns green once everyone has it.
        let color = match msg.delivery {
            Delivery::Delivered if !meta.on_picture => pal.go_text,
            _ => color,
        };
        widgets::paint_icon(p, Rect::from_center_size(c, Vec2::splat(11.0)), icon, color);
    }
    let day = text::day_label(text::local_day(msg.sent_at_ms), text::local_day(text::now_ms()));
    let mut tip = format!("{day}, {}", text::time_of_day(msg.sent_at_ms));
    if msg.mine {
        tip = format!("{}\n{tip}", text::delivery_tip(msg.delivery, look.conv));
    }
    ui.interact(r.expand(3.0), id.with("meta"), Sense::hover()).on_hover_text(tip);
}

fn menu(
    look: &Look,
    px: &mut Paint,
    msg: &Message,
    body: &Body,
    attachments: &[AttachmentView],
    resp: &egui::Response,
    target_id: egui::Id,
) {
    let pal = look.pal;
    let file_busy = px.file_busy;
    let open = kit::show_context_menu(resp, pal, 210.0, |ui| {
        let mut pick = |ui: &mut Ui, icon: Icon, label: &str, act: Act| {
            if kit::menu_item(ui, pal, Some(icon), label, pal.text).clicked() {
                px.acts.push(act);
                ui.close();
            }
        };
        if !look.conv.left {
            pick(ui, Icon::Reply, "Reply", Act::Reply(msg.id));
        }
        if !body.text.is_empty() {
            pick(ui, Icon::Copy, "Copy text", Act::CopyText(body.text.clone()));
        }
        if let Some(link) = body.links.first() {
            pick(ui, Icon::Copy, "Copy link", Act::CopyText(body.url(link)));
        }
        let target = ui.data(|d| d.get_temp::<usize>(target_id)).unwrap_or(0);
        if let Some(att) = attachments.get(target).or(attachments.first()) {
            let i = target.min(attachments.len() - 1);
            let kind = text::kind_word(att.meta.kind).to_lowercase();
            match &att.state {
                FileState::Ready(path) => {
                    if let Some(show) = match att.meta.kind {
                        AttachmentKind::Image => Some(Icon::Photo),
                        AttachmentKind::Video => Some(Icon::Play),
                        AttachmentKind::File => None,
                    } {
                        pick(ui, show, &format!("Open {kind}"), Act::View(msg.id, i));
                    }
                    ui.add_enabled_ui(!file_busy, |ui| {
                        pick(ui, Icon::Copy, &format!("Copy {kind}"), Act::CopyFile(path.clone(), att.meta.clone()));
                        pick(ui, Icon::Download, "Save as…", Act::SaveAs(path.clone(), att.meta.clone()));
                    });
                }
                state => match media::cell_action(state) {
                    CellAction::Cancel => {
                        pick(ui, Icon::Close, "Cancel download", Act::CancelDownload(att.meta.hash));
                    }
                    _ => pick(ui, Icon::Download, &format!("Download {kind}"), Act::Download(att.meta.hash)),
                },
            }
        }
        kit::menu_separator(ui, pal);
        let sure = *px.confirm_delete == Some(msg.id);
        let label = if sure { "Click again to delete" } else { "Delete for me" };
        let del = kit::menu_item(ui, pal, Some(Icon::Trash), label, pal.stop_text)
            .on_hover_text("Only from this device. Others keep it.");
        if del.clicked() {
            if sure {
                px.acts.push(Act::Delete(msg.id));
                *px.confirm_delete = None;
                ui.close();
            } else {
                *px.confirm_delete = Some(msg.id);
            }
        }
    });
    px.menu_open |= open.is_some();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::kit::{DARK, LIGHT};

    fn contrast(a: Color32, b: Color32) -> f32 {
        let lum = |c: Color32| {
            let f = |v: u8| {
                let v = v as f32 / 255.0;
                if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
        };
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn text_on_bubbles_is_readable_in_every_color() {
        for pal in [LIGHT, DARK] {
            let dark = pal.dark;
            for id in ["a", "b", "c", "d", "e", "f", "alice", "bob", "carol", "dave", "eve", "frank"] {
                for mine in [true, false] {
                    let fill = bubble_fill(&pal, mine, id);
                    assert!(contrast(pal.text, fill) >= 7.0, "text, dark={dark} {id}");
                    assert!(contrast(pal.weak, fill) >= 4.0, "time, dark={dark} {id} {}", contrast(pal.weak, fill));
                    assert!(contrast(pal.accent_text, fill) >= 4.0, "link, dark={dark} {id} {}", contrast(pal.accent_text, fill));
                }
                let c = contrast(name_color(&pal, id), bubble_fill(&pal, false, id));
                assert!(c >= 4.5, "name, dark={dark} {id}: {c}");
            }
        }
    }
}
