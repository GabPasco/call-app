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
    Attachment, BlobHash, CHAT_VERSION, ChatFrame, ChatTarget, GroupId, GroupInfo, GroupMember,
    MAX_ATTACHMENTS, MAX_GROUP_MEMBERS, MAX_REPLY_EXCERPT_LEN, MessageId, ReplyRef, WireMessage,
};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use super::group::{self, Edit, Group, Receipt, Version, has};
use super::logic::{
    AUTO_DOWNLOAD_BYTES, DIAL_TIMEOUT, clean_group, clean_message, dial_backoff, dial_target,
    group_name, may_contact, place_message, prefer_new_link, split_text, truncate,
};
use super::store::{
    Done, LOG_START, Layout, Loaded, Op, Record, Saved, SavedBlob, SavedConversation,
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
/// Most groups others can add us to.
const MAX_GROUPS: usize = 500;
/// Messages of a conversation on their way to one person without being acknowledged. Must
/// stay below [`MAX_SEEN`], so a resent message is always among the remembered ones.
const MAX_IN_FLIGHT: usize = 64;
/// Ids remembered per person, to recognize resent messages.
const MAX_SEEN: usize = 256;
/// Other group members (besides the author) dialed for a file.
const MAX_EXTRA_SOURCES: usize = 3;
/// A file is given up after its author failed to send it this often.
const MAX_STRIKES: u32 = 3;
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
const SAVE_DELAY: Duration = Duration::from_secs(1);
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
    meta: Attachment,
    tmp: PathBuf,
}

/// What a [`Done::Adopted`] is about.
enum Job {
    Send { id: u64, files: Vec<Attachment> },
    Download(BlobHash),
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
    wrote: bool,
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
    files: Option<Vec<Attachment>>,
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
    tried: Vec<String>,
    rounds: u32,
    /// Failures of an author who was online.
    strikes: u32,
    retry_at: Option<Instant>,
    failed: Option<String>,
}

struct Running {
    run: u64,
    peer: String,
    task: AbortHandle,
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
    outbox: Vec<Outgoing>,
    /// Received, not known to be on disk yet.
    unsaved: HashSet<(String, MessageId)>,
    sends: Vec<SendJob>,
    jobs: HashMap<u64, Job>,

    blobs: HashMap<BlobHash, SavedBlob>,
    files: HashMap<BlobHash, PathBuf>,
    downloads: HashMap<BlobHash, Download>,
    /// Held while writing a partial file: a cancelled transfer takes a moment to be gone.
    parts: HashMap<BlobHash, Arc<tokio::sync::Mutex<()>>>,

