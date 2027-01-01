//! Made-up conversations for the UI tests and the screenshots.

use std::sync::Arc;

use call_proto::chat::{Attachment, AttachmentKind, BlobHash, MessageId, ReplyRef};
use eframe::egui::{self, Color32, ColorImage, TextureHandle, vec2};

use super::text;
use crate::chat::{
    AttachmentView, ChatState, Conversation, ConversationId, Delivery, FileState, Member, Message, MessageBody,
};
use crate::ui::App;

pub const GROUP: [u8; 16] = [0x5c; 16];
pub const ME: &str = "me";

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;

/// Endpoint ids as long as real ones, so they're cut the same way.
pub fn peer(name: &str) -> String {
    name.to_lowercase().chars().chain("7f3k2q9x5m1v8c4t6p0z".chars().cycle()).take(52).collect()
}

fn id(n: u32) -> MessageId {
    let mut id = [0; 16];
    id[..4].copy_from_slice(&n.to_le_bytes());
    id
}

pub fn hash(n: u8) -> BlobHash {
    [n; 32]
}

pub fn photo(n: u8, width: u32, height: u32, state: FileState) -> AttachmentView {
    let meta = Attachment {
        kind: AttachmentKind::Image,
        hash: hash(n),
        size: 2_400_000 + n as u64 * 91_000,
        name: format!("photo-{n}.jpg"),
        width,
        height,
        duration_ms: 0,
        thumb: vec![],
    };
    AttachmentView { meta, state }
}

pub fn video(n: u8, state: FileState) -> AttachmentView {
    let mut v = photo(n, 1920, 1080, state);
    v.meta.kind = AttachmentKind::Video;
    v.meta.size = 48_000_000;
    v.meta.duration_ms = 83_000;
    v.meta.name = "clip.mp4".into();
    v
}

pub fn file(n: u8, name: &str, size: u64, state: FileState) -> AttachmentView {
    let meta = Attachment {
        kind: AttachmentKind::File,
        size,
        name: name.into(),
        ..photo(n, 0, 0, FileState::Remote).meta
    };
    AttachmentView { meta, state }
}

pub fn ready() -> FileState {
    FileState::Ready("C:/chat/file".into())
}

pub struct Talk {
    messages: Vec<Arc<Message>>,
    at: i64,
    next: u32,
}

impl Talk {
    pub fn new(start_ms: i64, first_id: u32) -> Self {
        Self { messages: Vec::new(), at: start_ms, next: first_id }
    }

    pub fn push(&mut self, who: &str, after_min: i64, body: MessageBody, delivery: Delivery) -> MessageId {
        self.at += after_min * MINUTE;
        self.next += 1;
        let mine = who == ME;
        self.messages.push(Arc::new(Message {
            id: id(self.next),
            author: if mine { ME.into() } else { peer(who) },
            author_name: if mine { "Alex".into() } else { who.into() },
            mine,
            sent_at_ms: self.at,
            body,
            delivery,
        }));
        id(self.next)
    }

    pub fn say(&mut self, who: &str, after_min: i64, text: &str) -> MessageId {
        self.send(who, after_min, text, vec![], None)
    }

    pub fn send(
        &mut self,
        who: &str,
        after_min: i64,
        text: &str,
        attachments: Vec<AttachmentView>,
        reply_to: Option<ReplyRef>,
    ) -> MessageId {
        self.push(who, after_min, MessageBody::User { text: text.into(), attachments, reply_to }, Delivery::Delivered)
    }

    pub fn system(&mut self, after_min: i64, line: &str) {
        self.push("Mira", after_min, MessageBody::System(line.into()), Delivery::Delivered);
    }

    /// A reply's reference to an earlier message.
    pub fn quote(&self, id: MessageId) -> ReplyRef {
        let m = self.messages.iter().find(|m| m.id == id).expect("quoted message");
        let MessageBody::User { text, attachments, .. } = &m.body else { panic!("quoted a system line") };
        ReplyRef {
            id,
            author: m.author.clone(),
            excerpt: if text.is_empty() { text::attachments_label(attachments) } else { text.clone() },
            attachment: attachments.first().map(|a| a.meta.kind),
        }
    }

    pub fn done(self, id: ConversationId, title: &str, members: &[(&str, bool)], unread: usize) -> Arc<Conversation> {
        Arc::new(Conversation {
            id,
            title: title.into(),
            members: members
                .iter()
                .map(|(n, online)| Member { id: peer(n), name: (*n).into(), online: *online })
                .collect(),
            messages: self.messages,
            has_older: false,
            unread,
            preparing: 0,
            last_activity_ms: self.at,
            left: false,
        })
    }
}

pub fn direct(name: &str) -> ConversationId {
    ConversationId::Direct(peer(name))
}

/// Mid-afternoon today, so that nothing lands on another day at night.
fn base() -> i64 {
    let now = text::now_ms();
    let today = text::local_day(now);
    let mut t = now - now.rem_euclid(DAY) + 12 * 60 * MINUTE;
    while text::local_day(t) > today || t > now {
        t -= 60 * MINUTE;
    }
    t.max(now - DAY)
}

