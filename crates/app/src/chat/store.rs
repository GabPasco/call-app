//! The chat on disk, and the one thread that touches it.
//!
//! ```text
//! chat/state.json        conversations, groups, people, undelivered messages
//! chat/blobs.json        which messages hold which attachment
//! chat/history/<id>.log  one conversation's messages, append-only
//! chat/files/<hash>.ext  attachments; `.part` while downloading, `tmp-*` while copying
//! ```
//!
//! The JSON files are replaced atomically. A log is a header and then one record per
//! message: `[len u32][check 4][payload][len u32]`, little-endian, `check` being the start
//! of the payload's SHA-256. The length on both sides lets a long history be read from
//! its end, a page at a time. A torn end (power loss mid-write) is cut off when the log is
//! opened, and damaged records are skipped. Deleting a message blanks its record in place.
//!
//! Writes go through [`Store`]'s queue in order. One that fails (disk full) stays at its
//! head and is retried, so nothing behind it is ever written without it.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};
use call_proto::chat::{Attachment, BlobHash, GroupId, MessageId, ReplyRef};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::ConversationId;
use super::group::{Departed, Group};
use crate::attach::{IMAGE_EXTENSIONS, VIDEO_EXTENSIONS};
use crate::config::{hex_decode, hex_encode};

const LOG_MAGIC: &[u8; 8] = b"CALLCHT1";
/// Where the first record of a log starts.
pub const LOG_START: u64 = LOG_MAGIC.len() as u64;
/// Bytes around a record's payload.
const FRAME_EXTRA: u64 = 12;
const MAX_PAYLOAD: u64 = 1024 * 1024;
/// First payload byte: what the record is.
const REMOVED: u8 = 0;
const MESSAGE: u8 = 1;

/// Messages of each conversation kept in memory (and read at startup).
pub const WINDOW: usize = 100;
/// Messages [`Op::ReadOlder`] returns at a time.
const PAGE: usize = 100;
/// Enough of a log for one read, whatever it holds (thumbnails make records large).
const READ_BYTES: u64 = 2 * 1024 * 1024;
/// How long a failed write waits before it is tried again.
const RETRY: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------- formats

/// A message as it sits in a log. Encoded with postcard: changing this (or the wire types
/// in it) needs a new record kind next to [`MESSAGE`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredMessage {
    pub id: MessageId,
    pub author: String,
    pub mine: bool,
    /// When it was sent, by our clock. Also its place in the conversation.
    pub at_ms: i64,
    pub body: StoredBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StoredBody {
    User { text: String, attachments: Vec<Attachment>, reply_to: Option<ReplyRef> },
    System(String),
}

/// A message and where its record is.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub pos: u64,
    /// Length of the whole record.
    pub len: u64,
    pub msg: StoredMessage,
}

/// `state.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    /// Our endpoint id last time, so the chat works before the network is up.
    pub me: String,
    pub conversations: Vec<SavedConversation>,
    pub groups: Vec<Group>,
    /// Groups we left and deleted, oldest first.
    pub departed: Vec<Departed>,
    pub people: Vec<SavedPerson>,
    pub outbox: Vec<SavedOutgoing>,
    /// Bytes downloaded without being asked to on `auto_day` (days since 1970).
    pub auto_day: i64,
    pub auto_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedConversation {
    pub id: ConversationId,
    #[serde(default)]
    pub unread: usize,
    #[serde(default)]
    pub last_activity_ms: i64,
    /// Deleted here while we are still in the group: out of sight until something new.
    #[serde(default)]
    pub hidden: bool,
    /// We wrote in it, made the group, or a contact added us: we want to hear from it.
    #[serde(default)]
    pub wrote: bool,
    /// Messages from people we don't know while that isn't so, since we last looked.
    #[serde(default)]
    pub unanswered: usize,
    #[serde(default)]
    pub unanswered_bytes: u64,
    /// The line saying that there is no room for more of them.
    #[serde(default)]
    pub notice: Option<MessageId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedPerson {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub ticket: Option<String>,
    /// Ids of the last messages received from them, to recognize a resent one.
    #[serde(default, with = "id_list")]
    pub seen: Vec<MessageId>,
}

/// A message of ours that someone doesn't have yet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedOutgoing {
    pub conversation: ConversationId,
    #[serde(with = "hex_bytes")]
    pub id: MessageId,
    pub pos: u64,
    pub pending: Vec<String>,
    pub total: usize,
}

/// One entry of `blobs.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedBlob {
    #[serde(with = "hex_bytes")]
    pub hash: BlobHash,
    /// To be downloaded, if it isn't larger than this.
    #[serde(default)]
    pub wanted: Option<u64>,
    pub refs: Vec<BlobRef>,
}

/// A message that holds an attachment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlobRef {
    pub conversation: ConversationId,
    #[serde(with = "hex_bytes")]
    pub message: MessageId,
    pub author: String,
    /// As its author says. Anyone can send a message with someone else's hash, so this
    /// says nothing about what others have.
    pub size: u64,
    /// For our copy, from our own list.
    pub ext: String,
    /// Our copy came with this message, rather than from some other conversation.
    #[serde(default)]
    pub got: bool,
}

impl From<ConversationId> for String {
    fn from(id: ConversationId) -> String {
        match id {
            ConversationId::Direct(peer) => format!("d-{peer}"),
            ConversationId::Group(g) => format!("g-{}", hex_encode(&g)),
        }
    }
}

impl TryFrom<String> for ConversationId {
    type Error = &'static str;

    /// Also the name of a log file, so only plain ids pass.
    fn try_from(s: String) -> Result<Self, Self::Error> {
        if let Some(peer) = s.strip_prefix("d-") {
            let plain = !peer.is_empty() && peer.bytes().all(|b| b.is_ascii_alphanumeric());
            return plain
                .then(|| ConversationId::Direct(peer.to_string()))
                .ok_or("not a peer id");
        }
        s.strip_prefix("g-")
            .and_then(hex_decode)
            .and_then(|b| GroupId::try_from(b).ok())
            .map(ConversationId::Group)
            .ok_or("not a conversation id")
    }
}

/// Byte arrays as hex strings.
mod hex_bytes {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer, const N: usize>(b: &[u8; N], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex_encode(b))
    }

    pub fn deserialize<'de, D: Deserializer<'de>, const N: usize>(
        d: D,
    ) -> Result<[u8; N], D::Error> {
        hex_decode(&String::deserialize(d)?)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| D::Error::custom("bad hex id"))
    }
}