    viewing: Option<ConversationId>,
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
            outbox: Vec::new(),
            unsaved: HashSet::new(),
            sends: Vec::new(),
            jobs: HashMap::new(),
            blobs: loaded.blobs,
            files: loaded.files,
            downloads: HashMap::new(),
            parts: HashMap::new(),
            viewing: None,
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
                    b.wanted = false;
                    self.blobs_dirty = true;
                }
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
                            self.fail(format!("Couldn't attach your files: {e}"));
                            Vec::new()
                        }
                    };
                    self.send_ready(id, files);
                }
                (Some(Job::Download(hash)), result) => self.on_downloaded(hash, result),
                (None, _) => {}
            },
            Done::Failing(e) => self.fail(format!("Couldn't save your chats, trying again: {e}")),
        }
    }

    fn on_transfer_limit(&mut self, limit: Option<u32>) {
        self.limit = limit;
        if let Some(n) = &self.node {
            n.set_transfer_limit(limit);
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
            self.start_downloads();
            let needed = self.needed_people();
            self.dial(&needed);
            self.close_idle_links(&needed);
        }
        self.show_progress();
        if self.save_at.is_some_and(|t| t <= self.now) {
            self.push_state();
        } else if self.blobs_dirty {
            self.push_blobs();
        }
    }

    /// When something is due next, if nothing else happens.
    fn next_wake(&self) -> Option<Instant> {
        let mut due: Vec<Instant> = self.save_at.into_iter().collect();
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
            for b in self.blobs.values().filter(|b| b.wanted) {
                let sources = self.sources(b);
                let authors = b.refs.iter().filter(|r| sources.contains(&r.author));
                let authors = authors.map(|r| &r.author).collect::<BTreeSet<_>>();
                sources.iter().take(authors.len() + MAX_EXTRA_SOURCES).for_each(|p| add(p));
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
                })
                .collect(),
            groups: self.groups.values().cloned().collect(),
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
                    seen: p.seen.iter().copied().collect(),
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
            serving: Arc::default(),
        });
        self.greet.retain(|p| *p != peer);
        for d in self.downloads.values_mut() {
            // They may have it.
            d.tried.retain(|p| *p != peer);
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
                let renamed = person.name != name;
                person.name = name;
                self.mark_dirty();
                if renamed {
                    self.refresh_names();
                }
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
        let id = match m.target {
            ChatTarget::Direct if self.may_contact(peer) => ConversationId::Direct(peer.into()),
            ChatTarget::Group(g)
                if self.groups.get(&g).is_some_and(|g| !g.left && has(&g.info, peer)) =>
            {
                ConversationId::Group(g)
            }
            _ => {
                tracing::debug!("ignoring a message from {}", short_id(peer));
                return;
            }
        };
        let key = (peer.to_string(), m.id);
        let Some(person) = self.people.get_mut(peer) else { return };
        let known = person.seen.contains(&m.id)
            || self.convs.get(&id).is_some_and(|c| {
                c.entries.iter().any(|e| e.msg.id == m.id && e.msg.author == peer)
            });
        if known {
            // Our answer got lost. (If it isn't on disk yet, that answer is still to come.)
            if !self.unsaved.contains(&key) {
                self.send_frame(peer, ChatFrame::Received(vec![m.id]));
            }
            return;
        }
        let Some(m) = clean_message(m) else {
            tracing::debug!("ignoring a bad message from {}", short_id(peer));
            return;
        };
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
        self.append(&id, msg, Some(key));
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
    /// people we know.
    fn fetch_automatically(&mut self, id: &ConversationId, msg: &StoredMessage) {
        let StoredBody::User { attachments, .. } = &msg.body else { return };
        let trusted = match id {
            ConversationId::Direct(p) => self.settings.contacts.contains_key(p),
            ConversationId::Group(_) => true,
        };
        for a in attachments {
            let blob = add_blob_ref(&mut self.blobs, id, msg, a);
            if !self.files.contains_key(&a.hash) {
                // A wrong size from someone else must not spoil it.
                blob.size = a.size;
                blob.wanted |= trusted && a.size <= AUTO_DOWNLOAD_BYTES;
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
        if !self.groups.contains_key(&id) && self.groups.len() >= MAX_GROUPS {
            return;
        }
        let may_add = self.may_contact(peer);
        let mut slot = self.groups.remove(&id);
        let receipt = group::receive(&mut slot, info, peer, &self.me, may_add);
        self.groups.extend(slot.map(|g| (id, g)));
        let stored = Op::GroupStored { peer: peer.to_string(), id, revision: version.revision };
        match receipt {
            Receipt::Refused => tracing::debug!("ignoring a group from {}", short_id(peer)),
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
                // This saves it; only then do we say that we have it.
                self.group_changed(id, old.as_ref());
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
        let new = !self.convs.contains_key(&conv);
        let c = self.conversation(&conv);
        c.dirty = true;
        if new || old.is_none() {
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
        self.refresh_names();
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
        let old = g.info.clone();
        match edit(&old) {
            Ok(edit) => {
                if g.edit(edit, &self.me) {
                    self.group_changed(id, Some(&old));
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
        let reply_to = reply_to.and_then(|id| {
            let entry = self.convs.get(&to)?.entries.iter().find(|e| e.msg.id == id)?;
            let MessageBody::User { text, attachments, .. } = &entry.msg.body else { return None };
            Some(ReplyRef {
                id,
                author: entry.msg.author.clone(),
                excerpt: truncate(text, MAX_REPLY_EXCERPT_LEN).to_string(),
                attachment: attachments.first().map(|a| a.meta.kind),
            })
        });
        let id = self.new_key();
        let ready = files.is_empty().then(Vec::new);
        self.sends.push(SendJob { id, to, text, reply_to, files: ready });
        if files.is_empty() {
            return self.send_finished();
        }
        let (prepare, dir, tx) = (self.host.prepare, self.layout.files(), self.tx.clone());
        let pasted = self.host.shared.chat.paste_dir();
        tokio::task::spawn_blocking(move || {
            let prepared = files
                .iter()
                .enumerate()
                .map(|(i, path)| {
                    let tmp = dir.join(format!("tmp-{id}-{i}"));
                    let result = copy_in(prepare, path, &tmp).map_err(|e| {
                        let _ = std::fs::remove_file(&tmp);
                        let name = path.file_name().unwrap_or_default().to_string_lossy();
                        format!("{name}: {e:#}")
                    });
                    if result.is_ok() && path.starts_with(&pasted) {
                        let _ = std::fs::remove_file(path);
                    }
                    result
                })
                .collect();
            let _ = tx.send(Internal::Prepared { job: id, files: prepared });
        });
    }

    fn on_prepared(&mut self, id: u64, files: Vec<Result<Prepared, String>>) {
        let (mut metas, mut moves, mut errors) = (Vec::new(), Vec::new(), Vec::new());
        for f in files {
            match f {
                Ok(Prepared { meta, tmp }) => {
                    let ext = super::logic::file_extension(&meta.name, meta.kind);
                    moves.push((tmp, self.layout.file(&meta.hash, ext)));
                    metas.push(meta);
                }
                Err(e) => errors.push(e),
            }
        }
        if !errors.is_empty() {
            self.fail(format!("Couldn't attach {}", errors.join("; ")));
        }
        if metas.is_empty() {
            return self.send_ready(id, Vec::new());
        }
        let job = self.new_key();
        self.jobs.insert(job, Job::Send { id, files: metas });
        self.store.push(Op::Adopt { files: moves, job });
    }

    fn send_ready(&mut self, id: u64, files: Vec<Attachment>) {
        if let Some(job) = self.sends.iter_mut().find(|j| j.id == id) {
            job.files = Some(files);
        }
        self.send_finished();
    }

    /// Send what is ready, keeping each conversation's order.
    fn send_finished(&mut self) {
        let mut blocked = HashSet::new();
        let mut i = 0;
        while i < self.sends.len() {
            let job = &self.sends[i];
            if blocked.contains(&job.to) || job.files.is_none() {
                blocked.insert(job.to.clone());
                i += 1;
                continue;
            }
            let job = self.sends.remove(i);
            self.commit(job);
        }
    }

    fn commit(&mut self, job: SendJob) {
        let SendJob { to, text, reply_to, files, .. } = job;
        let allowed = match &to {
            ConversationId::Direct(p) => *p != self.me && is_valid_peer_id(p),
            ConversationId::Group(g) => self.groups.get(g).is_some_and(|g| !g.left),
        };
        if !allowed {
            return self.fail("Your message wasn't sent: you are not in this conversation.");
        }
        let files = files.unwrap_or_default();
        for a in &files {
            let ext = super::logic::file_extension(&a.name, a.kind);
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
        conv.wrote = true;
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
                let blob = add_blob_ref(&mut self.blobs, to, &msg, a);
                (blob.size, blob.wanted) = (a.size, false);
                self.blobs_dirty = true;
            }
        }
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
        if let Some(old) = std::mem::replace(&mut self.viewing, id.clone()) {
            self.trim(&old);
        }
        let Some(id) = id else { return };
        if let Some(c) = self.convs.get_mut(&id).filter(|c| c.unread > 0) {
            c.unread = 0;
            c.dirty = true;
            self.mark_dirty();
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
        // Not while the user may have scrolled up in it.
        if self.viewing.as_ref() != Some(id)
            && self.convs.get(id).is_some_and(|c| c.entries.len() > 2 * WINDOW)
        {
            self.trim(id);
        }
        self.mark_dirty();
    }

    fn append_system(&mut self, id: &ConversationId, author: &str, text: String) {
        let now = (self.host.now_ms)();
        let conv = self.conversation(id);
        conv.last_activity_ms = now;
        let at_ms = conv.entries.last().map_or(now, |e| e.msg.sent_at_ms.max(now));
        let msg = StoredMessage {
            id: random_id(),
            author: author.to_string(),
            mine: false,
            at_ms,
            body: StoredBody::System(text),
        };
        self.append(id, msg, None);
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
        self.outbox.retain(|o| o.wire.id != message);
        self.push_state();
        self.store.push(Op::Erase { conversation: id.clone(), pos, len });
        if let MessageBody::User { attachments, .. } = &msg.body {
            for a in attachments {
                if let Some(b) = self.blobs.get_mut(&a.meta.hash) {
                    b.refs.retain(|r| r.message != message || r.conversation != *id);
                    self.blobs_dirty = true;
                }
                self.drop_unused_file(&a.meta.hash);
            }
        }
    }

    fn delete_conversation(&mut self, id: &ConversationId) {
        let Some(old) = self.convs.remove(id) else { return };
        if let ConversationId::Group(g) = id
            && self.groups.get(g).is_some_and(|g| !g.left)
        {
            // Still a member: it comes back with the next message.
            self.conversation(id).hidden = true;
        }
        drop(old);
        if self.viewing.as_ref() == Some(id) {
            self.viewing = None;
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
    }

    // ------------------------------------------------------------ attachments

    /// Who may have the file: authors first, then the others it was sent to.
    fn sources(&self, blob: &SavedBlob) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let authors = blob.refs.iter().map(|r| r.author.clone());
        let rest = blob.refs.iter().flat_map(|r| others(&self.groups, &self.me, &r.conversation));
        for p in authors.chain(rest) {
            if p != self.me && is_valid_peer_id(&p) && !out.contains(&p) {
                out.push(p);
            }
        }
        out
    }

    fn download(&mut self, hash: BlobHash) {
        if self.files.contains_key(&hash) {
            return;
        }
        let Some(blob) = self.blobs.get_mut(&hash) else { return };
        blob.wanted = true;
        self.blobs_dirty = true;
        let blob = self.blobs[&hash].clone();
        for p in self.sources(&blob) {
            self.hurry(&p);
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
            .filter(|b| b.wanted && !self.files.contains_key(&b.hash))
            .map(|b| b.hash)
            .collect();
        for hash in wanted {
            if free == 0 {
                return;
            }
            let blob = &self.blobs[&hash];
            let sources = self.sources(blob);
            let size = blob.size;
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
            let source = sources.into_iter().filter(|p| !d.tried.contains(p)).find_map(|p| {
                let l = self.people.get(&p)?.link.as_ref()?;
                Some((p, l.link.clone()))
            });
            let Some((peer, link)) = source else {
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
            let writing = self.parts.entry(hash).or_default().clone();
            let task = tokio::spawn(async move {
                let _writing = writing.lock().await;
                let result = link.fetch_blob(hash, size, &part, &progress).await;
                let _ = tx.send(Internal::Fetched { hash, run, result });
            });
            d.running = Some(Running { run, peer, task: task.abort_handle() });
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
                let to = self.layout.file(&hash, &blob.ext);
                let job = self.new_key();
                self.jobs.insert(job, Job::Download(hash));
                self.store.push(Op::Adopt { files: vec![(self.layout.part(&hash), to)], job });
            }
            Err(e) => {
                tracing::debug!("fetching from {}: {e:#}", short_id(&r.peer));
                let online = self
                    .people
                    .get(&r.peer)
                    .and_then(|p| p.link.as_ref())
                    .is_some_and(|l| !l.link.is_closed());
                let busy = matches!(e.downcast_ref(), Some(FetchError::Busy));
                if online && !busy && blob.refs.iter().any(|b| b.author == r.peer) {
                    d.strikes += 1;
                }
                d.tried.push(r.peer);
                if d.strikes >= MAX_STRIKES {
                    d.failed = Some("The sender couldn't provide this file.".into());
                    blob.wanted = false;
                    self.blobs_dirty = true;
                }
                self.refresh_file(&hash);
            }
        }
    }

    fn on_downloaded(&mut self, hash: BlobHash, result: Result<(), String>) {
        let Some(blob) = self.blobs.get_mut(&hash) else {
            // Its last message was deleted meanwhile.
            self.drop_download(&hash);
            return;
        };
        blob.wanted = false;
        self.blobs_dirty = true;
        match result {
            Ok(()) => {
                self.files.insert(hash, self.layout.file(&hash, &blob.ext));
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
        if let Some(b) = self.blobs.remove(hash) {
            for path in [self.layout.file(hash, &b.ext), self.layout.part(hash)] {
                self.store.push(Op::DeleteFile(path));
            }
        }
        if let Some(path) = self.files.remove(hash) {
            self.store.push(Op::DeleteFile(path));
        }
        self.blobs_dirty = true;
    }

    /// Our copy of a file, if `peer` may have it: it is in a conversation with them.
    fn file_for(&self, peer: &str, hash: &BlobHash) -> Option<PathBuf> {
        let shared = self.blobs.get(hash)?.refs.iter().any(|r| match &r.conversation {
            ConversationId::Direct(p) => p == peer,
            ConversationId::Group(g) => {
                self.groups.get(g).is_some_and(|g| !g.left && has(&g.info, peer))
            }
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
        if self.blobs.get(hash).is_some_and(|b| b.wanted) {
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
    Ok(Prepared { meta, tmp: tmp.to_path_buf() })
}
