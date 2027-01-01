//! Chat: direct and group conversations, independent of calls. A background service
//! owns the links, the outbox and the history on disk; the UI reads a snapshot and
//! sends [`ChatCommand`]s. There is no server: messages wait on the author's device
//! until each recipient is online.
//!
//! CONTRACT: the types and [`ChatHandle`] methods here are used by `ui::chat`.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use call_proto::chat::{Attachment, BlobHash, GroupId, MessageId, ReplyRef};
use tokio::sync::mpsc;

use crate::call::lock;

/// Identifies a conversation on this device.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConversationId {
    /// With this peer (endpoint id).
    Direct(String),
    Group(GroupId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: String,
    /// Saved contact name, else the name they announced.
    pub name: String,
    /// A chat link to them is up.
    pub online: bool,
}

/// How far our own message got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// On this device only; waiting for recipients to come online.
    Waiting,
    /// Some group members have it.
    Partial { delivered: usize, total: usize },
    Delivered,
}

/// Where an attachment's file stands on this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileState {
    /// Not here; [`ChatCommand::Download`] fetches it.
    Remote,
    /// Wanted, but nobody who has it is online (or transfers are paused for a call).
    Waiting,
    Downloading { received: u64 },
    Ready(PathBuf),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentView {
    pub meta: Attachment,
    pub state: FileState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageBody {
    User {
        text: String,
        attachments: Vec<AttachmentView>,
        reply_to: Option<ReplyRef>,
    },
    /// "Ana added Bob", "Ana renamed the group": a centered line.
    System(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: MessageId,
    /// Author's endpoint id.
    pub author: String,
    pub author_name: String,
    pub mine: bool,
    /// Unix milliseconds.
    pub sent_at_ms: i64,
    pub body: MessageBody,
    /// Meaningful when `mine`.
    pub delivery: Delivery,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    pub id: ConversationId,
    /// Contact or group name.
    pub title: String,
    /// Everyone else (one entry when direct).
    pub members: Vec<Member>,
    /// Oldest first.
    pub messages: Vec<Arc<Message>>,
    /// Older messages exist on disk ([`ChatCommand::LoadOlder`]).
    pub has_older: bool,
    pub unread: usize,
    pub last_activity_ms: i64,
    /// We left (or were removed from) this group: read-only.
    pub left: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatState {
    /// Most recent activity first. Contacts without a conversation are not listed.
    pub conversations: Vec<Arc<Conversation>>,
    /// Something went wrong that the user should know (e.g. a file couldn't be
    /// prepared, history couldn't be saved). Cleared by [`ChatCommand::DismissError`].
    pub error: Option<String>,
}

impl ChatState {
    pub fn unread(&self) -> usize {
        self.conversations.iter().map(|c| c.unread).sum()
    }

    pub fn conversation(&self, id: &ConversationId) -> Option<&Arc<Conversation>> {
        self.conversations.iter().find(|c| c.id == *id)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChatCommand {
    /// Make sure the conversation exists (opening a contact's chat) and dial its people.
    Open(ConversationId),
    /// What the user is looking at (window visible and focused), or `None`. Its messages
    /// count as read and it makes no sound.
    SetViewing(Option<ConversationId>),
    Send {
        to: ConversationId,
        text: String,
        /// Files to attach; prepared off-thread. The originals are copied into chat storage.
        files: Vec<PathBuf>,
        reply_to: Option<MessageId>,
    },
    CreateGroup {
        /// Chosen by the UI (see [`new_group_id`]) so it can open the group at once.
        id: GroupId,
        name: String,
        /// Endpoint ids, without us.
        members: Vec<String>,
    },
    RenameGroup { id: GroupId, name: String },
    AddMembers { id: GroupId, members: Vec<String> },
    LeaveGroup(GroupId),
    /// Delete from this device only.
    DeleteConversation(ConversationId),
    DeleteMessage { conversation: ConversationId, id: MessageId },
    LoadOlder(ConversationId),
    Download(BlobHash),
    CancelDownload(BlobHash),
    DismissError,
}

/// A fresh random group id.
pub fn new_group_id() -> GroupId {
    todo!("group id")
}

/// The UI's and controller's handle to the chat service. Cheap to clone.
#[derive(Clone)]
pub struct ChatHandle {
    state: Arc<Mutex<Arc<ChatState>>>,
    tx: mpsc::UnboundedSender<ChatCommand>,
}

impl ChatHandle {
    /// A handle with no service behind it (CLI, UI tests). Commands go nowhere.
    pub fn detached() -> Self {
        Self { state: Arc::default(), tx: mpsc::unbounded_channel().0 }
    }

    /// The latest state; cheap enough for every frame.
    pub fn snapshot(&self) -> Arc<ChatState> {
        lock(&self.state).clone()
    }

    pub fn send(&self, cmd: ChatCommand) {
        let _ = self.tx.send(cmd);
    }

    /// Put any state on screen in UI tests.
    #[cfg(test)]
    pub fn set_state(&self, state: ChatState) {
        *lock(&self.state) = Arc::new(state);
    }

    /// Directory for pasted images waiting to be sent.
    pub fn paste_dir(&self) -> PathBuf {
        std::env::temp_dir().join("call-app-paste")
    }
}