/// Message ids as one hex string.
mod id_list {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(ids: &[MessageId], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex_encode(ids.as_flattened()))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<MessageId>, D::Error> {
        let bytes = hex_decode(&String::deserialize(d)?).unwrap_or_default();
        Ok(bytes.as_chunks().0.to_vec())
    }
}

// ---------------------------------------------------------------- logs

fn check(payload: &[u8]) -> [u8; 4] {
    let sum = Sha256::digest(payload);
    [sum[0], sum[1], sum[2], sum[3]]
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let len = (payload.len() as u32).to_le_bytes();
    let mut out = Vec::with_capacity(payload.len() + FRAME_EXTRA as usize);
    out.extend_from_slice(&len);
    out.extend_from_slice(&check(payload));
    out.extend_from_slice(payload);
    out.extend_from_slice(&len);
    out
}

/// The bytes of a message's record.
pub fn encode(msg: &StoredMessage) -> Result<Vec<u8>> {
    let payload = postcard::to_extend(msg, vec![MESSAGE]).context("encoding a message")?;
    anyhow::ensure!(payload.len() as u64 <= MAX_PAYLOAD, "the message is too large");
    Ok(frame(&payload))
}

/// `None` for a removed message, or one written by a newer version.
fn decode(payload: &[u8]) -> Option<StoredMessage> {
    let (kind, body) = payload.split_first()?;
    (*kind == MESSAGE).then(|| postcard::from_bytes(body).ok())?
}

/// The payload at the start of `bytes`, if a whole, intact record is there.
fn parse(bytes: &[u8]) -> Option<&[u8]> {
    let (head, rest) = bytes.split_first_chunk::<4>()?;
    let (sum, rest) = rest.split_first_chunk::<4>()?;
    let len = u32::from_le_bytes(*head) as usize;
    if len == 0 || len as u64 > MAX_PAYLOAD {
        return None;
    }
    let (payload, rest) = rest.split_at_checked(len)?;
    (rest.get(..4)? == head && check(payload) == *sum).then_some(payload)
}

fn read_at(file: &mut File, pos: u64, len: u64) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(pos))?;
    let mut buf = vec![0; len as usize];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// The intact record that ends at `end`: its position and payload.
fn record_before(file: &mut File, end: u64) -> io::Result<Option<(u64, Vec<u8>)>> {
    if end < LOG_START + FRAME_EXTRA {
        return Ok(None);
    }
    let tail = read_at(file, end - 4, 4)?;
    let len = u64::from(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]])) + FRAME_EXTRA;
    if len > MAX_PAYLOAD + FRAME_EXTRA || end - LOG_START < len {
        return Ok(None);
    }
    let bytes = read_at(file, end - len, len)?;
    Ok(parse(&bytes).map(|p| (end - len, p.to_vec())))
}

/// Every intact record before `end`, reading the whole log. For damaged ones.
fn scan(file: &mut File, end: u64) -> io::Result<Vec<(u64, Vec<u8>)>> {
    let bytes = read_at(file, LOG_START, end.saturating_sub(LOG_START))?;
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        match parse(&bytes[at..]) {
            Some(p) => {
                out.push((LOG_START + at as u64, p.to_vec()));
                at += p.len() + FRAME_EXTRA as usize;
            }
            None => at += 1,
        }
    }
    Ok(out)
}

/// Overwrite a record with an empty one of the same length.
fn blank(file: &mut File, pos: u64, len: u64) -> Result<()> {
    let mut payload = vec![0; (len - FRAME_EXTRA) as usize];
    payload[0] = REMOVED;
    file.seek(SeekFrom::Start(pos))?;
    file.write_all(&frame(&payload)).context("deleting a message")
}

/// Up to `max` messages that come before `before`, oldest first, and where the earliest
/// record read starts (where to go on from).
fn read_back(file: &mut File, before: u64, max: usize) -> io::Result<(Vec<Record>, u64)> {
    let mut out = Vec::new();
    let mut at = before;
    while at > LOG_START && out.len() < max && before - at < READ_BYTES {
        if let Some((pos, payload)) = record_before(file, at)? {
            if let Some(msg) = decode(&payload) {
                out.push(Record { pos, len: at - pos, msg });
            }
            at = pos;
            continue;
        }
        // Damaged here: pick up the last intact ones before it.
        let mut found = scan(file, at)?;
        at = LOG_START;
        while let Some((pos, payload)) = found.pop() {
            if out.len() >= max {
                at = pos + payload.len() as u64 + FRAME_EXTRA;
                break;
            }
            if let Some(msg) = decode(&payload) {
                out.push(Record { pos, len: payload.len() as u64 + FRAME_EXTRA, msg });
            }
        }
        break;
    }
    out.reverse();
    Ok((out, at))
}

/// Open a log for reading and find its end, cutting off a torn tail.
fn open_log(path: &Path) -> io::Result<(File, u64)> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let size = file.metadata()?.len();
    let intact = size >= LOG_START && read_at(&mut file, 0, LOG_START)? == LOG_MAGIC;
    if !intact {
        if size >= LOG_START {
            // Not something we wrote: keep it out of the way.
            drop(file);
            set_aside(path, "log.corrupt")?;
            file = OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
        }
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(LOG_MAGIC)?;
        return Ok((file, LOG_START));
    }
    if size == LOG_START || record_before(&mut file, size)?.is_some() {
        return Ok((file, size));
    }
    let end = scan(&mut file, size)?
        .last()
        .map_or(LOG_START, |(pos, p)| pos + p.len() as u64 + FRAME_EXTRA);
    tracing::warn!("{}: cutting a damaged end ({} bytes)", path.display(), size - end);
    file.set_len(end)?;
    Ok((file, end))
}

// ---------------------------------------------------------------- loading

#[derive(Debug)]
pub struct LoadedConversation {
    pub id: ConversationId,
    pub records: Vec<Record>,
    /// Where the records in memory start and where the log ends.
    pub from: u64,
    pub end: u64,
}

/// Everything the service starts from.
#[derive(Debug, Default)]
pub struct Loaded {
    pub saved: Saved,
    pub conversations: Vec<LoadedConversation>,
    /// Undelivered messages with their contents.
    pub outbox: Vec<(SavedOutgoing, StoredMessage)>,
    pub blobs: HashMap<BlobHash, SavedBlob>,
    pub files: HashMap<BlobHash, PathBuf>,
    /// Something was lost.
    pub error: Option<String>,
}

