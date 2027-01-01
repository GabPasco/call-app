//! The whole chat service, two or three of them talking over an in-memory network.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use call_net::chat::ChatQueueFull;
use call_proto::chat::{
    Attachment, AttachmentKind, BlobHash, ChatFrame, ChatTarget, GroupId, GroupInfo, GroupMember,
    MAX_CHAT_FRAME_LEN, MessageId, WireMessage,
};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};

use super::logic::tests::IDS;
use super::service::{Control, Host, Inputs, MAX_STRIKES, SAVE_DELAY, STALL};
use super::store::tests::TempDir;
use super::transport::{Event, Link, Request, Transport};
use super::*;
use crate::call::logic::is_valid_peer_id;
use crate::call::{CallInfo, Phase};
use crate::call_log::CallLogConfig;
use crate::config::{Config, ConfigStore, Contact};

const ANA: usize = 0;
const BOB: usize = 1;
const CAROL: usize = 2;
const DAN: usize = 3;
/// How long something may take; a redial alone is 3 s or more.
const PATIENCE: Duration = Duration::from_secs(20);
/// For closing an app. It saves all it has, and a busy disk takes its time. Opening its data
/// again before that is done would miss the rest.
const CLOSED_BY: Duration = Duration::from_secs(60);
const NAMES: [&str; 4] = ["Ana", "Bob", "Carol", "Dan"];

// ---------------------------------------------------------------- network

/// Everyone who is online, and ways to make trouble.
#[derive(Clone, Default)]
struct Net(Arc<Mutex<NetState>>);

#[derive(Default)]
struct NetState {
    online: HashMap<String, mpsc::UnboundedSender<FakeLink>>,
    wires: Vec<Arc<Wire>>,
    dial_delay: Duration,
    dials: usize,
    /// Acknowledgements vanish.
    lose_acks: bool,
    lost_acks: Vec<ChatFrame>,
    /// The next transfer breaks off, with its connection, after this many bytes.
    cut_transfer: Option<usize>,
    /// Frames that fit in a link's queue before it is full for a moment.
    queue: Option<usize>,
    /// Writing a downloaded file fails.
    disk_full: bool,
    /// Partial files being written.
    writing: HashSet<PathBuf>,
    /// Two transfers wrote the same one.
    clash: bool,
    /// Offsets transfers started from.
    offsets: Vec<u64>,
    /// Who was asked, in the same order.
    asked: Vec<String>,
    /// So many transfers end with their link, and it takes until there is a new one for
    /// that to be noticed.
    late_cuts: usize,
    /// How long apps started from now on wait for files when closing, if not as long as it
    /// takes.
    close_patience: Option<Duration>,
}

/// One connection.
struct Wire {
    closed: watch::Sender<bool>,
}

#[derive(Clone)]
struct FakeNode {
    id: String,
    net: Net,
    incoming: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<FakeLink>>>,
    limit: Arc<Mutex<Option<u32>>>,
}

#[derive(Clone)]
struct FakeLink {
    remote: String,
    net: Net,
    wire: Arc<Wire>,
    tx: mpsc::UnboundedSender<Event<FakeRequest>>,
    rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Event<FakeRequest>>>>,
    queued: Arc<AtomicUsize>,
}

/// A transfer that takes a moment to be gone once it is cancelled.
struct Writing(Net, PathBuf);

impl Writing {
    fn start(net: &Net, part: &Path) -> Self {
        let mut s = net.lock();
        s.clash |= !s.writing.insert(part.into());
        Self(net.clone(), part.into())
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        std::thread::sleep(Duration::from_millis(20));
        self.0.lock().writing.remove(&self.1);
    }
}

struct FakeRequest {
    hash: BlobHash,
    offset: u64,
    reply: oneshot::Sender<Vec<u8>>,
}

impl Net {
    fn lock(&self) -> std::sync::MutexGuard<'_, NetState> {
        lock(&self.0)
    }

    fn node(&self, id: &str) -> FakeNode {
        let (tx, rx) = mpsc::unbounded_channel();
        self.lock().online.insert(id.into(), tx);
        FakeNode {
            id: id.into(),
            net: self.clone(),
            incoming: Arc::new(tokio::sync::Mutex::new(rx)),
            limit: Arc::default(),
        }
    }

    fn open_wires(&self) -> usize {
        self.lock().wires.iter().filter(|w| !*w.closed.borrow()).count()
    }

    /// Cut every connection.
    fn cut(&self) {
        for w in &self.lock().wires {
            w.closed.send_replace(true);
        }
    }
}

impl Transport for FakeNode {
    type Link = FakeLink;

    fn id(&self) -> String {
        self.id.clone()
    }

    fn allow_local(&self) -> bool {
        true
    }

    async fn accept(&self) -> Result<Option<FakeLink>> {
        Ok(self.incoming.lock().await.recv().await)
    }

    async fn dial(&self, target: &str) -> Result<FakeLink> {
        let delay = {
            let mut net = self.net.lock();
            net.dials += 1;
            net.dial_delay
        };
        tokio::time::sleep(delay).await;
        let mut net = self.net.lock();
        let Some(peer) = net.online.get(target).cloned() else { bail!("offline") };
        let wire = Arc::new(Wire { closed: watch::channel(false).0 });
        net.wires.push(wire.clone());
        drop(net);
        let (a_tx, a_rx) = mpsc::unbounded_channel();
        let (b_tx, b_rx) = mpsc::unbounded_channel();
        let end = |remote: &str, tx, rx| FakeLink {
            remote: remote.into(),
            net: self.net.clone(),
            wire: wire.clone(),
            tx,
            rx: Arc::new(tokio::sync::Mutex::new(rx)),
            queued: Arc::default(),
        };
        if peer.send(end(&self.id, a_tx, b_rx)).is_err() {
            bail!("offline");
        }
        Ok(end(target, b_tx, a_rx))
    }

    fn set_transfer_limit(&self, kbps: Option<u32>) {
        *lock(&self.limit) = kbps;
    }
}

impl Link for FakeLink {
    type Request = FakeRequest;

    fn remote_id(&self) -> String {
        self.remote.clone()
    }

    fn send(&self, frame: &ChatFrame) -> Result<()> {
        if self.is_closed() {
            bail!("closed");
        }
        // Over the wire and back. Nothing is checked on the way, unlike the real thing:
        // the service must cope by itself.
        let bytes = postcard::to_stdvec(frame)?;
        assert!(bytes.len() <= MAX_CHAT_FRAME_LEN);
        if self.net.lock().queue.is_some_and(|q| self.queued.load(Ordering::Relaxed) >= q) {
            bail!(ChatQueueFull);
        }
        self.queued.fetch_add(1, Ordering::Relaxed);
        let ack = matches!(frame, ChatFrame::Received(_) | ChatFrame::GroupReceived { .. });
        let mut net = self.net.lock();
        if ack && net.lose_acks {
            net.lost_acks.push(frame.clone());
            return Ok(());
        }
        drop(net);
        let _ = self.tx.send(Event::Frame(postcard::from_bytes(&bytes)?));
        Ok(())
    }

    async fn flushed(&self) {
        tokio::time::sleep(Duration::from_millis(5)).await;
        self.queued.store(0, Ordering::Relaxed);
    }

    async fn next_event(&self) -> Option<Event<FakeRequest>> {
        let mut rx = self.rx.lock().await;
        let mut closed = self.wire.closed.subscribe();
        tokio::select! {
            biased;
            ev = rx.recv() => ev,
            _ = closed.wait_for(|c| *c) => None,
        }
    }

    async fn fetch_blob(
        &self,
        hash: BlobHash,
        size: u64,
        part: &Path,
        progress: &AtomicU64,
    ) -> Result<()> {
        let _writing = Writing::start(&self.net, part);
        if self.net.lock().disk_full {
            let e = std::io::Error::from(std::io::ErrorKind::StorageFull);
            return Err(anyhow::Error::from(e).context("writing the attachment"));
        }
        let mut have = std::fs::read(part).unwrap_or_default();
        let (reply, answer) = oneshot::channel();
        {
            let mut net = self.net.lock();
            net.offsets.push(have.len() as u64);
            net.asked.push(self.remote.clone());
        }
        let _ = self.tx.send(Event::BlobRequest(FakeRequest {
            hash,
            offset: have.len() as u64,
            reply,
        }));
        let mut closed = self.wire.closed.subscribe();
        let bytes = tokio::select! {
            b = answer => b?,
            _ = closed.wait_for(|c| *c) => bail!("closed"),
        };
        let late = {
            let mut net = self.net.lock();
            let late = net.late_cuts > 0;
            net.late_cuts -= usize::from(late);
            late
        };
        if late {
            self.close("cut");
            while self.net.open_wires() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            a_while().await;
            bail!("cut");
        }
        let cut = self.net.lock().cut_transfer.take();
        have.extend(&bytes[..cut.unwrap_or(bytes.len())]);
        std::fs::write(part, &have)?;
        progress.store(have.len() as u64, Ordering::Relaxed);
        if cut.is_some() {
            self.close("cut");
            bail!("cut");
        }
        if have.len() as u64 != size || Sha256::digest(&have).as_slice() != hash {
            std::fs::remove_file(part)?;
            bail!("wrong bytes");
        }
        Ok(())
    }

    fn is_closed(&self) -> bool {
        *self.wire.closed.borrow()
    }

    fn close(&self, _reason: &str) {
        self.wire.closed.send_replace(true);
    }
}

impl Request for FakeRequest {
    fn hash(&self) -> BlobHash {
        self.hash
    }

    async fn serve(self, file: &Path) -> Result<()> {
        let bytes = std::fs::read(file)?;
        let _ = self.reply.send(bytes[self.offset as usize..].to_vec());
        Ok(())
    }

    fn refuse(self) {}
}

// ---------------------------------------------------------------- people

/// One person's app.
struct App {
    who: usize,
    net: Net,
    shared: Shared,
    /// Dropped before `dir`, so that nothing is written to it any more.
    _close: Close,
    nodes: mpsc::UnboundedSender<Option<FakeNode>>,
    node: FakeNode,
    cues: Arc<AtomicUsize>,
    repaints: Arc<AtomicUsize>,
    /// How far their clock is off.
    skew_ms: Arc<AtomicI64>,
    dir: Arc<TempDir>,
}

/// Stops the service and waits for it.
struct Close(ChatHandle);

impl Drop for Close {
    fn drop(&mut self) {
        self.0.shutdown(Duration::from_secs(10));
    }
}

/// While this exists, [`prepare`] isn't done with `path`.
fn hold(path: &Path) -> PathBuf {
    path.with_extension("hold")
}

fn prepare(path: &Path) -> Result<Attachment> {
    let bytes = std::fs::read(path)?;
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    // Takes as long as the test says: until the file `hold` names is gone.
    let started = Instant::now();
    while hold(path).exists() && started.elapsed() < PATIENCE {
        std::thread::sleep(Duration::from_millis(5));
    }
    if bytes.is_empty() {
        bail!("it's empty");
    }
    let kind = match &name {
        n if n.contains(".mp4") => AttachmentKind::Video,
        n if n.contains(".png") => AttachmentKind::Image,
        _ => AttachmentKind::File,
    };
    Ok(Attachment {
        kind,
        hash: Sha256::digest(&bytes).into(),
        size: bytes.len() as u64,
        name,
        width: 4,
        height: 3,
        duration_ms: 0,
        thumb: vec![9],
    })
}

fn direct(who: usize) -> ConversationId {
    ConversationId::Direct(IDS[who].into())
}

