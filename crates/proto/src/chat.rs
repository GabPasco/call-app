//! Chat wire types. Chat runs on its own connection ([`CHAT_ALPN`]), separate from
//! calls, so it needs no call and never touches a call's control stream.
//!
//! Text, groups and receipts are length-prefixed postcard [`ChatFrame`]s on one
//! bidirectional stream; attachments ("blobs") are fetched on their own streams by
//! content hash, resumable from an offset.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

/// ALPN of chat connections on the shared iroh endpoint.
pub const CHAT_ALPN: &[u8] = b"call-app-chat/1";
/// Sent in [`ChatFrame::Hello`].
pub const CHAT_VERSION: u16 = 1;

/// Largest encoded [`ChatFrame`] accepted.
pub const MAX_CHAT_FRAME_LEN: usize = 256 * 1024;
/// Longest message text, in bytes.
pub const MAX_CHAT_TEXT_LEN: usize = 16 * 1024;
/// Most attachments in one message.
pub const MAX_ATTACHMENTS: usize = 10;
/// Largest attachment.
pub const MAX_ATTACHMENT_BYTES: u64 = 200 * 1024 * 1024;
/// Largest inline JPEG thumbnail.
pub const MAX_THUMB_LEN: usize = 16 * 1024;
/// Most people in one chat group, ourselves included.
pub const MAX_GROUP_MEMBERS: usize = 32;
/// Longest group name, in bytes.
pub const MAX_GROUP_NAME_LEN: usize = 128;
/// Longest quoted excerpt in a [`ReplyRef`], in bytes.
pub const MAX_REPLY_EXCERPT_LEN: usize = 400;
/// Longest display name of a person, in bytes.
pub const MAX_CHAT_NAME_LEN: usize = 256;
/// Longest attachment file name, in bytes.
pub const MAX_FILE_NAME_LEN: usize = 255;
/// Longest ticket; longer ones are dropped.
pub const MAX_CHAT_TICKET_LEN: usize = 2048;
/// Largest attachment width or height, in pixels.
pub const MAX_MEDIA_DIMENSION: u32 = 32_768;
/// Longest video duration shown; longer claims are clamped.
pub const MAX_MEDIA_DURATION_MS: u64 = 24 * 60 * 60 * 1000;
/// Latest `sent_at_ms` (end of the year 9999); times are clamped to `0..=` this.
pub const MAX_SENT_AT_MS: i64 = 253_402_300_799_999;
/// Highest group revision accepted. Leaves room to add one without overflow.
pub const MAX_GROUP_REVISION: u64 = u64::MAX / 2;

/// Random, made by the author.
pub type MessageId = [u8; 16];
/// Random, made by whoever creates the group.
pub type GroupId = [u8; 16];
/// SHA-256 of an attachment's bytes.
pub type BlobHash = [u8; 32];

/// Where a message belongs, as seen on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChatTarget {
    /// The 1:1 conversation between the two ends of this connection.
    Direct,
    Group(GroupId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AttachmentKind {
    Image,
    Video,
    /// Anything else, shown by its name only.
    File,
}

/// An attachment's description. Its bytes are fetched separately by `hash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub kind: AttachmentKind,
    pub hash: BlobHash,
    pub size: u64,
    /// File name as the author had it. Untrusted: sanitize before touching the disk.
    pub name: String,
    /// Display size in pixels (orientation applied); 0 for files.
    pub width: u32,
    pub height: u32,
    /// 0 for images and files.
    pub duration_ms: u64,
    /// Small JPEG preview (at most [`MAX_THUMB_LEN`]); may be empty, and is always for files.
    pub thumb: Vec<u8>,
}

/// What a message replies to. Carries an excerpt so it reads even when the original
/// isn't there (e.g. sent before we joined the group).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyRef {
    pub id: MessageId,
    /// Author's endpoint id.
    pub author: String,
    pub excerpt: String,
    /// Kind of the original's first attachment, if it had one.
    pub attachment: Option<AttachmentKind>,
}

/// A message. The author is whoever is at the other end of the connection: there is
/// no author field, so nobody can speak for someone else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMessage {
    pub id: MessageId,
    pub target: ChatTarget,
    /// Author's clock, Unix milliseconds.
    pub sent_at_ms: i64,
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub reply_to: Option<ReplyRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMember {
    /// Endpoint id.
    pub id: String,
    pub name: String,
    pub ticket: Option<String>,
}