/// Where things are.
#[derive(Debug, Clone)]
pub struct Layout {
    dir: PathBuf,
}

impl Layout {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn state(&self) -> PathBuf {
        self.dir.join("state.json")
    }

    fn blobs(&self) -> PathBuf {
        self.dir.join("blobs.json")
    }

    fn history(&self) -> PathBuf {
        self.dir.join("history")
    }

    pub fn log(&self, id: &ConversationId) -> PathBuf {
        self.history().join(format!("{}.log", String::from(id.clone())))
    }

    pub fn files(&self) -> PathBuf {
        self.dir.join("files")
    }

    /// Our copy of an attachment.
    pub fn file(&self, hash: &BlobHash, ext: &str) -> PathBuf {
        self.files().join(format!("{}.{ext}", hex_encode(hash)))
    }

    pub fn part(&self, hash: &BlobHash) -> PathBuf {
        self.file(hash, "part")
    }
}

/// Read a JSON file. A damaged one is set aside and reported in `damage`; one that can't
/// be read at all is an error, so that it isn't replaced.
fn load_json<T: DeserializeOwned>(path: &Path, damage: &mut Option<String>) -> Result<Option<T>> {
    let read = patiently(|| match fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        r => r.map(Some),
    });
    let Some(bytes) = read.with_context(|| format!("reading {}", path.display()))? else {
        return Ok(None);
    };
    match serde_json::from_slice(&bytes) {
        Ok(v) => Ok(Some(v)),
        Err(e) => {
            tracing::warn!("{} is corrupt ({e}); setting it aside", path.display());
            set_aside(path, "json.corrupt")?;
            *damage = Some("Some chat data was damaged and had to be rebuilt.".into());
            Ok(None)
        }
    }
}

fn load(layout: &Layout) -> Result<Loaded> {
    for dir in [layout.history(), layout.files()] {
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut error = None;
    let saved: Saved = load_json(&layout.state(), &mut error)?.unwrap_or_default();

    let mut ids: Vec<ConversationId> = saved.conversations.iter().map(|c| c.id.clone()).collect();
    // Logs the state doesn't know (it was lost).
    for entry in fs::read_dir(layout.history())?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(Ok(id)) = name.strip_suffix(".log").map(|n| n.to_string().try_into())
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }

    let mut conversations = Vec::new();
    let mut outbox = Vec::new();
    for id in ids {
        let path = layout.log(&id);
        let mut c = LoadedConversation { id, records: Vec::new(), from: LOG_START, end: LOG_START };
        if patiently(|| path.try_exists())? {
            // Damage is dealt with in there. If it can't be read at all, writing to it
            // could destroy it, so then it's an error.
            let (records, from, end, waiting) = patiently(|| {
                let (mut file, end) = open_log(&path)?;
                let (records, from) = read_back(&mut file, end, WINDOW)?;
                let mut waiting = Vec::new();
                for o in saved.outbox.iter().filter(|o| o.conversation == c.id) {
                    waiting.extend(find(&mut file, end, o)?.map(|m| (o.clone(), m)));
                }
                Ok((records, from, end, waiting))
            })
            .with_context(|| format!("reading {}", path.display()))?;
            (c.records, c.from, c.end) = (records, from, end);
            outbox.extend(waiting);
        }
        conversations.push(c);
    }
    // `outbox` was gathered per conversation; back to the order they were written in.
    let order: HashMap<MessageId, usize> =
        saved.outbox.iter().enumerate().map(|(i, o)| (o.id, i)).collect();
    outbox.sort_by_key(|(o, _)| order.get(&o.id).copied());

    let mut lost = None;
    let blobs: Option<Vec<SavedBlob>> = load_json(&layout.blobs(), &mut lost)?;
    let blobs = match blobs {
        Some(b) => b.into_iter().map(|b| (b.hash, b)).collect(),
        None => rebuild_blobs(layout, &conversations)?,
    };
    let files = load_files(layout, &blobs)?;
    Ok(Loaded { saved, conversations, outbox, blobs, files, error: error.or(lost) })
}

/// An undelivered message: at its place, or wherever it is if the log was repaired.
fn find(file: &mut File, end: u64, o: &SavedOutgoing) -> io::Result<Option<StoredMessage>> {
    if o.pos >= LOG_START && o.pos + FRAME_EXTRA <= end {
        let head = read_at(file, o.pos, 4)?;
        let len = u64::from(u32::from_le_bytes([head[0], head[1], head[2], head[3]]));
        if len <= MAX_PAYLOAD && o.pos + len + FRAME_EXTRA <= end {
            let bytes = read_at(file, o.pos, len + FRAME_EXTRA)?;
            if let Some(m) = parse(&bytes).and_then(decode).filter(|m| m.id == o.id) {
                return Ok(Some(m));
            }
        }
    }
    let all = scan(file, end)?;
    Ok(all.iter().filter_map(|(_, p)| decode(p)).find(|m| m.id == o.id && m.mine))
}

/// The attachment index from the logs themselves (none yet, or it was damaged).
fn rebuild_blobs(
    layout: &Layout,
    convs: &[LoadedConversation],
) -> Result<HashMap<BlobHash, SavedBlob>> {
    let mut out = HashMap::new();
    for c in convs.iter().filter(|c| c.end > LOG_START) {
        let (mut file, end) = patiently(|| open_log(&layout.log(&c.id)))?;
        for (_, payload) in scan(&mut file, end)? {
            let Some(msg) = decode(&payload) else { continue };
            let StoredBody::User { attachments, .. } = &msg.body else { continue };
            for a in attachments {
                add_blob_ref(&mut out, &c.id, &msg, a);
            }
        }
    }
    Ok(out)
}

/// Note that `msg` holds `a`. Returns the attachment's entry.
pub fn add_blob_ref<'a>(
    blobs: &'a mut HashMap<BlobHash, SavedBlob>,
    conversation: &ConversationId,
    msg: &StoredMessage,
    a: &Attachment,
) -> &'a mut SavedBlob {
    let blob = blobs.entry(a.hash).or_insert_with(|| SavedBlob {
        hash: a.hash,
        wanted: None,
        refs: Vec::new(),
    });
    // Someone else can send a message with the same id.
    let known = |r: &BlobRef| {
        r.message == msg.id && r.author == msg.author && r.conversation == *conversation
    };
    if !blob.refs.iter().any(known) {
        blob.refs.push(BlobRef {
            conversation: conversation.clone(),
            message: msg.id,
            author: msg.author.clone(),
            size: a.size,
            ext: super::logic::file_extension(&a.name, a.kind).to_string(),
            got: false,
        });
    }
    blob
}