/// A direct chat with text, links, photos, a reply and a message still waiting.
pub fn with_mira() -> Arc<Conversation> {
    let mut t = Talk::new(base() - DAY, 100);
    t.say("Mira", 0, "Are you around this weekend?");
    t.say(ME, 3, "Yes! Want to do the lake again?");
    t.send("Mira", 2, "Only if the weather is like last time 😄", vec![photo(1, 1600, 1067, ready())], None);
    let plan = t.say("Mira", DAY / MINUTE - 20, "Let's leave at 9, the early train is half empty. Tickets are here: https://trains.example.com/lake?adults=2");
    t.say("Mira", 1, "I'll bring coffee");
    let q = t.quote(plan);
    t.send(ME, 6, "9 works. I'll get the tickets tonight.", vec![], Some(q));
    t.send(ME, 1, "", vec![video(2, ready())], None);
    t.say("Mira", 4, "Haha that was the best part of the trip");
    t.push(
        ME,
        2,
        MessageBody::User { text: "See you on Saturday".into(), attachments: vec![], reply_to: None },
        Delivery::Waiting,
    );
    t.done(direct("Mira"), "Mira", &[("Mira", true)], 0)
}

/// A group with system lines, a grid of photos, replies and downloads.
pub fn group() -> Arc<Conversation> {
    let mut t = Talk::new(base() - 90 * MINUTE, 200);
    t.system(0, "Mira created the group");
    t.say("Mira", 1, "New place for the trip plans");
    let pics = vec![
        photo(3, 1600, 1067, ready()),
        photo(4, 1067, 1600, ready()),
        photo(5, 1600, 1200, ready()),
        photo(6, 1600, 900, ready()),
        photo(1, 1600, 1067, ready()),
    ];
    let album = t.send("Theo", 8, "From last year", pics, None);
    let q = t.quote(album);
    t.send("Priya", 5, "The second one should be on a postcard", vec![], Some(q));
    t.say("Priya", 1, "Who is driving?");
    let who = t.say(ME, 9, "I can, there's room for four");
    let q = t.quote(who);
    t.send("Theo", 3, "Count me in", vec![], Some(q));
    t.system(2, "Mira added Jonas");
    t.send("Jonas", 4, "Found this on my phone", vec![video(7, FileState::Downloading { received: 19_000_000 })], None);
    t.push(
        ME,
        3,
        MessageBody::User { text: "Saving that one".into(), attachments: vec![], reply_to: None },
        Delivery::Partial { delivered: 2, total: 4 },
    );
    let people = [("Mira", true), ("Theo", true), ("Priya", false), ("Jonas", true)];
    t.done(ConversationId::Group(GROUP), "Lake weekend", &people, 0)
}

/// Files of every kind and in every state, alone and next to photos.
pub fn with_files() -> Arc<Conversation> {
    const MB: u64 = 1024 * 1024;
    let mut t = Talk::new(base() - 60 * MINUTE, 300);
    let pdf = t.send("Priya", 0, "", vec![file(20, "Cabin booking.pdf", 380_000, ready())], None);
    let q = t.quote(pdf);
    t.send(ME, 2, "Got it, thanks! Here's everything else for the trip", vec![], Some(q));
    let mixed = vec![
        photo(3, 1600, 1067, ready()),
        photo(5, 1600, 1200, ready()),
        file(21, "Packing list and shared costs for the lake weekend, final version 3.xlsx", 48_000, ready()),
        file(22, "route.gpx", 912_000, ready()),
    ];
    t.send(ME, 1, "The route is for your watch", mixed, None);
    let states = vec![
        file(23, "holiday-photo.jpg-from-the-lake-with-everyone-in-it.exe", 9 * MB, FileState::Remote),
        file(24, "Lake 4K footage.zip", 180 * MB, FileState::Downloading { received: 70 * MB }),
        file(25, "songs.flac", 41 * MB, FileState::Waiting),
        file(26, "README", 3_000, FileState::Failed("The sender couldn't provide this file.".into())),
    ];
    t.send("Priya", 6, "", states, None);
    let tall = vec![file(27, "waiver.docx", 91_000, ready()), photo(4, 1067, 1600, ready())];
    t.send("Priya", 3, "", tall, None);
    t.send("Priya", 1, "", vec![file(28, "Insurance policy number 20261107 (signed copy).pdf", 2 * MB, ready())], None);
    t.done(direct("Priya"), "Priya", &[("Priya", true)], 0)
}