impl App {
    /// Online, with everyone in `contacts` saved.
    fn start(net: &Net, who: usize, contacts: &[usize]) -> Self {
        let app = Self::offline(net, who, contacts, Arc::new(TempDir::new()));
        app.go_online();
        app
    }

    fn offline(net: &Net, who: usize, contacts: &[usize], dir: Arc<TempDir>) -> Self {
        let config = Config {
            display_name: NAMES[who].into(),
            contacts: contacts
                .iter()
                .map(|&c| Contact { name: NAMES[c].into(), id: IDS[c].into() })
                .collect(),
            ..Default::default()
        };
        let log = CallLogConfig { dir: dir.0.join("logs"), profile: None, force_disabled: true };
        let store = ConfigStore::at(dir.0.join("config.toml"));
        let repaints = Arc::new(AtomicUsize::new(0));
        let count = repaints.clone();
        let repaint = Arc::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        let mut shared = Shared::new(config, store, log, repaint);
        let (handle, inputs) = ChatHandle::channel();
        shared.chat = handle.clone();
        let (nodes, node_rx) = mpsc::unbounded_channel();
        let cues = Arc::new(AtomicUsize::new(0));
        let skew_ms = Arc::new(AtomicI64::new(0));
        let (count, skew) = (cues.clone(), skew_ms.clone());
        let host = Host {
            shared: shared.clone(),
            dir: dir.0.join("chat"),
            now_ms: Box::new(move || now_ms() + skew.load(Ordering::Relaxed)),
            cue: Box::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
            }),
            prepare,
            close_patience: net.lock().close_patience.unwrap_or(CLOSED_BY / 2),
        };
        let inputs =
            Inputs { commands: inputs.commands, controls: inputs.controls, nodes: node_rx };
        handle.spawn(&tokio::runtime::Handle::current(), host, inputs);
        let node = net.node(IDS[who]);
        net.lock().online.remove(IDS[who]);
        let _close = Close(shared.chat.clone());
        Self { who, net: net.clone(), shared, _close, nodes, node, cues, repaints, skew_ms, dir }
    }

    fn go_online(&self) {
        let node = self.net.node(IDS[self.who]);
        let node = FakeNode { limit: self.node.limit.clone(), ..node };
        self.nodes.send(Some(node)).ok().unwrap();
    }

    fn go_offline(&self) {
        self.net.lock().online.remove(IDS[self.who]);
        self.nodes.send(None).ok().unwrap();
    }

    /// Close the app; `start_again` opens it with the same data.
    async fn stop(self) -> Arc<TempDir> {
        self.net.lock().online.remove(IDS[self.who]);
        let chat = self.shared.chat.clone();
        let closed = tokio::task::spawn_blocking(move || chat.shutdown(CLOSED_BY)).await.unwrap();
        assert!(closed, "still closing");
        self.dir
    }

    fn cmd(&self, cmd: ChatCommand) {
        self.shared.chat.send(cmd);
    }

    fn say(&self, to: &ConversationId, text: &str) {
        self.send(to, text, &[]);
    }

    fn send(&self, to: &ConversationId, text: &str, files: &[PathBuf]) {
        self.cmd(ChatCommand::Send {
            to: to.clone(),
            text: text.into(),
            files: files.to_vec(),
            reply_to: None,
        });
    }

    fn state(&self) -> Arc<ChatState> {
        self.shared.chat.snapshot()
    }

    /// Wait until `f` holds.
    #[track_caller]
    fn until<'a>(
        &'a self,
        what: &'a str,
        f: impl Fn(&ChatState) -> bool + 'a,
    ) -> impl Future<Output = ()> + 'a {
        let at = std::panic::Location::caller();
        async move {
            let deadline = Instant::now() + PATIENCE;
            while Instant::now() < deadline {
                if f(&self.state()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("{at}: {} never sees: {what}\n{:#?}", NAMES[self.who], self.state());
        }
    }

    /// Wait until the conversation reads exactly like this.
    #[track_caller]
    fn reads<'a>(
        &'a self,
        id: &'a ConversationId,
        want: &'a [&'a str],
    ) -> impl Future<Output = ()> + 'a {
        let at = std::panic::Location::caller();
        async move {
            let deadline = Instant::now() + PATIENCE;
            while Instant::now() < deadline {
                if self.lines(id) == want {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("{at}: {} reads {:?}, not {want:?}", NAMES[self.who], self.lines(id));
        }
    }

    /// The conversation as text: "Ana: hi", or a system line.
    fn lines(&self, id: &ConversationId) -> Vec<String> {
        let state = self.state();
        let Some(c) = state.conversation(id) else { return vec![] };
        c.messages
            .iter()
            .map(|m| match &m.body {
                MessageBody::System(s) => s.clone(),
                MessageBody::User { text, .. } => format!("{}: {text}", m.author_name),
            })
            .collect()
    }

    fn last(&self, id: &ConversationId) -> Arc<Message> {
        self.state().conversation(id).unwrap().messages.last().unwrap().clone()
    }

    /// The state of the only attachment in the last message.
    fn file(&self, id: &ConversationId) -> Option<FileState> {
        let state = self.state();
        match &state.conversation(id)?.messages.last()?.body {
            MessageBody::User { attachments, .. } => Some(attachments.first()?.state.clone()),
            MessageBody::System(_) => None,
        }
    }

    fn put(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.dir.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn stored_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.0.join("chat/files"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

/// A moment for things that must not happen.
async fn a_while() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

fn delivered(id: &ConversationId) -> impl Fn(&ChatState) -> bool {
    move |s| {
        s.conversation(id).is_some_and(|c| {
            c.messages.iter().filter(|m| m.mine).all(|m| m.delivery == Delivery::Delivered)
        })
    }
}

fn wire(id: u8, target: ChatTarget, text: &str) -> WireMessage {
    WireMessage {
        id: [id; 16],
        target,
        sent_at_ms: now_ms(),
        text: text.into(),
        attachments: vec![],
        reply_to: None,
    }
}

/// An image that nobody has to have.
fn image(hash: u8, size: u64) -> Attachment {
    Attachment { hash: [hash; 32], ..logic::tests::attachment(AttachmentKind::Image, size) }
}

/// Everyone who isn't a whole app talks by hand. Refuses to serve files.
fn ignore_events(link: &FakeLink) {
    let link = link.clone();
    tokio::spawn(async move { while link.next_event().await.is_some() {} });
}

async fn can_get(link: &FakeLink, app: &App, bytes: &[u8]) -> bool {
    let hash: BlobHash = Sha256::digest(bytes).into();
    let part = app.dir.0.join("stolen");
    let _ = std::fs::remove_file(&part);
    link.fetch_blob(hash, bytes.len() as u64, &part, &AtomicU64::new(0)).await.is_ok()
}

fn member(who: usize) -> GroupMember {
    GroupMember { id: IDS[who].into(), name: NAMES[who].into(), ticket: None }
}

/// Ana's group with the others, known to everyone in `members`.
async fn make_group(ana: &App, others: &[&App]) -> (GroupId, ConversationId) {
    let id = new_group_id();
    ana.cmd(ChatCommand::CreateGroup {
        id,
        name: "Team".into(),
        members: others.iter().map(|a| IDS[a.who].to_string()).collect(),
    });
    let conv = ConversationId::Group(id);
    for o in others {
        o.until("the group", |s| s.conversation(&conv).is_some()).await;
    }
    (id, conv)
}

// ---------------------------------------------------------------- direct chats

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_people_talk() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[]);
    ana.say(&direct(BOB), "hi");
    bob.reads(&direct(ANA), &["Ana: hi"]).await;
    ana.until("delivered", delivered(&direct(BOB))).await;
    let c = bob.state().conversation(&direct(ANA)).unwrap().clone();
    assert_eq!((c.title.as_str(), c.unread, c.members[0].online), ("Ana", 1, true));
    assert_eq!(bob.cues.load(Ordering::Relaxed), 1);

    // Looking at it marks it read, and nothing more is counted or heard.
    bob.cmd(ChatCommand::SetViewing(Some(direct(ANA))));
    bob.until("read", |s| s.unread() == 0).await;
    let question = bob.last(&direct(ANA)).id;
    bob.cmd(ChatCommand::Send {
        to: direct(ANA),
        text: "hello".into(),
        files: vec![],
        reply_to: Some(question),
    });
    ana.reads(&direct(BOB), &["Ana: hi", "Bob: hello"]).await;
    let MessageBody::User { reply_to: Some(reply), .. } = &ana.last(&direct(BOB)).body else {
        panic!("not a reply");
    };
    assert_eq!((reply.author.as_str(), reply.excerpt.as_str()), (IDS[ANA], "hi"));
    tokio::time::sleep(Duration::from_millis(2100)).await;
    ana.say(&direct(BOB), "bye");
    bob.reads(&direct(ANA), &["Ana: hi", "Bob: hello", "Ana: bye"]).await;
    assert_eq!((bob.state().unread(), bob.cues.load(Ordering::Relaxed)), (0, 1));
    assert_eq!(net.open_wires(), 1);

    // A new name, and a name of our own for them, show at once.
    bob.shared.edit_config(|c| c.display_name = "Bobby".into());
    bob.shared.edit_config(|c| {
        c.upsert_contact("Mum", IDS[ANA]);
    });
    bob.reads(&direct(ANA), &["Mum: hi", "Bobby: hello", "Mum: bye"]).await;
    assert!(ana.state().error.is_none() && bob.state().error.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_wait_for_an_offline_person() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    for i in 0..100 {
        ana.say(&direct(BOB), &i.to_string());
    }
    ana.until("waiting", |s| {
        s.conversation(&direct(BOB)).is_some_and(|c| {
            c.messages.len() == 100 && c.messages.iter().all(|m| m.delivery == Delivery::Waiting)
        })
    })
    .await;
    let bob = App::start(&net, BOB, &[ANA]);
    let want: Vec<String> = (0..100).map(|i| format!("Ana: {i}")).collect();
    let want: Vec<&str> = want.iter().map(String::as_str).collect();
    bob.reads(&direct(ANA), &want).await;
    ana.until("delivered", delivered(&direct(BOB))).await;
    // A backlog is one sound, not a hundred.
    assert!(bob.cues.load(Ordering::Relaxed) <= 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_queue_only_slows_things_down() {
    let net = Net::default();
    net.lock().queue = Some(3);
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    let (_, team) = make_group(&ana, &[&bob]).await;
    let mut want = vec!["Ana added you".to_string()];
    for i in 0..90 {
        ana.say(&team, &i.to_string());
        want.push(format!("Ana: {i}"));
    }
    let want: Vec<&str> = want.iter().map(String::as_str).collect();
    bob.reads(&team, &want).await;
    ana.until("delivered", delivered(&team)).await;
    assert_eq!(net.lock().wires.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn everything_survives_a_restart() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    ana.say(&direct(BOB), "one");
    bob.reads(&direct(ANA), &["Ana: one"]).await;
    ana.until("delivered", delivered(&direct(BOB))).await;
    let bobs = bob.stop().await;
    ana.say(&direct(BOB), "two");
    // Typed right before closing.
    let anas = ana.stop().await;

    // History and undelivered messages are there even before going online.
    let ana = App::offline(&net, ANA, &[BOB], anas);
    ana.reads(&direct(BOB), &["Ana: one", "Ana: two"]).await;
    let c = ana.state().conversation(&direct(BOB)).unwrap().clone();
    assert_eq!(c.messages[0].delivery, Delivery::Delivered);
    assert_eq!(c.messages[1].delivery, Delivery::Waiting);

    let bob = App::offline(&net, BOB, &[ANA], bobs);
    bob.until("unread", |s| s.unread() == 1).await;
    ana.go_online();
    bob.go_online();
    bob.reads(&direct(ANA), &["Ana: one", "Ana: two"]).await;
    ana.until("delivered", delivered(&direct(BOB))).await;
    assert_eq!(bob.state().unread(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_acknowledgements_do_not_duplicate() {
    let net = Net::default();
    net.lock().lose_acks = true;
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    ana.say(&direct(BOB), "one");
    ana.say(&direct(BOB), "two");
    bob.reads(&direct(ANA), &["Ana: one", "Ana: two"]).await;
    // One of them deleted: it must not come back either.
    let last = bob.last(&direct(ANA)).id;
    bob.cmd(ChatCommand::DeleteMessage { conversation: direct(ANA), id: last });
    bob.reads(&direct(ANA), &["Ana: one"]).await;
    a_while().await;
    assert_eq!(ana.last(&direct(BOB)).delivery, Delivery::Waiting);

    let (ana, bob) = (ana.stop().await, bob.stop().await);
    net.lock().lose_acks = false;
    let ana = App::offline(&net, ANA, &[BOB], ana);
    let bob = App::offline(&net, BOB, &[ANA], bob);
    ana.go_online();
    bob.go_online();
    ana.until("delivered", delivered(&direct(BOB))).await;
    a_while().await;
    assert_eq!(bob.lines(&direct(ANA)), ["Ana: one"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dialing_each_other_leaves_one_link() {
    for round in 0..8 {
        let net = Net::default();
        net.lock().dial_delay = Duration::from_millis(30);
        let ana = App::start(&net, ANA, &[BOB]);
        let bob = App::start(&net, BOB, &[ANA]);
        ana.say(&direct(BOB), "a");
        bob.say(&direct(ANA), "b");
        for (app, other) in [(&ana, BOB), (&bob, ANA)] {
            app.until("both messages", |s| {
                s.conversation(&direct(other)).is_some_and(|c| c.messages.len() == 2)
            })
            .await;
            app.until("delivered", delivered(&direct(other))).await;
        }
        ana.until("one link", |_| net.open_wires() == 1).await;
        for (app, other) in [(&ana, BOB), (&bob, ANA)] {
            app.until("the other online", |s| s.conversation(&direct(other)).unwrap().members[0].online).await;
        }
        a_while().await;
        assert_eq!(net.open_wires(), 1, "round {round}");
        for (app, other) in [(&ana, BOB), (&bob, ANA)] {
            assert!(app.state().conversation(&direct(other)).unwrap().members[0].online);
            assert_eq!(app.lines(&direct(other)).len(), 2);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_link_is_restored_when_needed() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    ana.say(&direct(BOB), "one");
    bob.reads(&direct(ANA), &["Ana: one"]).await;
    ana.until("delivered", delivered(&direct(BOB))).await;
    net.cut();
    let offline = |s: &ChatState| !s.conversations[0].members[0].online;
    ana.until("offline", offline).await;
    bob.until("offline", offline).await;
    // Nothing to say: nobody dials.
    let dials = net.lock().dials;
    a_while().await;
    assert_eq!(net.lock().dials, dials);
    bob.say(&direct(ANA), "two");
    ana.reads(&direct(BOB), &["Ana: one", "Bob: two"]).await;
    assert_eq!(net.open_wires(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_clock_does_not_scramble_the_chat() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    // Bob's clock is three hours behind.
    bob.skew_ms.store(-3 * 3_600_000, Ordering::Relaxed);
    let (a, b) = (direct(ANA), direct(BOB));
    ana.say(&b, "1");
    bob.reads(&a, &["Ana: 1"]).await;
    bob.say(&a, "2");
    ana.reads(&b, &["Ana: 1", "Bob: 2"]).await;
    ana.say(&b, "3");
    bob.reads(&a, &["Ana: 1", "Bob: 2", "Ana: 3"]).await;
    bob.say(&a, "4");
    ana.reads(&b, &["Ana: 1", "Bob: 2", "Ana: 3", "Bob: 4"]).await;
    // Ana sees sensible times.
    let times: Vec<i64> = ana.state().conversation(&b).unwrap().messages.iter()
        .map(|m| now_ms() - m.sent_at_ms).collect();
    assert!(times.iter().all(|t| (0..60_000).contains(t)), "{times:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_histories_load_in_pages() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[]);
    for i in 0..250 {
        ana.say(&direct(BOB), &format!("{i}"));
    }
    ana.until("all sent", |s| {
        s.conversations.first().is_some_and(|c| {
            c.messages.last().is_some_and(|m| {
                matches!(&m.body, MessageBody::User { text, .. } if text == "249")
            })
        })
    })
    .await;
    let ana = App::offline(&net, ANA, &[], ana.stop().await);
    let bob = direct(BOB);
    let count = |n: usize, older: bool| {
        move |s: &ChatState| {
            s.conversations.first().is_some_and(|c| c.messages.len() == n && c.has_older == older)
        }
    };
    ana.until("the latest", count(100, true)).await;
    ana.cmd(ChatCommand::SetViewing(Some(bob.clone())));
    ana.cmd(ChatCommand::LoadOlder(bob.clone()));
    ana.until("a page more", count(200, true)).await;
    // Asked twice, the last page still comes once.
    ana.cmd(ChatCommand::LoadOlder(bob.clone()));
    ana.cmd(ChatCommand::LoadOlder(bob.clone()));
    ana.until("everything", count(250, false)).await;
    let want: Vec<String> = (0..250).map(|i| format!("Ana: {i}")).collect();
    assert_eq!(ana.lines(&bob), want);

    // Asking for more when there is nothing costs nothing.
    let before = ana.state();
    for _ in 0..1000 {
        ana.cmd(ChatCommand::LoadOlder(bob.clone()));
    }
    // Nor does the window losing the focus.
    ana.cmd(ChatCommand::SetViewing(None));
    a_while().await;
    ana.cmd(ChatCommand::SetViewing(Some(bob.clone())));
    a_while().await;
    assert!(Arc::ptr_eq(&before, &ana.state()));

    // Another conversation does, but not what the user was replying to.
    let original = before.conversation(&bob).unwrap().messages[3].id;
    ana.cmd(ChatCommand::SetViewing(Some(direct(CAROL))));
    ana.until("the latest again", count(100, true)).await;
    assert_eq!(ana.lines(&bob), want[150..]);
    let reply = |to| ChatCommand::Send {
        to: bob.clone(),
        text: "about that".into(),
        files: vec![],
        reply_to: Some(to),
    };
    ana.cmd(reply(original));
    ana.say(&bob, "next");
    ana.until("both", |_| ana.lines(&bob).ends_with(&["Ana: about that".into(), "Ana: next".into()]))
        .await;
    let messages = ana.state().conversation(&bob).unwrap().messages.clone();
    let MessageBody::User { reply_to, .. } = &messages[messages.len() - 2].body else { panic!() };
    let reply_to = reply_to.as_ref().expect("still a reply");
    assert_eq!((reply_to.id, reply_to.excerpt.as_str()), (original, "3"));
    assert!(ana.state().error.is_none());
    // One that doesn't exist (any more) is not dropped in silence.
    ana.cmd(reply([0; 16]));
    ana.until("a word about it", |s| s.error.is_some()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_is_local_and_complete() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    let image = ana.put("cat.png", b"meow");
    ana.send(&direct(BOB), "look", std::slice::from_ref(&image));
    ana.send(&direct(BOB), "again", &[image]);
    bob.until("both images", |s| {
        s.conversation(&direct(ANA)).is_some_and(|c| c.messages.len() == 2)
    })
    .await;
    bob.until("downloaded", |_| matches!(bob.file(&direct(ANA)), Some(FileState::Ready(_)))).await;
    assert_eq!(bob.stored_files().len(), 1);

    // The other message still uses the file.
    let last = bob.last(&direct(ANA)).id;
    bob.cmd(ChatCommand::DeleteMessage { conversation: direct(ANA), id: last });
    bob.reads(&direct(ANA), &["Ana: look"]).await;
    a_while().await;
    assert_eq!(bob.stored_files().len(), 1);
    bob.cmd(ChatCommand::DeleteConversation(direct(ANA)));
    bob.until("nothing", |s| s.conversations.is_empty()).await;
    bob.until("the file deleted", |_| bob.stored_files().is_empty()).await;
    assert_eq!(ana.lines(&direct(BOB)), ["Ana: look", "Ana: again"]);

    let bob = App::offline(&net, BOB, &[ANA], bob.stop().await);
    a_while().await;
    assert!(bob.state().conversations.is_empty());
    bob.go_online();
    ana.say(&direct(BOB), "new");
    bob.reads(&direct(ANA), &["Ana: new"]).await;
}

// ---------------------------------------------------------------- who may reach us

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strangers_are_refused_when_only_contacts_may_call() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    ana.shared.edit_config(|c| c.only_contacts_can_call = true);
    let carol = App::start(&net, CAROL, &[ANA]);
    let bob = App::start(&net, BOB, &[ANA]);
    carol.say(&direct(ANA), "buy this");
    let group = ConversationId::Group([5; 16]);
    carol.cmd(ChatCommand::CreateGroup {
        id: [5; 16],
        name: "Spam".into(),
        members: vec![IDS[ANA].into()],
    });
    bob.say(&direct(ANA), "hi");
    ana.reads(&direct(BOB), &["Bob: hi"]).await;
    a_while().await;
    assert!(ana.state().conversation(&direct(CAROL)).is_none());
    assert!(ana.state().conversation(&group).is_none());
    assert_eq!(carol.last(&direct(ANA)).delivery, Delivery::Waiting);

    // Bob's group has Carol in it: she reaches Ana there, and only there.
    let id = new_group_id();
    bob.cmd(ChatCommand::CreateGroup {
        id,
        name: "Team".into(),
        members: vec![IDS[ANA].into(), IDS[CAROL].into()],
    });
    let team = ConversationId::Group(id);
    ana.until("the group", |s| s.conversation(&team).is_some()).await;
    carol.until("the group", |s| s.conversation(&team).is_some()).await;
    carol.say(&team, "hello");
    ana.reads(&team, &["Bob added you", "Carol: hello"]).await;
    a_while().await;
    assert!(ana.state().conversation(&direct(CAROL)).is_none());

    // Once Ana writes to her, she may answer (and what she wrote before arrives).
    ana.say(&direct(CAROL), "who are you?");
    carol.reads(&direct(ANA), &["Carol: buy this", "Ana: who are you?"]).await;
    carol.say(&direct(ANA), "Carol");
    ana.until("the answer", |_| ana.lines(&direct(CAROL)).contains(&"Carol: Carol".into())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_refused_arrives_once_it_is_allowed() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    ana.shared.edit_config(|c| c.only_contacts_can_call = true);
    let bob = App::start(&net, BOB, &[ANA]);
    let carol = App::start(&net, CAROL, &[ANA]);
    // A group of Bob's keeps a link between Ana and Carol.
    let (_, team) = make_group(&bob, &[&ana, &carol]).await;
    carol.say(&team, "hello");
    ana.until("Carol's message", |_| ana.lines(&team).contains(&"Carol: hello".into())).await;
    carol.say(&direct(ANA), "let me in");
    let group = [5; 16];
    let members = vec![IDS[ANA].into()];
    carol.cmd(ChatCommand::CreateGroup { id: group, name: "Two".into(), members });
    a_while().await;
    assert_eq!(ana.state().conversations.len(), 1);
    // Deleting that group doesn't make Ana forget that there is something to get.
    ana.cmd(ChatCommand::DeleteConversation(team));
    ana.until("nothing", |s| s.conversations.is_empty()).await;
    ana.shared.edit_config(|c| {
        c.upsert_contact("Carol", IDS[CAROL]);
    });
    ana.reads(&direct(CAROL), &["Carol: let me in"]).await;
    ana.reads(&ConversationId::Group(group), &["Carol added you"]).await;
    carol.until("delivered", delivered(&direct(ANA))).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strangers_can_only_leave_so_much() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let dan = net.node(IDS[DAN]);
    let link = dan.dial(IDS[ANA]).await.unwrap();
    ignore_events(&link);

    // Groups, and files nobody asked for.
    let invite = |n: u8| {
        let members = vec![member(ANA), member(DAN)];
        let editor = IDS[DAN].into();
        ChatFrame::Group(GroupInfo { id: [n; 16], name: "G".into(), members, revision: 1, editor })
    };
    for n in 1..=30 {
        link.send(&invite(n)).unwrap();
    }
    let group = ConversationId::Group([1; 16]);
    let mut m = wire(1, ChatTarget::Group([1; 16]), "look");
    m.attachments = vec![image(1, 5)];
    link.send(&ChatFrame::Message(m)).unwrap();
    ana.until("the message", |_| ana.file(&group).is_some()).await;
    assert_eq!(ana.file(&group), Some(FileState::Remote));
    assert_eq!(ana.state().conversations.len(), logic::MAX_UNANSWERED_GROUPS);

    // Messages.
    let text = |n: usize| {
        let mut m = wire(0, ChatTarget::Direct, &n.to_string());
        m.id[..8].copy_from_slice(&n.to_le_bytes());
        ChatFrame::Message(m)
    };
    for n in 0..60 {
        link.send(&text(n + 1000)).unwrap();
    }
    let count = |n: usize| {
        move |s: &ChatState| s.conversation(&direct(DAN)).is_some_and(|c| c.messages.len() == n)
    };
    // And a line that says so.
    ana.until("some", count(logic::MAX_UNANSWERED + 1)).await;
    let said = |s: &ChatState| {
        let c = s.conversation(&direct(DAN)).unwrap();
        c.messages.iter().any(|m| matches!(m.body, MessageBody::System(_)))
    };
    assert!(said(&ana.state()));

    // People.
    let ids = (0u32..).map(|n| format!("{n:08x}{}", "1".repeat(56)));
    let ids: Vec<String> = ids.filter(|id| is_valid_peer_id(id)).take(31).collect();
    let mut links = Vec::new();
    for (n, id) in ids.iter().enumerate() {
        let link = net.node(id).dial(IDS[ANA]).await.unwrap();
        link.send(&text(n + 2000)).unwrap();
        links.push(link);
    }
    let chats = |s: &ChatState| {
        s.conversations.iter().filter(|c| matches!(c.id, ConversationId::Direct(_))).count()
    };
    ana.until("some of them", |s| chats(s) == logic::MAX_UNANSWERED_CHATS).await;
    a_while().await;
    assert_eq!(chats(&ana.state()), logic::MAX_UNANSWERED_CHATS);
    assert!(count(logic::MAX_UNANSWERED + 1)(&ana.state()));

    // None of it keeps a friend out.
    let bob = App::start(&net, BOB, &[ANA]);
    bob.say(&direct(ANA), "hi");
    ana.reads(&direct(BOB), &["Bob: hi"]).await;
    let (_, team) = make_group(&bob, &[&ana]).await;
    bob.send(&team, "", &[bob.put("cat.png", b"meow")]);
    ana.until("the image", |_| matches!(ana.file(&team), Some(FileState::Ready(_)))).await;

    // Ana answers Dan: he starts over and gets through.
    ana.say(&direct(DAN), "what is it?");
    let link = dan.accept().await.unwrap().unwrap();
    ignore_events(&link);
    link.send(&text(5000)).unwrap();
    ana.until("more", count(logic::MAX_UNANSWERED + 2)).await;
    assert!(!said(&ana.state()));
    ana.say(&group, "nice");
    ana.until("it sent", |_| ana.lines(&group).contains(&"Ana: nice".into())).await;
    let mut m = wire(2, ChatTarget::Group([1; 16]), "another");
    m.attachments = vec![image(2, 5)];
    link.send(&ChatFrame::Message(m)).unwrap();
    ana.until("a wanted file", |_| ana.file(&group) == Some(FileState::Waiting)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn someone_who_only_reads_gets_everything() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[]);
    let bob = App::start(&net, BOB, &[ANA]);
    let (_, team) = make_group(&bob, &[&ana]).await;
    for (to, seen_as, most) in [
        (team.clone(), team.clone(), logic::MAX_UNANSWERED_IN_GROUP),
        (direct(ANA), direct(BOB), logic::MAX_UNANSWERED),
    ] {
        let total = most + 30;
        for n in 0..total {
            bob.say(&to, &n.to_string());
        }
        let full = |s: &ChatState| {
            let last = s.conversation(&seen_as).and_then(|c| c.messages.last().cloned());
            last.is_some_and(|m| {
                matches!(&m.body, MessageBody::System(t) if t.starts_with("More messages"))
            })
        };
        ana.until("that there is more", full).await;
        a_while().await;
        assert!(full(&ana.state()));
        let waiting = bob.last(&to).delivery;
        assert_eq!(waiting, Delivery::Waiting);

        // Looking at it is enough, and as long as she does there is no limit.
        ana.cmd(ChatCommand::SetViewing(Some(seen_as.clone())));
        bob.until("delivered", delivered(&to)).await;
        for n in total..2 * total {
            bob.say(&to, &n.to_string());
        }
        bob.until("delivered", |s| {
            bob.lines(&to).ends_with(&[format!("Bob: {}", 2 * total - 1)]) && delivered(&to)(s)
        })
        .await;
        let lines = ana.lines(&seen_as);
        assert!(!lines.iter().any(|l| l.starts_with("More messages")));
        let want: Vec<String> = (0..2 * total).map(|n| format!("Bob: {n}")).collect();
        assert!(lines.ends_with(&want[2 * total - 90..]), "{lines:?}");
        ana.cmd(ChatCommand::SetViewing(None));
        bob.say(&to, "one more");
        ana.until("it", |_| ana.lines(&seen_as).ends_with(&["Bob: one more".into()])).await;
    }
    assert!(ana.state().error.is_none());
}

const FLOODED: GroupId = [4; 16];

fn numbered(n: usize) -> ChatFrame {
    let mut m = wire(0, ChatTarget::Group(FLOODED), &n.to_string());
    m.id[..8].copy_from_slice(&n.to_le_bytes());
    ChatFrame::Message(m)
}

/// Dan writes more than there is room for, in a group of Ana, Bob and him.
async fn flood(net: &Net, ana: &App) -> ConversationId {
    let dan = net.node(IDS[DAN]).dial(IDS[ANA]).await.unwrap();
    ignore_events(&dan);
    let members = vec![member(ANA), member(BOB), member(DAN)];
    let (name, editor) = ("G".into(), IDS[DAN].into());
    dan.send(&ChatFrame::Group(GroupInfo { id: FLOODED, name, members, revision: 1, editor }))
        .unwrap();
    for n in 0..logic::MAX_UNANSWERED_IN_GROUP + 10 {
        dan.send(&numbered(n)).unwrap();
    }
    let team = ConversationId::Group(FLOODED);
    ana.until("the line", |_| {
        ana.lines(&team).last().is_some_and(|l| l.starts_with("More messages"))
    })
    .await;
    team
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_line_about_more_messages_takes_nothing_else_with_it() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let team = flood(&net, &ana).await;
    // A power loss keeps the state, but not the end of the log.
    let dir = ana.stop().await;
    let log = super::store::Layout::new(dir.0.join("chat")).log(&team);
    let bytes = std::fs::read(&log).unwrap();
    let (_, len) = bytes.split_last_chunk::<4>().unwrap();
    std::fs::write(&log, &bytes[..bytes.len() - u32::from_le_bytes(*len) as usize - 12]).unwrap();

    let ana = App::offline(&net, ANA, &[BOB], dir);
    let bob = net.node(IDS[BOB]);
    ana.go_online();
    // The group itself was the first thing he left with her.
    let last = format!("Dan: {}", logic::MAX_UNANSWERED_IN_GROUP - 2);
    ana.until("the line gone", |_| ana.lines(&team).last() == Some(&last)).await;
    // She calls the people of her latest chats.
    let bob = bob.accept().await.unwrap().unwrap();
    ignore_events(&bob);
    bob.send(&ChatFrame::Message(wire(1, ChatTarget::Group(FLOODED), "dinner at 8?"))).unwrap();
    let want = [last, "Bob: dinner at 8?".into()];
    ana.until("his message", |_| ana.lines(&team).ends_with(&want)).await;
    ana.cmd(ChatCommand::SetViewing(Some(team.clone())));
    a_while().await;
    assert!(ana.lines(&team).ends_with(&want));
    let ana = App::offline(&net, ANA, &[BOB], ana.stop().await);
    ana.until("it still there", |_| ana.lines(&team).ends_with(&want)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_line_about_more_messages_goes_even_when_it_is_far_back() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let team = flood(&net, &ana).await;
    let bob = net.node(IDS[BOB]).dial(IDS[ANA]).await.unwrap();
    ignore_events(&bob);
    let said = || ana.lines(&team).iter().any(|l| l.starts_with("More messages"));
    // Bob, a contact, goes on.
    for n in 1000..1250 {
        bob.send(&numbered(n)).unwrap();
    }
    ana.until("his last", |_| ana.lines(&team).ends_with(&["Bob: 1249".into()])).await;
    assert!(!said());
    ana.cmd(ChatCommand::SetViewing(Some(team.clone())));
    ana.until("everything", |s| {
        ana.cmd(ChatCommand::LoadOlder(team.clone()));
        !s.conversation(&team).unwrap().has_older
    })
    .await;
    let lines = ana.lines(&team);
    assert!(lines.contains(&"Dan: 0".into()) && lines.contains(&"Bob: 1000".into()));
    assert!(!said());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_strangers_chat_does_not_call_them_back() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[]);
    let dan = net.node(IDS[DAN]);
    let link = dan.dial(IDS[ANA]).await.unwrap();
    ignore_events(&link);
    for n in 0..60 {
        link.send(&ChatFrame::Message(wire(n, ChatTarget::Direct, "buy"))).unwrap();
    }
    ana.until("the limit", |_| ana.lines(&direct(DAN)).len() == logic::MAX_UNANSWERED + 1).await;
    ana.cmd(ChatCommand::DeleteConversation(direct(DAN)));
    ana.until("nothing", |s| s.conversations.is_empty()).await;
    // Nor does deleting a group of theirs.
    let id = [4; 16];
    let (members, editor) = (vec![member(ANA), member(DAN)], IDS[DAN].into());
    let info = GroupInfo { id, name: "G".into(), members, revision: 1, editor };
    link.send(&ChatFrame::Group(info)).unwrap();
    let team = ConversationId::Group(id);
    for n in 0..logic::MAX_UNANSWERED_IN_GROUP + 10 {
        let mut m = wire(1, ChatTarget::Group(id), "buy");
        m.id[..8].copy_from_slice(&n.to_le_bytes());
        link.send(&ChatFrame::Message(m)).unwrap();
    }
    ana.until("the limit", |_| {
        ana.lines(&team).iter().any(|l| l.starts_with("More messages"))
    })
    .await;
    ana.cmd(ChatCommand::DeleteConversation(team));
    ana.until("nothing", |s| s.conversations.is_empty()).await;
    let call = tokio::time::timeout(Duration::from_secs(1), dan.accept()).await;
    assert!(call.is_err() && !link.is_closed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_downloads_have_a_daily_limit() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let link = net.node(IDS[BOB]).dial(IDS[ANA]).await.unwrap();
    ana.shared.chat.control.send(Control::TransferLimit(Some(0))).ok().unwrap();
    let fits = (logic::AUTO_BYTES_PER_DAY / logic::AUTO_DOWNLOAD_BYTES) as u8;
    for n in 1..=fits + 1 {
        let mut m = wire(n, ChatTarget::Direct, &n.to_string());
        m.attachments = vec![image(n, logic::AUTO_DOWNLOAD_BYTES)];
        link.send(&ChatFrame::Message(m)).unwrap();
        ana.until("it", |_| ana.lines(&direct(BOB)).len() == n as usize).await;
        let want = if n <= fits { FileState::Waiting } else { FileState::Remote };
        assert_eq!(ana.file(&direct(BOB)), Some(want));
    }
    // Asking for it still works.
    ana.cmd(ChatCommand::Download([fits + 1; 32]));
    ana.until("it wanted", |_| ana.file(&direct(BOB)) == Some(FileState::Waiting)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn knowing_a_hash_does_not_give_access_to_the_file() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB, DAN]);
    let bob = App::start(&net, BOB, &[ANA]);
    let private = b"private";
    bob.send(&direct(ANA), "", &[bob.put("me.png", private)]);
    ana.until("the image", |_| matches!(ana.file(&direct(BOB)), Some(FileState::Ready(_)))).await;

    // Dan claims to have sent it himself, to Ana and to a group with an accomplice.
    let claim = |id: u8, target| {
        let mut m = wire(id, target, "mine");
        m.attachments = vec![Attachment {
            hash: Sha256::digest(private).into(),
            ..image(0, private.len() as u64)
        }];
        ChatFrame::Message(m)
    };
    let (dan, carol) = (net.node(IDS[DAN]), net.node(IDS[CAROL]));
    let dans = dan.dial(IDS[ANA]).await.unwrap();
    let carols = carol.dial(IDS[ANA]).await.unwrap();
    ignore_events(&dans);
    ignore_events(&carols);
    let mut info = GroupInfo {
        id: [3; 16],
        name: "G".into(),
        members: vec![member(ANA), member(CAROL), member(DAN)],
        revision: 1,
        editor: IDS[DAN].into(),
    };
    let group = ConversationId::Group(info.id);
    dans.send(&ChatFrame::Group(info.clone())).unwrap();
    dans.send(&claim(1, ChatTarget::Direct)).unwrap();
    dans.send(&claim(2, ChatTarget::Group(info.id))).unwrap();
    ana.until("the claims", |_| ana.file(&group).is_some()).await;
    assert!(!can_get(&dans, &ana, private).await);
    assert!(!can_get(&carols, &ana, private).await);

    // What Ana sends to the group is for its members, until they leave.
    ana.send(&group, "", &[ana.put("all.png", b"for all")]);
    ana.until("her image", |_| ana.last(&group).mine).await;
    assert!(can_get(&dans, &ana, b"for all").await);
    assert!(can_get(&carols, &ana, b"for all").await);
    info.members.pop();
    info.revision = 1 << 16;
    dans.send(&ChatFrame::Group(info)).unwrap();
    ana.until("him gone", |s| s.conversation(&group).unwrap().members.len() == 1).await;
    assert!(!can_get(&dans, &ana, b"for all").await);
    assert!(can_get(&carols, &ana, b"for all").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flood_of_names_is_shown_now_and_then() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[]);
    let link = net.node(IDS[DAN]).dial(IDS[ANA]).await.unwrap();
    link.send(&ChatFrame::Message(wire(1, ChatTarget::Direct, "hi"))).unwrap();
    ana.until("the message", |s| !s.conversations.is_empty()).await;
    let before = ana.repaints.load(Ordering::Relaxed);
    let start = Instant::now();
    for n in 0.. {
        let (display_name, done) = (format!("Dan {n}"), start.elapsed() > Duration::from_secs(2));
        let display_name = if done { "Dan".into() } else { display_name };
        link.send(&ChatFrame::Hello { version: 1, display_name, ticket: None }).unwrap();
        if done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    ana.reads(&direct(DAN), &["Dan: hi"]).await;
    let repaints = ana.repaints.load(Ordering::Relaxed) - before;
    let most = 4 + start.elapsed().as_secs() as usize;
    assert!(repaints <= most, "{repaints} repaints, not {most}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_frames_change_nothing() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    let (id, team) = make_group(&ana, &[&bob]).await;
    ana.say(&team, "secret");
    bob.reads(&team, &["Ana added you", "Ana: secret"]).await;
    let secret = ana.put("secret.png", b"secret image");
    ana.send(&team, "", &[secret]);
    bob.until("the image", |_| matches!(bob.file(&team), Some(FileState::Ready(_)))).await;

    // Dan, who isn't in the group, speaks the protocol by hand.
    let dan = net.node(IDS[DAN]);
    let link = dan.dial(IDS[ANA]).await.unwrap();
    let forged = GroupInfo {
        id,
        name: "Mine now".into(),
        members: vec![member(ANA), member(DAN)],
        revision: 50,
        editor: IDS[BOB].into(),
    };
    for frame in [
        ChatFrame::Message(wire(1, ChatTarget::Group(id), "let me in")),
        ChatFrame::Message(wire(2, ChatTarget::Group([9; 16]), "no such group")),
        ChatFrame::Group(forged),
        ChatFrame::Group(GroupInfo {
            id: [7; 16],
            name: String::new(),
            members: vec![member(DAN); 1000],
            revision: u64::MAX,
            editor: "x".repeat(10_000),
        }),
        ChatFrame::Message(wire(3, ChatTarget::Direct, " \0 ")),
        ChatFrame::Received(vec![[0; 16]; 1000]),
        ChatFrame::GroupReceived { id, revision: 1 },
        ChatFrame::Extension { kind: 1, data: i64::MIN.to_le_bytes().to_vec() },
        ChatFrame::Extension { kind: 1, data: vec![1] },
        ChatFrame::Extension { kind: 77, data: vec![0; 1000] },
        ChatFrame::Hello { version: 99, display_name: "\u{202E}".into(), ticket: Some("x".into()) },
    ] {
        link.send(&frame).unwrap();
    }
    // Nor does he get the group's files.
    let hash: BlobHash = Sha256::digest(b"secret image").into();
    let part = ana.dir.0.join("stolen");
    assert!(link.fetch_blob(hash, 12, &part, &AtomicU64::new(0)).await.is_err());
    link.send(&ChatFrame::Message(wire(4, ChatTarget::Direct, "hi"))).unwrap();
    ana.until("the one good message", |s| s.conversation(&direct(DAN)).is_some()).await;
    let c = ana.state().conversation(&team).unwrap().clone();
    assert_eq!((c.title.as_str(), c.members.len()), ("Team", 1));
    assert_eq!(ana.lines(&team), ["You created the group", "Ana: secret", "Ana: "]);
    assert_eq!(ana.state().conversations.len(), 2);
    assert!(ana.state().error.is_none());
}

// ---------------------------------------------------------------- groups

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_talks_and_catches_up() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB, CAROL]);
    let bob = App::start(&net, BOB, &[ANA]);
    let carol = App::start(&net, CAROL, &[ANA]);
    let (_, team) = make_group(&ana, &[&bob, &carol]).await;
    // Bob and Carol don't know each other: the group introduces them.
    bob.say(&team, "hello all");
    carol.reads(&team, &["Ana added you", "Bob: hello all"]).await;
    ana.reads(&team, &["You created the group", "Bob: hello all"]).await;
    bob.until("delivered", delivered(&team)).await;

    let carols = carol.stop().await;
    ana.say(&team, "where is Carol?");
    ana.until("partly delivered", |_| {
        ana.last(&team).delivery == Delivery::Partial { delivered: 1, total: 2 }
    })
    .await;
    let carol = App::offline(&net, CAROL, &[ANA], carols);
    carol.go_online();
    carol.reads(&team, &["Ana added you", "Bob: hello all", "Ana: where is Carol?"]).await;
    ana.until("delivered", delivered(&team)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_group_changes_converge() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB, CAROL, DAN]);
    let bob = App::start(&net, BOB, &[ANA]);
    let carol = App::start(&net, CAROL, &[ANA]);
    let dan = App::start(&net, DAN, &[ANA]);
    let (id, team) = make_group(&ana, &[&bob, &carol]).await;
    // Everyone has it, then everyone goes their own way.
    ana.say(&team, "x");
    ana.until("delivered", delivered(&team)).await;
    for a in [&ana, &bob, &carol] {
        a.go_offline();
    }
    ana.cmd(ChatCommand::AddMembers { id, members: vec![IDS[DAN].into()] });
    bob.cmd(ChatCommand::RenameGroup { id, name: "Friends".into() });
    carol.cmd(ChatCommand::LeaveGroup(id));
    carol.until("left", |s| s.conversation(&team).is_some_and(|c| c.left)).await;
    bob.until("renamed", |s| s.conversation(&team).is_some_and(|c| c.title == "Friends")).await;
    for a in [&ana, &bob, &carol] {
        a.go_online();
    }
    let agreed = |me: usize| {
        let team = team.clone();
        move |s: &ChatState| {
            s.conversation(&team).is_some_and(|c| {
                let mut ids: Vec<&str> = c.members.iter().map(|m| m.id.as_str()).collect();
                ids.push(IDS[me]);
                ids.sort();
                c.title == "Friends" && !c.left && ids == [IDS[ANA], IDS[BOB], IDS[DAN]]
            })
        }
    };
    ana.until("agreement", agreed(ANA)).await;
    bob.until("agreement", agreed(BOB)).await;
    dan.until("agreement", agreed(DAN)).await;
    a_while().await;
    assert!(carol.state().conversation(&team).unwrap().left);
    dan.say(&team, "hi, I am new");
    bob.until("Dan's message", |_| bob.lines(&team).contains(&"Dan: hi, I am new".into())).await;
    dan.until("delivered", delivered(&team)).await;
    assert!(!carol.lines(&team).iter().any(|l| l.contains("I am new")));
    // Writing after leaving isn't possible.
    carol.say(&team, "still here?");
    carol.until("an error", |s| s.error.is_some()).await;
    carol.cmd(ChatCommand::DismissError);
    carol.until("no error", |s| s.error.is_none()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_group_is_not_revived_by_someone_who_was_away() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB, CAROL]);
    let bob = App::start(&net, BOB, &[ANA, CAROL]);
    let carol = App::start(&net, CAROL, &[ANA, BOB]);
    let (id, team) = make_group(&bob, &[&ana, &carol]).await;
    bob.say(&team, "x");
    bob.until("delivered", delivered(&team)).await;
    // Ana, who only ever read, leaves and forgets it while Carol is away.
    carol.go_offline();
    ana.cmd(ChatCommand::LeaveGroup(id));
    ana.cmd(ChatCommand::DeleteConversation(team.clone()));
    bob.until("her gone", |s| s.conversation(&team).unwrap().members.len() == 1).await;
    let state = ana.dir.0.join("chat/state.json");
    ana.until("it forgotten", |_| {
        std::fs::read_to_string(&state).is_ok_and(|s| !s.contains(r#""name":"Team""#))
    })
    .await;
    let ana = App::offline(&net, ANA, &[BOB, CAROL], ana.stop().await);
    ana.go_online();

    // Carol comes back before she could hear of it.
    bob.go_offline();
    carol.go_online();
    carol.say(&team, "anyone?");
    carol.say(&direct(ANA), "hi");
    ana.reads(&direct(CAROL), &["Carol: hi"]).await;
    a_while().await;
    assert!(ana.state().conversation(&team).is_none());
    bob.go_online();
    bob.until("her message", |_| bob.lines(&team).contains(&"Carol: anyone?".into())).await;
    carol.until("delivered", delivered(&team)).await;
    assert_eq!(carol.state().conversation(&team).unwrap().members.len(), 1);

    // A real invitation still works, for everyone.
    bob.cmd(ChatCommand::AddMembers { id, members: vec![IDS[ANA].into()] });
    ana.reads(&team, &["Bob added you"]).await;
    carol.until("her back", |s| s.conversation(&team).unwrap().members.len() == 2).await;
    carol.say(&team, "welcome back");
    ana.reads(&team, &["Bob added you", "Carol: welcome back"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn someone_who_left_a_forgotten_group_stays_out_of_it() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB, CAROL]);
    let bob = App::start(&net, BOB, &[ANA, CAROL]);
    let carol = App::start(&net, CAROL, &[ANA, BOB]);
    // Ana and Carol never meet in there: nobody waits to tell the other about leaving.
    ana.go_offline();
    let id = new_group_id();
    let team = ConversationId::Group(id);
    let members = vec![IDS[ANA].into(), IDS[CAROL].into()];
    bob.cmd(ChatCommand::CreateGroup { id, name: "Team".into(), members });
    carol.until("the group", |s| s.conversation(&team).is_some()).await;
    carol.go_offline();
    let alone = |s: &ChatState| s.conversation(&team).unwrap().members.iter().all(|m| !m.online);
    carol.until("nobody", alone).await;
    carol.cmd(ChatCommand::LeaveGroup(id));
    carol.until("left", |s| s.conversation(&team).unwrap().left).await;
    ana.go_online();
    ana.until("the group", |s| s.conversation(&team).is_some()).await;
    ana.cmd(ChatCommand::LeaveGroup(id));
    ana.cmd(ChatCommand::DeleteConversation(team.clone()));
    let state = ana.dir.0.join("chat/state.json");
    ana.until("it forgotten", |_| {
        std::fs::read_to_string(&state).is_ok_and(|s| s.contains(r#""departed":[{"#))
    })
    .await;
    // Carol's leaving outranks Ana's.
    carol.go_online();
    bob.until("both gone", |_| bob.lines(&team).contains(&"Carol left".into())).await;
    bob.until("nobody else", |s| s.conversation(&team).unwrap().members.is_empty()).await;
    a_while().await;
    assert!(bob.state().conversation(&team).unwrap().members.is_empty());
    assert!(ana.state().conversation(&team).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn someone_who_left_hears_that_their_last_words_arrived() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    let (id, team) = make_group(&ana, &[&bob]).await;
    // Ana has it all and Bob is no member to her any more, but no answer gets through.
    net.lock().lose_acks = true;
    bob.say(&team, "bye");
    ana.reads(&team, &["You created the group", "Bob: bye"]).await;
    bob.cmd(ChatCommand::LeaveGroup(id));
    ana.reads(&team, &["You created the group", "Bob: bye", "Bob left"]).await;
    ana.until("both answers lost", |_| {
        let lost = &net.lock().lost_acks;
        lost.iter().any(|f| matches!(f, ChatFrame::Received(_)))
            && lost.iter().any(|f| matches!(f, ChatFrame::GroupReceived { revision, .. } if *revision > 1))
    })
    .await;
    assert!(!delivered(&team)(&bob.state()));

    net.lock().lose_acks = false;
    bob.go_offline();
    bob.go_online();
    bob.until("delivered", delivered(&team)).await;
    // And nothing more to wait for: the group is forgotten once it is deleted.
    bob.cmd(ChatCommand::DeleteConversation(team.clone()));
    let state = bob.dir.0.join("chat/state.json");
    bob.until("it forgotten", |_| {
        std::fs::read_to_string(&state).is_ok_and(|s| !s.contains(r#""name":"Team""#))
    })
    .await;
    assert_eq!(ana.lines(&team), ["You created the group", "Bob: bye", "Bob left"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_words_before_leaving_arrive() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    let (id, team) = make_group(&ana, &[&bob]).await;
    bob.say(&team, "x");
    bob.until("delivered", delivered(&team)).await;
    ana.go_offline();
    bob.until("alone", |s| !s.conversation(&team).unwrap().members[0].online).await;
    bob.say(&team, "bye");
    bob.cmd(ChatCommand::LeaveGroup(id));
    bob.until("left", |s| s.conversation(&team).unwrap().left).await;
    ana.go_online();
    ana.reads(&team, &["You created the group", "Bob: x", "Bob: bye", "Bob left"]).await;
    bob.until("delivered", delivered(&team)).await;

    // Nothing of a group is kept once it is left, deleted and everyone knows.
    let state = bob.dir.0.join("chat/state.json");
    let noted = |yes: bool| {
        let state = &state;
        let group = r#""name":"Team""#;
        move |_: &ChatState| std::fs::read_to_string(state).is_ok_and(|s| s.contains(group) == yes)
    };
    bob.until("it noted", noted(true)).await;

    // A deleted group that we left stays away; one we are in comes back when used.
    bob.cmd(ChatCommand::DeleteConversation(team.clone()));
    bob.until("it forgotten", noted(false)).await;
    ana.cmd(ChatCommand::DeleteConversation(team.clone()));
    ana.until("nothing", |s| s.conversations.is_empty()).await;
    ana.cmd(ChatCommand::AddMembers { id, members: vec![IDS[BOB].into()] });
    bob.reads(&team, &["Ana added you"]).await;
    bob.say(&team, "back");
    ana.reads(&team, &["Bob: back"]).await;
}

// ---------------------------------------------------------------- attachments

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attachments_arrive_by_themselves_or_on_request() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[]);
    let (a, b) = (direct(ANA), direct(BOB));
    // The text typed after a picture stays after it, and a bad file costs only itself.
    let image = ana.put("my cat.png.exe", b"meow");
    let junk = ana.put("notes.txt", b"");
    ana.send(&b, "look", &[image, junk]);
    ana.say(&b, "nice?");
    bob.reads(&a, &["Ana: look", "Ana: nice?"]).await;
    ana.until("an error", |s| s.error.as_ref().is_some_and(|e| e.contains("notes.txt"))).await;

    // Ana isn't Bob's contact: he has to ask for the file.
    let attachment = || {
        let state = bob.state();
        let MessageBody::User { attachments, .. } = &state.conversation(&a).unwrap().messages[0].body
        else {
            panic!()
        };
        attachments[0].clone()
    };
    assert_eq!(attachment().state, FileState::Remote);
    bob.cmd(ChatCommand::Download(attachment().meta.hash));
    bob.until("the file", |_| matches!(attachment().state, FileState::Ready(_))).await;
    let FileState::Ready(path) = attachment().state else { unreachable!() };
    assert_eq!(std::fs::read(&path).unwrap(), b"meow");
    // The name on disk is ours, whatever the peer called it.
    assert_eq!(path.extension().unwrap(), "png");
    assert_eq!(path.parent().unwrap(), bob.dir.0.join("chat/files"));

    // From a contact it comes by itself, unless it is big.
    bob.shared.edit_config(|c| {
        c.upsert_contact("Ana", IDS[ANA]);
    });
    ana.send(&b, "", &[ana.put("clip.mp4", b"small video")]);
    bob.until("the video", |_| matches!(bob.file(&a), Some(FileState::Ready(_)))).await;
    let big = vec![7u8; logic::AUTO_DOWNLOAD_BYTES as usize + 1];
    ana.send(&b, "big", &[ana.put("film.mp4", &big)]);
    bob.until("the big one", |_| bob.lines(&a).len() == 4).await;
    a_while().await;
    assert_eq!(bob.file(&a), Some(FileState::Remote));
    bob.cmd(ChatCommand::Download(Sha256::digest(&big).into()));
    bob.until("the film", |_| matches!(bob.file(&a), Some(FileState::Ready(_)))).await;
}

/// A program, a file without an extension and one with a name meant to fool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn any_kind_of_file_arrives_and_is_stored_harmless() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    let (a, b) = (direct(ANA), direct(BOB));
    let attachments = |app: &App, id: &ConversationId| match &app.last(id).body {
        MessageBody::User { attachments, .. } => attachments.clone(),
        MessageBody::System(_) => vec![],
    };
    let here = |app: &App, id: &ConversationId, n: usize| {
        let all = attachments(app, id);
        all.len() == n && all.iter().all(|a| matches!(a.state, FileState::Ready(_)))
    };
    let stored = |v: &AttachmentView| match &v.state {
        FileState::Ready(path) => path.clone(),
        other => panic!("{other:?}"),
    };
    let long = format!("{}.tar.gz", "backup ".repeat(20).trim_end());
    let sent: [(&str, &[u8]); 4] =
        [("setup.exe", b"MZ"), ("Makefile", b"all:"), (&long, b"\x1f\x8b"), ("again.exe", b"MZ")];
    let paths: Vec<_> = sent.iter().map(|(name, bytes)| ana.put(name, bytes)).collect();
    ana.send(&b, "", &paths);
    bob.until("the files", |s| s.conversation(&a).is_some() && here(&bob, &a, 4)).await;
    let got = attachments(&bob, &a);
    for (v, (name, bytes)) in got.iter().zip(&sent) {
        assert_eq!((v.meta.kind, v.meta.width, v.meta.thumb.len()), (AttachmentKind::File, 0, 0));
        assert!(v.meta.name.starts_with(&name[..8]), "{}", v.meta.name);
        assert_eq!(v.meta.name.rsplit('.').next(), name.rsplit('.').next());
        let path = stored(v);
        assert_eq!(std::fs::read(&path).unwrap(), *bytes);
        assert_eq!(path.extension().unwrap(), "bin", "nothing runs from our storage");
    }
    // The same bytes under two names are one file.
    assert_eq!(stored(&got[0]), stored(&got[3]));
    assert_eq!(bob.stored_files().len(), 3);

    // A reply to a file names it.
    let original = bob.last(&a).id;
    let text = "what is this?".to_string();
    bob.cmd(ChatCommand::Send { to: a.clone(), text, files: vec![], reply_to: Some(original) });
    ana.until("the reply", |_| ana.lines(&b).len() == 2).await;
    let MessageBody::User { reply_to: Some(quote), .. } = &ana.last(&b).body else { panic!() };
    assert_eq!((quote.excerpt.as_str(), quote.attachment), ("setup.exe", Some(AttachmentKind::File)));

    // The same bytes again, said to be a photo: no second copy, and both stay after a restart.
    ana.send(&b, "", &[ana.put("program.png", b"MZ")]);
    bob.until("the photo", |_| bob.lines(&a).len() == 3 && here(&bob, &a, 1)).await;
    assert_eq!(attachments(&bob, &a)[0].meta.kind, AttachmentKind::Image);
    assert_eq!(bob.stored_files().len(), 3);
    let bob = App::offline(&net, BOB, &[ANA], bob.stop().await);
    bob.until("the history", |s| s.conversation(&a).is_some() && here(&bob, &a, 1)).await;
    assert_eq!(bob.stored_files().len(), 3);

    // A file goes with the last message that has it.
    let ids: Vec<_> = bob.state().conversation(&a).unwrap().messages.iter().map(|m| m.id).collect();
    let delete = |id| bob.cmd(ChatCommand::DeleteMessage { conversation: a.clone(), id });
    delete(ids[0]);
    bob.until("one less", |_| bob.lines(&a).len() == 2).await;
    bob.until("two files deleted", |_| bob.stored_files().len() <= 1).await;
    a_while().await;
    assert_eq!(bob.stored_files(), [stored(&got[0]).file_name().unwrap().to_str().unwrap()], "the photo still uses it");
    delete(ids[2]);
    bob.until("none", |_| bob.lines(&a).len() == 1).await;
    bob.until("the last file deleted", |_| bob.stored_files().is_empty()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_resumes_after_the_link_drops() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    net.lock().cut_transfer = Some(600);
    ana.send(&direct(BOB), "", &[ana.put("cat.png", &[5; 1000])]);
    bob.until("the image", |_| matches!(bob.file(&direct(ANA)), Some(FileState::Ready(_)))).await;
    // (A third time if both sides redialed and the first new link gave way.)
    let offsets = net.lock().offsets.clone();
    assert!(offsets[0] == 0 && offsets.len() > 1);
    assert!(offsets[1..].iter().all(|o| *o == 600), "{offsets:?}");
    assert_eq!(bob.stored_files().len(), 1);
}

/// More often than someone may fail to provide a file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_link_is_not_held_against_the_next_one() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    net.lock().late_cuts = MAX_STRIKES as usize;
    ana.send(&direct(BOB), "", &[ana.put("cat.png", b"meow")]);
    for left in (0..MAX_STRIKES as usize).rev() {
        bob.until("another try", |_| net.lock().late_cuts == left).await;
    }
    bob.until("the image", |_| matches!(bob.file(&direct(ANA)), Some(FileState::Ready(_)))).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_member_serves_a_file_when_its_author_is_gone() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB, CAROL]);
    let bob = App::start(&net, BOB, &[ANA]);
    let carol = App::start(&net, CAROL, &[ANA]);
    let (_, team) = make_group(&ana, &[&bob, &carol]).await;
    // Carol's downloads are paused while she shares her screen.
    carol.shared.update(|s| {
        let mut call = CallInfo::new("Dan".into(), IDS[DAN].into(), false);
        call.sharing = Some("Screen 1".into());
        (s.phase, s.call) = (Phase::InCall, Some(call));
    });
    carol.until("paused", |_| *lock(&carol.node.limit) == Some(0)).await;
    ana.send(&team, "pic", &[ana.put("cat.png", b"meow")]);
    bob.until("the image", |_| matches!(bob.file(&team), Some(FileState::Ready(_)))).await;
    ana.until("delivered", delivered(&team)).await;
    carol.until("that there is one", |_| carol.file(&team) == Some(FileState::Waiting)).await;
    a_while().await;
    assert_eq!(carol.file(&team), Some(FileState::Waiting));
    ana.stop().await;
    carol.shared.update(|s| (s.phase, s.call) = (Phase::Idle, None));
    carol.until("the image", |_| matches!(carol.file(&team), Some(FileState::Ready(_)))).await;
    assert_eq!(*lock(&carol.node.limit), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_nobody_can_provide_fails_and_can_be_retried() {
    let net = Net::default();
    let bob = App::start(&net, BOB, &[ANA]);
    // Ana announces a file but never hands it over.
    let ana = net.node(IDS[ANA]);
    let link = ana.dial(IDS[BOB]).await.unwrap();
    let mut m = wire(1, ChatTarget::Direct, "look");
    m.attachments = vec![logic::tests::attachment(AttachmentKind::Image, 5)];
    link.send(&ChatFrame::Message(m)).unwrap();
    let refusing = link.clone();
    tokio::spawn(async move { while refusing.next_event().await.is_some() {} });
    let failed = |_: &ChatState| matches!(bob.file(&direct(ANA)), Some(FileState::Failed(_)));
    bob.until("a failure", failed).await;
    bob.cmd(ChatCommand::Download([7; 32]));
    bob.until("another try", |_| bob.file(&direct(ANA)) == Some(FileState::Waiting)).await;
    bob.cmd(ChatCommand::CancelDownload([7; 32]));
    bob.until("cancelled", |_| bob.file(&direct(ANA)) == Some(FileState::Remote)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_member_cannot_spoil_a_file() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB, DAN]);
    let bob = App::start(&net, BOB, &[ANA]);
    let dan = net.node(IDS[DAN]);
    let id = new_group_id();
    let team = ConversationId::Group(id);
    let members = vec![IDS[BOB].into(), IDS[DAN].into()];
    ana.cmd(ChatCommand::CreateGroup { id, name: "Team".into(), members });
    bob.until("the group", |s| s.conversation(&team).is_some()).await;
    let link = dan.accept().await.unwrap().unwrap();
    ignore_events(&link);
    ana.shared.chat.control.send(Control::TransferLimit(Some(0))).ok().unwrap();
    // Dan announces Bob's file before and after him, with other sizes, and has none of it.
    let claim = |n: u8, size: u64| {
        let mut m = wire(n, ChatTarget::Group(id), "");
        let hash = Sha256::digest(b"meow").into();
        m.attachments = vec![Attachment { hash, ..image(0, size) }];
        link.send(&ChatFrame::Message(m)).unwrap();
    };
    let count = |n: usize| {
        let team = team.clone();
        move |s: &ChatState| s.conversation(&team).is_some_and(|c| c.messages.len() == n)
    };
    claim(1, 5);
    claim(2, 4);
    ana.until("the first claims", count(3)).await;
    bob.send(&team, "", &[bob.put("cat.png", b"meow")]);
    ana.until("Bob's message", count(4)).await;
    claim(3, 3);
    claim(4, 1000);
    ana.until("the other claims", count(6)).await;
    ana.shared.chat.control.send(Control::TransferLimit(None)).ok().unwrap();
    ana.until("the image", |_| matches!(ana.file(&team), Some(FileState::Ready(_)))).await;
    let Some(FileState::Ready(path)) = ana.file(&team) else { unreachable!() };
    assert_eq!(std::fs::read(path).unwrap(), b"meow");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn someone_silent_cannot_hold_up_a_file() {
    for click in [true, false] {
        let net = Net::default();
        let ana = App::start(&net, ANA, &[BOB, DAN]);
        let bob = App::start(&net, BOB, &[ANA]);
        let dan = net.node(IDS[DAN]);
        let id = new_group_id();
        let team = ConversationId::Group(id);
        let members = vec![IDS[BOB].into(), IDS[DAN].into()];
        ana.cmd(ChatCommand::CreateGroup { id, name: "Team".into(), members });
        bob.until("the group", |s| s.conversation(&team).is_some()).await;
        let link = dan.accept().await.unwrap().unwrap();
        // Dan takes requests and never answers.
        let silent = link.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Some(ev) = silent.next_event().await {
                held.push(ev);
            }
        });
        let hash: BlobHash = Sha256::digest(b"meow").into();
        let mut m = wire(1, ChatTarget::Group(id), "");
        m.attachments = vec![Attachment { hash, ..image(0, 1) }];
        let start = Instant::now();
        link.send(&ChatFrame::Message(m)).unwrap();
        ana.until("Dan asked", |_| net.lock().asked.len() == 1).await;
        bob.send(&team, "", &[bob.put("cat.png", b"meow")]);
        ana.until("Bob's message", |_| ana.lines(&team).len() == 3).await;
        if click {
            ana.cmd(ChatCommand::Download(hash));
        }
        // By itself after a while, at once when asked to.
        ana.until("another try", |_| net.lock().asked.len() >= 2).await;
        assert_eq!(start.elapsed() < STALL, click);
        assert_eq!(net.lock().asked[..2], [IDS[DAN], IDS[BOB]]);
        ana.until("the image", |_| matches!(ana.file(&team), Some(FileState::Ready(_)))).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_disk_is_not_blamed_on_the_sender() {
    let net = Net::default();
    net.lock().disk_full = true;
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    ana.send(&direct(BOB), "", &[ana.put("cat.png", b"meow")]);
    bob.until("a failure", |_| matches!(bob.file(&direct(ANA)), Some(FileState::Failed(_)))).await;
    let Some(FileState::Failed(e)) = bob.file(&direct(ANA)) else { unreachable!() };
    assert!(e.starts_with("Couldn't save the file"), "{e}");
    net.lock().disk_full = false;
    bob.cmd(ChatCommand::Download(Sha256::digest(b"meow").into()));
    bob.until("the image", |_| matches!(bob.file(&direct(ANA)), Some(FileState::Ready(_)))).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_download_waits_for_the_cancelled_one() {
    let net = Net::default();
    let bob = App::start(&net, BOB, &[ANA]);
    // Ana takes requests and never answers.
    let ana = net.node(IDS[ANA]);
    let link = ana.dial(IDS[BOB]).await.unwrap();
    let mut m = wire(1, ChatTarget::Direct, "look");
    m.attachments = vec![logic::tests::attachment(AttachmentKind::Image, 5)];
    link.send(&ChatFrame::Message(m)).unwrap();
    let silent = link.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Some(ev) = silent.next_event().await {
            held.push(ev);
        }
    });
    let started = |n: usize| {
        let net = net.clone();
        move |_: &ChatState| net.lock().offsets.len() >= n
    };
    bob.until("a transfer", started(1)).await;
    for n in 2..8 {
        bob.cmd(ChatCommand::CancelDownload([7; 32]));
        bob.cmd(ChatCommand::Download([7; 32]));
        bob.until("another transfer", started(n)).await;
    }
    assert!(!net.lock().clash);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_keeps_messages_whose_files_are_being_prepared() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let to = direct(BOB);
    let pasted = ana.shared.chat.paste_dir();
    std::fs::create_dir_all(&pasted).unwrap();
    let paste = |name: &str| {
        let path = pasted.join(format!("test-{}-{name}", std::process::id()));
        std::fs::write(hold(&path), "").unwrap();
        std::fs::write(&path, name).unwrap();
        path
    };
    let (slow, stuck) = (paste("slow.png"), paste("stuck.png"));
    ana.send(&to, "look", std::slice::from_ref(&slow));
    ana.say(&to, "after");
    ana.until("it being prepared", |s| s.conversation(&to).is_some_and(|c| c.preparing == 1)).await;
    assert!(ana.lines(&to).is_empty());
    // It is done a moment after the app starts closing.
    let done = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        std::fs::remove_file(hold(&slow)).unwrap();
    };
    let (dir, ()) = tokio::join!(ana.stop(), done);
    net.lock().close_patience = Some(Duration::from_secs(1));
    let ana = App::offline(&net, ANA, &[BOB], dir);
    ana.reads(&to, &["Ana: look", "Ana: after"]).await;
    let first = ana.state().conversation(&to).unwrap().messages[0].clone();
    let MessageBody::User { attachments, .. } = &first.body else { panic!() };
    assert!(matches!(attachments[0].state, FileState::Ready(_)));
    assert!(!slow.exists());

    // One that takes too long goes without, and says so.
    ana.send(&to, "and this", std::slice::from_ref(&stuck));
    ana.say(&to, "bye");
    ana.until("it being prepared", |s| s.conversation(&to).unwrap().preparing == 1).await;
    let ana = App::offline(&net, ANA, &[BOB], ana.stop().await);
    ana.until("four", |_| ana.lines(&to).len() == 5).await;
    let lines = ana.lines(&to);
    assert_eq!((lines[2].as_str(), lines[4].as_str()), ("Ana: and this", "Ana: bye"));
    assert!(lines[3].starts_with("Couldn't attach test-"), "{}", lines[3]);
    assert_eq!(ana.state().conversation(&to).unwrap().preparing, 0);
    assert!(stuck.exists());
    std::fs::remove_file(hold(&stuck)).unwrap();
    std::fs::remove_file(stuck).unwrap();
    ana.go_online();
    let bob = App::start(&net, BOB, &[ANA]);
    bob.reads(&direct(ANA), &["Ana: look", "Ana: after", "Ana: and this", "Ana: bye"]).await;
}

// ---------------------------------------------------------------- the rest

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_is_only_seen_once_it_is_saved() {
    let net = Net::default();
    // Saving it is not going to work while the app closes.
    net.lock().close_patience = Some(Duration::from_secs(1));
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    let chat = bob.dir.0.join("chat");
    let (state, log) = (chat.join("state.json"), chat.join(format!("history/d-{}.log", IDS[ANA])));
    let saved = |who: usize| {
        let state = state.clone();
        move |_: &ChatState| std::fs::read_to_string(&state).is_ok_and(|s| s.contains(IDS[who]))
    };
    bob.until("a first state", saved(BOB)).await;
    // Neither the state nor the history can be written: directories are in the way.
    let tmp = chat.join("state.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    std::fs::create_dir(&log).unwrap();
    bob.cmd(ChatCommand::Open(direct(CAROL)));
    bob.until("an error", |s| s.error.is_some()).await;
    ana.say(&direct(BOB), "one");
    bob.reads(&direct(ANA), &["Ana: one"]).await;
    // Time for a state that knows of the message (and of Dan) to get in line, in place of the
    // one that failed: later ones are behind the message. Then only the state can be written.
    bob.cmd(ChatCommand::Open(direct(DAN)));
    bob.until("Dan's chat", |s| s.conversation(&direct(DAN)).is_some()).await;
    tokio::time::sleep(SAVE_DELAY * 3).await;
    std::fs::remove_dir(&tmp).unwrap();
    bob.until("the state saved", saved(DAN)).await;
    assert_eq!(ana.last(&direct(BOB)).delivery, Delivery::Waiting);

    let dir = bob.stop().await;
    std::fs::remove_dir(&log).unwrap();
    let bob = App::offline(&net, BOB, &[ANA], dir);
    bob.go_online();
    // Calls him at once: by now she waits longer between tries.
    ana.cmd(ChatCommand::Open(direct(BOB)));
    bob.reads(&direct(ANA), &["Ana: one"]).await;
    ana.until("delivered", delivered(&direct(BOB))).await;
    let bob = App::offline(&net, BOB, &[ANA], bob.stop().await);
    bob.reads(&direct(ANA), &["Ana: one"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_data_does_not_keep_the_chat_from_working() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    ana.say(&direct(BOB), "one");
    ana.reads(&direct(BOB), &["Ana: one"]).await;
    let dir = ana.stop().await;
    let chat = dir.0.join("chat");
    std::fs::write(chat.join("state.json"), b"\xFF\xFE{").unwrap();
    std::fs::write(chat.join("blobs.json"), b"").unwrap();
    let log = chat.join("history").join(format!("d-{}.log", IDS[BOB]));
    let mut bytes = std::fs::read(&log).unwrap();
    bytes.extend([0x55; 40]);
    std::fs::write(&log, bytes).unwrap();

    let ana = App::offline(&net, ANA, &[BOB], dir);
    ana.reads(&direct(BOB), &["Ana: one"]).await;
    assert!(ana.state().error.is_some());
    ana.go_online();
    ana.say(&direct(BOB), "two");
    let bob = App::start(&net, BOB, &[ANA]);
    bob.reads(&direct(ANA), &["Ana: two"]).await;
    let ana = App::offline(&net, ANA, &[BOB], ana.stop().await);
    ana.reads(&direct(BOB), &["Ana: one", "Ana: two"]).await;
    assert!(ana.state().error.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_comes_back_to_someone_who_lost_their_data() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB]);
    let bob = App::start(&net, BOB, &[ANA]);
    let (_, team) = make_group(&ana, &[&bob]).await;
    ana.say(&team, "one");
    bob.reads(&team, &["Ana added you", "Ana: one"]).await;
    ana.until("delivered", delivered(&team)).await;
    bob.stop().await;
    let bob = App::start(&net, BOB, &[ANA]);
    ana.say(&team, "two");
    bob.reads(&team, &["Ana added you", "Ana: two"]).await;
    bob.say(&team, "three");
    ana.reads(&team, &["You created the group", "Ana: one", "Ana: two", "Bob: three"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_for_someone_offline_costs_next_to_nothing() {
    let net = Net::default();
    let ana = App::start(&net, ANA, &[BOB, CAROL]);
    // Nobody is dialed without a reason.
    a_while().await;
    assert_eq!(net.lock().dials, 0);
    ana.say(&direct(BOB), "hi");
    ana.until("a try", |_| net.lock().dials == 1).await;
    // Half the time until the next one.
    tokio::time::sleep(logic::dial_backoff(0) / 2).await;
    assert_eq!(net.lock().dials, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_a_chat_lists_it_and_calls_out() {
    let net = Net::default();
    let bob = App::start(&net, BOB, &[ANA]);
    let ana = App::start(&net, ANA, &[BOB]);
    ana.cmd(ChatCommand::Open(ConversationId::Direct("nonsense".into())));
    ana.cmd(ChatCommand::Open(direct(ANA)));
    ana.cmd(ChatCommand::Open(direct(BOB)));
    ana.until("Bob online", |s| {
        s.conversations.len() == 1 && s.conversations[0].members[0].online
    })
    .await;
    assert!(bob.state().conversations.is_empty());
    // Never used: gone after a restart.
    let ana = App::offline(&net, ANA, &[BOB], ana.stop().await);
    a_while().await;
    assert!(ana.state().conversations.is_empty());
}

#[test]
fn ids_are_random() {
    let ids: std::collections::HashSet<MessageId> = (0..100).map(|_| new_group_id()).collect();
    assert_eq!(ids.len(), 100);
}

#[test]
fn each_profile_has_its_own_directory() {
    let name = |p| default_dir(p).unwrap().file_name().unwrap().to_str().unwrap().to_string();
    assert_eq!(name(None), "chat");
    assert_eq!(name(Some("b")), "chat-b");
    assert_eq!(name(Some("../x")), "chat-___x");
}

/// Chat with `peer` over a real node, keeping its data in `dir`.
fn start_real(
    me: &call_net::Node,
    peer: &call_net::Node,
    ticket: &str,
    dir: &TempDir,
) -> ChatHandle {
    use super::store::{Layout, Op, Saved, SavedPerson, Store};

    let chat = dir.0.join("chat");
    if !chat.exists() {
        // Offline nodes only find each other by ticket.
        let store = Store::open(Layout::new(chat.clone()), |_| {}).unwrap();
        let ticket = Some(ticket.to_string());
        let person = SavedPerson { id: peer.id(), name: String::new(), ticket, seen: vec![] };
        store.push(Op::SaveState(Box::new(Saved { people: vec![person], ..Default::default() })));
        store.close();
    }
    let config = Config {
        contacts: vec![Contact { name: "Peer".into(), id: peer.id() }],
        ..Default::default()
    };
    let log = CallLogConfig { dir: dir.0.join("logs"), profile: None, force_disabled: true };
    let store = ConfigStore::at(dir.0.join("config.toml"));
    let mut shared = Shared::new(config, store, log, Arc::new(|| {}));
    let (handle, inputs) = ChatHandle::channel();
    shared.chat = handle.clone();
    let host =
        Host {
            shared,
            dir: chat,
            now_ms: Box::new(now_ms),
            cue: Box::new(|| {}),
            prepare,
            close_patience: CLOSED_BY / 2,
        };
    handle.spawn(&tokio::runtime::Handle::current(), host, inputs);
    handle.set_node(Some(me.clone()));
    handle
}

/// The bytes of every attachment that arrived with a message reading `text`.
async fn arrives(chat: &ChatHandle, text: &str, files: usize) -> Vec<Vec<u8>> {
    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline {
        let state = chat.snapshot();
        for m in state.conversations.iter().flat_map(|c| &c.messages) {
            let MessageBody::User { text: t, attachments, .. } = &m.body else { continue };
            let ready: Vec<_> = attachments
                .iter()
                .filter_map(|a| match &a.state {
                    FileState::Ready(path) => Some(std::fs::read(path).unwrap()),
                    _ => None,
                })
                .collect();
            if !m.mine && t == text && ready.len() == files {
                return ready;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{text:?} never arrives: {:#?}", chat.snapshot());
}

/// Two services over real loopback connections: both write first at the same moment, files
/// go both ways, and one of them restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_people_talk_over_the_real_transport() {
    let node = |seed| call_net::Node::bind_local(Some([seed; 32]));
    let (a, b) = (node(1).await.unwrap(), node(2).await.unwrap());
    let (a_ticket, b_ticket) = (a.ticket().await.unwrap(), b.ticket().await.unwrap());
    let (ana_dir, bob_dir) = (TempDir::new(), TempDir::new());
    let ana = start_real(&a, &b, &b_ticket, &ana_dir);
    let bob = start_real(&b, &a, &a_ticket, &bob_dir);
    let say = |from: &ChatHandle, to: &call_net::Node, text: &str, files: Vec<PathBuf>| {
        let to = ConversationId::Direct(to.id());
        from.send(ChatCommand::Send { to, text: text.into(), files, reply_to: None });
    };
    let file = |dir: &TempDir, seed: u32| {
        let path = dir.0.join("cat.png");
        let bytes: Vec<u8> = (0..500_000u32).map(|i| (i * seed) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        (path, bytes)
    };
    let (cat, cat_bytes) = file(&ana_dir, 7);
    let (dog, dog_bytes) = file(&bob_dir, 11);
    say(&ana, &b, "from ana", vec![cat]);
    say(&bob, &a, "from bob", vec![dog]);
    assert_eq!(arrives(&bob, "from ana", 1).await, [cat_bytes]);
    assert_eq!(arrives(&ana, "from bob", 1).await, [dog_bytes]);

    // Written while Bob's app is closed, it arrives when he opens it again.
    assert!(tokio::task::spawn_blocking(move || bob.shutdown(CLOSED_BY)).await.unwrap());
    say(&ana, &b, "are you there?", vec![]);
    let bob = start_real(&b, &a, &a_ticket, &bob_dir);
    let _close = (Close(ana.clone()), Close(bob.clone()));
    arrives(&bob, "are you there?", 0).await;
    say(&bob, &a, "yes", vec![]);
    arrives(&ana, "yes", 0).await;

    let deadline = Instant::now() + PATIENCE;
    while ana.snapshot().conversations[0].messages.iter().any(|m| m.delivery != Delivery::Delivered)
    {
        assert!(Instant::now() < deadline, "{:#?}", ana.snapshot());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let texts = |chat: &ChatHandle| chat.snapshot().conversations[0].messages.len();
    assert_eq!((texts(&ana), texts(&bob)), (4, 4));
}