/// The attachments we have, whole. Anything nobody refers to is deleted.
fn load_files(
    layout: &Layout,
    blobs: &HashMap<BlobHash, SavedBlob>,
) -> Result<HashMap<BlobHash, PathBuf>> {
    let mut files = HashMap::new();
    for entry in fs::read_dir(layout.files())?.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let blob = name
            .split_once('.')
            .and_then(|(stem, ext)| Some((BlobHash::try_from(hex_decode(stem)?).ok()?, ext)))
            .and_then(|(hash, ext)| Some((blobs.get(&hash)?, ext.to_string())));
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        match blob {
            Some((_, ext)) if ext == "part" => continue,
            Some((b, ext))
                if b.refs.iter().any(|r| r.size == size) && is_media_extension(&ext) =>
            {
                files.insert(b.hash, path);
                continue;
            }
            _ => {}
        }
        tracing::debug!("removing {}", path.display());
        let _ = fs::remove_file(&path);
    }
    Ok(files)
}

fn is_media_extension(ext: &str) -> bool {
    IMAGE_EXTENSIONS.contains(&ext) || VIDEO_EXTENSIONS.contains(&ext)
}

// ---------------------------------------------------------------- the thread

/// Work for the store thread, done in order.
#[derive(Debug)]
pub enum Op {
    Append {
        conversation: ConversationId,
        pos: u64,
        bytes: Vec<u8>,
        /// Who to tell that we have it, and its id.
        ack: Option<(String, MessageId)>,
    },
    /// Blank a record.
    Erase { conversation: ConversationId, pos: u64, len: u64 },
    /// Blank a message's record, wherever it is, if it is there.
    EraseMessage { conversation: ConversationId, id: MessageId },
    DeleteLog(ConversationId),
    SaveState(Box<Saved>),
    SaveBlobs(Vec<SavedBlob>),
    DeleteFile(PathBuf),
    /// Move finished files into place, then report [`Done::Adopted`].
    Adopt { files: Vec<(PathBuf, PathBuf)>, job: u64 },
    ReadOlder { conversation: ConversationId, before: u64 },
    /// Look a message up, for [`Done::Found`].
    Find { conversation: ConversationId, id: MessageId, job: u64 },
    /// Report [`Done::GroupStored`] once everything before this is saved.
    GroupStored { peer: String, id: GroupId, revision: u64 },
}

/// What the store thread reports.
#[derive(Debug)]
pub enum Done {
    Loaded(Box<Loaded>),
    /// These received messages are safely on disk.
    Stored(Vec<(String, MessageId)>),
    Older { conversation: ConversationId, before: u64, records: Vec<Record>, from: u64 },
    Adopted { job: u64, result: Result<(), String> },
    Found { job: u64, msg: Option<Box<StoredMessage>> },
    /// The group revision `peer` sent is safely on disk.
    GroupStored { peer: String, id: GroupId, revision: u64 },
    /// Writing fails; it will be tried again.
    Failing(String),
}

/// Handle to the store thread. It finishes its queue when this is closed.
pub struct Store {
    tx: Sender<Op>,
    thread: JoinHandle<()>,
}

impl Store {
    /// Start the thread. It loads everything first and reports [`Done::Loaded`].
    pub fn open(layout: Layout, report: impl Fn(Done) + Send + 'static) -> io::Result<Self> {
        let (tx, rx) = channel();
        let thread = std::thread::Builder::new().name("chat-store".into()).spawn(move || {
            match load(&layout) {
                Ok(loaded) => {
                    report(Done::Loaded(Box::new(loaded)));
                    Worker { layout, report, failing: false, sync: File::sync_data }.run(rx);
                }
                Err(e) => {
                    // Writing now could destroy what couldn't be read.
                    tracing::error!("chat storage: {e:#}");
                    let error = format!("Couldn't open the chat storage, so nothing is saved: {e:#}");
                    let loaded = Loaded { error: Some(error.clone()), ..Default::default() };
                    report(Done::Loaded(Box::new(loaded)));
                    for op in rx {
                        match op {
                            Op::Adopt { job, .. } => {
                                report(Done::Adopted { job, result: Err(error.clone()) });
                            }
                            Op::Find { job, .. } => report(Done::Found { job, msg: None }),
                            _ => {}
                        }
                    }
                }
            }
        })?;
        Ok(Self { tx, thread })
    }

    pub fn push(&self, op: Op) {
        let _ = self.tx.send(op);
    }

    /// Finish what is queued. Blocking.
    pub fn close(self) {
        drop(self.tx);
        let _ = self.thread.join();
    }
}

struct Worker<F> {
    layout: Layout,
    report: F,
    failing: bool,
    /// [`File::sync_data`], other than in tests.
    sync: fn(&File) -> io::Result<()>,
}

impl<F: Fn(Done)> Worker<F> {
    fn run(mut self, rx: Receiver<Op>) {
        let mut queue = VecDeque::new();
        loop {
            let op = if queue.is_empty() {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                rx.recv_timeout(RETRY)
            };
            let closed = matches!(op, Err(RecvTimeoutError::Disconnected));
            queue.extend(op.ok());
            queue.extend(rx.try_iter());
            self.work(&mut queue);
            if closed {
                return;
            }
        }
    }