pub fn state() -> ChatState {
    let one = |name: &str, ago_min: i64, body: (&str, Vec<AttachmentView>), mine: bool, online: bool, unread| {
        let mut t = Talk::new(base() - ago_min * MINUTE, 1000 + ago_min as u32);
        t.send(if mine { ME } else { name }, 0, body.0, body.1, None);
        t.done(direct(name), name, &[(name, online)], unread)
    };
    ChatState {
        conversations: vec![
            with_mira(),
            group(),
            one("Theo", 75, ("", vec![photo(4, 1067, 1600, ready())]), false, true, 3),
            one("Priya", 26 * 60, ("Sounds good, talk tomorrow", vec![]), true, false, 0),
            one("Jonas", 3 * 24 * 60, ("Did you get the keys from the neighbor?", vec![]), false, true, 1),
            one("Sam", 30 * 24 * 60, ("", vec![video(8, FileState::Remote)]), true, false, 0),
        ],
        error: None,
    }
}

/// Thousands of messages of very different lengths.
pub fn long(count: u32) -> Arc<Conversation> {
    let mut t = Talk::new(base() - 20 * DAY, 10_000);
    for i in 0..count {
        let text = "word ".repeat(1 + (i as usize * 7) % 60);
        t.say(if i % 3 == 0 { ME } else { "Mira" }, (i % 9) as i64, &format!("{i} {text}"));
    }
    t.done(direct("Mira"), "Mira", &[("Mira", true)], 0)
}

/// Landscapes for the demo's pictures. Keep the handles: dropping one frees it.
pub fn pictures(ctx: &egui::Context, app: &mut App) -> Vec<TextureHandle> {
    let sizes = [(1, 1600, 1067), (2, 1920, 1080), (3, 1600, 1067), (4, 1067, 1600), (5, 1600, 1200), (6, 1600, 900), (7, 1920, 1080), (8, 1920, 1080)];
    sizes
        .into_iter()
        .map(|(n, w, h)| {
            let size = [w / 3, h / 3];
            let tex = ctx.load_texture(format!("demo-{n}"), landscape(n as u8, size), egui::TextureOptions::LINEAR);
            app.chat.images.fake.insert(hash(n as u8), (tex.id(), vec2(w as f32, h as f32)));
            tex
        })
        .collect()
}

/// A frame of a shared screen: a plain one.
pub fn screen() -> call_video::DecodedFrame {
    let (width, height) = (1280, 720);
    let pixels = (width * height) as usize;
    call_video::DecodedFrame { width, height, y: vec![40; pixels], uv: vec![128; pixels / 2] }
}

/// A sky, a sun, hills behind hills, and their reflection in some.
pub fn landscape(n: u8, [w, h]: [usize; 2]) -> ColorImage {
    let rgb = Color32::from_rgb;
    // Top and bottom of the sky, the far and the near hills.
    let (sky, glow, far, near) = match n % 4 {
        1 => (rgb(64, 84, 140), rgb(250, 180, 130), rgb(120, 110, 150), rgb(38, 42, 66)),
        2 => (rgb(90, 160, 215), rgb(220, 238, 245), rgb(130, 170, 170), rgb(40, 92, 76)),
        3 => (rgb(40, 50, 90), rgb(235, 120, 110), rgb(140, 80, 110), rgb(44, 26, 54)),
        _ => (rgb(150, 190, 205), rgb(250, 232, 200), rgb(165, 175, 150), rgb(84, 104, 62)),
    };
    let mix = |a: Color32, b: Color32, t: f32| crate::ui::kit::mix(a, b, t.clamp(0.0, 1.0));
    let (fw, fh) = (w as f32, h as f32);
    let seed = n as f32 * 1.7;
    let sun = (fw * (0.25 + 0.5 * (seed.sin() * 0.5 + 0.5)), fh * 0.36);
    let ridge = |layer: f32, x: f32| {
        let u = x / fw * 6.0 + seed + layer * 2.3;
        let wave = (u.sin() + 0.5 * (u * 2.3).sin() + 0.25 * (u * 5.1).sin()) / 1.75;
        fh * (0.48 + 0.09 * layer) - wave * fh * (0.11 - 0.015 * layer)
    };
    let water = fh * 0.80;
    let mut pixels = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let (fx, mut fy) = (x as f32, y as f32);
            let mut shade = 0.0;
            if fy > water {
                // Mirrored and squeezed, with ripples.
                fy = water - (fy - water) * 1.9 + (fy * 1.3).sin() * 1.5;
                shade = 0.22;
            }
            let mut c = mix(sky, glow, fy / (fh * 0.55));
            let d = ((fx - sun.0).powi(2) + (fy - sun.1).powi(2)).sqrt() / fh;
            c = mix(c, rgb(255, 246, 220), (1.0 - d / 0.30).max(0.0) * 0.5);
            c = mix(c, rgb(255, 250, 235), ((0.055 - d) * 90.0).clamp(0.0, 1.0));
            for layer in 0..4 {
                let edge = ridge(layer as f32, fx);
                if fy > edge - 1.0 {
                    let hill = mix(far, near, layer as f32 / 3.0);
                    c = mix(c, hill, (fy - edge + 1.0).min(1.0));
                }
            }
            pixels.push(mix(c, sky, shade));
        }
    }
    ColorImage::new([w, h], pixels)
}
