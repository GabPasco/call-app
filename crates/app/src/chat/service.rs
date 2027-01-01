//! The chat service: one task that owns all chat state.
//!
//! It wakes up for commands, network events, finished disk work and its own deadlines
//! (redials, retries, saving), and sleeps otherwise. Disk work runs on the store thread
//! ([`super::store`]), preparing files on blocking threads, dialing and transfers in tasks
//! of their own; all of them report back through channels.
//!
//! Delivery: a message waits in `outbox` until every recipient has acknowledged it. Each
//! new link to someone sends them everything they are missing, in order, so nothing needs
//! to be tracked across links: what was lost with the old one goes out again, and the
//! receiver recognizes what it already has.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use call_net::chat::{ChatQueueFull, ChatUnsupported, FetchError};
use call_proto::chat::{
    Attachment, AttachmentKind, BlobHash, CHAT_VERSION, ChatFrame, ChatTarget, GroupId, GroupInfo, GroupMember,
    MAX_ATTACHMENTS, MAX_GROUP_MEMBERS, MAX_REPLY_EXCERPT_LEN, MessageId, ReplyRef, WireMessage,
};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use super::group::{self, Departed, Edit, Group, Receipt, Version, has};
use super::logic::{
    AUTO_BYTES_PER_DAY, AUTO_DOWNLOAD_BYTES, DIAL_TIMEOUT, MAX_UNANSWERED, MAX_UNANSWERED_BYTES,
    MAX_UNANSWERED_CHATS, MAX_UNANSWERED_GROUPS, MAX_UNANSWERED_IN_GROUP,
    clean_group, clean_message, dial_backoff, dial_target, file_extension, group_name, may_contact,
    place_message, prefer_new_link, split_text, truncate,
};
use super::store::{
    BlobRef, Done, LOG_START, Layout, Loaded, Op, Record, Saved, SavedBlob, SavedConversation,
    SavedOutgoing, SavedPerson, Store, StoredBody, StoredMessage, WINDOW, add_blob_ref, encode,
};
use super::transport::{Event, Link, Request, Transport};
use super::{
    AttachmentView, ChatCommand, ChatState, Conversation, ConversationId, Delivery, FileState,
    Member, Message, MessageBody,
};
use crate::call::logic::{clean_name, clean_ticket_for, is_valid_peer_id, short_id};
use crate::call::{Shared, lock, random_id};

/// Dials at a time.
const MAX_DIALS: usize = 4;
/// Downloads at a time.
const MAX_DOWNLOADS: usize = 3;
/// Files served to one person at a time.
const MAX_SERVED: usize = 8;
/// Links to people who are neither contacts nor in a group with us.
const MAX_STRANGER_LINKS: usize = 32;
/// Most groups others can add us to, not counting those we left.
const MAX_GROUPS: usize = 500;
/// Messages of a conversation on their way to one person without being acknowledged. Must
/// stay below [`MAX_SEEN`], so a resent message is always among the remembered ones.
const MAX_IN_FLIGHT: usize = 64;
/// Ids remembered per person, to recognize resent messages.
const MAX_SEEN: usize = 256;
/// Other group members (besides the author) dialed for a file.
const MAX_EXTRA_SOURCES: usize = 3;
/// A file is given up after each of its authors failed to send it this often, or after we
/// failed to write it this often.
pub(super) const MAX_STRIKES: u32 = 3;
/// A transfer that has been silent for this long makes way for another one.
pub(super) const STALL: Duration = Duration::from_secs(if cfg!(test) { 8 } else { 15 });
/// Groups we left and deleted that are remembered.
const MAX_DEPARTED: usize = 200;
/// How often we tell one person, per link, that we left a group after all.
const MAX_LEFT_AGAIN: usize = MAX_DEPARTED;
/// Shown in place of messages there was no room for.
const MORE_WAITING: &str = "More messages are waiting. Open this chat or reply to get them.";
/// Least time between two rounds of updating names everywhere.
const NAMES_INTERVAL: Duration = Duration::from_secs(1);
/// How long closing waits for files being attached and messages being saved.
pub(super) const CLOSE_PATIENCE: Duration = Duration::from_secs(2);
/// A link nobody needs is closed after this long without use.
const IDLE_LINK: Duration = Duration::from_secs(10 * 60);
/// People of recent conversations to say hello to when coming online, so that what they
/// have for us arrives right away instead of with their next try.
const MAX_GREETED: usize = 16;
/// How long to leave alone someone whose app has no chat yet.
const UNSUPPORTED_RETRY: Duration = Duration::from_secs(60 * 60);
/// Answers waiting for a link with a full queue. Someone who lets more pile up asks
/// without ever listening.
const MAX_BACKLOG: usize = 4096;
/// Minor changes are saved together.
pub(super) const SAVE_DELAY: Duration = Duration::from_secs(1);
/// How often download progress reaches the UI.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(300);
/// Least time between two message sounds.
const SOUND_GAP: Duration = Duration::from_secs(2);
/// [`ChatFrame::Extension`]: the sender's clock (Unix ms, `i64` little-endian), right
/// after its `Hello`. Lets the other side put messages from a wrong clock in their place.
const CLOCK_EXTENSION: u16 = 1;

/// What the service needs from the app.
pub struct Host {
    pub shared: Shared,
    pub dir: PathBuf,
    /// Unix milliseconds.
    pub now_ms: Box<dyn Fn() -> i64 + Send + Sync>,
    /// Plays the new-message sound.
    pub cue: Box<dyn Fn() + Send + Sync>,
    /// [`crate::attach::prepare`].
    pub prepare: fn(&Path) -> Result<Attachment>,
    /// [`CLOSE_PATIENCE`].
    pub close_patience: Duration,
}

/// Requests other than the UI's.
pub enum Control {
    TransferLimit(Option<u32>),
    ConfigChanged,
    Shutdown,
}

pub struct Inputs<T> {
    pub commands: mpsc::UnboundedReceiver<ChatCommand>,
    pub controls: mpsc::UnboundedReceiver<Control>,
    pub nodes: mpsc::UnboundedReceiver<Option<T>>,
}