/// A group's full state. The highest `(revision, editor)` wins on every device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupInfo {
    pub id: GroupId,
    pub name: String,
    pub members: Vec<GroupMember>,
    pub revision: u64,
    /// Endpoint id of whoever made this revision.
    pub editor: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatFrame {
    /// First frame from each side.
    Hello {
        version: u16,
        display_name: String,
        ticket: Option<String>,
    },
    Message(WireMessage),
    /// These messages are stored on the sender's device.
    Received(Vec<MessageId>),
    /// Group created or changed. Sent before the first message in it.
    Group(GroupInfo),
    /// The sender stored this group revision.
    GroupReceived { id: GroupId, revision: u64 },
    /// Keep as the last resort for additions; old versions ignore frames they can't read.
    Extension { kind: u16, data: Vec<u8> },
}

impl ChatFrame {
    /// Check and serialize, with a 4-byte big-endian length prefix, ready for the stream.
    /// Names that are too long are shortened; anything else a peer would reject (see
    /// [`ChatFrame::checked`]) is an error.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let frame = self.clone().checked()?;
        let body = postcard::to_stdvec(&frame).context("serializing chat frame")?;
        ensure!(body.len() <= MAX_CHAT_FRAME_LEN, "chat frame too large: {} bytes", body.len());
        let mut out = Vec::with_capacity(4 + body.len());
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Parse the length prefix read from the stream. Rejects oversized frames.
    pub fn decode_len(prefix: [u8; 4]) -> Result<usize> {
        let len = u32::from_be_bytes(prefix) as usize;
        ensure!(len <= MAX_CHAT_FRAME_LEN, "chat frame too large: {len} bytes");
        Ok(len)
    }

    /// Deserialize and check a frame body (without the length prefix). An error means
    /// "skip this frame", not that the stream is broken. Bytes after the frame are
    /// ignored, so later versions can append fields.
    pub fn decode(body: &[u8]) -> Result<Self> {
        ensure!(body.len() <= MAX_CHAT_FRAME_LEN, "chat frame too large: {} bytes", body.len());
        postcard::from_bytes::<Self>(body).context("unreadable chat frame")?.checked()
    }

    /// Bound everything in the frame: clean and shorten labels (names, excerpts), clamp
    /// times and durations, drop oversized tickets, and reject what can't be repaired
    /// (too much text, too many items, bad ids or sizes).
    pub fn checked(self) -> Result<Self> {
        Ok(match self {
            ChatFrame::Hello { version, display_name, ticket } => ChatFrame::Hello {
                version,
                display_name: clean_label(&display_name, MAX_CHAT_NAME_LEN),
                ticket: checked_ticket(ticket),
            },
            ChatFrame::Message(msg) => ChatFrame::Message(msg.checked()?),
            ChatFrame::Group(group) => ChatFrame::Group(group.checked()?),
            ChatFrame::GroupReceived { revision, .. } if revision > MAX_GROUP_REVISION => {
                anyhow::bail!("group revision too high")
            }
            // Bounded by the frame's length.
            other @ (ChatFrame::Received(_)
            | ChatFrame::GroupReceived { .. }
            | ChatFrame::Extension { .. }) => other,
        })
    }
}

impl WireMessage {
    /// See [`ChatFrame::checked`].
    pub fn checked(mut self) -> Result<Self> {
        ensure!(self.text.len() <= MAX_CHAT_TEXT_LEN, "message too long: {} bytes", self.text.len());
        ensure!(self.attachments.len() <= MAX_ATTACHMENTS, "too many attachments: {}", self.attachments.len());
        ensure!(!self.text.trim().is_empty() || !self.attachments.is_empty(), "empty message");
        self.sent_at_ms = self.sent_at_ms.clamp(0, MAX_SENT_AT_MS);
        self.attachments = self.attachments.into_iter().map(Attachment::checked).collect::<Result<_>>()?;
        if let Some(reply) = &mut self.reply_to {
            ensure!(is_endpoint_id(&reply.author), "bad author id in reply");
            truncate_utf8(&mut reply.excerpt, MAX_REPLY_EXCERPT_LEN);
        }
        Ok(self)
    }
}

