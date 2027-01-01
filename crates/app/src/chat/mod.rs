//! Chat: direct and group conversations, independent of calls. A background service
//! owns the links, the outbox and the history on disk; the UI reads a snapshot and
//! sends [`ChatCommand`]s. There is no server: messages wait on the author's device
//! until each recipient is online.
//!
//! CONTRACT: the types and [`ChatHandle`] methods here are used by `ui::chat`.
//!
//! Inside: [`service`] is the background task, [`store`] the disk, [`transport`] the seam
//! to `call_net::chat`, [`logic`] and [`group`] the pure decisions.

mod group;
mod logic;
mod service;
mod store;
#[cfg(test)]
mod tests;
mod transport;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use call_net::Node;
use call_proto::chat::{Attachment, BlobHash, GroupId, MessageId, ReplyRef};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::call::{Shared, UiState, lock};
use crate::config::sanitize_profile;
use service::{Control, Host, Inputs};

/// Identifies a conversation on this device.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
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
    /// Files of messages being sent here that are still being checked and copied. The
    /// messages appear once that is done.
    pub preparing: usize,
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
    crate::call::random_id()
}

/// Where a profile's chats live: `chat` or `chat-<profile>`, next to the call logs.
pub fn default_dir(profile: Option<&str>) -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "call-app")
        .context("could not determine the chat directory")?;
    let name = match profile.map(sanitize_profile).filter(|p| !p.is_empty()) {
        Some(p) => format!("chat-{p}"),
        None => "chat".to_string(),
    };
    Ok(dirs.data_local_dir().join(name))
}

/// The UI's and controller's handle to the chat service. Cheap to clone; no method blocks
/// except [`ChatHandle::shutdown`].
#[derive(Clone)]
pub struct ChatHandle {
    state: Arc<Mutex<Arc<ChatState>>>,
    tx: mpsc::UnboundedSender<ChatCommand>,
    control: mpsc::UnboundedSender<Control>,
    nodes: mpsc::UnboundedSender<Option<Node>>,
    /// The transfer limit last asked for.
    limit: Arc<Mutex<Option<u32>>>,
    /// Hears from the service when it has stopped.
    done: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
}

impl ChatHandle {
    /// A handle with no service behind it (CLI, UI tests). Commands go nowhere.
    pub fn detached() -> Self {
        Self::channel().0
    }

    /// A handle and the service's ends of it.
    fn channel() -> (Self, Inputs<Node>) {
        let (tx, commands) = mpsc::unbounded_channel();
        let (control, controls) = mpsc::unbounded_channel();
        let (nodes, node_rx) = mpsc::unbounded_channel();
        let handle = Self {
            state: Arc::default(),
            tx,
            control,
            nodes,
            limit: Arc::default(),
            done: Arc::default(),
        };
        (handle, Inputs { commands, controls, nodes: node_rx })
    }

    /// Start the service on `rt`, keeping its data in `dir`. Used by [`Shared::with_chat`],
    /// which puts the handle in `shared`. History shows right away; talking to people
    /// starts with [`ChatHandle::set_node`].
    pub(crate) fn start(rt: &tokio::runtime::Handle, mut shared: Shared, dir: PathBuf) -> Self {
        let (handle, inputs) = Self::channel();
        shared.chat = handle.clone();
        let cue = shared.clone();
        let host = Host {
            shared,
            dir,
            now_ms: Box::new(now_ms),
            cue: Box::new(move || cue.play_message_sound()),
            prepare: crate::attach::prepare,
            close_patience: service::CLOSE_PATIENCE,
        };
        handle.spawn(rt, host, inputs);
        handle
    }

    fn spawn<T: transport::Transport>(
        &self,
        rt: &tokio::runtime::Handle,
        host: Host,
        inputs: Inputs<T>,
    ) {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        *lock(&self.done) = Some(done_rx);
        let state = self.state.clone();
        rt.spawn(async move {
            service::run(host, state, inputs).await;
            let _ = done_tx.send(());
        });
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

    /// The network came up, or is about to go away (`None`).
    pub fn set_node(&self, node: Option<Node>) {
        let _ = self.nodes.send(node);
    }

    /// The call changed: give it the bandwidth it needs. Called on every state change, so
    /// it only does something when the limit is a different one.
    pub fn follow_call(&self, state: &UiState) {
        let limit = logic::transfer_limit(state);
        let mut last = lock(&self.limit);
        if *last != limit {
            *last = limit;
            let _ = self.control.send(Control::TransferLimit(limit));
        }
    }

    /// Contacts, our name or who may reach us changed.
    pub fn config_changed(&self) {
        let _ = self.control.send(Control::ConfigChanged);
    }

    /// Stop the service and wait (at most `timeout`) until everything is saved.
    /// `false` if it is still not done.
    pub fn shutdown(&self, timeout: Duration) -> bool {
        let _ = self.control.send(Control::Shutdown);
        if let Some(done) = lock(&self.done).take()
            && done.recv_timeout(timeout) == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            tracing::warn!("the chat service did not stop in time");
            return false;
        }
        true
    }
}

/// Unix milliseconds.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}