/// Run the service until [`Control::Shutdown`].
pub async fn run<T: Transport>(
    host: Host,
    out: Arc<Mutex<Arc<ChatState>>>,
    mut inputs: Inputs<T>,
) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    // Bounded: someone sending faster than we can store waits.
    let (link_tx, mut link_rx) = mpsc::channel(64);
    let layout = Layout::new(host.dir.clone());
    let report = tx.clone();
    let store = Store::open(layout.clone(), move |done| {
        let _ = report.send(Internal::Store(done));
    });
    let store = match store {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("chat is unavailable: {e}");
            return;
        }
    };
    let Some(Internal::Store(Done::Loaded(loaded))) = rx.recv().await else {
        return;
    };
    let mut s = Service::new(host, out, layout, store, tx, link_tx, *loaded);
    s.publish();
    loop {
        let wake = s.next_wake();
        let sleep = async {
            match wake {
                Some(t) => tokio::time::sleep_until(t.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            // Before we know who we are (the very first start) they wait.
            Some(cmd) = inputs.commands.recv(), if !s.me.is_empty() => s.on_command(cmd),
            c = inputs.controls.recv() => match c {
                Some(Control::Shutdown) | None => break,
                Some(Control::TransferLimit(limit)) => s.on_transfer_limit(limit),
                Some(Control::ConfigChanged) => s.on_config_changed(),
            },
            Some(node) = inputs.nodes.recv() => s.on_node(node),
            Some(ev) = rx.recv() => s.on_internal(ev),
            Some(ev) = link_rx.recv() => {
                s.on_link_event(ev);
                // A backlog arriving is one change for the UI.
                for _ in 0..256 {
                    let Ok(ev) = link_rx.try_recv() else { break };
                    s.on_link_event(ev);
                }
            }
            () = sleep => {}
        }
        s.drive();
        s.publish();
    }
    // Messages typed just before closing.
    while !s.me.is_empty()
        && let Ok(cmd) = inputs.commands.try_recv()
    {
        s.on_command(cmd);
    }
    s.on_node(None);
    s.closing = true;
    let deadline = tokio::time::Instant::now() + s.host.close_patience;
    while !(s.sends.is_empty() && s.unsaved.is_empty())
        && let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await
    {
        s.on_internal(ev);
    }
    s.send_without_files();
    s.push_state();
    let _ = tokio::task::spawn_blocking(move || s.store.close()).await;
}

// ---------------------------------------------------------------- state

enum Internal<L> {
    Store(Done),
    Accepted(L),
    /// A link whose queue was full has room again.
    Drained { peer: String, key: u64 },
    Dialed { peer: String, attempt: u64, result: Result<L> },
    Prepared { job: u64, files: Vec<Result<Prepared, String>> },
    Fetched { hash: BlobHash, run: u64, result: Result<()> },
}

struct LinkEvent<L: Link> {
    peer: String,
    key: u64,
    /// `None`: closed.
    event: Option<Event<L::Request>>,
}

/// A file copied into chat storage, not in its final place yet.
struct Prepared {
    from: PathBuf,
    meta: Attachment,
    tmp: PathBuf,
}

/// What a [`Done::Adopted`] is about.
enum Job {
    Send { id: u64, files: Vec<Attachment> },
    /// And where it goes.
    Download(BlobHash, PathBuf),
    /// For the reply in this [`SendJob`].
    Reply(u64),
}

/// Someone we talk to, or know of from a group.
struct Person<L> {
    /// As they announced it.
    name: String,
    ticket: Option<String>,
    /// Last messages received from them.
    seen: VecDeque<MessageId>,
    link: Option<Connected<L>>,
    dialing: Option<(u64, AbortHandle)>,
    /// Dials failed since they were last heard from.
    failures: u32,
    next_dial: Option<Instant>,
}

impl<L> Default for Person<L> {
    fn default() -> Self {
        Self {
            name: String::new(),
            ticket: None,
            seen: VecDeque::new(),
            link: None,
            dialing: None,
            failures: 0,
            next_dial: None,
        }
    }
}

struct Connected<L> {
    link: L,
    key: u64,
    dialed_by_us: bool,
    since: Instant,
    last_used: Instant,
    /// Sent on this link, not acknowledged yet.
    in_flight: HashMap<MessageId, ChatTarget>,
    groups_sent: Vec<(GroupId, Version)>,
    /// Its queue is full: these frames, and any more messages, go once it has drained.
    backlog: VecDeque<ChatFrame>,
    draining: bool,
    /// How far our clock is ahead of theirs.
    clock_offset_ms: i64,
    /// We refused something of theirs. They keep it until the next link.
    refused: bool,
    /// Times we told them again that we left a group.
    left_again: usize,
    /// Files being sent to them.
    serving: Arc<AtomicUsize>,
}

struct Entry {
    pos: u64,
    len: u64,
    msg: Arc<Message>,
}

struct Conv {
    unread: usize,
    last_activity_ms: i64,
    hidden: bool,
    /// We wrote in it, made the group, or a contact added us: we want to hear from it.
    wrote: bool,
    /// Messages from people we don't know while that isn't so, since we last looked.
    unanswered: usize,
    unanswered_bytes: u64,
    /// The line saying that there is no room for more of them.
    notice: Option<MessageId>,
    /// By time, then by when they were stored.
    entries: Vec<Entry>,
    /// The log from here on is in `entries`.
    from: u64,
    end: u64,
    loading_older: bool,
    /// As published. Rebuilt when `dirty`.
    view: Arc<Conversation>,
    dirty: bool,
}

/// A message of ours that isn't everywhere yet.
struct Outgoing {
    conv: ConversationId,
    pos: u64,
    wire: WireMessage,
    pending: BTreeSet<String>,
    total: usize,
}

/// A `Send` whose files are being prepared. Later messages of the conversation wait.
struct SendJob {
    id: u64,
    to: ConversationId,
    text: String,
    reply_to: Option<ReplyRef>,
    /// The message it replies to is being looked up.
    finding: bool,
    /// What it was asked to send, by name.
    names: Vec<String>,
    files: Option<Vec<Attachment>>,
    /// Pasted images, to be deleted once the message is saved.
    pasted: Vec<PathBuf>,
    /// Files that couldn't be attached, and nobody is there to read an error.
    lost: Vec<String>,
}

#[derive(Default)]
struct Download {
    progress: Arc<AtomicU64>,
    /// As last published.
    shown: u64,
    running: Option<Running>,
    /// Complete; moving into place.
    adopting: bool,
    /// Asked since the last pause, without luck.
    tried: Vec<Source>,
    rounds: u32,
    /// Failures of authors who were online.
    strikes: HashMap<String, u32>,
    /// Failures of our own.
    troubles: u32,
    retry_at: Option<Instant>,
    failed: Option<String>,
}

struct Running {
    run: u64,
    source: Source,
    /// The link it was asked on ([`Connected::key`]).
    link: u64,
    task: AbortHandle,
    /// Bytes that were there before. Unknown (the largest number) until it gets going.
    from: Arc<AtomicU64>,
    /// When something last arrived.
    moved_at: Instant,
}

/// Someone who may have a file, and its size according to one of its authors.
#[derive(Clone, PartialEq)]
struct Source {
    peer: String,
    size: u64,
}

/// What we read from the app's config.
#[derive(Default, PartialEq)]
struct Settings {
    display_name: String,
    contacts: HashMap<String, String>,
    only_contacts: bool,
}

struct Service<T: Transport> {
    host: Host,
    out: Arc<Mutex<Arc<ChatState>>>,
    layout: Layout,
    store: Store,
    tx: mpsc::UnboundedSender<Internal<T::Link>>,
    link_tx: mpsc::Sender<LinkEvent<T::Link>>,

    settings: Settings,
    /// Our endpoint id; empty until the first time the node is up.
    me: String,
    node: Option<T>,
    accepting: Option<AbortHandle>,
    limit: Option<u32>,

    people: HashMap<String, Person<T::Link>>,
    convs: HashMap<ConversationId, Conv>,
    groups: HashMap<GroupId, Group>,
    departed: Vec<Departed>,
    outbox: Vec<Outgoing>,
    /// Received, not known to be on disk yet.
    unsaved: HashSet<(String, MessageId)>,
    sends: Vec<SendJob>,
    jobs: HashMap<u64, Job>,

    blobs: HashMap<BlobHash, SavedBlob>,
    files: HashMap<BlobHash, PathBuf>,
    downloads: HashMap<BlobHash, Download>,
    /// Who was asked for a file and stayed silent: others go first.
    silent: HashMap<BlobHash, Vec<String>>,
    /// Held while writing a partial file: a cancelled transfer takes a moment to be gone.
    parts: HashMap<BlobHash, Arc<tokio::sync::Mutex<()>>>,

    /// What the user is looking at right now.
    viewing: Option<ConversationId>,
    /// What they looked at last: still on screen, maybe in a window without focus.
    opened: Option<ConversationId>,
    /// Automatic downloads: the day (since 1970) and its bytes.
    auto_used: (i64, u64),
    /// People to dial once.
    greet: Vec<String>,
    error: Option<String>,
    next_key: u64,

    /// When [`Service::drive`] last ran; deadlines up to here have been handled.
    now: Instant,
    progress_at: Instant,
    save_at: Option<Instant>,
    blobs_dirty: bool,
    list_dirty: bool,
    cue_wanted: bool,
    last_cue: Option<Instant>,
    /// Someone goes by another name now.
    names_stale: bool,
    names_at: Option<Instant>,
    /// The app is closing.
    closing: bool,
}

/// The people of `id` other than us.
fn others(groups: &HashMap<GroupId, Group>, me: &str, id: &ConversationId) -> Vec<String> {
    match id {
        ConversationId::Direct(peer) => vec![peer.clone()],
        ConversationId::Group(g) => groups
            .get(g)
            .map(|g| g.others(me).map(str::to_string).collect())
            .unwrap_or_default(),
    }
}

fn target_of(id: &ConversationId) -> ChatTarget {
    match id {
        ConversationId::Direct(_) => ChatTarget::Direct,
        ConversationId::Group(g) => ChatTarget::Group(*g),
    }
}

impl<T: Transport> Service<T> {
    fn new(
        host: Host,
        out: Arc<Mutex<Arc<ChatState>>>,
        layout: Layout,
        store: Store,
        tx: mpsc::UnboundedSender<Internal<T::Link>>,
        link_tx: mpsc::Sender<LinkEvent<T::Link>>,
        loaded: Loaded,
    ) -> Self {
        let now = Instant::now();
        let mut s = Self {
            host,
            out,
            layout,
            store,
            tx,
            link_tx,
            settings: Settings::default(),
            me: loaded.saved.me,
            node: None,
            accepting: None,
            limit: None,
            people: HashMap::new(),
            convs: HashMap::new(),
            groups: loaded.saved.groups.into_iter().map(|g| (g.info.id, g)).collect(),
            departed: loaded.saved.departed,
            outbox: Vec::new(),
            unsaved: HashSet::new(),
            sends: Vec::new(),
            jobs: HashMap::new(),
            blobs: loaded.blobs,
            files: loaded.files,
            downloads: HashMap::new(),
            silent: HashMap::new(),
            parts: HashMap::new(),
            viewing: None,
            opened: None,
            auto_used: (loaded.saved.auto_day, loaded.saved.auto_bytes),
            greet: Vec::new(),
            error: loaded.error,
            next_key: 1,
            now,
            progress_at: now,
            save_at: None,
            blobs_dirty: false,
            list_dirty: true,
            cue_wanted: false,
            last_cue: None,
            names_stale: false,
            names_at: None,
            closing: false,
        };
        s.settings = s.read_settings();
        for p in loaded.saved.people {
            let person = s.people.entry(p.id).or_default();
            (person.name, person.ticket, person.seen) = (p.name, p.ticket, p.seen.into());
        }
        for (o, msg) in loaded.outbox {
            let StoredBody::User { text, attachments, reply_to } = msg.body else { continue };
            s.outbox.push(Outgoing {
                pos: o.pos,
                wire: WireMessage {
                    id: msg.id,
                    target: target_of(&o.conversation),
                    sent_at_ms: msg.at_ms,
                    text,
                    attachments,
                    reply_to,
                },
                conv: o.conversation,
                pending: o.pending.into_iter().collect(),
                total: o.total,
            });
        }
        let mut saved: HashMap<ConversationId, SavedConversation> =
            loaded.saved.conversations.into_iter().map(|c| (c.id.clone(), c)).collect();
        for c in loaded.conversations {
            let info = saved.remove(&c.id);
            let latest = c.records.iter().map(|r| r.msg.at_ms).max();
            if latest.is_none() && c.end == LOG_START && matches!(c.id, ConversationId::Direct(_)) {
                // Opened once, never used.
                continue;
            }
            let conv = s.conversation(&c.id);
            (conv.from, conv.end) = (c.from, c.end);
            if let Some(i) = info {
                conv.unread = i.unread;
                conv.hidden = i.hidden;
                conv.wrote = i.wrote;
                conv.unanswered = i.unanswered;
                conv.unanswered_bytes = i.unanswered_bytes;
                conv.notice = i.notice;
                conv.last_activity_ms = i.last_activity_ms;
            }
            conv.last_activity_ms = conv.last_activity_ms.max(latest.unwrap_or(0));
            for r in &c.records {
                // Stored right before a crash, with the index still behind.
                if let StoredBody::User { attachments, .. } = &r.msg.body {
                    for a in attachments {
                        add_blob_ref(&mut s.blobs, &c.id, &r.msg, a);
                    }
                }
            }
            s.insert_records(&c.id, c.records);
        }
        let ids: Vec<GroupId> = s.groups.values().filter(|g| !g.left).map(|g| g.info.id).collect();
        for id in ids {
            s.conversation(&ConversationId::Group(id));
        }
        s
    }

    fn read_settings(&self) -> Settings {
        let cfg = self.host.shared.config();
        Settings {
            display_name: cfg.display_name.clone(),
            contacts: cfg.contacts.iter().map(|c| (c.id.clone(), c.name.clone())).collect(),
            only_contacts: cfg.only_contacts_can_call,
        }
    }

    fn new_key(&mut self) -> u64 {
        self.next_key += 1;
        self.next_key
    }

    fn fail(&mut self, text: impl Into<String>) {
        let text = text.into();
        tracing::warn!("chat: {text}");
        self.error = Some(text);
        self.list_dirty = true;
    }

    // ------------------------------------------------------------ inputs

    fn on_command(&mut self, cmd: ChatCommand) {
        match cmd {
            ChatCommand::Open(id) => self.open(id),
            ChatCommand::SetViewing(id) => self.set_viewing(id),
            ChatCommand::Send { to, text, files, reply_to } => {
                self.queue_send(to, text, files, reply_to);
            }
            ChatCommand::CreateGroup { id, name, members } => self.create_group(id, name, members),
            ChatCommand::RenameGroup { id, name } => {
                let to = group_name(&name);
                self.edit_group(id, |info| Ok(Edit::Rename { from: info.name.clone(), to }));
            }
            ChatCommand::AddMembers { id, members } => self.add_members(id, members),
            ChatCommand::LeaveGroup(id) => self.edit_group(id, |_| Ok(Edit::Leave)),
            ChatCommand::DeleteConversation(id) => self.delete_conversation(&id),
            ChatCommand::DeleteMessage { conversation, id } => {
                self.delete_message(&conversation, id);
            }
            ChatCommand::LoadOlder(id) => {
                if let Some(c) = self.convs.get_mut(&id)
                    && c.from > LOG_START
                    && !std::mem::replace(&mut c.loading_older, true)
                {
                    self.store.push(Op::ReadOlder { conversation: id, before: c.from });
                }
            }
            ChatCommand::Download(hash) => self.download(hash),
            ChatCommand::CancelDownload(hash) => {
                if let Some(b) = self.blobs.get_mut(&hash) {
                    b.wanted = None;
                    self.blobs_dirty = true;
                }
                self.drop_if_silent(&hash);
                self.drop_download(&hash);
                self.refresh_file(&hash);
            }
            ChatCommand::DismissError => {
                self.error = None;
                self.list_dirty = true;
            }
        }
    }

    fn on_internal(&mut self, ev: Internal<T::Link>) {
        match ev {
            Internal::Store(done) => self.on_store(done),
            Internal::Accepted(link) => self.link_up(link, false),
            Internal::Drained { peer, key } => self.on_drained(&peer, key),
            Internal::Dialed { peer, attempt, result } => self.on_dialed(peer, attempt, result),
            Internal::Prepared { job, files } => self.on_prepared(job, files),
            Internal::Fetched { hash, run, result } => self.on_fetched(hash, run, result),
        }
    }

    fn on_store(&mut self, done: Done) {
        match done {
            Done::Loaded(_) => {}
            Done::Stored(acks) => {
                let mut by_peer: HashMap<String, Vec<MessageId>> = HashMap::new();
                for (peer, id) in acks {
                    let key = (peer, id);
                    self.unsaved.remove(&key);
                    by_peer.entry(key.0).or_default().push(id);
                }
                for (peer, ids) in by_peer {
                    self.send_frame(&peer, ChatFrame::Received(ids));
                }
                // Only now may the saved state say that we have seen them.
                self.mark_dirty();
            }
            Done::GroupStored { peer, id, revision } => {
                self.send_frame(&peer, ChatFrame::GroupReceived { id, revision });
            }
            Done::Older { conversation, before, records, from } => {
                let Some(c) = self.convs.get_mut(&conversation) else { return };
                c.loading_older = false;
                // Unless the history was trimmed or deleted meanwhile.
                if c.from == before {
                    c.from = from;
                    c.dirty = true;
                    self.insert_records(&conversation, records);
                }
            }
            Done::Adopted { job, result } => match (self.jobs.remove(&job), result) {
                (Some(Job::Send { id, files }), result) => {
                    let files = match result {
                        Ok(()) => files,
                        Err(e) => {
                            if let Some(j) = self.sends.iter_mut().find(|j| j.id == id) {
                                j.pasted.clear();
                            }
                            self.not_attached(id, format!("your files: {e}"));
                            Vec::new()
                        }
                    };
                    self.send_ready(id, files);
                }
                (Some(Job::Download(hash, path)), result) => {
                    self.on_downloaded(hash, path, result);
                }
                _ => {}
            },
            Done::Found { job, msg } => {
                let Some(Job::Reply(id)) = self.jobs.remove(&job) else { return };
                let Some(job) = self.sends.iter_mut().find(|j| j.id == id) else { return };
                job.finding = false;
                job.reply_to = msg.and_then(|m| {
                    let StoredBody::User { text, attachments, .. } = &m.body else { return None };
                    Some(reply_ref(m.id, &m.author, text, attachments.first()))
                });
                if job.reply_to.is_none() {
                    self.fail("The message you replied to is gone. Yours was sent without it.");
                }
                self.send_finished();
            }
            Done::Failing(e) => self.fail(format!("Couldn't save your chats, trying again: {e}")),
        }
    }

    fn on_transfer_limit(&mut self, limit: Option<u32>) {
        self.limit = limit;
        if let Some(n) = &self.node {
            n.set_transfer_limit(limit);
        }
        for r in self.downloads.values_mut().filter_map(|d| d.running.as_mut()) {
            r.moved_at = Instant::now();
        }
        // Running downloads show as waiting while paused.
        let hashes: Vec<BlobHash> = self.downloads.keys().copied().collect();
        for h in hashes {
            self.refresh_file(&h);
        }
    }

    fn paused(&self) -> bool {
        self.limit == Some(0)
    }

    fn on_config_changed(&mut self) {
        let new = self.read_settings();
        if new == self.settings {
            return;
        }
        let renamed = new.display_name != self.settings.display_name;
        self.settings = new;
        self.refresh_names();
        let welcome: Vec<ConversationId> = self
            .convs
            .keys()
            .filter(|id| matches!(id, ConversationId::Direct(p) if self.settings.contacts.contains_key(p)))
            .cloned()
            .collect();
        for id in welcome {
            self.make_room(&id);
        }
        self.retry_refused();
        if renamed {
            let hello = self.hello();
            let online: Vec<String> = self
                .people
                .iter()
                .filter(|(_, p)| p.link.is_some())
                .map(|(id, _)| id.clone())
                .collect();
            for p in online {
                self.send_frame(&p, hello.clone());
            }
        }
    }

    fn on_node(&mut self, node: Option<T>) {
        if let Some(t) = self.accepting.take() {
            t.abort();
        }
        for p in self.people.values_mut() {
            if let Some(l) = p.link.take() {
                l.link.close("going offline");
            }
            if let Some((_, t)) = p.dialing.take() {
                t.abort();
            }
            (p.failures, p.next_dial) = (0, None);
        }
        let hashes: Vec<BlobHash> = self.downloads.keys().copied().collect();
        for h in hashes {
            if let Some(r) = self.downloads.get_mut(&h).and_then(|d| d.running.take()) {
                r.task.abort();
                self.refresh_file(&h);
            }
        }
        for c in self.convs.values_mut() {
            c.dirty = true;
        }
        self.node = node;
        let Some(node) = self.node.clone() else { return };

        node.set_transfer_limit(self.limit);
        let id = node.id();
        if self.me != id {
            self.me = id;
            for g in self.groups.values_mut() {
                g.left = !has(&g.info, &self.me);
            }
            self.mark_dirty();
        }
        let tx = self.tx.clone();
        let accept = tokio::spawn(async move {
            loop {
                match node.accept().await {
                    Ok(Some(link)) => {
                        if tx.send(Internal::Accepted(link)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(e) => {
                        tracing::warn!("accepting a chat failed: {e:#}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        });
        self.accepting = Some(accept.abort_handle());
        self.greet = self.recent_people();
    }

    /// People of the latest conversations.
    fn recent_people(&self) -> Vec<String> {
        let mut recent: Vec<_> = self.convs.iter().filter(|(_, c)| !c.hidden).collect();
        recent.sort_by_key(|(_, c)| std::cmp::Reverse(c.last_activity_ms));
        let mut out: Vec<String> = Vec::new();
        for (id, _) in recent {
            for p in others(&self.groups, &self.me, id) {
                if out.len() < MAX_GREETED && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        out
    }

    // ------------------------------------------------------------ deadlines

    /// Start whatever is due. Runs after every event.
    fn drive(&mut self) {
        self.now = Instant::now();
        if self.node.is_some() {
            self.drop_stalled();
            self.start_downloads();
            let needed = self.needed_people();
            self.dial(&needed);
            self.close_idle_links(&needed);
        }
        if self.names_stale && self.names_due().is_none_or(|t| t <= self.now) {
            self.refresh_names();
        }
        self.show_progress();
        if self.save_at.is_some_and(|t| t <= self.now) {
            self.push_state();
        } else if self.blobs_dirty {
            self.push_blobs();
        }
    }

    /// When names may be updated again.
    fn names_due(&self) -> Option<Instant> {
        self.names_at.map(|t| t + NAMES_INTERVAL)
    }

    /// When something is due next, if nothing else happens.
    fn next_wake(&self) -> Option<Instant> {
        let mut due: Vec<Instant> = self.save_at.into_iter().collect();
        due.extend(self.names_due().filter(|_| self.names_stale));
        if self.node.is_some() {
            let needed = self.needed_people();
            if self.dials() < MAX_DIALS {
                due.extend(
                    needed
                        .iter()
                        .filter_map(|p| self.people.get(p))
                        .filter(|p| p.link.is_none() && p.dialing.is_none())
                        .filter_map(|p| p.next_dial),
                );
            }
            for (id, p) in &self.people {
                if let Some(l) = &p.link
                    && !needed.contains(id)
                {
                    due.push(l.last_used + IDLE_LINK);
                }
            }
            if !self.paused() {
                due.extend(self.downloads.values().filter_map(|d| d.retry_at));
                if self.downloads.values().any(|d| d.running.is_some()) {
                    due.push(self.progress_at + PROGRESS_INTERVAL);
                }
            }
        }
        due.into_iter().filter(|t| *t > self.now).min()
    }

    /// Who we have a reason to be connected to, most pressing first.
    fn needed_people(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut add = |id: &str| {
            if id != self.me && seen.insert(id.to_string()) {
                out.push(id.to_string());
            }
        };
        if let Some(v) = &self.viewing {
            others(&self.groups, &self.me, v).iter().for_each(|p| add(p));
        }
        for o in &self.outbox {
            o.pending.iter().for_each(|p| add(p));
        }
        for g in self.groups.values().filter(|g| g.info.editor == self.me) {
            for p in g.others(&self.me).filter(|p| !g.is_synced(p)) {
                // Someone who never knew us in the group can't learn from us that we left.
                if !g.left || g.synced.contains_key(p) {
                    add(p);
                }
            }
        }
        if !self.paused() {
            for b in self.blobs.values().filter(|b| b.wanted.is_some()) {
                let mut extra = BTreeSet::new();
                for Source { peer, .. } in self.sources(b) {
                    if b.refs.iter().any(|r| r.author == peer)
                        || extra.len() < MAX_EXTRA_SOURCES
                        || extra.contains(&peer)
                    {
                        add(&peer);
                        extra.insert(peer);
                    }
                }
            }
        }
        self.greet.iter().for_each(|p| add(p));
        out
    }

    fn mark_dirty(&mut self) {
        self.save_at.get_or_insert(self.now + SAVE_DELAY);
    }

    fn push_blobs(&mut self) {
        if std::mem::take(&mut self.blobs_dirty) {
            self.store.push(Op::SaveBlobs(self.blobs.values().cloned().collect()));
        }
    }

    /// Save everything now (on the store thread).
    fn push_state(&mut self) {
        self.forget_groups();
        self.push_blobs();
        self.save_at = None;
        let known = |id: &String| {
            self.settings.contacts.contains_key(id)
                || self.convs.contains_key(&ConversationId::Direct(id.clone()))
                || self.groups.values().any(|g| has(&g.info, id))
        };
        let saved = Saved {
            me: self.me.clone(),
            conversations: self
                .convs
                .iter()
                .map(|(id, c)| SavedConversation {
                    id: id.clone(),
                    unread: c.unread,
                    last_activity_ms: c.last_activity_ms,
                    hidden: c.hidden,
                    wrote: c.wrote,
                    unanswered: c.unanswered,
                    unanswered_bytes: c.unanswered_bytes,
                    notice: c.notice,
                })
                .collect(),
            groups: self.groups.values().cloned().collect(),
            departed: self.departed.clone(),
            people: self
                .people
                .iter()
                .filter(|(id, p)| {
                    known(id) && !(p.name.is_empty() && p.ticket.is_none() && p.seen.is_empty())
                })
                .map(|(id, p)| SavedPerson {
                    id: id.clone(),
                    name: p.name.clone(),
                    ticket: p.ticket.clone(),
                    // What isn't on disk yet must be taken when it is sent again.
                    seen: p
                        .seen
                        .iter()
                        .filter(|m| !self.unsaved.contains(&(id.clone(), **m)))
                        .copied()
                        .collect(),
                })
                .collect(),
            outbox: self
                .outbox
                .iter()
                .map(|o| SavedOutgoing {
                    conversation: o.conv.clone(),
                    id: o.wire.id,
                    pos: o.pos,
                    pending: o.pending.iter().cloned().collect(),
                    total: o.total,
                })
                .collect(),
            auto_day: self.auto_used.0,
            auto_bytes: self.auto_used.1,
        };
        self.store.push(Op::SaveState(Box::new(saved)));
    }

    // ------------------------------------------------------------ links

    fn dials(&self) -> usize {
        self.people.values().filter(|p| p.dialing.is_some()).count()
    }

    fn dial(&mut self, needed: &[String]) {
        let Some(node) = self.node.clone() else { return };
        let mut free = MAX_DIALS.saturating_sub(self.dials());
        for id in needed {
            if free == 0 {
                return;
            }
            let attempt = self.new_key();
            let now = self.now;
            let person = self.people.entry(id.clone()).or_default();
            if person.link.is_some()
                || person.dialing.is_some()
                || person.next_dial.is_some_and(|t| t > now)
            {
                continue;
            }
            free -= 1;
            let target = dial_target(id, person.ticket.as_deref(), person.failures).to_string();
            let (node, tx, peer) = (node.clone(), self.tx.clone(), id.clone());
            let task = tokio::spawn(async move {
                let result = tokio::time::timeout(DIAL_TIMEOUT, node.dial(&target))
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")));
                let _ = tx.send(Internal::Dialed { peer, attempt, result });
            });
            person.dialing = Some((attempt, task.abort_handle()));
        }
    }

    fn on_dialed(&mut self, peer: String, attempt: u64, result: Result<T::Link>) {
        let Some(person) = self.people.get_mut(&peer) else { return };
        if person.dialing.as_ref().is_none_or(|(a, _)| *a != attempt) {
            if let Ok(link) = result {
                link.close("no longer needed");
            }
            return;
        }
        person.dialing = None;
        self.greet.retain(|p| *p != peer);
        match result {
            Ok(link) if link.remote_id() == peer => self.link_up(link, true),
            Ok(link) => link.close("not who we dialed"),
            Err(e) => {
                tracing::debug!("chat with {} is not reachable: {e:#}", short_id(&peer));
                let wait = if e.is::<ChatUnsupported>() {
                    UNSUPPORTED_RETRY
                } else {
                    dial_backoff(person.failures)
                };
                person.next_dial = Some(Instant::now() + wait);
                person.failures += 1;
            }
        }
    }

    /// Try someone again right away: the user is waiting for them.
    fn hurry(&mut self, peer: &str) {
        let person = self.people.entry(peer.to_string()).or_default();
        (person.failures, person.next_dial) = (0, None);
    }

    /// They share a group with us (that we are still in), or think so.
    fn in_a_group(&self, peer: &str) -> bool {
        self.groups.values().any(|g| !g.left && g.concerns(peer))
    }

    /// Whether they may write to us directly and add us to groups.
    fn may_contact(&self, peer: &str) -> bool {
        let conv = self.convs.get(&ConversationId::Direct(peer.to_string()));
        may_contact(
            self.settings.only_contacts,
            self.settings.contacts.contains_key(peer),
            conv.is_some_and(|c| c.wrote),
        )
    }

    /// Whether `peer` may leave something more with us in `id`. People we don't know can
    /// only leave so much until we look or answer.
    fn has_room(&self, peer: &str, id: &ConversationId) -> bool {
        if self.settings.contacts.contains_key(peer) || self.viewing.as_ref() == Some(id) {
            return true;
        }
        let (most, most_chats) = match id {
            ConversationId::Direct(_) => (MAX_UNANSWERED, MAX_UNANSWERED_CHATS),
            ConversationId::Group(_) => (MAX_UNANSWERED_IN_GROUP, MAX_UNANSWERED_GROUPS),
        };
        if let Some(c) = self.convs.get(id) {
            return c.wrote
                || (c.unanswered < most && c.unanswered_bytes < MAX_UNANSWERED_BYTES);
        }
        let unanswered = self.convs.iter().filter(|(other, c)| {
            !c.wrote
                && c.unanswered > 0
                && match (id, other) {
                    (ConversationId::Direct(_), ConversationId::Direct(p)) => {
                        !self.settings.contacts.contains_key(p)
                    }
                    (ConversationId::Group(_), ConversationId::Group(_)) => true,
                    _ => false,
                }
        });
        unanswered.count() < most_chats
    }

    /// Count something `peer` left with us since the log was `end` long.
    fn count_unanswered(&mut self, peer: &str, id: &ConversationId, end: u64) {
        let known = self.settings.contacts.contains_key(peer) || self.viewing.as_ref() == Some(id);
        let conv = self.conversation(id);
        if !known && !conv.wrote {
            conv.unanswered += 1;
            conv.unanswered_bytes += conv.end.saturating_sub(end);
        }
    }

    /// There was no room for something in `id`: say so there, once.
    fn note_more(&mut self, id: &ConversationId) {
        if self.convs.get(id).is_some_and(|c| c.notice.is_none()) {
            let me = self.me.clone();
            let notice = self.append_system(id, &me, MORE_WAITING.into());
            let conv = self.conversation(id);
            (conv.notice, conv.hidden) = (Some(notice), false);
        }
    }

    /// Someone looked at `id`, or answered: whoever writes there may go on. `false` if
    /// nothing was held against them.
    fn make_room(&mut self, id: &ConversationId) -> bool {
        let Some(c) = self.convs.get_mut(id) else { return false };
        let notice = c.notice.take();
        if c.unanswered == 0 && notice.is_none() {
            return false;
        }
        (c.unanswered, c.unanswered_bytes) = (0, 0);
        if let Some(n) = notice {
            if c.entries.iter().any(|e| e.msg.id == n) {
                self.delete_message(id, n);
            } else {
                // Too far back to be in memory, or a power loss took it.
                self.store.push(Op::EraseMessage { conversation: id.clone(), id: n });
            }
        }
        self.mark_dirty();
        true
    }

    /// We didn't take something from `peer`.
    fn refused(&mut self, peer: &str, what: &str) {
        tracing::debug!("not taking {what} from {}", short_id(peer));
        if let Some(l) = self.people.get_mut(peer).and_then(|p| p.link.as_mut()) {
            l.refused = true;
        }
    }

    /// We may take now what we refused before. People send everything we don't have yet
    /// with each new link, so get new ones.
    fn retry_refused(&mut self) {
        self.retry_refused_but(&[]);
    }

    fn retry_refused_but(&mut self, not: &[String]) {
        let refused: Vec<String> = self
            .people
            .iter()
            .filter(|(id, p)| {
                p.link.as_ref().is_some_and(|l| l.refused) && !not.contains(id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for peer in refused {
            if let Some(l) = self.people.get(&peer).and_then(|p| p.link.as_ref()) {
                l.link.close("starting over");
            }
            self.link_down(&peer);
            self.hurry(&peer);
            self.greet.push(peer);
        }
    }

    /// We answered in `id`, or showed otherwise that we want to hear from it.
    fn welcome(&mut self, id: &ConversationId) {
        if !std::mem::replace(&mut self.conversation(id).wrote, true) {
            self.make_room(id);
            self.retry_refused();
        }
    }

    fn hello(&self) -> ChatFrame {
        ChatFrame::Hello {
            version: CHAT_VERSION,
            display_name: self.settings.display_name.clone(),
            ticket: self.host.shared.state().ticket.clone(),
        }
    }

    fn link_up(&mut self, link: T::Link, dialed_by_us: bool) {
        let peer = link.remote_id();
        if self.node.is_none() || peer == self.me || !is_valid_peer_id(&peer) {
            link.close("not now");
            return;
        }
        let known = self.settings.contacts.contains_key(&peer) || self.in_a_group(&peer);
        if !dialed_by_us && !known {
            let strangers = self
                .people
                .iter()
                .filter(|(id, p)| {
                    p.link.is_some()
                        && !self.settings.contacts.contains_key(*id)
                        && !self.in_a_group(id)
                })
                .count();
            if !self.may_contact(&peer) || strangers >= MAX_STRANGER_LINKS {
                tracing::debug!("refusing a chat from {}", short_id(&peer));
                link.close("not accepted");
                return;
            }
        }
        let now = Instant::now();
        let key = self.new_key();
        let hello = self.hello();
        let clock = (self.host.now_ms)().to_le_bytes().to_vec();
        let person = self.people.entry(peer.clone()).or_default();
        if let Some(old) = &person.link {
            let age = now - old.since;
            if !prefer_new_link(&self.me, &peer, old.dialed_by_us, dialed_by_us, age) {
                link.close("duplicate");
                return;
            }
            old.link.close("duplicate");
        }
        for frame in [hello, ChatFrame::Extension { kind: CLOCK_EXTENSION, data: clock }] {
            let _ = link.send(&frame);
        }
        let (tx, events, from) = (self.link_tx.clone(), link.clone(), peer.clone());
        tokio::spawn(async move {
            loop {
                let event = events.next_event().await;
                let closed = event.is_none();
                let ev = LinkEvent { peer: from.clone(), key, event };
                if tx.send(ev).await.is_err() || closed {
                    return;
                }
            }
        });
        person.link = Some(Connected {
            link,
            key,
            dialed_by_us,
            since: now,
            last_used: now,
            in_flight: HashMap::new(),
            groups_sent: Vec::new(),
            backlog: VecDeque::new(),
            draining: false,
            clock_offset_ms: 0,
            refused: false,
            left_again: 0,
            serving: Arc::default(),
        });
        self.greet.retain(|p| *p != peer);
        for d in self.downloads.values_mut() {
            // They may have it.
            d.tried.retain(|s| s.peer != peer);
            d.retry_at = None;
        }
        self.touch_person(&peer);
        self.flush(&peer);
    }

    fn link_down(&mut self, peer: &str) {
        let Some(person) = self.people.get_mut(peer) else { return };
        person.link = None;
        // A `Hello` resets the count, so someone who keeps hanging up on us is left alone
        // for longer and longer.
        person.next_dial = Some(Instant::now() + dial_backoff(person.failures));
        person.failures += 1;
        self.touch_person(peer);
    }

    fn close_idle_links(&mut self, needed: &[String]) {
        let mut idle = Vec::new();
        for (id, p) in &mut self.people {
            let Some(l) = &mut p.link else { continue };
            if l.serving.load(Ordering::Relaxed) > 0 || needed.contains(id) {
                l.last_used = self.now;
            } else if l.last_used + IDLE_LINK <= self.now {
                l.link.close("idle");
                idle.push(id.clone());
            }
        }
        for id in idle {
            self.link_down(&id);
        }
    }

    fn send_frame(&mut self, peer: &str, frame: ChatFrame) {
        if let Some(l) = self.people.get_mut(peer).and_then(|p| p.link.as_mut()) {
            l.send(frame);
            self.wait_if_full(peer);
        }
    }

    /// Hear about it when a link that is full has room again.
    fn wait_if_full(&mut self, peer: &str) {
        let Some(l) = self.people.get_mut(peer).and_then(|p| p.link.as_mut()) else { return };
        if l.backlog.is_empty() || std::mem::replace(&mut l.draining, true) {
            return;
        }
        let (link, tx, peer, key) = (l.link.clone(), self.tx.clone(), peer.to_string(), l.key);
        tokio::spawn(async move {
            link.flushed().await;
            let _ = tx.send(Internal::Drained { peer, key });
        });
    }

    fn on_drained(&mut self, peer: &str, key: u64) {
        let link = self.people.get_mut(peer).and_then(|p| p.link.as_mut());
        let Some(l) = link.filter(|l| l.key == key) else { return };
        l.draining = false;
        for frame in std::mem::take(&mut l.backlog) {
            l.send(frame);
        }
        self.flush(peer);
    }

    fn on_link_event(&mut self, ev: LinkEvent<T::Link>) {
        let LinkEvent { peer, key, event } = ev;
        let Some(person) = self.people.get_mut(&peer) else { return };
        let Some(link) = person.link.as_mut().filter(|l| l.key == key) else { return };
        link.last_used = Instant::now();
        let frame = match event {
            None => return self.link_down(&peer),
            Some(Event::BlobRequest(r)) => return self.serve(&peer, r),
            Some(Event::Frame(f)) => f,
        };
        match frame {
            ChatFrame::Hello { display_name, ticket, .. } => {
                let allow_local = self.node.as_ref().is_some_and(Transport::allow_local);
                let (name, ticket) =
                    (clean_name(&display_name), clean_ticket_for(&peer, ticket, allow_local));
                person.failures = 0;
                person.ticket = ticket.or(person.ticket.take());
                self.names_stale |= person.name != name;
                person.name = name;
                self.mark_dirty();
            }
            ChatFrame::Message(m) => self.on_message(&peer, m),
            ChatFrame::Received(ids) => self.on_received(&peer, &ids),
            ChatFrame::Group(info) => self.on_group(&peer, info),
            ChatFrame::GroupReceived { id, revision } => self.on_group_received(&peer, id, revision),
            ChatFrame::Extension { kind: CLOCK_EXTENSION, data } => {
                if let Ok(theirs) = data.try_into().map(i64::from_le_bytes) {
                    link.clock_offset_ms = (self.host.now_ms)().saturating_sub(theirs);
                }
            }
            ChatFrame::Extension { .. } => {}
        }
    }

    /// Send `peer` what they are missing: groups first, then messages in order.
    fn flush(&mut self, peer: &str) {
        let Some(l) = self.people.get_mut(peer).and_then(|p| p.link.as_mut()) else { return };
        for g in self.groups.values().filter(|g| !g.left) {
            if !g.is_synced(peer) {
                l.send_group(g, peer);
            }
        }
        // Per conversation: one they don't accept must not hold up the others.
        let mut on_the_way: HashMap<ChatTarget, usize> = HashMap::new();
        for target in l.in_flight.values() {
            *on_the_way.entry(*target).or_default() += 1;
        }
        for o in self.outbox.iter().filter(|o| o.pending.contains(peer)) {
            if !l.backlog.is_empty() {
                break;
            }
            let count = on_the_way.entry(o.wire.target).or_default();
            if *count >= MAX_IN_FLIGHT || l.in_flight.contains_key(&o.wire.id) {
                continue;
            }
            if let ChatTarget::Group(g) = o.wire.target
                && let Some(g) = self.groups.get(&g).filter(|g| !g.left)
            {
                // Once per link even if they should have it: they may have lost it.
                l.send_group(g, peer);
            }
            l.send(ChatFrame::Message(o.wire.clone()));
            l.in_flight.insert(o.wire.id, o.wire.target);
            *count += 1;
        }
        // They stop listening to us once they know we left, so that goes last.
        for g in self.groups.values().filter(|g| g.left) {
            let id = ConversationId::Group(g.info.id);
            let waiting = self.outbox.iter().any(|o| {
                o.conv == id && o.pending.contains(peer) && !l.in_flight.contains_key(&o.wire.id)
            });
            if !waiting && !g.is_synced(peer) {
                l.send_group(g, peer);
            }
        }
        self.wait_if_full(peer);
    }

    /// Send the group's messages to `peer` again: they know us as a member now, and may
    /// have refused them before.
    fn flush_group_again(&mut self, peer: &str, id: GroupId) {
        let conv = ConversationId::Group(id);
        if let Some(l) = self.people.get_mut(peer).and_then(|p| p.link.as_mut()) {
            for o in self.outbox.iter().filter(|o| o.conv == conv) {
                l.in_flight.remove(&o.wire.id);
            }
        }
        self.flush(peer);
    }

    // ------------------------------------------------------------ receiving

    fn on_message(&mut self, peer: &str, m: WireMessage) {
        let (id, welcome) = match m.target {
            ChatTarget::Direct => {
                (ConversationId::Direct(peer.into()), self.may_contact(peer))
            }
            ChatTarget::Group(g) => (
                ConversationId::Group(g),
                self.groups.get(&g).is_some_and(|g| !g.left && has(&g.info, peer)),
            ),
        };
        let key = (peer.to_string(), m.id);
        let Some(person) = self.people.get(peer) else { return };
        let known = person.seen.contains(&m.id)
            || self.convs.get(&id).is_some_and(|c| {
                c.entries.iter().any(|e| e.msg.id == m.id && e.msg.author == peer)
            });
        if known {
            // Our answer got lost. (If it isn't on disk yet, that answer is still to come.)
            // They may have left the group since: they wait for it all the same.
            if !self.unsaved.contains(&key) {
                self.send_frame(peer, ChatFrame::Received(vec![m.id]));
            }
            return;
        }
        if !welcome {
            return self.refused(peer, "a message");
        }
        let Some(m) = clean_message(m) else {
            tracing::debug!("ignoring a bad message from {}", short_id(peer));
            return;
        };
        if !self.has_room(peer, &id) {
            self.note_more(&id);
            return self.refused(peer, "another message");
        }
        let Some(person) = self.people.get_mut(peer) else { return };
        person.seen.push_back(m.id);
        if person.seen.len() > MAX_SEEN {
            person.seen.pop_front();
        }
        let offset = person.link.as_ref().map_or(0, |l| l.clock_offset_ms);
        let now = (self.host.now_ms)();
        let conv = self.conversation(&id);
        let replied = m.reply_to.as_ref().map(|r| r.id);
        let after = conv
            .entries
            .iter()
            .filter(|e| e.msg.author == peer || Some(e.msg.id) == replied)
            .map(|e| e.msg.sent_at_ms)
            .max();
        let msg = StoredMessage {
            id: m.id,
            author: peer.to_string(),
            mine: false,
            at_ms: place_message(m.sent_at_ms, offset, now, after),
            body: StoredBody::User {
                text: m.text,
                attachments: m.attachments,
                reply_to: m.reply_to,
            },
        };
        self.fetch_automatically(&id, &msg);
        self.unsaved.insert(key.clone());
        let end = self.conversation(&id).end;
        self.append(&id, msg, Some(key));
        self.count_unanswered(peer, &id, end);
        self.noticed(&id, now);
    }

    /// Something arrived in `id` that the user should hear about.
    fn noticed(&mut self, id: &ConversationId, now_ms: i64) {
        let viewing = self.viewing.as_ref() == Some(id);
        let conv = self.conversation(id);
        conv.hidden = false;
        conv.last_activity_ms = now_ms;
        conv.dirty = true;
        if !viewing {
            conv.unread += 1;
            self.cue_wanted = true;
        }
        self.mark_dirty();
    }

    /// Note a new message's attachments, and get them if they are small enough and from
    /// people we know, or in a group we want to hear from.
    fn fetch_automatically(&mut self, id: &ConversationId, msg: &StoredMessage) {
        let StoredBody::User { attachments, .. } = &msg.body else { return };
        let trusted = self.settings.contacts.contains_key(&msg.author)
            || (matches!(id, ConversationId::Group(_)) && self.conversation(id).wrote);
        let today = (self.host.now_ms)().div_euclid(24 * 60 * 60 * 1000);
        if self.auto_used.0 != today {
            self.auto_used = (today, 0);
        }
        for a in attachments {
            let blob = add_blob_ref(&mut self.blobs, id, msg, a);
            let used = self.auto_used.1 + a.size;
            if trusted
                && blob.wanted.is_none()
                && !self.files.contains_key(&a.hash)
                && a.size <= AUTO_DOWNLOAD_BYTES
                && used <= AUTO_BYTES_PER_DAY
            {
                blob.wanted = Some(AUTO_DOWNLOAD_BYTES);
                self.auto_used.1 = used;
            }
            self.blobs_dirty = true;
        }
    }

    fn on_received(&mut self, peer: &str, ids: &[MessageId]) {
        let Some(l) = self.people.get_mut(peer).and_then(|p| p.link.as_mut()) else { return };
        let mut changed = Vec::new();
        for id in ids {
            l.in_flight.remove(id);
            if let Some(o) = self.outbox.iter_mut().find(|o| o.wire.id == *id)
                && o.pending.remove(peer)
            {
                changed.push((o.conv.clone(), *id));
            }
        }
        if changed.is_empty() {
            return;
        }
        self.outbox.retain(|o| !o.pending.is_empty());
        for (conv, id) in changed {
            self.refresh_delivery(&conv, id);
        }
        self.mark_dirty();
        self.flush(peer);
    }

    // ------------------------------------------------------------ groups

    fn on_group(&mut self, peer: &str, info: GroupInfo) {
        let allow_local = self.node.as_ref().is_some_and(Transport::allow_local);
        let Some(info) = clean_group(info, allow_local) else {
            tracing::debug!("ignoring a bad group from {}", short_id(peer));
            return;
        };
        let (id, version) = (info.id, Version::of(&info));
        let conv = ConversationId::Group(id);
        let joined = self.groups.get(&id).is_some_and(|g| !g.left);
        let invited = !joined && has(&info, &self.me);
        if let Some(d) = self.departed.iter().find(|d| d.id == id && !d.is_invitation(&info)) {
            // If it is older than our leaving, the others tell them. If not, they all have
            // us in their list again, and each of them sends us this.
            let answer = d.leave_again(info, peer, &self.me);
            if let Some(l) = self.people.get_mut(peer).and_then(|p| p.link.as_mut())
                && l.left_again < MAX_LEFT_AGAIN
                && let Some(answer) = answer
            {
                l.left_again += 1;
                self.send_frame(peer, ChatFrame::Group(answer));
            }
            return self.refused(peer, "a group we left");
        }
        if (joined || invited) && !self.has_room(peer, &conv)
            || invited && self.groups.values().filter(|g| !g.left).count() >= MAX_GROUPS
        {
            self.note_more(&conv);
            return self.refused(peer, "a group");
        }
        let may_add = self.may_contact(peer);
        let mut slot = self.groups.remove(&id);
        let receipt = group::receive(&mut slot, info, peer, &self.me, may_add);
        self.groups.extend(slot.map(|g| (id, g)));
        let stored = Op::GroupStored { peer: peer.to_string(), id, revision: version.revision };
        match receipt {
            Receipt::Refused => self.refused(peer, "a group"),
            Receipt::Known => {
                self.store.push(stored);
                self.flush_group_again(peer, id);
            }
            Receipt::Outdated => {
                if let Some(l) = self.people.get_mut(peer).and_then(|p| p.link.as_mut()) {
                    l.groups_sent.retain(|(g, _)| *g != id);
                }
                self.flush_group_again(peer, id);
            }
            Receipt::Updated { old } => {
                if old.is_none() {
                    self.conversation(&conv).wrote = self.settings.contacts.contains_key(peer);
                    self.departed.retain(|d| d.id != id);
                }
                let end = self.conversation(&conv).end;
                // This saves it; only then do we say that we have it.
                self.group_changed(id, old.as_ref());
                self.count_unanswered(peer, &conv, end);
                self.store.push(stored);
                self.flush_group_again(peer, id);
            }
        }
        // They hold something else now than before: soon is enough for that.
        self.mark_dirty();
    }

    fn on_group_received(&mut self, peer: &str, id: GroupId, revision: u64) {
        let Some(l) = self.people.get_mut(peer).and_then(|p| p.link.as_mut()) else { return };
        let Some(i) =
            l.groups_sent.iter().position(|(g, v)| *g == id && v.revision == revision)
        else {
            return;
        };
        let (_, version) = l.groups_sent.remove(i);
        let Some(g) = self.groups.get_mut(&id) else { return };
        g.mark_synced(peer, version);
        if g.left && g.is_synced(peer) {
            // They won't take anything from us in there any more.
            self.forget_recipients(id);
        }
        self.mark_dirty();
    }

    /// Our copy of a group changed from `old` (`None`: we were just added).
    fn group_changed(&mut self, id: GroupId, old: Option<&GroupInfo>) {
        let conv = ConversationId::Group(id);
        let Some(info) = self.groups.get(&id).map(|g| g.info.clone()) else { return };
        for m in &info.members {
            let person = self.people.entry(m.id.clone()).or_default();
            if person.ticket.is_none() {
                person.ticket.clone_from(&m.ticket);
            }
        }
        let name = |p: &str| (p != self.me).then(|| self.name(p));
        let lines = match old {
            Some(old) => group::describe(old, &info, name),
            None => vec![match name(&info.editor) {
                Some(n) => format!("{n} added you"),
                None => "You created the group".into(),
            }],
        };
        let c = self.conversation(&conv);
        c.dirty = true;
        if old.is_none() {
            c.hidden = false;
        }
        if !c.hidden {
            for line in lines {
                self.append_system(&conv, &info.editor, line);
            }
        }
        if old.is_none() && info.editor != self.me {
            self.noticed(&conv, (self.host.now_ms)());
        }
        self.forget_recipients(id);
        self.names_stale = true;
        for p in others(&self.groups, &self.me, &conv) {
            self.flush(&p);
        }
        self.push_state();
    }

    /// Stop waiting for people who left the group, or who we can't reach there after
    /// leaving it ourselves.
    fn forget_recipients(&mut self, id: GroupId) {
        let Some(g) = self.groups.get(&id) else { return };
        let conv = ConversationId::Group(id);
        let mut changed = Vec::new();
        for o in self.outbox.iter_mut().filter(|o| o.conv == conv) {
            let before = o.pending.len();
            o.pending.retain(|p| {
                has(&g.info, p) && (!g.left || (g.synced.contains_key(p) && !g.is_synced(p)))
            });
            let gone = before - o.pending.len();
            if gone > 0 {
                o.total -= gone;
                changed.push(o.wire.id);
            }
        }
        self.outbox.retain(|o| !o.pending.is_empty());
        for m in changed {
            self.refresh_delivery(&conv, m);
        }
    }

    /// Drop groups that we left and deleted, once everyone who counted us in knows.
    fn forget_groups(&mut self) {
        self.groups.retain(|id, g| {
            let keep = !g.left
                || self.convs.contains_key(&ConversationId::Group(*id))
                || (g.info.editor == self.me
                    && g.others(&self.me).any(|p| g.synced.contains_key(p) && !g.is_synced(p)));
            if !keep {
                self.departed.retain(|d| d.id != *id);
                self.departed.push(g.departed());
            }
            keep
        });
        let extra = self.departed.len().saturating_sub(MAX_DEPARTED);
        self.departed.drain(..extra);
    }

    fn member(&self, id: &str) -> GroupMember {
        let person = self.people.get(id);
        if id == self.me {
            return GroupMember {
                id: id.to_string(),
                name: self.settings.display_name.clone(),
                ticket: self.host.shared.state().ticket.clone(),
            };
        }
        // The name they go by, rather than what we call them.
        let name = person.map(|p| p.name.clone()).filter(|n| !n.is_empty());
        GroupMember {
            id: id.to_string(),
            name: name.unwrap_or_else(|| self.name(id)),
            ticket: person.and_then(|p| p.ticket.clone()),
        }
    }

    /// Valid, distinct people other than us.
    fn valid_people(&self, ids: Vec<String>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for id in ids {
            if id != self.me && is_valid_peer_id(&id) && !out.contains(&id) {
                out.push(id);
            }
        }
        out
    }

    fn create_group(&mut self, id: GroupId, name: String, members: Vec<String>) {
        if self.groups.contains_key(&id) {
            return;
        }
        let people = self.valid_people(members);
        if people.len() >= MAX_GROUP_MEMBERS {
            return self.fail(format!("A group can have at most {MAX_GROUP_MEMBERS} people."));
        }
        let members: Vec<GroupMember> =
            std::iter::once(&self.me).chain(&people).map(|p| self.member(p)).collect();
        let group = Group::create(id, group_name(&name), members, &self.me);
        self.groups.insert(id, group);
        people.iter().for_each(|p| self.hurry(p));
        self.welcome(&ConversationId::Group(id));
        self.group_changed(id, None);
    }

    fn add_members(&mut self, id: GroupId, members: Vec<String>) {
        let people = self.valid_people(members);
        let members: Vec<GroupMember> = people.iter().map(|p| self.member(p)).collect();
        people.iter().for_each(|p| self.hurry(p));
        self.edit_group(id, |info| {
            let new = members.iter().filter(|m| !has(info, &m.id)).count();
            if info.members.len() + new > MAX_GROUP_MEMBERS {
                return Err(format!("A group can have at most {MAX_GROUP_MEMBERS} people."));
            }
            Ok(Edit::Add(members))
        });
    }

    fn edit_group(
        &mut self,
        id: GroupId,
        edit: impl FnOnce(&GroupInfo) -> Result<Edit, String>,
    ) {
        let Some(g) = self.groups.get_mut(&id).filter(|g| !g.left) else {
            return self.fail("You are not in this group any more.");
        };
        if g.is_exhausted() {
            return self.fail("This group can't be changed any more. Create a new one.");
        }
        let old = g.info.clone();
        match edit(&old) {
            Ok(edit) => {
                let leaving = edit == Edit::Leave;
                if g.edit(edit, &self.me) {
                    self.group_changed(id, Some(&old));
                    if !leaving {
                        self.welcome(&ConversationId::Group(id));
                    }
                }
            }
            Err(e) => self.fail(e),
        }
    }

    // ------------------------------------------------------------ sending

    fn queue_send(
        &mut self,
        to: ConversationId,
        text: String,
        files: Vec<PathBuf>,
        reply_to: Option<MessageId>,
    ) {
        let id = self.new_key();
        let original = reply_to
            .and_then(|r| self.convs.get(&to)?.entries.iter().find(|e| e.msg.id == r))
            .and_then(|e| match &e.msg.body {
                MessageBody::User { text, attachments, .. } => {
                    let first = attachments.first().map(|a| &a.meta);
                    Some(reply_ref(e.msg.id, &e.msg.author, text, first))
                }
                MessageBody::System(_) => None,
            });
        // The user may have been elsewhere since, and the original isn't in memory.
        let finding = reply_to.filter(|_| original.is_none());
        if let Some(message) = finding {
            let job = self.new_key();
            self.jobs.insert(job, Job::Reply(id));
            self.store.push(Op::Find { conversation: to.clone(), id: message, job });
        }
        if !files.is_empty() {
            // Where to show that something is on its way.
            self.open(to.clone());
        }
        if let Some(c) = self.convs.get_mut(&to) {
            c.dirty = true;
        }
        self.sends.push(SendJob {
            id,
            to,
            text,
            reply_to: original,
            finding: finding.is_some(),
            names: files.iter().map(|f| file_name(f)).collect(),
            files: files.is_empty().then(Vec::new),
            pasted: Vec::new(),
            lost: Vec::new(),
        });
        if files.is_empty() {
            return self.send_finished();
        }
        let (prepare, dir, tx) = (self.host.prepare, self.layout.files(), self.tx.clone());
        tokio::task::spawn_blocking(move || {
            let prepared = files
                .iter()
                .enumerate()
                .map(|(i, path)| {
                    let tmp = dir.join(format!("tmp-{id}-{i}"));
                    copy_in(prepare, path, &tmp).map_err(|e| {
                        let _ = std::fs::remove_file(&tmp);
                        format!("{}: {e:#}", file_name(path))
                    })
                })
                .collect();
            let _ = tx.send(Internal::Prepared { job: id, files: prepared });
        });
    }

    fn on_prepared(&mut self, id: u64, files: Vec<Result<Prepared, String>>) {
        let Some(send) = self.sends.iter().position(|j| j.id == id) else {
            // The conversation was deleted meanwhile.
            for Prepared { tmp, .. } in files.into_iter().flatten() {
                self.store.push(Op::DeleteFile(tmp));
            }
            return;
        };
        let pasted = self.host.shared.chat.paste_dir();
        let (mut metas, mut moves, mut errors) = (Vec::new(), Vec::new(), Vec::new());
        for f in files {
            match f {
                Ok(Prepared { from, meta, tmp }) => {
                    let ext = file_extension(&meta.name, meta.kind);
                    let to = self.files.get(&meta.hash).cloned();
                    moves.push((tmp, to.unwrap_or_else(|| self.layout.file(&meta.hash, ext))));
                    metas.push(meta);
                    if from.starts_with(&pasted) {
                        self.sends[send].pasted.push(from);
                    }
                }
                Err(e) => errors.push(e),
            }
        }
        if !errors.is_empty() {
            self.not_attached(id, errors.join("; "));
        }
        if metas.is_empty() {
            return self.send_ready(id, Vec::new());
        }
        let job = self.new_key();
        self.jobs.insert(job, Job::Send { id, files: metas });
        self.store.push(Op::Adopt { files: moves, job });
    }

    /// Say that a message goes without (some of) its files.
    fn not_attached(&mut self, id: u64, what: String) {
        if self.closing
            && let Some(job) = self.sends.iter_mut().find(|j| j.id == id)
        {
            job.lost.push(what);
        } else {
            self.fail(format!("Couldn't attach {what}"));
        }
    }

    fn send_ready(&mut self, id: u64, files: Vec<Attachment>) {
        if let Some(job) = self.sends.iter_mut().find(|j| j.id == id) {
            job.files = Some(files);
            if let Some(c) = self.convs.get_mut(&job.to) {
                c.dirty = true;
            }
        }
        self.send_finished();
    }

    /// The app is closing and can't wait any longer: keep the texts, and a note in place
    /// of the files.
    fn send_without_files(&mut self) {
        for job in &mut self.sends {
            job.finding = false;
            if job.files.is_none() {
                job.files = Some(Vec::new());
                job.pasted.clear();
                let names = job.names.join(", ");
                job.lost.push(format!("{names}: the app was closed too early"));
            }
        }
        self.send_finished();
    }

    /// Send what is ready, keeping each conversation's order.
    fn send_finished(&mut self) {
        let mut blocked = HashSet::new();
        let mut i = 0;
        while i < self.sends.len() {
            let job = &self.sends[i];
            if blocked.contains(&job.to) || job.files.is_none() || job.finding {
                blocked.insert(job.to.clone());
                i += 1;
                continue;
            }
            let job = self.sends.remove(i);
            self.commit(job);
        }
    }

    fn commit(&mut self, job: SendJob) {
        let SendJob { to, text, reply_to, files, pasted, lost, .. } = job;
        let allowed = match &to {
            ConversationId::Direct(p) => *p != self.me && is_valid_peer_id(p),
            ConversationId::Group(g) => self.groups.get(g).is_some_and(|g| !g.left),
        };
        if !allowed {
            return self.fail("Your message wasn't sent: you are not in this conversation.");
        }
        let files = files.unwrap_or_default();
        for a in &files {
            let ext = file_extension(&a.name, a.kind);
            self.files.entry(a.hash).or_insert_with(|| self.layout.file(&a.hash, ext));
        }
        // More than one message can hold is spread over several.
        let mut chunks: VecDeque<Vec<Attachment>> =
            files.chunks(MAX_ATTACHMENTS).map(<[_]>::to_vec).collect();
        let mut texts: VecDeque<String> = split_text(text.trim()).into();
        let mut reply_to = reply_to;
        while !texts.is_empty() || !chunks.is_empty() {
            let text = texts.pop_front().unwrap_or_default();
            let files = if texts.is_empty() { chunks.pop_front() } else { None };
            let files = files.unwrap_or_default();
            if !text.is_empty() || !files.is_empty() {
                self.send_one(&to, text, files, reply_to.take());
            }
        }
        if !lost.is_empty() {
            let me = self.me.clone();
            self.append_system(&to, &me, format!("Couldn't attach {}", lost.join("; ")));
        }
        // After the message in the queue, so only once that is saved.
        for path in pasted {
            self.store.push(Op::DeleteFile(path));
        }
    }

    fn send_one(
        &mut self,
        to: &ConversationId,
        text: String,
        attachments: Vec<Attachment>,
        reply_to: Option<ReplyRef>,
    ) {
        let now = (self.host.now_ms)();
        let me = self.me.clone();
        let conv = self.conversation(to);
        // Below everything that was on screen.
        let at_ms = conv.entries.last().map_or(now, |e| e.msg.sent_at_ms.max(now));
        conv.hidden = false;
        conv.last_activity_ms = now;
        let pos = conv.end;
        let id = random_id();
        let recipients = others(&self.groups, &self.me, to);
        if !recipients.is_empty() {
            self.outbox.push(Outgoing {
                conv: to.clone(),
                pos,
                wire: WireMessage {
                    id,
                    target: target_of(to),
                    sent_at_ms: at_ms,
                    text: text.clone(),
                    attachments: attachments.clone(),
                    reply_to: reply_to.clone(),
                },
                pending: recipients.iter().cloned().collect(),
                total: recipients.len(),
            });
        }
        let msg = StoredMessage {
            id,
            author: me,
            mine: true,
            at_ms,
            body: StoredBody::User { text, attachments, reply_to },
        };
        if let StoredBody::User { attachments, .. } = &msg.body {
            for a in attachments {
                add_blob_ref(&mut self.blobs, to, &msg, a).wanted = None;
                self.blobs_dirty = true;
            }
        }
        self.welcome(to);
        // First who still needs it, then the message: a crash in between must not leave
        // one that looks delivered.
        self.push_state();
        self.append(to, msg, None);
        for p in recipients {
            self.hurry(&p);
            self.flush(&p);
        }
    }

    // ------------------------------------------------------------ conversations

    /// The conversation, created if needed.
    fn conversation(&mut self, id: &ConversationId) -> &mut Conv {
        self.convs.entry(id.clone()).or_insert_with(|| Conv {
            unread: 0,
            last_activity_ms: 0,
            hidden: false,
            wrote: false,
            unanswered: 0,
            unanswered_bytes: 0,
            notice: None,
            entries: Vec::new(),
            from: LOG_START,
            end: LOG_START,
            loading_older: false,
            view: Arc::new(Conversation {
                id: id.clone(),
                title: String::new(),
                members: Vec::new(),
                messages: Vec::new(),
                has_older: false,
                unread: 0,
                preparing: 0,
                last_activity_ms: 0,
                left: false,
            }),
            dirty: true,
        })
    }

    fn open(&mut self, id: ConversationId) {
        let new = !self.convs.contains_key(&id);
        match &id {
            ConversationId::Direct(p) => {
                if *p == self.me || !is_valid_peer_id(p) {
                    return;
                }
            }
            ConversationId::Group(_) if new => return,
            ConversationId::Group(_) => {}
        }
        let now = (self.host.now_ms)();
        let conv = self.conversation(&id);
        if new || conv.hidden {
            conv.hidden = false;
            conv.last_activity_ms = now;
            conv.dirty = true;
            self.mark_dirty();
        }
        self.greet_people(&id);
    }

    /// Dial the conversation's people now.
    fn greet_people(&mut self, id: &ConversationId) {
        for p in others(&self.groups, &self.me, id) {
            if self.people.get(&p).is_none_or(|p| p.link.is_none()) {
                self.hurry(&p);
                if !self.greet.contains(&p) {
                    self.greet.push(p);
                }
            }
        }
    }

    fn set_viewing(&mut self, id: Option<ConversationId>) {
        if self.viewing == id {
            return;
        }
        self.viewing.clone_from(&id);
        // `None` may only mean that the window lost the focus.
        let Some(id) = id else { return };
        if self.opened.as_ref() != Some(&id)
            && let Some(old) = self.opened.replace(id.clone())
        {
            self.trim(&old);
        }
        if let Some(c) = self.convs.get_mut(&id).filter(|c| c.unread > 0) {
            c.unread = 0;
            c.dirty = true;
            self.mark_dirty();
        }
        if self.make_room(&id) {
            self.retry_refused();
        }
        self.greet_people(&id);
    }

    /// Back to the recent messages of a long history.
    fn trim(&mut self, id: &ConversationId) {
        let Some(c) = self.convs.get_mut(id) else { return };
        if c.entries.len() <= WINDOW {
            return;
        }
        let mut positions: Vec<u64> = c.entries.iter().map(|e| e.pos).collect();
        positions.sort_unstable();
        c.from = positions[positions.len() - WINDOW];
        c.entries.retain(|e| e.pos >= c.from);
        c.dirty = true;
    }

    /// Add a new message to a conversation and its log.
    fn append(
        &mut self,
        id: &ConversationId,
        msg: StoredMessage,
        ack: Option<(String, MessageId)>,
    ) {
        let bytes = match encode(&msg) {
            Ok(b) => b,
            Err(e) => return self.fail(format!("Couldn't save a message: {e:#}")),
        };
        self.push_blobs();
        let conv = self.conversation(id);
        let (pos, len) = (conv.end, bytes.len() as u64);
        conv.end += len;
        conv.dirty = true;
        self.store.push(Op::Append { conversation: id.clone(), pos, bytes, ack });
        self.insert_records(id, vec![Record { pos, len, msg }]);
        // Not while the user may have scrolled up in it, unless it's left open for days.
        let most = if self.opened.as_ref() == Some(id) { 50 * WINDOW } else { 2 * WINDOW };
        if self.viewing.as_ref() != Some(id)
            && self.convs.get(id).is_some_and(|c| c.entries.len() > most)
        {
            self.trim(id);
        }
        self.mark_dirty();
    }

    fn append_system(&mut self, id: &ConversationId, author: &str, text: String) -> MessageId {
        let now = (self.host.now_ms)();
        let conv = self.conversation(id);
        conv.last_activity_ms = now;
        let at_ms = conv.entries.last().map_or(now, |e| e.msg.sent_at_ms.max(now));
        let message = random_id();
        let msg = StoredMessage {
            id: message,
            author: author.to_string(),
            mine: false,
            at_ms,
            body: StoredBody::System(text),
        };
        self.append(id, msg, None);
        message
    }

    fn insert_records(&mut self, id: &ConversationId, records: Vec<Record>) {
        for Record { pos, len, msg } in records {
            let msg = Arc::new(self.message_view(msg));
            let conv = self.conversation(id);
            let key = (msg.sent_at_ms, pos);
            let i = conv.entries.partition_point(|e| (e.msg.sent_at_ms, e.pos) < key);
            conv.entries.insert(i, Entry { pos, len, msg });
        }
    }

    fn delete_message(&mut self, id: &ConversationId, message: MessageId) {
        let Some(c) = self.convs.get_mut(id) else { return };
        let Some(i) = c.entries.iter().position(|e| e.msg.id == message) else { return };
        let Entry { pos, len, msg } = c.entries.remove(i);
        c.dirty = true;
        if msg.mine {
            self.outbox.retain(|o| o.wire.id != message);
        }
        self.push_state();
        self.store.push(Op::Erase { conversation: id.clone(), pos, len });
        if let MessageBody::User { attachments, .. } = &msg.body {
            for a in attachments {
                if let Some(b) = self.blobs.get_mut(&a.meta.hash) {
                    b.refs.retain(|r| {
                        r.message != message || r.author != msg.author || r.conversation != *id
                    });
                    self.blobs_dirty = true;
                }
                self.drop_unused_file(&a.meta.hash);
            }
        }
    }

    fn delete_conversation(&mut self, id: &ConversationId) {
        let Some(old) = self.convs.remove(id) else { return };
        // What they have left can come with their next link, but don't go and get it.
        let people = others(&self.groups, &self.me, id);
        if let ConversationId::Direct(p) = id
            && let Some(l) = self.people.get_mut(p).and_then(|p| p.link.as_mut())
        {
            l.refused = false;
        }
        if let ConversationId::Group(g) = id
            && self.groups.get(g).is_some_and(|g| !g.left)
        {
            // Still a member: it comes back with the next message.
            let c = self.conversation(id);
            (c.hidden, c.wrote) = (true, old.wrote);
        }
        drop(old);
        for v in [&mut self.viewing, &mut self.opened] {
            v.take_if(|v| v == id);
        }
        self.outbox.retain(|o| o.conv != *id);
        self.sends.retain(|j| j.to != *id);
        let mut touched = Vec::new();
        for b in self.blobs.values_mut() {
            let before = b.refs.len();
            b.refs.retain(|r| r.conversation != *id);
            if b.refs.len() < before {
                touched.push(b.hash);
            }
        }
        self.blobs_dirty |= !touched.is_empty();
        self.push_state();
        self.store.push(Op::DeleteLog(id.clone()));
        for hash in touched {
            self.drop_unused_file(&hash);
        }
        self.list_dirty = true;
        // There may be room for others now.
        self.retry_refused_but(&people);
    }

    // ------------------------------------------------------------ attachments

    /// Who may have the file: authors first, then the others it was sent to. An author
    /// may state a wrong size, so each is only asked for the size they stated, and the
    /// others for all sizes in question.
    fn sources(&self, blob: &SavedBlob) -> Vec<Source> {
        let mut out: Vec<Source> = Vec::new();
        let authors = blob.refs.iter().map(|r| Source { peer: r.author.clone(), size: r.size });
        let rest = blob.refs.iter().flat_map(|r| {
            let people = others(&self.groups, &self.me, &r.conversation);
            let people = people.into_iter().filter(|p| blob.refs.iter().all(|r| r.author != *p));
            people.map(|peer| Source { peer, size: r.size })
        });
        for s in authors.chain(rest) {
            if s.peer != self.me && is_valid_peer_id(&s.peer) && !out.contains(&s) {
                out.push(s);
            }
        }
        if let Some(silent) = self.silent.get(&blob.hash) {
            out.sort_by_key(|s| silent.contains(&s.peer));
        }
        out
    }

    /// Who to ask for a file now.
    fn pick_source(&self, blob: &SavedBlob) -> Option<(Source, u64, T::Link)> {
        self.pick_source_but(blob, None)
    }

    /// The same, other than `not`.
    fn pick_source_but(&self, blob: &SavedBlob, not: Option<&Source>) -> Option<(Source, u64, T::Link)> {
        let d = self.downloads.get(&blob.hash);
        let largest = blob.wanted.unwrap_or(0);
        self.sources(blob)
            .into_iter()
            .filter(|s| s.size <= largest && Some(s) != not)
            .filter(|s| {
                d.is_none_or(|d| {
                    !d.tried.contains(s)
                        && d.strikes.get(&s.peer).is_none_or(|n| *n < MAX_STRIKES)
                })
            })
            .find_map(|s| {
                let l = self.people.get(&s.peer)?.link.as_ref()?;
                Some((s, l.key, l.link.clone()))
            })
    }

    /// Stop a transfer that has brought nothing so far, and ask others first from now on.
    fn drop_if_silent(&mut self, hash: &BlobHash) {
        let Some(d) = self.downloads.get_mut(hash) else { return };
        let progress = d.progress.load(Ordering::Relaxed);
        let silent = |r: &mut Running| progress <= r.from.load(Ordering::Relaxed);
        if let Some(r) = d.running.take_if(silent) {
            r.task.abort();
            let silent = self.silent.entry(*hash).or_default();
            if !silent.contains(&r.source.peer) {
                silent.push(r.source.peer);
            }
        }
    }

    /// Someone may have a reason to be silent for minutes (a call of theirs), so a
    /// transfer only ends for that when there is something better to do.
    fn drop_stalled(&mut self) {
        if self.paused() {
            return;
        }
        let running = self.downloads.values().filter(|d| d.running.is_some()).count();
        let waiting = running >= MAX_DOWNLOADS
            && self.blobs.values().any(|b| {
                let idle = self.downloads.get(&b.hash).is_none_or(|d| {
                    d.running.is_none() && !d.adopting && d.retry_at.is_none_or(|t| t <= self.now)
                });
                b.wanted.is_some()
                    && idle
                    && !self.files.contains_key(&b.hash)
                    && self.pick_source(b).is_some()
            });
        let stalled: Vec<BlobHash> = self
            .downloads
            .iter()
            .filter(|(_, d)| {
                d.running.as_ref().is_some_and(|r| r.moved_at + STALL <= self.now)
            })
            .map(|(h, _)| *h)
            .collect();
        for hash in stalled {
            let Some(blob) = self.blobs.get(&hash) else { continue };
            let current = self.downloads[&hash].running.as_ref().map(|r| r.source.clone());
            let other = self.pick_source_but(blob, current.as_ref()).is_some();
            let Some(d) = self.downloads.get_mut(&hash) else { continue };
            if !other && !waiting {
                continue;
            }
            let Some(r) = d.running.take() else { continue };
            tracing::debug!("{} sends nothing", short_id(&r.source.peer));
            r.task.abort();
            if other {
                d.tried.push(r.source.clone());
            } else {
                d.retry_at = Some(self.now + STALL);
            }
            let silent = self.silent.entry(hash).or_default();
            if !silent.contains(&r.source.peer) {
                silent.push(r.source.peer);
            }
            self.refresh_file(&hash);
        }
    }

    fn download(&mut self, hash: BlobHash) {
        if self.files.contains_key(&hash) {
            return;
        }
        self.drop_if_silent(&hash);
        let Some(blob) = self.blobs.get_mut(&hash) else { return };
        blob.wanted = Some(u64::MAX);
        self.blobs_dirty = true;
        for s in self.sources(&self.blobs[&hash]) {
            self.hurry(&s.peer);
        }
        let d = self.downloads.entry(hash).or_default();
        if d.running.is_none() {
            *d = Download { adopting: d.adopting, ..Default::default() };
        }
        self.refresh_file(&hash);
    }

    fn start_downloads(&mut self) {
        if self.paused() {
            return;
        }
        let mut free = MAX_DOWNLOADS
            .saturating_sub(self.downloads.values().filter(|d| d.running.is_some()).count());
        let wanted: Vec<BlobHash> = self
            .blobs
            .values()
            .filter(|b| b.wanted.is_some() && !self.files.contains_key(&b.hash))
            .map(|b| b.hash)
            .collect();
        for hash in wanted {
            if free == 0 {
                return;
            }
            let source = self.pick_source(&self.blobs[&hash]);
            let run = self.new_key();
            let d = self.downloads.entry(hash).or_default();
            if d.running.is_some()
                || d.adopting
                || d.failed.is_some()
                || d.retry_at.is_some_and(|t| t > self.now)
            {
                continue;
            }
            d.retry_at = None;
            let Some((source, key, link)) = source else {
                if !d.tried.is_empty() {
                    // Nobody here has it right now.
                    d.tried.clear();
                    d.retry_at = Some(self.now + dial_backoff(d.rounds));
                    d.rounds += 1;
                }
                continue;
            };
            free -= 1;
            let (tx, part, progress) =
                (self.tx.clone(), self.layout.part(&hash), d.progress.clone());
            self.parts.retain(|_, p| Arc::strong_count(p) > 1);
            let size = source.size;
            let writing = self.parts.entry(hash).or_default().clone();
            let from = Arc::new(AtomicU64::new(u64::MAX));
            let before = from.clone();
            let task = tokio::spawn(async move {
                let _writing = writing.lock().await;
                let there = tokio::fs::metadata(&part).await.map_or(0, |m| m.len());
                before.store(if there > size { 0 } else { there }, Ordering::Relaxed);
                let result = link.fetch_blob(hash, size, &part, &progress).await;
                let _ = tx.send(Internal::Fetched { hash, run, result });
            });
            let (task, moved_at) = (task.abort_handle(), self.now);
            d.running = Some(Running { run, source, link: key, task, from, moved_at });
            self.refresh_file(&hash);
        }
    }

    fn on_fetched(&mut self, hash: BlobHash, run: u64, result: Result<()>) {
        let Some(d) = self.downloads.get_mut(&hash) else { return };
        let Some(r) = d.running.take_if(|r| r.run == run) else { return };
        let Some(blob) = self.blobs.get_mut(&hash) else { return };
        match result {
            Ok(()) => {
                d.adopting = true;
                let Source { peer, size } = r.source;
                // Which messages it came with. Someone else's message with the same hash
                // doesn't make the file theirs to have, unless this one is the only
                // conversation that `peer` can have given it to us from.
                let from_peer = |r: &BlobRef| {
                    r.size == size
                        && (r.author == peer
                            || others(&self.groups, &self.me, &r.conversation).contains(&peer))
                };
                let convs: HashSet<ConversationId> = blob
                    .refs
                    .iter()
                    .filter(|r| from_peer(r))
                    .map(|r| r.conversation.clone())
                    .collect();
                for r in &mut blob.refs {
                    r.got |= from_peer(r) && (r.author == peer || convs.len() == 1);
                }
                self.blobs_dirty = true;
                let best = blob.refs.iter().filter(|r| r.got);
                let best = best.min_by_key(|r| r.author != peer).or(blob.refs.first());
                let ext = best.map_or("png", |r| r.ext.as_str());
                let to = self.layout.file(&hash, ext);
                let job = self.new_key();
                self.jobs.insert(job, Job::Download(hash, to.clone()));
                self.store.push(Op::Adopt { files: vec![(self.layout.part(&hash), to)], job });
            }
            Err(e) => {
                let peer = &r.source.peer;
                tracing::debug!("fetching from {}: {e:#}", short_id(peer));
                if let Some(e) = e.chain().find_map(|e| e.downcast_ref::<std::io::Error>()) {
                    // Not their fault.
                    d.troubles += 1;
                    d.retry_at = Some(self.now + dial_backoff(0));
                    if e.kind() == std::io::ErrorKind::StorageFull || d.troubles >= MAX_STRIKES {
                        d.failed = Some(format!("Couldn't save the file: {e}"));
                        blob.wanted = None;
                        self.blobs_dirty = true;
                    }
                    return self.refresh_file(&hash);
                }
                let link = self.people.get(peer).and_then(|p| p.link.as_ref());
                if link.is_some_and(|l| l.key != r.link) {
                    // It ended with the link, and they are back already: ask again.
                    return self.refresh_file(&hash);
                }
                let online = link.is_some_and(|l| !l.link.is_closed());
                let busy = matches!(e.downcast_ref(), Some(FetchError::Busy));
                let authors: BTreeSet<&String> =
                    blob.refs.iter().map(|r| &r.author).filter(|a| **a != self.me).collect();
                if online && !busy && authors.contains(peer) {
                    *d.strikes.entry(peer.clone()).or_default() += 1;
                }
                // Any of them may be lying about having it; the others still count.
                let out = |a: &&String| d.strikes.get(*a).is_some_and(|n| *n >= MAX_STRIKES);
                let hopeless = !authors.is_empty() && authors.iter().all(out);
                d.tried.push(r.source);
                if hopeless {
                    d.failed = Some("The sender couldn't provide this file.".into());
                    blob.wanted = None;
                    self.blobs_dirty = true;
                }
                self.refresh_file(&hash);
            }
        }
    }

    fn on_downloaded(&mut self, hash: BlobHash, path: PathBuf, result: Result<(), String>) {
        let Some(blob) = self.blobs.get_mut(&hash) else {
            // Its last message was deleted meanwhile.
            self.drop_download(&hash);
            self.store.push(Op::DeleteFile(path));
            return;
        };
        blob.wanted = None;
        self.blobs_dirty = true;
        self.silent.remove(&hash);
        match result {
            Ok(()) => {
                self.files.insert(hash, path);
                self.drop_download(&hash);
            }
            Err(e) => {
                let d = self.downloads.entry(hash).or_default();
                d.adopting = false;
                d.failed = Some(format!("Couldn't save the file: {e}"));
            }
        }
        self.refresh_file(&hash);
    }

    fn drop_download(&mut self, hash: &BlobHash) {
        if let Some(Running { task, .. }) = self.downloads.remove(hash).and_then(|d| d.running) {
            task.abort();
        }
    }

    /// Delete an attachment's file once no message holds it.
    fn drop_unused_file(&mut self, hash: &BlobHash) {
        if !self.blobs.get(hash).is_some_and(|b| b.refs.is_empty()) {
            return;
        }
        self.drop_download(hash);
        self.blobs.remove(hash);
        self.silent.remove(hash);
        self.store.push(Op::DeleteFile(self.layout.part(hash)));
        if let Some(path) = self.files.remove(hash) {
            self.store.push(Op::DeleteFile(path));
        }
        self.blobs_dirty = true;
    }

    /// Our copy of a file, if `peer` may have it: we sent it to them, or got it in a
    /// group they are (still) in. That someone sends a message with its hash proves
    /// nothing: hashes aren't secret.
    fn file_for(&self, peer: &str, hash: &BlobHash) -> Option<PathBuf> {
        let shared = self.blobs.get(hash)?.refs.iter().any(|r| {
            let mine = r.author == self.me;
            let theirs = match &r.conversation {
                ConversationId::Direct(p) => p == peer,
                // What we sent before leaving is still on its way to some.
                ConversationId::Group(g) => {
                    self.groups.get(g).is_some_and(|g| (mine || !g.left) && has(&g.info, peer))
                }
            };
            theirs && (mine || (r.got && r.author != peer))
        });
        self.files.get(hash).filter(|_| shared).cloned()
    }

    fn serve(&mut self, peer: &str, request: <T::Link as Link>::Request) {
        let file = self.file_for(peer, &request.hash());
        let Some(l) = self.people.get(peer).and_then(|p| p.link.as_ref()) else { return };
        let Some(file) = file.filter(|_| l.serving.load(Ordering::Relaxed) < MAX_SERVED) else {
            tracing::debug!("refusing a file to {}", short_id(peer));
            return request.refuse();
        };
        let serving = l.serving.clone();
        serving.fetch_add(1, Ordering::Relaxed);
        let peer = short_id(peer);
        tokio::spawn(async move {
            if let Err(e) = request.serve(&file).await {
                tracing::debug!("sending a file to {peer}: {e:#}");
            }
            serving.fetch_sub(1, Ordering::Relaxed);
        });
    }

    fn show_progress(&mut self) {
        if self.paused() || self.now < self.progress_at + PROGRESS_INTERVAL {
            return;
        }
        self.progress_at = self.now;
        let mut moved = Vec::new();
        for (hash, d) in self.downloads.iter_mut().filter(|(_, d)| d.running.is_some()) {
            let received = d.progress.load(Ordering::Relaxed);
            if std::mem::replace(&mut d.shown, received) != received {
                if let Some(r) = &mut d.running {
                    r.moved_at = self.now;
                }
                moved.push(*hash);
            }
        }
        for hash in moved {
            self.refresh_file(&hash);
        }
    }

    // ------------------------------------------------------------ views

    /// What to call someone: our name for them, the one they announced, or the one the
    /// group gives them.
    fn name(&self, id: &str) -> String {
        if let Some(n) = self.settings.contacts.get(id) {
            return n.clone();
        }
        let announced = self.people.get(id).map(|p| &p.name).filter(|n| !n.is_empty());
        announced
            .or_else(|| {
                let members = self.groups.values().flat_map(|g| &g.info.members);
                members.filter(|m| m.id == id).map(|m| &m.name).find(|n| !n.is_empty())
            })
            .cloned()
            .unwrap_or_else(|| short_id(id))
    }

    fn file_state(&self, hash: &BlobHash) -> FileState {
        if let Some(path) = self.files.get(hash) {
            return FileState::Ready(path.clone());
        }
        if let Some(d) = self.downloads.get(hash) {
            if let Some(e) = &d.failed {
                return FileState::Failed(e.clone());
            }
            if d.adopting || (d.running.is_some() && !self.paused()) {
                return FileState::Downloading { received: d.shown };
            }
        }
        if self.blobs.get(hash).is_some_and(|b| b.wanted.is_some()) {
            FileState::Waiting
        } else {
            FileState::Remote
        }
    }

    fn delivery(&self, id: &MessageId) -> Delivery {
        match self.outbox.iter().find(|o| o.wire.id == *id) {
            None => Delivery::Delivered,
            Some(o) if o.pending.len() == o.total => Delivery::Waiting,
            Some(o) => {
                Delivery::Partial { delivered: o.total - o.pending.len(), total: o.total }
            }
        }
    }

    fn author_name(&self, author: &str, mine: bool) -> String {
        if mine { self.settings.display_name.clone() } else { self.name(author) }
    }

    fn message_view(&self, m: StoredMessage) -> Message {
        Message {
            author_name: self.author_name(&m.author, m.mine),
            delivery: if m.mine { self.delivery(&m.id) } else { Delivery::Delivered },
            id: m.id,
            author: m.author,
            mine: m.mine,
            sent_at_ms: m.at_ms,
            body: match m.body {
                StoredBody::System(text) => MessageBody::System(text),
                StoredBody::User { text, attachments, reply_to } => MessageBody::User {
                    text,
                    reply_to,
                    attachments: attachments
                        .into_iter()
                        .map(|meta| AttachmentView { state: self.file_state(&meta.hash), meta })
                        .collect(),
                },
            },
        }
    }

    fn refresh_delivery(&mut self, conv: &ConversationId, id: MessageId) {
        let delivery = self.delivery(&id);
        if let Some(c) = self.convs.get_mut(conv)
            && let Some(e) = c.entries.iter_mut().find(|e| e.msg.id == id && e.msg.mine)
        {
            Arc::make_mut(&mut e.msg).delivery = delivery;
            c.dirty = true;
        }
    }

    fn refresh_file(&mut self, hash: &BlobHash) {
        let state = self.file_state(hash);
        let Some(blob) = self.blobs.get(hash) else { return };
        for r in &blob.refs {
            let Some(c) = self.convs.get_mut(&r.conversation) else { continue };
            for e in c.entries.iter_mut().filter(|e| e.msg.id == r.message) {
                let changed = match &e.msg.body {
                    MessageBody::User { attachments, .. } => {
                        attachments.iter().any(|a| a.meta.hash == *hash && a.state != state)
                    }
                    MessageBody::System(_) => false,
                };
                if changed
                    && let MessageBody::User { attachments, .. } =
                        &mut Arc::make_mut(&mut e.msg).body
                {
                    for a in attachments.iter_mut().filter(|a| a.meta.hash == *hash) {
                        a.state = state.clone();
                    }
                    c.dirty = true;
                }
            }
        }
    }

    fn refresh_names(&mut self) {
        (self.names_stale, self.names_at) = (false, Some(Instant::now()));
        let mut names: HashMap<(String, bool), String> = HashMap::new();
        for c in self.convs.values() {
            for e in &c.entries {
                let key = (e.msg.author.clone(), e.msg.mine);
                names.entry(key).or_insert_with_key(|(id, mine)| self.author_name(id, *mine));
            }
        }
        for c in self.convs.values_mut() {
            c.dirty = true;
            for e in &mut c.entries {
                let name = &names[&(e.msg.author.clone(), e.msg.mine)];
                if e.msg.author_name != *name {
                    Arc::make_mut(&mut e.msg).author_name.clone_from(name);
                }
            }
        }
    }

    /// `peer` went online or offline.
    fn touch_person(&mut self, peer: &str) {
        for (id, c) in &mut self.convs {
            c.dirty |= match id {
                ConversationId::Direct(p) => p == peer,
                ConversationId::Group(g) => {
                    self.groups.get(g).is_some_and(|g| has(&g.info, peer))
                }
            };
        }
    }

    fn conversation_view(&self, id: &ConversationId, c: &Conv) -> Conversation {
        let members: Vec<Member> = others(&self.groups, &self.me, id)
            .into_iter()
            .map(|p| Member {
                name: self.name(&p),
                online: self.people.get(&p).is_some_and(|p| p.link.is_some()),
                id: p,
            })
            .collect();
        let group = match id {
            ConversationId::Direct(_) => None,
            ConversationId::Group(g) => Some(self.groups.get(g)),
        };
        Conversation {
            id: id.clone(),
            title: match (id, group.flatten()) {
                (ConversationId::Direct(p), _) => self.name(p),
                (_, Some(g)) => g.info.name.clone(),
                (_, None) => "Group".into(),
            },
            members,
            messages: c.entries.iter().map(|e| e.msg.clone()).collect(),
            has_older: c.from > LOG_START,
            unread: c.unread,
            preparing: self
                .sends
                .iter()
                .filter(|j| j.to == *id && j.files.is_none())
                .map(|j| j.names.len())
                .sum(),
            last_activity_ms: c.last_activity_ms,
            left: group.is_some_and(|g| g.is_none_or(|g| g.left)),
        }
    }

    /// Show what changed. Conversations that didn't are shared with the last snapshot.
    fn publish(&mut self) {
        if std::mem::take(&mut self.cue_wanted)
            && self.last_cue.is_none_or(|t| t.elapsed() >= SOUND_GAP)
        {
            self.last_cue = Some(Instant::now());
            (self.host.cue)();
        }
        let mut views = Vec::new();
        for (id, c) in self.convs.iter().filter(|(_, c)| c.dirty) {
            views.push((id.clone(), self.conversation_view(id, c)));
        }
        if views.is_empty() && !self.list_dirty {
            return;
        }
        self.list_dirty = false;
        for (id, view) in views {
            if let Some(c) = self.convs.get_mut(&id) {
                (c.view, c.dirty) = (Arc::new(view), false);
            }
        }
        let mut conversations: Vec<Arc<Conversation>> =
            self.convs.values().filter(|c| !c.hidden).map(|c| c.view.clone()).collect();
        conversations.sort_by_key(|c| std::cmp::Reverse(c.last_activity_ms));
        *lock(&self.out) = Arc::new(ChatState { conversations, error: self.error.clone() });
        self.host.shared.repaint();
    }
}

impl<L: Link> Connected<L> {
    /// Send a frame, in order, as soon as there is room.
    fn send(&mut self, frame: ChatFrame) {
        if self.backlog.is_empty() {
            match self.link.send(&frame) {
                Ok(()) => return,
                Err(e) if e.is::<ChatQueueFull>() => {}
                Err(e) => {
                    return tracing::debug!("to {}: {e:#}", short_id(&self.link.remote_id()));
                }
            }
        }
        if self.backlog.len() >= MAX_BACKLOG {
            self.link.close("not listening");
            return;
        }
        self.backlog.push_back(frame);
    }

    /// Send a group's state to `peer`, if it's theirs to know, once per link.
    fn send_group(&mut self, g: &Group, peer: &str) {
        let entry = (g.info.id, g.version());
        if !g.concerns(peer) || self.groups_sent.contains(&entry) {
            return;
        }
        self.send(ChatFrame::Group(g.info.clone()));
        self.groups_sent.push(entry);
    }
}

fn reply_ref(id: MessageId, author: &str, text: &str, file: Option<&Attachment>) -> ReplyRef {
    // A file without a word about it is quoted by its name.
    let named = file.filter(|f| text.is_empty() && f.kind == AttachmentKind::File);
    let excerpt = named.map_or(text, |f| f.name.as_str());
    ReplyRef {
        id,
        author: author.to_string(),
        excerpt: truncate(excerpt, MAX_REPLY_EXCERPT_LEN).to_string(),
        attachment: file.map(|a| a.kind),
    }
}

fn file_name(path: &Path) -> String {
    crate::attach::safe_file_name(&path.file_name().unwrap_or_default().to_string_lossy())
}

/// Describe a file and copy it to `tmp`. Blocking.
fn copy_in(
    prepare: fn(&Path) -> Result<Attachment>,
    path: &Path,
    tmp: &Path,
) -> Result<Prepared> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};

    let meta = prepare(path)?;
    let mut from = std::fs::File::open(path).context("opening it")?.take(meta.size + 1);
    let mut to = std::fs::File::create(tmp).context("copying it")?;
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut buf = vec![0; 256 * 1024];
    loop {
        let n = from.read(&mut buf).context("reading it")?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        to.write_all(&buf[..n]).context("copying it")?;
        size += n as u64;
    }
    to.sync_all().context("copying it")?;
    let same = size == meta.size && hash.finalize().as_slice() == meta.hash.as_slice();
    ensure!(same, "it changed while it was being attached");
    Ok(Prepared { from: path.to_path_buf(), meta, tmp: tmp.to_path_buf() })
}