    /// Do everything in the queue, up to the first write that fails.
    fn work(&mut self, queue: &mut VecDeque<Op>) {
        coalesce(queue);
        // What was written to each log and isn't known to be safe yet, oldest first.
        let mut written: HashMap<ConversationId, Vec<Op>> = HashMap::new();
        let mut acks = Vec::new();
        let mut logs: HashMap<ConversationId, File> = HashMap::new();
        let mut result = Ok(());
        while let Some(op) = queue.front() {
            result = self.run_op(op, &mut logs);
            if result.is_err() {
                break;
            }
            match queue.pop_front() {
                Some(op @ (Op::Append { .. } | Op::Erase { .. } | Op::EraseMessage { .. })) => {
                    let (Op::Append { conversation: id, .. }
                    | Op::Erase { conversation: id, .. }
                    | Op::EraseMessage { conversation: id, .. }) = &op
                    else {
                        unreachable!()
                    };
                    written.entry(id.clone()).or_default().push(op);
                }
                // Deleted for good: nobody needs to send those again.
                Some(Op::DeleteLog(id)) => {
                    acks.extend(written.remove(&id).into_iter().flatten().filter_map(ack_of));
                }
                _ => {}
            }
        }
        for (id, ops) in written {
            // No longer open only if deleting the log just failed.
            let file = logs.get(&id).ok_or_else(|| io::Error::other("the log is closed"));
            match file.and_then(|f| (self.sync)(f)) {
                Ok(()) => acks.extend(ops.into_iter().filter_map(ack_of)),
                Err(e) => {
                    // Who knows what is on disk: write all of it again.
                    result = Err(e.into());
                    for op in ops.into_iter().rev() {
                        queue.push_front(op);
                    }
                }
            }
        }
        if !acks.is_empty() {
            (self.report)(Done::Stored(acks));
        }
        match result {
            Ok(()) => self.failing = false,
            Err(e) => {
                tracing::warn!("chat storage: {e:#}");
                if !std::mem::replace(&mut self.failing, true) {
                    (self.report)(Done::Failing(format!("{e:#}")));
                }
            }
        }
    }

    fn log<'a>(
        &self,
        logs: &'a mut HashMap<ConversationId, File>,
        id: &ConversationId,
    ) -> Result<&'a mut File> {
        use std::collections::hash_map::Entry;
        Ok(match logs.entry(id.clone()) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let mut file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(self.layout.log(id))
                    .context("opening chat history")?;
                if file.metadata()?.len() < LOG_START {
                    file.write_all(LOG_MAGIC)?;
                }
                e.insert(file)
            }
        })
    }

    fn run_op(&self, op: &Op, logs: &mut HashMap<ConversationId, File>) -> Result<()> {
        match op {
            Op::Append { conversation, pos, bytes, .. } => {
                let file = self.log(logs, conversation)?;
                file.seek(SeekFrom::Start(*pos))?;
                file.write_all(bytes).context("writing chat history")?;
                // Whatever a failed write left behind.
                file.set_len(pos + bytes.len() as u64)?;
            }
            Op::Erase { conversation, pos, len } => {
                blank(self.log(logs, conversation)?, *pos, *len)?;
            }
            Op::EraseMessage { conversation, id } => {
                let file = self.log(logs, conversation)?;
                let end = file.metadata()?.len();
                for (pos, payload) in scan(file, end)? {
                    if decode(&payload).is_some_and(|m| m.id == *id) {
                        blank(file, pos, payload.len() as u64 + FRAME_EXTRA)?;
                    }
                }
            }
            Op::DeleteLog(id) => {
                logs.remove(id);
                remove_file(&self.layout.log(id)).context("deleting chat history")?;
            }
            Op::SaveState(s) => save_json(&self.layout.state(), s)?,
            Op::SaveBlobs(b) => save_json(&self.layout.blobs(), b)?,
            Op::DeleteFile(path) => {
                // May be open in a viewer; then the next start deletes it.
                if let Err(e) = remove_file(path) {
                    tracing::debug!("{}: {e}", path.display());
                }
            }
            Op::Adopt { files, job } => {
                let result = files.iter().try_for_each(|(from, to)| {
                    if to.exists() {
                        return remove_file(from);
                    }
                    // Or a power loss could leave an empty file under its final name.
                    patiently(|| OpenOptions::new().write(true).open(from)?.sync_all())?;
                    patiently(|| fs::rename(from, to))
                });
                let result = result.map_err(|e| e.to_string());
                (self.report)(Done::Adopted { job: *job, result });
            }
            Op::GroupStored { peer, id, revision } => {
                (self.report)(Done::GroupStored {
                    peer: peer.clone(),
                    id: *id,
                    revision: *revision,
                });
            }
            Op::Find { conversation, id, job } => {
                let found = self.log(logs, conversation).and_then(|file| {
                    let end = file.metadata()?.len();
                    Ok(scan(file, end)?.iter().filter_map(|(_, p)| decode(p)).find(|m| m.id == *id))
                });
                let msg = found.unwrap_or_else(|e| {
                    tracing::warn!("looking up a message: {e:#}");
                    None
                });
                (self.report)(Done::Found { job: *job, msg: msg.map(Box::new) });
            }
            Op::ReadOlder { conversation, before } => {
                let read = self
                    .log(logs, conversation)
                    .and_then(|file| Ok(read_back(file, *before, PAGE)?));
                let (records, from) = read.unwrap_or_else(|e| {
                    tracing::warn!("reading older messages: {e:#}");
                    (Vec::new(), LOG_START)
                });
                (self.report)(Done::Older {
                    conversation: conversation.clone(),
                    before: *before,
                    records,
                    from,
                });
            }
        }
        Ok(())
    }
}

fn ack_of(op: Op) -> Option<(String, MessageId)> {
    match op {
        Op::Append { ack, .. } => ack,
        _ => None,
    }
}

/// Write the newest of several queued states once, in place of the first. Doing it late
/// could forget that a written message still has to be delivered. Doing it early is safe:
/// an undelivered message that isn't in its log is dropped on load, and received ones are
/// only noted as seen once they are on disk ([`Done::Stored`]).
fn coalesce(queue: &mut VecDeque<Op>) {
    let (mut state, mut blobs) = (None, None);
    for op in queue.iter_mut().rev() {
        match op {
            Op::SaveState(s) => {
                state.get_or_insert_with(|| std::mem::take(s));
            }
            Op::SaveBlobs(b) => {
                blobs.get_or_insert_with(|| std::mem::take(b));
            }
            _ => {}
        }
    }
    queue.retain_mut(|op| match op {
        Op::SaveState(s) => match state.take() {
            Some(new) => {
                *s = new;
                true
            }
            None => false,
        },
        Op::SaveBlobs(b) => match blobs.take() {
            Some(new) => {
                *b = new;
                true
            }
            None => false,
        },
        _ => true,
    });
}

/// Delete a file; fine if it is gone already.
fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Retry for a moment (about a second): antivirus scanners briefly lock files.
fn patiently<T>(f: impl Fn() -> io::Result<T>) -> io::Result<T> {
    let mut result = f();
    for wait_ms in [40, 40, 80, 160, 320, 480] {
        if result.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(wait_ms));
        result = f();
    }
    result
}

