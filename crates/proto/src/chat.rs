//! Chat wire types. Chat runs on its own connection ([`CHAT_ALPN`]), separate from
//! calls, so it needs no call and never touches a call's control stream.
//!
//! Text, groups and receipts are length-prefixed postcard [`ChatFrame`]s on one
//! bidirectional stream; attachments ("blobs") are fetched on their own streams by
//! content hash, resumable from an offset.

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
}

/// An attachment's description. Its bytes are fetched separately by `hash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub kind: AttachmentKind,
    pub hash: BlobHash,
    pub size: u64,
    /// File name as the author had it. Untrusted: sanitize before touching the disk.
    pub name: String,
    /// Display size in pixels (orientation applied).
    pub width: u32,
    pub height: u32,
    /// 0 for images.
    pub duration_ms: u64,
    /// Small JPEG preview (at most [`MAX_THUMB_LEN`]); may be empty.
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