impl Attachment {
    /// See [`ChatFrame::checked`].
    pub fn checked(mut self) -> Result<Self> {
        ensure!((1..=MAX_ATTACHMENT_BYTES).contains(&self.size), "bad attachment size: {} bytes", self.size);
        ensure!(self.thumb.len() <= MAX_THUMB_LEN, "thumbnail too large: {} bytes", self.thumb.len());
        self.name = clean_label(&self.name, MAX_FILE_NAME_LEN);
        if self.kind == AttachmentKind::File {
            // It has none of this, whatever its sender says.
            (self.width, self.height, self.duration_ms) = (0, 0, 0);
            self.thumb.clear();
            return Ok(self);
        }
        let dimensions = 1..=MAX_MEDIA_DIMENSION;
        ensure!(
            dimensions.contains(&self.width) && dimensions.contains(&self.height),
            "bad attachment dimensions: {}x{}",
            self.width,
            self.height
        );
        self.duration_ms = match self.kind {
            AttachmentKind::Video => self.duration_ms.min(MAX_MEDIA_DURATION_MS),
            _ => 0,
        };
        Ok(self)
    }
}

impl GroupInfo {
    /// See [`ChatFrame::checked`].
    pub fn checked(mut self) -> Result<Self> {
        ensure!(self.members.len() <= MAX_GROUP_MEMBERS, "too many group members: {}", self.members.len());
        ensure!(self.revision <= MAX_GROUP_REVISION, "group revision too high");
        ensure!(is_endpoint_id(&self.editor), "bad group editor id");
        self.name = clean_label(&self.name, MAX_GROUP_NAME_LEN);
        for (i, member) in self.members.iter().enumerate() {
            ensure!(is_endpoint_id(&member.id), "bad group member id");
            ensure!(self.members[..i].iter().all(|m| m.id != member.id), "group member listed twice");
        }
        for member in &mut self.members {
            member.name = clean_label(&member.name, MAX_CHAT_NAME_LEN);
            member.ticket = checked_ticket(member.ticket.take());
        }
        Ok(self)
    }
}

/// Whether `id` has the form of an endpoint id as `call_net::Node::id` prints it:
/// 64 lowercase hex digits.
pub fn is_endpoint_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Shorten `s` to at most `max` bytes without splitting a character.
pub fn truncate_utf8(s: &mut String, max: usize) {
    s.truncate(s.floor_char_boundary(max));
}