/// Rename a damaged file to `<name>.<ext>`, or `.<ext>-2` and so on: never over another.
fn set_aside(path: &Path, ext: &str) -> io::Result<()> {
    let free = (1..)
        .map(|n| path.with_extension(if n == 1 { ext.to_string() } else { format!("{ext}-{n}") }))
        .find(|p| !p.exists())
        .expect("some number is free");
    patiently(|| fs::rename(path, &free))
}

/// Replace a JSON file so that a crash leaves either the old or the new one.
fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let write = || -> Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(&serde_json::to_vec(value)?)?;
        file.sync_all()?;
        drop(file);
        Ok(patiently(|| fs::rename(&tmp, path))?)
    };
    write().with_context(|| format!("saving {}", path.display()))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::chat::logic::tests::{IDS, attachment};
    use call_proto::chat::AttachmentKind;

    /// A fresh directory, removed again when dropped.
    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("call-app-chat-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = patiently(|| fs::remove_dir_all(&self.0));
        }
    }

    fn message(n: u32, text: &str) -> StoredMessage {
        let mut id = [0; 16];
        id[..4].copy_from_slice(&n.to_le_bytes());
        StoredMessage {
            id,
            author: IDS[0].into(),
            mine: true,
            at_ms: i64::from(n),
            body: StoredBody::User { text: text.into(), attachments: vec![], reply_to: None },
        }
    }

    fn direct() -> ConversationId {
        ConversationId::Direct(IDS[1].into())
    }

    /// Run `ops` on a fresh store thread and close it.
    fn run(layout: &Layout, ops: Vec<Op>) -> (Loaded, Vec<Done>) {
        let (tx, rx) = channel();
        let store = Store::open(layout.clone(), move |d| tx.send(d).unwrap()).unwrap();
        let Done::Loaded(loaded) = rx.recv().unwrap() else { panic!("loads first") };
        for op in ops {
            store.push(op);
        }
        store.close();
        (*loaded, rx.iter().collect())
    }

    /// Appends for messages `range`, continuing at `*pos`.
    fn appends(pos: &mut u64, range: std::ops::Range<u32>) -> Vec<Op> {
        range
            .map(|n| {
                let bytes = encode(&message(n, &format!("message {n}"))).unwrap();
                let op = Op::Append { conversation: direct(), pos: *pos, ack: None, bytes };
                let Op::Append { bytes, .. } = &op else { unreachable!() };
                *pos += bytes.len() as u64;
                op
            })
            .collect()
    }

    fn numbers(records: &[Record]) -> Vec<i64> {
        records.iter().map(|r| r.msg.at_ms).collect()
    }

    #[test]
    fn history_survives_and_is_read_in_pages() {
        let dir = TempDir::new();
        let layout = Layout::new(dir.0.clone());
        let mut pos = LOG_START;
        run(&layout, appends(&mut pos, 0..250));
        let (loaded, _) = run(&layout, vec![]);
        let c = &loaded.conversations[0];
        assert_eq!((c.id.clone(), c.end), (direct(), pos));
        assert_eq!(numbers(&c.records), (150..250).collect::<Vec<_>>());

        let older = |before| {
            let (_, done) = run(&layout, vec![Op::ReadOlder { conversation: direct(), before }]);
            let Some(Done::Older { records, from, .. }) = done.into_iter().next() else {
                panic!("no answer")
            };
            (records, from)
        };
        let (records, from) = older(c.from);
        assert_eq!(numbers(&records), (50..150).collect::<Vec<_>>());
        let (records, from) = older(from);
        assert_eq!(numbers(&records), (0..50).collect::<Vec<_>>());
        assert_eq!(from, LOG_START);
    }

    #[test]
    fn a_torn_end_is_cut_and_writing_goes_on() {
        for cut in [1, 5, 20] {
            let dir = TempDir::new();
            let layout = Layout::new(dir.0.clone());
            let mut pos = LOG_START;
            run(&layout, appends(&mut pos, 0..10));
            let log = layout.log(&direct());
            let bytes = fs::read(&log).unwrap();
            fs::write(&log, &bytes[..bytes.len() - cut]).unwrap();

            let (loaded, _) = run(&layout, vec![]);
            let c = &loaded.conversations[0];
            assert_eq!(numbers(&c.records), (0..9).collect::<Vec<_>>());
            let mut pos = c.end;
            run(&layout, appends(&mut pos, 20..22));
            let (loaded, _) = run(&layout, vec![]);
            let got = numbers(&loaded.conversations[0].records);
            assert_eq!(got[7..], [7, 8, 20, 21]);
        }
    }

    #[test]
    fn damage_only_costs_the_damaged_messages() {
        let dir = TempDir::new();
        let layout = Layout::new(dir.0.clone());
        let mut pos = LOG_START;
        run(&layout, appends(&mut pos, 0..20));
        let log = layout.log(&direct());
        let mut bytes = fs::read(&log).unwrap();
        let record = encode(&message(0, "message 0")).unwrap().len();
        // One record's contents, and another one's length.
        bytes[LOG_START as usize + 5 * record + 20] ^= 0xFF;
        bytes[LOG_START as usize + 9 * record] = 0xFF;
        fs::write(&log, &bytes).unwrap();
        let (loaded, _) = run(&layout, vec![]);
        let want: Vec<i64> = (0..20).filter(|n| ![5, 9].contains(n)).collect();
        assert_eq!(numbers(&loaded.conversations[0].records), want);

        // Garbage all over, or a file that isn't ours: nothing to show, no crash.
        for junk in [vec![0xAB; 5000], b"x".to_vec(), vec![], LOG_MAGIC.to_vec()] {
            fs::write(&log, junk).unwrap();
            let (loaded, _) = run(&layout, vec![]);
            assert!(loaded.conversations[0].records.is_empty());
            assert_eq!(loaded.conversations[0].end, LOG_START);
        }
    }

    #[test]
    fn an_erased_message_is_gone_from_the_file() {
        let dir = TempDir::new();
        let layout = Layout::new(dir.0.clone());
        let mut pos = LOG_START;
        run(&layout, appends(&mut pos, 0..3));
        let (loaded, _) = run(&layout, vec![]);
        let r = &loaded.conversations[0].records[1];
        run(&layout, vec![Op::Erase { conversation: direct(), pos: r.pos, len: r.len }]);
        let (loaded, _) = run(&layout, vec![]);
        assert_eq!(numbers(&loaded.conversations[0].records), [0, 2]);
        let bytes = fs::read(layout.log(&direct())).unwrap();
        assert!(!bytes.windows(9).any(|w| w == b"message 1"));

        // By its id: that one, or nothing.
        let id = loaded.conversations[0].records[1].msg.id;
        run(&layout, vec![Op::EraseMessage { conversation: direct(), id: [0xEE; 16] }]);
        assert!(fs::read(layout.log(&direct())).unwrap() == bytes);
        run(&layout, vec![Op::EraseMessage { conversation: direct(), id }]);
        let (loaded, _) = run(&layout, vec![]);
        assert_eq!(numbers(&loaded.conversations[0].records), [0]);
    }

    #[test]
    fn a_lost_state_is_rebuilt_from_the_logs() {
        let dir = TempDir::new();
        let layout = Layout::new(dir.0.clone());
        let mut msg = message(1, "look");
        let image = attachment(AttachmentKind::Image, 3);
        let StoredBody::User { attachments, .. } = &mut msg.body else { unreachable!() };
        attachments.push(image.clone());
        let bytes = encode(&msg).unwrap();
        run(
            &layout,
            vec![Op::Append { conversation: direct(), pos: LOG_START, bytes, ack: None }],
        );
        fs::write(layout.file(&image.hash, "png"), b"abc").unwrap();
        fs::write(layout.state(), b"{ nonsense").unwrap();
        fs::write(layout.blobs(), b"\0\0").unwrap();
        let (loaded, _) = run(&layout, vec![]);
        assert!(loaded.error.is_some());
        assert_eq!(loaded.conversations[0].records[0].msg, msg);
        assert_eq!(loaded.blobs[&image.hash].refs[0].conversation, direct());
        assert!(loaded.files.contains_key(&image.hash));
        assert!(layout.state().with_extension("json.corrupt").exists());
    }

    #[test]
    fn only_whole_files_that_are_still_needed_are_kept() {
        let dir = TempDir::new();
        let layout = Layout::new(dir.0.clone());
        run(&layout, vec![]);
        let blob = |hash, size| SavedBlob {
            hash,
            wanted: None,
            refs: vec![BlobRef {
                conversation: direct(),
                message: [0; 16],
                author: IDS[1].into(),
                size,
                ext: "png".into(),
                got: false,
            }],
        };
        run(&layout, vec![Op::SaveBlobs(vec![blob([1; 32], 3), blob([2; 32], 3)])]);
        let put = |name: PathBuf| fs::write(name, b"abc").unwrap();
        put(layout.file(&[1; 32], "png"));
        fs::write(layout.file(&[2; 32], "png"), b"ab").unwrap(); // torn
        put(layout.part(&[2; 32])); // resumable
        put(layout.part(&[3; 32]));
        put(layout.file(&[3; 32], "png"));
        put(layout.file(&[1; 32], "exe"));
        put(layout.files().join("tmp-1.png"));
        let (loaded, _) = run(&layout, vec![]);
        assert_eq!(loaded.files.keys().collect::<Vec<_>>(), [&[1; 32]]);
        let mut left: Vec<PathBuf> =
            fs::read_dir(layout.files()).unwrap().map(|e| e.unwrap().path()).collect();
        left.sort();
        assert_eq!(left, [layout.file(&[1; 32], "png"), layout.part(&[2; 32])]);
    }

    #[test]
    fn a_failed_write_is_retried_in_order() {
        let dir = TempDir::new();
        let layout = Layout::new(dir.0.clone());
        fs::create_dir_all(layout.history()).unwrap();
        // A directory where the log should be: it can't be opened.
        fs::create_dir(layout.log(&direct())).unwrap();
        let (tx, rx) = channel();
        let mut worker = Worker {
            layout: layout.clone(),
            report: |d| tx.send(d).unwrap(),
            failing: false,
            sync: File::sync_data,
        };
        let mut pos = LOG_START;
        let mut queue: VecDeque<Op> = appends(&mut pos, 0..3).into();
        if let Some(Op::Append { ack, .. }) = queue.front_mut() {
            *ack = Some(("peer".into(), [0; 16]));
        }
        worker.work(&mut queue);
        worker.work(&mut queue);
        assert_eq!(queue.len(), 3);
        // Said once, and nothing acknowledged.
        assert!(matches!(rx.try_iter().collect::<Vec<_>>()[..], [Done::Failing(_)]));
        fs::remove_dir(layout.log(&direct())).unwrap();
        worker.work(&mut queue);
        assert!(queue.is_empty());
        assert!(matches!(rx.try_iter().collect::<Vec<_>>()[..], [Done::Stored(_)]));
        let (loaded, _) = run(&layout, vec![]);
        assert_eq!(numbers(&loaded.conversations[0].records), [0, 1, 2]);
    }

    #[test]
    fn deleting_a_chat_still_acknowledges_what_just_arrived() {
        let dir = TempDir::new();
        let layout = Layout::new(dir.0.clone());
        let (tx, rx) = channel();
        fs::create_dir_all(layout.history()).unwrap();
        let mut worker = Worker {
            layout: layout.clone(),
            report: |d| tx.send(d).unwrap(),
            failing: false,
            sync: File::sync_data,
        };
        let mut queue: VecDeque<Op> = appends(&mut { LOG_START }, 0..1).into();
        let Some(Op::Append { ack, .. }) = queue.front_mut() else { unreachable!() };
        *ack = Some(("peer".into(), [0; 16]));
        queue.push_back(Op::DeleteLog(direct()));
        worker.work(&mut queue);
        assert!(matches!(&rx.try_iter().collect::<Vec<_>>()[..], [Done::Stored(a)] if a.len() == 1));
        assert!(!layout.log(&direct()).exists());
    }

    #[test]
    fn a_copied_message_id_does_not_replace_the_original() {
        let mut blobs = HashMap::new();
        let real = message(1, "");
        let copy = StoredMessage { author: IDS[2].into(), ..real.clone() };
        add_blob_ref(&mut blobs, &direct(), &copy, &attachment(AttachmentKind::Image, 1));
        add_blob_ref(&mut blobs, &direct(), &real, &attachment(AttachmentKind::Image, 3));
        add_blob_ref(&mut blobs, &direct(), &real, &attachment(AttachmentKind::Image, 3));
        let refs = &blobs.values().next().unwrap().refs;
        let got: Vec<_> = refs.iter().map(|r| (r.author.as_str(), r.size)).collect();
        assert_eq!(got, [(IDS[2], 1), (IDS[0], 3)]);
    }

    #[test]
    fn what_may_not_be_safe_is_written_again_before_it_is_acknowledged() {
        let dir = TempDir::new();
        let layout = Layout::new(dir.0.clone());
        fs::create_dir_all(layout.history()).unwrap();
        let (tx, rx) = channel();
        let mut worker = Worker {
            layout: layout.clone(),
            report: |d| tx.send(d).unwrap(),
            failing: false,
            sync: |_| Err(io::Error::other("no")),
        };
        let mut pos = LOG_START;
        let mut queue: VecDeque<Op> = appends(&mut pos, 0..3).into();
        let Some(Op::Append { ack, pos, bytes, .. }) = queue.front_mut() else { unreachable!() };
        *ack = Some(("peer".into(), [0; 16]));
        let erase = Op::Erase { conversation: direct(), pos: *pos, len: bytes.len() as u64 };
        queue.push_back(erase);
        worker.work(&mut queue);
        assert_eq!(queue.len(), 4);
        assert!(matches!(rx.try_iter().collect::<Vec<_>>()[..], [Done::Failing(_)]));
        // Say that none of it made it to the disk.
        fs::write(layout.log(&direct()), b"").unwrap();
        worker.sync = File::sync_data;
        worker.work(&mut queue);
        assert!(queue.is_empty());
        assert!(matches!(&rx.try_iter().collect::<Vec<_>>()[..], [Done::Stored(a)] if a.len() == 1));
        let (loaded, _) = run(&layout, vec![]);
        assert_eq!(numbers(&loaded.conversations[0].records), [1, 2]);
    }

    /// Another program has the file open for itself.
    #[cfg(windows)]
    fn locked(path: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new().read(true).share_mode(0).open(path).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_history_is_not_thrown_out() {
        let dir = TempDir::new();
        let layout = Layout::new(dir.0.clone());
        run(&layout, appends(&mut { LOG_START }, 0..3));
        let lock = locked(&layout.log(&direct()));
        let waiting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(lock);
        });
        let (loaded, _) = run(&layout, vec![]);
        waiting.join().unwrap();
        assert!(loaded.error.is_none());
        assert_eq!(numbers(&loaded.conversations[0].records), [0, 1, 2]);

        // Locked for longer: an error, and nothing is written.
        let lock = locked(&layout.log(&direct()));
        let mut ops = appends(&mut { LOG_START }, 7..8);
        ops.push(Op::Find { conversation: direct(), id: [0; 16], job: 5 });
        let (loaded, done) = run(&layout, ops);
        assert!(loaded.error.is_some());
        // Whoever waits for an answer gets one.
        assert!(matches!(done[..], [Done::Found { job: 5, msg: None }]));
        drop(lock);
        let (loaded, _) = run(&layout, vec![]);
        assert_eq!(numbers(&loaded.conversations[0].records), [0, 1, 2]);
    }

    #[test]
    fn damaged_files_are_kept_apart() {
        let dir = TempDir::new();
        let path = dir.0.join("a.log");
        for n in 0..3 {
            fs::write(&path, n.to_string()).unwrap();
            set_aside(&path, "log.corrupt").unwrap();
        }
        let read = |name: &str| fs::read_to_string(dir.0.join(name)).unwrap();
        assert_eq!(read("a.log.corrupt"), "0");
        assert_eq!(read("a.log.corrupt-2"), "1");
        assert_eq!(read("a.log.corrupt-3"), "2");
    }

    #[test]
    fn queued_states_are_written_once_with_the_newest() {
        let state = |me: &str| Op::SaveState(Box::new(Saved { me: me.into(), ..Default::default() }));
        let mut pos = LOG_START;
        let mut queue: VecDeque<Op> = VecDeque::new();
        queue.push_back(state("old"));
        queue.extend(appends(&mut pos, 0..1));
        queue.push_back(state("new"));
        coalesce(&mut queue);
        assert_eq!(queue.len(), 2);
        assert!(matches!(&queue[0], Op::SaveState(s) if s.me == "new"));
        assert!(matches!(&queue[1], Op::Append { .. }));
    }

    /// The bytes on users' disks: if this fails, histories written by released versions
    /// would no longer read.
    #[test]
    fn the_record_format_is_stable() {
        let msg = StoredMessage {
            id: [9; 16],
            author: "ab".into(),
            mine: false,
            at_ms: 5,
            body: StoredBody::User {
                text: "hi".into(),
                attachments: vec![Attachment {
                    thumb: vec![1],
                    name: "c".into(),
                    duration_ms: 3,
                    ..attachment(AttachmentKind::Video, 2)
                }],
                reply_to: Some(ReplyRef {
                    id: [8; 16],
                    author: "x".into(),
                    excerpt: "y".into(),
                    attachment: Some(AttachmentKind::Image),
                }),
            },
        };
        let bytes = encode(&msg).unwrap();
        let payload = parse(&bytes).unwrap();
        let want = [
            "01",                               // kind
            "09090909090909090909090909090909", // id
            "026162",                           // author
            "00",                               // mine
            "0a",                               // at_ms (zigzag)
            "00",                               // User
            "026869",                           // text
            "01",                               // one attachment
            "01",                               // Video
            "0707070707070707070707070707070707070707070707070707070707070707",
            "02",     // size
            "0163",   // name
            "281e03", // width, height, duration
            "0101",   // thumb
            "01",     // a reply
            "08080808080808080808080808080808",
            "0178",
            "0179",
            "0100",
        ]
        .concat();
        assert_eq!(hex_encode(payload), want);
        assert_eq!(decode(payload), Some(msg));
    }

    #[test]
    fn conversation_names_are_safe_file_names() {
        for id in [direct(), ConversationId::Group([0xAB; 16])] {
            let s = String::from(id.clone());
            assert_eq!(ConversationId::try_from(s), Ok(id));
        }
        for bad in ["", "d-", "d-../x", "g-zz", "g-00", "x-1"] {
            assert!(ConversationId::try_from(bad.to_string()).is_err());
        }
    }
}