/// One line of at most `max` bytes: no control characters or line separators, and none
/// of the invisible direction marks that can disguise a file name (`"exe.gpj"` shown as
/// `"jpg.exe"`).
pub fn clean_label(s: &str, max: usize) -> String {
    let hidden = |c| {
        matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    let mut out = String::new();
    for c in s.trim().chars().filter(|&c| !c.is_control() && !hidden(c)) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out.truncate(out.trim_end().len());
    out
}

fn checked_ticket(ticket: Option<String>) -> Option<String> {
    ticket.filter(|t| t.len() <= MAX_CHAT_TICKET_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    fn attachment() -> Attachment {
        Attachment {
            kind: AttachmentKind::Video,
            hash: [7; 32],
            size: 1234,
            name: "férias 🏖.mp4".into(),
            width: 1920,
            height: 1080,
            duration_ms: 5_000,
            thumb: vec![0xff, 0xd8, 1, 2],
        }
    }

    fn file() -> Attachment {
        Attachment {
            kind: AttachmentKind::File,
            name: "notes.tar.gz".into(),
            width: 0,
            height: 0,
            duration_ms: 0,
            thumb: vec![],
            ..attachment()
        }
    }

    fn message() -> WireMessage {
        WireMessage {
            id: [1; 16],
            target: ChatTarget::Group([2; 16]),
            sent_at_ms: 1_700_000_000_000,
            text: "olá\nmundo 👋".into(),
            attachments: vec![attachment(), file()],
            reply_to: Some(ReplyRef {
                id: [3; 16],
                author: id(4),
                excerpt: "before".into(),
                attachment: Some(AttachmentKind::Image),
            }),
        }
    }

    fn group() -> GroupInfo {
        let member = |n| GroupMember { id: id(n), name: format!("M{n}"), ticket: Some("endpointabc".into()) };
        GroupInfo {
            id: [5; 16],
            name: "Friends".into(),
            members: vec![member(1), member(2)],
            revision: 3,
            editor: id(1),
        }
    }

    /// Serialize without checks, as a hostile peer would.
    fn raw(frame: &ChatFrame) -> Vec<u8> {
        postcard::to_stdvec(frame).unwrap()
    }

    fn roundtrip(frame: &ChatFrame) -> ChatFrame {
        let bytes = frame.encode().unwrap();
        let len = ChatFrame::decode_len(bytes[..4].try_into().unwrap()).unwrap();
        assert_eq!(len, bytes.len() - 4);
        ChatFrame::decode(&bytes[4..]).unwrap()
    }

    #[test]
    fn every_frame_roundtrips() {
        for frame in [
            ChatFrame::Hello { version: CHAT_VERSION, display_name: "Ana".into(), ticket: Some("endpointabc".into()) },
            ChatFrame::Message(message()),
            ChatFrame::Message(WireMessage {
                target: ChatTarget::Direct,
                attachments: vec![],
                reply_to: None,
                ..message()
            }),
            ChatFrame::Received(vec![[1; 16], [2; 16]]),
            ChatFrame::Group(group()),
            ChatFrame::GroupReceived { id: [5; 16], revision: 3 },
            ChatFrame::Extension { kind: 9, data: vec![1, 2, 3] },
        ] {
            assert_eq!(roundtrip(&frame), frame);
        }
    }

    #[test]
    fn the_largest_valid_frames_fit() {
        let attachment = Attachment {
            thumb: vec![0xff; MAX_THUMB_LEN],
            name: "n".repeat(MAX_FILE_NAME_LEN),
            size: MAX_ATTACHMENT_BYTES,
            ..attachment()
        };
        let msg = WireMessage {
            text: "x".repeat(MAX_CHAT_TEXT_LEN),
            attachments: vec![attachment; MAX_ATTACHMENTS],
            ..message()
        };
        roundtrip(&ChatFrame::Message(msg));
        let members = (0..MAX_GROUP_MEMBERS as u8)
            .map(|n| GroupMember {
                id: id(n),
                name: "n".repeat(MAX_CHAT_NAME_LEN),
                ticket: Some("t".repeat(MAX_CHAT_TICKET_LEN)),
            })
            .collect();
        roundtrip(&ChatFrame::Group(GroupInfo { members, ..group() }));
    }

    #[test]
    fn labels_are_shortened_on_character_boundaries() {
        // "é" is 2 bytes, so an odd limit must not split it.
        let msg = WireMessage {
            sent_at_ms: i64::MIN,
            reply_to: Some(ReplyRef {
                excerpt: "€".repeat(MAX_REPLY_EXCERPT_LEN),
                ..message().reply_to.unwrap()
            }),
            attachments: vec![Attachment {
                name: format!("a{}", "é".repeat(MAX_FILE_NAME_LEN)),
                duration_ms: u64::MAX,
                ..attachment()
            }],
            ..message()
        };
        let Ok(ChatFrame::Message(msg)) = ChatFrame::decode(&raw(&ChatFrame::Message(msg))) else { panic!() };
        assert_eq!(msg.sent_at_ms, 0);
        assert_eq!(msg.reply_to.unwrap().excerpt, "€".repeat(MAX_REPLY_EXCERPT_LEN / 3));
        assert_eq!(msg.attachments[0].name, format!("a{}", "é".repeat(MAX_FILE_NAME_LEN / 2)));
        assert_eq!(msg.attachments[0].duration_ms, MAX_MEDIA_DURATION_MS);

        let hello = ChatFrame::Hello {
            version: 99,
            display_name: format!(" A\n\u{202e}na\0{}", "👋".repeat(200)),
            ticket: Some("t".repeat(MAX_CHAT_TICKET_LEN + 1)),
        };
        let Ok(ChatFrame::Hello { display_name, ticket, version: 99 }) = ChatFrame::decode(&raw(&hello)) else {
            panic!()
        };
        assert_eq!(display_name, format!("Ana{}", "👋".repeat((MAX_CHAT_NAME_LEN - 3) / 4)));
        assert_eq!(ticket, None);
        assert_eq!(clean_label("  \u{202e} ", 10), "");
        assert_eq!(clean_label("ab cd", 3), "ab");
        assert_eq!(clean_label("a\u{2028}b\u{2029}c\u{61c}d\u{200f}e\u{2066}f\r\n", 99), "abcdef");
        // Joiners stay: emoji and several scripts need them.
        assert_eq!(clean_label("👩\u{200d}🚀", 99), "👩\u{200d}🚀");
    }

    #[test]
    fn a_file_has_no_picture_whatever_its_sender_says() {
        let claims = Attachment { width: u32::MAX, height: 7, duration_ms: 9, thumb: vec![1; 50], ..file() };
        assert_eq!(claims.checked().unwrap(), file());
        // The other kinds still need their size.
        for kind in [AttachmentKind::Image, AttachmentKind::Video] {
            assert!(Attachment { kind, ..file() }.checked().is_err(), "{kind:?}");
        }
        assert_eq!(postcard::to_stdvec(&AttachmentKind::File).unwrap(), [2]);
    }

    #[test]
    fn frames_out_of_bounds_are_rejected_both_ways() {
        let with = |change: &dyn Fn(&mut WireMessage)| {
            let mut m = message();
            change(&mut m);
            ChatFrame::Message(m)
        };
        let with_group = |change: &dyn Fn(&mut GroupInfo)| {
            let mut g = group();
            change(&mut g);
            ChatFrame::Group(g)
        };
        let bad = [
            with(&|m| m.text = "x".repeat(MAX_CHAT_TEXT_LEN + 1)),
            with(&|m| m.attachments = vec![attachment(); MAX_ATTACHMENTS + 1]),
            with(&|m| {
                m.text = " \n ".into();
                m.attachments.clear();
            }),
            with(&|m| m.attachments[0].size = 0),
            with(&|m| m.attachments[0].size = MAX_ATTACHMENT_BYTES + 1),
            with(&|m| m.attachments[0].width = 0),
            with(&|m| m.attachments[0].height = u32::MAX),
            with(&|m| m.attachments[0].thumb = vec![0; MAX_THUMB_LEN + 1]),
            with(&|m| m.attachments[1].size = 0),
            with(&|m| m.attachments[1].size = MAX_ATTACHMENT_BYTES + 1),
            with(&|m| m.attachments[1].thumb = vec![0; MAX_THUMB_LEN + 1]),
            with(&|m| m.reply_to.as_mut().unwrap().author = "é".repeat(32)),
            with_group(&|g| {
                g.members = (0..=MAX_GROUP_MEMBERS as u8)
                    .map(|n| GroupMember { id: id(n), name: String::new(), ticket: None })
                    .collect()
            }),
            with_group(&|g| g.members[1].id = id(1)),
            with_group(&|g| g.members[1].id = "../../etc".into()),
            with_group(&|g| g.editor.clear()),
            with_group(&|g| g.revision = u64::MAX),
            ChatFrame::GroupReceived { id: [0; 16], revision: u64::MAX },
        ];
        for (i, frame) in bad.iter().enumerate() {
            assert!(ChatFrame::decode(&raw(frame)).is_err(), "case {i} was accepted");
            assert!(frame.encode().is_err(), "case {i} was encoded");
        }
        assert!(ChatFrame::Extension { kind: 0, data: vec![0; MAX_CHAT_FRAME_LEN] }.encode().is_err());
        assert!(ChatFrame::decode(&vec![0; MAX_CHAT_FRAME_LEN + 1]).is_err());
        assert!(ChatFrame::decode_len((MAX_CHAT_FRAME_LEN as u32 + 1).to_be_bytes()).is_err());
        assert!(ChatFrame::decode_len([0xff; 4]).is_err());
    }

    #[test]
    fn garbage_never_panics() {
        assert!(ChatFrame::decode(&[]).is_err());
        // A variant from the future.
        assert!(ChatFrame::decode(&[200, 1, 2, 3]).is_err());
        // Huge claimed lengths with nothing behind them (Received, Extension).
        for tag in [2, 5] {
            assert!(ChatFrame::decode(&[tag, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]).is_err());
        }
        // Every truncation, and every single-byte corruption, of real frames.
        for frame in [ChatFrame::Message(message()), ChatFrame::Group(group())] {
            let bytes = raw(&frame);
            for cut in 0..bytes.len() {
                assert!(ChatFrame::decode(&bytes[..cut]).is_err());
            }
            for i in 0..bytes.len() {
                for value in [0, 1, 0x7f, 0x80, 0xff] {
                    let mut changed = bytes.clone();
                    changed[i] = value;
                    let _ = ChatFrame::decode(&changed);
                }
            }
        }
        // Fields appended by a later version are ignored.
        let mut longer = raw(&ChatFrame::Group(group()));
        longer.extend([1, 2, 3]);
        assert_eq!(ChatFrame::decode(&longer).unwrap(), ChatFrame::Group(group()));
    }
}
