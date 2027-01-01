//! Chat transport: a second ALPN on the same endpoint. A [`ChatLink`] carries
//! [`ChatFrame`]s and serves/fetches attachments; it has nothing to do with [`crate::Call`].
//!
//! CONTRACT: used by `call-app`'s chat service. Keep signatures; adding items is fine.
//!
//! Wire details (see docs/PROTOCOL.md): the dialer opens the frame stream and writes
//! [`CHAT_PREAMBLE`]; after that both directions carry length-prefixed frames. Each
//! attachment download is one more bidirectional stream opened by whoever wants it.

use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use call_proto::chat::{BlobHash, CHAT_ALPN, ChatFrame, MAX_ATTACHMENT_BYTES};
use iroh::endpoint::{
    ConnectOptions, Connection, ConnectionError, QuicTransportConfig, ReadError, ReadExactError, RecvStream,
    SendStream, TransportErrorCode, VarInt,
};
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, info, trace, warn};

use crate::limiter::{Limiter, MAX_PIECE};
use crate::tasks::{CLOSE_NORMAL, CLOSE_PROTOCOL_ERROR};
use crate::{DIAL_TIMEOUT, Node, parse_target, rate_cap, sanitize_addr};

/// Magic bytes the dialer writes first on the frame stream.
pub const CHAT_PREAMBLE: &[u8; 4] = b"CHAT";
/// How long a chat connection may go silent (keepalives included) before it's dead.
/// Longer than a call's: nobody is waiting on the line, and flapping means redialing.
pub const CHAT_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
/// Most encoded frames (bytes) waiting to be sent on one link; [`ChatLink::send`] fails
/// with [`ChatQueueFull`] beyond it.
pub const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;
/// Downloads running at once per link; more wait their turn.
pub const MAX_FETCHES: usize = 4;
/// Requests from one peer (pending and being served) at once; more are turned away.
pub const MAX_REQUESTS: usize = 8;

/// Received events waiting for [`ChatLink::next_event`]. When full, the peer is held back
/// by flow control, so at most this many frames are in memory.
const EVENTS_CAP: usize = 8;
/// Receive window per stream. Small, so that reading an attachment slowly (or not at
/// all) holds its sender back in under a second. Much smaller windows cost throughput:
/// this is a full link's worth of data at [`crate::MAX_SEND_KBPS`] and 700 ms round trips.
const STREAM_WINDOW: u32 = 128 * 1024;
/// Receive window of the whole connection, and the most we keep buffered for sending.
/// Paused downloads can fill their streams' windows; frames must still get through.
const CONN_WINDOW: u32 = (MAX_FETCHES as u32 + 4) * STREAM_WINDOW;
/// Frames go out ahead of attachments (priority 0), and so do requests for them.
const FRAME_PRIORITY: i32 = 10;
const REQUEST_PRIORITY: i32 = 5;

/// How long a close waits for queued frames to be delivered.
const CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);
/// After the peer ends its frame stream, how long it gets to close the connection.
const PEER_EOF_GRACE: Duration = Duration::from_secs(2);
/// How long a peer may take to send the few bytes of an attachment request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Stream reset codes that answer an attachment request.
const RESET_REFUSED: u32 = 0x20;
const RESET_BUSY: u32 = 0x21;
const RESET_FAILED: u32 = 0x22;

/// First byte of a request stream; other values are for future kinds.
const REQUEST_BLOB: u8 = 1;
/// `[REQUEST_BLOB][hash][offset: u64 BE]`
const REQUEST_LEN: usize = 1 + 32 + 8;

/// Why an attachment couldn't be fetched, where it matters to the caller. Found in the
/// error of [`ChatLink::fetch_blob`] with `downcast_ref`; any other error means the
/// transfer was interrupted and can be resumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchError {
    /// The peer doesn't have it, or won't share it with us.
    Refused,
    /// The peer is serving too many requests; try again later.
    Busy,
    /// The bytes don't match the hash (the partial file was deleted), or the peer's
    /// file has another size.
    Corrupt,
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            FetchError::Refused => "the file is not available from this person",
            FetchError::Busy => "too many downloads from this person at once",
            FetchError::Corrupt => "the received file is damaged",
        })
    }
}

impl std::error::Error for FetchError {}

/// Error of [`Node::dial_chat`] (`downcast_ref`) when the peer runs a version without chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatUnsupported;

impl std::fmt::Display for ChatUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this person's app version has no chat")
    }
}

impl std::error::Error for ChatUnsupported {}

/// Error of [`ChatLink::send`] (`downcast_ref`) when [`MAX_QUEUED_BYTES`] are waiting. The
/// link still works: wait with [`ChatLink::flushed`] and send the frame again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatQueueFull;

impl std::fmt::Display for ChatQueueFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("too many messages are waiting to be sent")
    }
}

impl std::error::Error for ChatQueueFull {}

/// What arrives on a [`ChatLink`].
pub enum ChatEvent {
    Frame(ChatFrame),
    /// The peer wants an attachment. Dropping the request refuses it.
    BlobRequest(BlobRequest),
}

/// Limits and timing of attachment transfers, shared by all of a node's links.
pub(crate) struct Transfers {
    up: Limiter,
    down: Limiter,
    /// A download fails when its sender shows no sign of life for this long.
    stall_timeout: Duration,
    /// How often a sender that is being held back shows one.
    heartbeat: Duration,
}

impl Default for Transfers {
    fn default() -> Self {
        Self {
            up: Limiter::default(),
            down: Limiter::default(),
            stall_timeout: Duration::from_secs(30),
            heartbeat: Duration::from_secs(8),
        }
    }
}

/// QUIC settings for chat connections: small windows, no video streams or datagrams, and
/// the same send cap as a call (`None`: uncapped, for local tests).
pub(crate) fn transport_config(max_kbps: Option<u32>) -> QuicTransportConfig {
    let idle = iroh::endpoint::IdleTimeout::try_from(CHAT_IDLE_TIMEOUT).expect("15 s fits in a VarInt");
    let config = QuicTransportConfig::builder()
        .max_idle_timeout(Some(idle))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .max_concurrent_bidi_streams(max_bidi_streams())
        .datagram_receive_buffer_size(None)
        .stream_receive_window(VarInt::from_u32(STREAM_WINDOW))
        .receive_window(VarInt::from_u32(CONN_WINDOW))
        .send_window(CONN_WINDOW.into());
    match max_kbps {
        Some(kbps) => config.congestion_controller_factory(Arc::new(rate_cap::CappedBbr3Config::new(kbps))),
        None => config,
    }
    .build()
}

/// The frame stream plus one per request.
fn max_bidi_streams() -> VarInt {
    VarInt::from_u32(MAX_REQUESTS as u32 + 1)
}

/// Apply the stream limits to an accepted connection that may have a call's settings.
pub(crate) fn limit_streams(conn: &Connection) {
    conn.set_max_concurrent_uni_streams(VarInt::from_u32(0));
    conn.set_max_concurrent_bi_streams(max_bidi_streams());
}

/// One established chat connection. Cheap to clone; closes when the last clone drops.
#[derive(Clone)]
pub struct ChatLink {
    inner: Arc<LinkInner>,
}

struct LinkInner {
    conn: Connection,
    handle: Handle,
    /// `None` once closing. The writer sends what is queued, then ends.
    writer: Mutex<Option<Writer>>,
    queued: Arc<Queued>,
    events: tokio::sync::Mutex<mpsc::Receiver<ChatEvent>>,
    fetches: Semaphore,
    transfers: Arc<Transfers>,
}

struct Writer {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    task: JoinHandle<()>,
}

/// Bytes handed to [`ChatLink::send`] and not yet accepted by QUIC.
#[derive(Default)]
struct Queued {
    bytes: AtomicUsize,
    empty: tokio::sync::Notify,
}

impl LinkInner {
    fn close(&self, reason: &str) {
        let Some(writer) = self.writer.lock().expect("poisoned").take() else { return };
        if self.conn.close_reason().is_some() {
            return;
        }
        debug!(%reason, "closing chat link");
        let Writer { tx, task } = writer;
        drop(tx);
        let conn = self.conn.clone();
        let reason = reason.to_string();
        self.handle.spawn(async move {
            let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, task).await;
            conn.close(VarInt::from_u32(CLOSE_NORMAL), reason.as_bytes());
        });
    }
}

impl Drop for LinkInner {
    fn drop(&mut self) {
        self.close("chat link dropped");
    }
}

impl ChatLink {
    /// Spawn the background tasks on the current runtime. Must be called inside tokio.
    pub(crate) fn start(conn: Connection, send: SendStream, recv: RecvStream, transfers: Arc<Transfers>) -> ChatLink {
        let _ = send.set_priority(FRAME_PRIORITY);
        let (tx, rx) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::channel(EVENTS_CAP);
        let queued = Arc::new(Queued::default());
        let task = tokio::spawn(frame_writer(conn.clone(), send, rx, queued.clone()));
        tokio::spawn(frame_reader(conn.clone(), recv, events_tx.clone()));
        tokio::spawn(request_acceptor(conn.clone(), events_tx, transfers.clone()));
        ChatLink {
            inner: Arc::new(LinkInner {
                conn,
                handle: Handle::current(),
                writer: Mutex::new(Some(Writer { tx, task })),
                queued,
                events: events.into(),
                fetches: Semaphore::new(MAX_FETCHES),
                transfers,
            }),
        }
    }

    /// The peer's (cryptographically verified) endpoint id.
    pub fn remote_id(&self) -> String {
        self.inner.conn.remote_id().to_string()
    }

    /// Queue a frame. Never blocks. Errors if closed or the frame is too large.
    ///
    /// Also errors if the frame is invalid ([`ChatFrame::checked`]) or, with
    /// [`ChatQueueFull`], if the peer has fallen too far behind. Frames arrive in the
    /// order they were sent; `Ok` only means queued, not delivered.
    pub fn send(&self, frame: &ChatFrame) -> Result<()> {
        let bytes = frame.encode()?;
        let writer = self.inner.writer.lock().expect("poisoned");
        let writer = writer.as_ref().filter(|_| !self.conn_closed()).context("chat link is closed")?;
        let queued = &self.inner.queued.bytes;
        ensure!(queued.load(Ordering::Relaxed) + bytes.len() <= MAX_QUEUED_BYTES, ChatQueueFull);
        queued.fetch_add(bytes.len(), Ordering::Relaxed);
        writer.tx.send(bytes).map_err(|_| anyhow!("chat link is closed"))
    }

    /// Wait until every queued frame is on its way, or the link closed.
    pub async fn flushed(&self) {
        let queued = &self.inner.queued;
        loop {
            let mut empty = pin!(queued.empty.notified());
            empty.as_mut().enable();
            if queued.bytes.load(Ordering::Acquire) == 0 {
                return;
            }
            tokio::select! {
                _ = empty => {}
                _ = self.inner.conn.closed() => return,
            }
        }
    }

    /// Next event; `None` once the connection is closed and drained. Undecodable
    /// frames are skipped, not fatal. Call from one task only.
    ///
    /// Cancel-safe. While nobody calls it, the peer is held back after a few frames.
    pub async fn next_event(&self) -> Option<ChatEvent> {
        self.inner.events.lock().await.recv().await
    }

    /// Download a blob into `part`, resuming from the bytes already there. Writes at
    /// most `size` bytes, adds the total on disk to `progress` as it goes (absolute
    /// value), and returns once `part` holds exactly `size` bytes with SHA-256 `hash`.
    /// On a hash mismatch `part` is deleted. Dropping the future cancels; the partial
    /// file stays for resuming.
    ///
    /// At most [`MAX_FETCHES`] run at once per link; more wait here. See [`FetchError`]
    /// for the failures worth telling apart.
    pub async fn fetch_blob(&self, hash: BlobHash, size: u64, part: &Path, progress: &AtomicU64) -> Result<()> {
        ensure!(size <= MAX_ATTACHMENT_BYTES, "attachment too large: {size} bytes");
        let _permit = tokio::select! {
            biased;
            permit = self.inner.fetches.acquire() => permit?,
            _ = self.inner.conn.closed() => bail!("chat link is closed"),
        };
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(part)
            .await
            .with_context(|| format!("opening {}", part.display()))?;
        let mut have = file.metadata().await.context("reading the partial file")?.len();
        if have > size {
            // Not a part of this file.
            file.set_len(0).await.context("clearing the partial file")?;
            have = 0;
        }
        progress.store(have, Ordering::Relaxed);
        if have < size {
            file.seek(SeekFrom::Start(have)).await.context("resuming the partial file")?;
            let res = self.download(hash, have, size, &mut file, progress).await;
            let flushed = file.flush().await;
            res?;
            flushed.context("writing the attachment")?;
        }
        drop(file);

        let path = part.to_path_buf();
        let actual = tokio::task::spawn_blocking(move || hash_file(&path)).await?.context("checking the attachment")?;
        if actual != hash {
            warn!("attachment hash mismatch, deleting it");
            tokio::fs::remove_file(part).await.context("deleting a damaged attachment")?;
            progress.store(0, Ordering::Relaxed);
            bail!(FetchError::Corrupt);
        }
        Ok(())
    }

    /// Request the bytes from `have` on and append them to `file` until it holds `size`.
    async fn download(
        &self,
        hash: BlobHash,
        mut have: u64,
        size: u64,
        file: &mut File,
        progress: &AtomicU64,
    ) -> Result<()> {
        let transfers = &self.inner.transfers;
        let limiter = &transfers.down;
        let alive = |what| stalled(transfers.stall_timeout, what);
        self.unless_closed(limiter.resumed()).await;
        let (mut send, mut recv) =
            alive("opening a stream").run(self.inner.conn.open_bi()).await?.context("opening a stream")?;
        let _ = send.set_priority(REQUEST_PRIORITY);
        let mut request = [0u8; REQUEST_LEN];
        request[0] = REQUEST_BLOB;
        request[1..33].copy_from_slice(&hash);
        request[33..].copy_from_slice(&have.to_be_bytes());
        alive("asking for the attachment").run(send.write_all(&request)).await?.context("asking for the attachment")?;
        let _ = send.finish();

        let mut total = [0u8; 8];
        alive("waiting for the attachment").run(recv.read_exact(&mut total)).await?.map_err(exact_error)?;
        ensure!(u64::from_be_bytes(total) == size, FetchError::Corrupt);

        let mut buf = vec![0u8; MAX_PIECE];
        // What is left of the chunk being read.
        let mut chunk = 0usize;
        while have < size {
            // Not reading is what holds the sender back. Our own pauses are spent here,
            // outside the stall timeout; a sender that is paused sends empty chunks.
            self.unless_closed(limiter.resumed()).await;
            if chunk == 0 {
                let mut len = [0u8; 2];
                alive("receiving the attachment").run(recv.read_exact(&mut len)).await?.map_err(exact_error)?;
                chunk = u16::from_be_bytes(len).into();
                ensure!(chunk as u64 <= size - have, FetchError::Corrupt);
                // So that a flood of empty chunks doesn't get around the limit.
                self.unless_closed(limiter.acquire(len.len())).await;
                continue;
            }
            let want = chunk.min(limiter.piece_len());
            let n = alive("receiving the attachment")
                .run(recv.read(&mut buf[..want]))
                .await?
                .map_err(read_error)?
                .context("the attachment ended early")?;
            file.write_all(&buf[..n]).await.context("writing the attachment")?;
            chunk -= n;
            have += n as u64;
            progress.store(have, Ordering::Relaxed);
            self.unless_closed(limiter.acquire(n)).await;
        }
        Ok(())
    }

    /// Wait for the transfer limit, but not once the link is gone: there is nothing left
    /// to hold back then. What had arrived can still be read, and the next read after
    /// that (or opening a stream) reports the loss.
    async fn unless_closed(&self, wait: impl Future<Output = ()>) {
        tokio::select! {
            biased;
            _ = wait => {}
            _ = self.inner.conn.closed() => {}
        }
    }

    /// Also true right after [`ChatLink::close`], while the last frames are on their way.
    pub fn is_closed(&self) -> bool {
        self.conn_closed() || self.inner.writer.lock().expect("poisoned").is_none()
    }

    fn conn_closed(&self) -> bool {
        self.inner.conn.close_reason().is_some()
    }

    /// Close the link. Returns at once; frames queued before are still sent, for at most
    /// a second. Idempotent.
    pub fn close(&self, reason: &str) {
        self.inner.close(reason);
    }
}

/// Puts a time limit on one step of a download, naming the step in the error.
struct Stall {
    timeout: Duration,
    what: &'static str,
}

fn stalled(timeout: Duration, what: &'static str) -> Stall {
    Stall { timeout, what }
}

impl Stall {
    async fn run<T>(self, step: impl Future<Output = T>) -> Result<T> {
        let Self { timeout, what } = self;
        tokio::time::timeout(timeout, step).await.map_err(|_| anyhow!("{what}: no answer for {timeout:?}"))
    }
}

fn read_error(e: ReadError) -> anyhow::Error {
    match e {
        ReadError::Reset(code) if code == VarInt::from_u32(RESET_REFUSED) => FetchError::Refused.into(),
        ReadError::Reset(code) if code == VarInt::from_u32(RESET_BUSY) => FetchError::Busy.into(),
        ReadError::Reset(_) => anyhow!("the other side stopped sending the attachment"),
        e => anyhow::Error::from(e).context("receiving the attachment"),
    }
}

fn exact_error(e: ReadExactError) -> anyhow::Error {
    match e {
        ReadExactError::ReadError(e) => read_error(e),
        ReadExactError::FinishedEarly(_) => anyhow!("the attachment ended early"),
    }
}

fn hash_file(path: &Path) -> std::io::Result<BlobHash> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match file.read(&mut buf)? {
            0 => return Ok(hasher.finalize().into()),
            n => hasher.update(&buf[..n]),
        }
    }
}

/// An incoming request for an attachment.
pub struct BlobRequest {
    pub hash: BlobHash,
    pub offset: u64,
    reply: Reply,
    transfers: Arc<Transfers>,
    _permit: OwnedSemaphorePermit,
}

/// The answering stream. Resets it with `code` when dropped unfinished, so the peer
/// never takes an aborted reply for a complete one.
struct Reply {
    send: SendStream,
    code: u32,
}

impl Drop for Reply {
    fn drop(&mut self) {
        // Does nothing once the stream is finished and acknowledged.
        let _ = self.send.reset(VarInt::from_u32(self.code));
    }
}

impl BlobRequest {
    /// Stream the file from `offset` to its end, under the node's chat rate limit.
    ///
    /// Returns once the peer has it all. Waits as long as the link lives: a peer that
    /// doesn't read may just have paused its own transfers.
    pub async fn serve(self, file: &Path) -> Result<()> {
        let BlobRequest { offset, mut reply, transfers, _permit, .. } = self;
        let limiter = &transfers.up;
        // Until the reply starts, any failure means "not available" to the peer.
        let mut file = File::open(file).await.with_context(|| format!("opening {}", file.display()))?;
        let meta = file.metadata().await.context("reading the attachment")?;
        let total = meta.len();
        ensure!(meta.is_file() && offset <= total, "can't serve from byte {offset} of {total}");
        file.seek(SeekFrom::Start(offset)).await.context("reading the attachment")?;
        reply.code = RESET_FAILED;
        reply.send.write_all(&total.to_be_bytes()).await.context("sending the attachment")?;

        let mut stopped = pin!(reply.send.stopped());
        let mut buf = vec![0u8; 2 + MAX_PIECE];
        let mut left = total - offset;
        while left > 0 {
            let n = left.min(limiter.piece_len() as u64) as usize;
            {
                let mut turn = pin!(limiter.acquire(n));
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut turn => break,
                        _ = &mut stopped => bail!("the peer cancelled the download"),
                        // An empty chunk: held back, but still here. This may wait for a
                        // peer that doesn't read, which costs other transfers nothing.
                        _ = tokio::time::sleep(transfers.heartbeat) => {
                            reply.send.write_all(&[0, 0]).await.context("sending the attachment")?;
                        }
                    }
                }
            }
            buf[..2].copy_from_slice(&(n as u16).to_be_bytes());
            file.read_exact(&mut buf[2..2 + n]).await.context("reading the attachment")?;
            reply.send.write_all(&buf[..2 + n]).await.context("sending the attachment")?;
            left -= n as u64;
        }
        let _ = reply.send.finish();
        // The peer may also stop the stream once it has every byte.
        stopped.await.context("sending the attachment")?;
        Ok(())
    }

    /// Tell the peer we don't have it (or they may not have it).
    pub fn refuse(self) {}
}

/// Drains the queue onto the frame stream; ends once the queue is closed and the peer's
/// QUIC stack has everything.
async fn frame_writer(
    conn: Connection,
    mut send: SendStream,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    queued: Arc<Queued>,
) {
    while let Some(frame) = rx.recv().await {
        if let Err(e) = send.write_all(&frame).await {
            debug!("chat frame write failed: {e}");
            // Without its frame stream the link is useless (no-op if that's why it failed).
            conn.close(VarInt::from_u32(CLOSE_PROTOCOL_ERROR), b"frame stream broken");
            return;
        }
        if queued.bytes.fetch_sub(frame.len(), Ordering::AcqRel) == frame.len() {
            queued.empty.notify_waiters();
        }
    }
    let _ = send.finish();
    let _ = send.stopped().await;
}

/// Delivers incoming frames until the stream ends, then makes sure the connection does too.
async fn frame_reader(conn: Connection, mut recv: RecvStream, events: mpsc::Sender<ChatEvent>) {
    match read_frames(&mut recv, &events).await {
        Ok(()) => {
            // A graceful close: let the peer close the connection itself.
            if tokio::time::timeout(PEER_EOF_GRACE, conn.closed()).await.is_err() {
                conn.close(VarInt::from_u32(CLOSE_NORMAL), b"peer ended the chat");
            }
        }
        Err(e) if conn.close_reason().is_none() => {
            warn!("chat stream error: {e:#}");
            conn.close(VarInt::from_u32(CLOSE_PROTOCOL_ERROR), b"protocol error");
        }
        Err(_) => {}
    }
    debug!(remote = %conn.remote_id().fmt_short(), "chat link ended: {:?}", conn.close_reason());
}

/// Returns `Ok(())` on a clean end of stream at a frame boundary, or when nobody listens.
async fn read_frames(recv: &mut RecvStream, events: &mpsc::Sender<ChatEvent>) -> Result<()> {
    loop {
        let mut prefix = [0u8; 4];
        match recv.read_exact(&mut prefix).await {
            Ok(()) => {}
            Err(ReadExactError::FinishedEarly(0)) => return Ok(()),
            Err(e) => return Err(e).context("reading frame length"),
        }
        let mut body = vec![0u8; ChatFrame::decode_len(prefix)?];
        recv.read_exact(&mut body).await.context("reading frame body")?;
        match ChatFrame::decode(&body) {
            Ok(frame) => {
                if events.send(ChatEvent::Frame(frame)).await.is_err() {
                    return Ok(());
                }
            }
            Err(e) => debug!("skipping chat frame: {e:#}"),
        }
    }
}

/// Accepts one stream per attachment request and passes the requests on.
async fn request_acceptor(conn: Connection, events: mpsc::Sender<ChatEvent>, transfers: Arc<Transfers>) {
    let permits = Arc::new(Semaphore::new(MAX_REQUESTS));
    while let Ok((send, mut recv)) = conn.accept_bi().await {
        let mut reply = Reply { send, code: RESET_REFUSED };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            reply.code = RESET_BUSY;
            continue;
        };
        let (events, transfers) = (events.clone(), transfers.clone());
        tokio::spawn(async move {
            let mut request = [0u8; REQUEST_LEN];
            match tokio::time::timeout(REQUEST_TIMEOUT, recv.read_exact(&mut request)).await {
                Ok(Ok(())) if request[0] == REQUEST_BLOB => {}
                other => {
                    debug!("bad attachment request: {other:?}");
                    return;
                }
            }
            let request = BlobRequest {
                hash: request[1..33].try_into().expect("32 bytes"),
                offset: u64::from_be_bytes(request[33..].try_into().expect("8 bytes")),
                reply,
                transfers,
                _permit: permit,
            };
            trace!(offset = request.offset, "attachment requested");
            let _ = events.send(ChatEvent::BlobRequest(request)).await;
        });
    }
}

impl Node {
    /// Next incoming chat connection; `None` once the node is shut down.
    /// Independent of [`Node::accept`], which only ever returns calls. Both must be polled.
    pub async fn accept_chat(&self) -> Result<Option<ChatLink>> {
        Ok(self.router.next_chat(self).await)
    }

    /// Open a chat connection to a ticket or bare id (like [`Node::dial`]). Fails with
    /// [`ChatUnsupported`] if the peer's app has no chat.
    pub async fn dial_chat(&self, target: &str) -> Result<ChatLink> {
        let addr = sanitize_addr(parse_target(target)?, !self.relays);
        if addr.id == self.endpoint.id() {
            bail!("cannot chat with yourself");
        }
        debug!(remote = %addr.id.fmt_short(), "dialing chat");
        let fut = async {
            let options = ConnectOptions::new().with_transport_config(self.chat_transport.clone());
            let conn = self
                .endpoint
                .connect_with_opts(addr, CHAT_ALPN, options)
                .await
                .context("connecting to peer")?
                .await
                .map_err(|e| match e {
                    e if is_unknown_alpn(&e) => ChatUnsupported.into(),
                    e => anyhow::Error::from(e).context("connecting to peer"),
                })?;
            let (mut send, recv) = conn.open_bi().await.context("opening chat stream")?;
            send.write_all(CHAT_PREAMBLE).await.context("writing chat preamble")?;
            anyhow::Ok((conn, send, recv))
        };
        let (conn, send, recv) = tokio::time::timeout(DIAL_TIMEOUT, fut)
            .await
            .map_err(|_| anyhow!("timed out after {DIAL_TIMEOUT:?} connecting to peer"))??;
        info!(remote = %conn.remote_id().fmt_short(), "chat connected (outgoing)");
        Ok(ChatLink::start(conn, send, recv, self.chat_transfers.clone()))
    }

    /// Limit attachment traffic over all chat links together, per direction, so it
    /// leaves room for a call. `None`: only the per-connection cap. `Some(0)`: pause.
    /// Takes effect on running transfers. Frames (text) are never limited.
    ///
    /// Counts attachment bytes; packet overhead adds roughly 5%.
    pub fn set_chat_transfer_limit(&self, kbps: Option<u32>) {
        self.chat_transfers.up.set(kbps);
        self.chat_transfers.down.set(kbps);
    }
}

/// Whether the peer turned the connection down because it doesn't know our ALPN.
fn is_unknown_alpn(e: &iroh::endpoint::ConnectingError) -> bool {
    /// TLS alert `no_application_protocol` (RFC 7301).
    const NO_APPLICATION_PROTOCOL: u8 = 120;
    let iroh::endpoint::ConnectingError::ConnectionError {
        source: ConnectionError::ConnectionClosed(close), ..
    } = e
    else {
        return false;
    };
    close.error_code == TransportErrorCode::crypto(NO_APPLICATION_PROTOCOL)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two linked nodes whose stall timeout is short enough to test:
    /// (serving link, fetching link, serving node, fetching node).
    async fn pair() -> (ChatLink, ChatLink, Node, Node) {
        let bind = async || {
            let mut node = Node::bind_local(None).await.unwrap();
            node.chat_transfers = Arc::new(Transfers {
                stall_timeout: Duration::from_millis(1_000),
                heartbeat: Duration::from_millis(200),
                ..Default::default()
            });
            node
        };
        let (host, guest) = (bind().await, bind().await);
        let ticket = host.ticket().await.unwrap();
        let (accepted, dialed) = tokio::join!(host.accept_chat(), guest.dial_chat(&ticket));
        (accepted.unwrap().unwrap(), dialed.unwrap(), host, guest)
    }

    async fn request(link: &ChatLink) -> BlobRequest {
        match tokio::time::timeout(Duration::from_secs(5), link.next_event()).await {
            Ok(Some(ChatEvent::BlobRequest(request))) => request,
            _ => panic!("no request"),
        }
    }

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("call-net-{name}-{}", std::process::id()))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pause_on_either_side_is_not_a_stall_but_silence_is() {
        let (host, guest, host_node, guest_node) = pair().await;
        let (source, part) = (temp("stall-source"), temp("stall-part"));
        let _ = std::fs::remove_file(&part);
        let data = vec![5u8; 1_000_000];
        std::fs::write(&source, &data).unwrap();
        let hash: BlobHash = Sha256::digest(&data).into();

        for node in [&host_node, &guest_node] {
            let progress = Arc::new(AtomicU64::new(0));
            let before = host.inner.conn.stats().udp_tx.bytes;
            node.set_chat_transfer_limit(Some(800));
            let fetch = tokio::spawn({
                let (guest, part, progress) = (guest.clone(), part.clone(), progress.clone());
                async move { guest.fetch_blob(hash, 1_000_000, &part, &progress).await }
            });
            let serve = tokio::spawn({
                let (request, source) = (request(&host).await, source.clone());
                async move { request.serve(&source).await }
            });
            tokio::time::sleep(Duration::from_millis(300)).await;
            node.set_chat_transfer_limit(Some(0));
            tokio::time::sleep(Duration::from_millis(200)).await;
            let sent = host.inner.conn.stats().udp_tx.bytes;
            tokio::time::sleep(Duration::from_millis(2_500)).await;
            assert!(!fetch.is_finished() && !serve.is_finished(), "paused is not stalled");
            // Flow control holds the sender back when it's the receiver that paused.
            let sent = host.inner.conn.stats().udp_tx.bytes - sent;
            assert!(sent < 20_000, "{sent} bytes sent while paused");
            let ahead = host.inner.conn.stats().udp_tx.bytes - before - progress.load(Ordering::Relaxed);
            assert!(ahead < 2 * u64::from(STREAM_WINDOW), "{ahead} bytes in flight");
            node.set_chat_transfer_limit(None);
            tokio::time::timeout(Duration::from_secs(10), fetch).await.unwrap().unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), serve).await.unwrap().unwrap().unwrap();
            std::fs::remove_file(&part).unwrap();
        }

        // Now a peer that takes the request and never answers.
        let fetch = tokio::spawn({
            let (guest, part) = (guest.clone(), part.clone());
            async move { guest.fetch_blob(hash, 1_000_000, &part, &AtomicU64::new(0)).await }
        });
        let _held = request(&host).await;
        let error = tokio::time::timeout(Duration::from_secs(5), fetch).await.unwrap().unwrap().unwrap_err();
        assert!(format!("{error:#}").contains("no answer"), "{error:#}");
        for file in [source, part] {
            let _ = std::fs::remove_file(file);
        }
    }

    /// A peer whose tiny window is full before the first heartbeat.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_stops_reading_does_not_block_other_uploads() {
        for resume in [Some(8_000), None] {
            let (host, guest, host_node, _guest_node) = pair().await;
            let (source, part) = (temp("hostile-source"), temp("hostile-part"));
            let _ = std::fs::remove_file(&part);
            let data = vec![3u8; 200_000];
            std::fs::write(&source, &data).unwrap();
            host_node.set_chat_transfer_limit(Some(0));

            let hostile = Node::bind_local(None).await.unwrap();
            let tiny = QuicTransportConfig::builder().stream_receive_window(VarInt::from_u32(8)).build();
            let options = ConnectOptions::new().with_transport_config(tiny);
            let dial = async {
                let addr = host_node.endpoint.addr();
                let conn = hostile.endpoint.connect_with_opts(addr, CHAT_ALPN, options).await.unwrap().await.unwrap();
                let (mut frames, frames_in) = conn.open_bi().await.unwrap();
                frames.write_all(CHAT_PREAMBLE).await.unwrap();
                (conn, frames, frames_in)
            };
            let (accepted, (conn, _frames, _frames_in)) = tokio::join!(host_node.accept_chat(), dial);
            let at_host = accepted.unwrap().unwrap();
            let (mut ask, _never_read) = conn.open_bi().await.unwrap();
            ask.write_all(&[&[REQUEST_BLOB][..], &[0; 40]].concat()).await.unwrap();
            let serve = |request: BlobRequest| {
                let source = source.clone();
                tokio::spawn(async move { request.serve(&source).await })
            };
            let stuck = serve(request(&at_host).await);
            tokio::time::sleep(Duration::from_millis(100)).await;

            let fetch = tokio::spawn({
                let (guest, part, hash) = (guest.clone(), part.clone(), Sha256::digest(&data).into());
                async move { guest.fetch_blob(hash, 200_000, &part, &AtomicU64::new(0)).await }
            });
            let honest = serve(request(&host).await);
            // Time for the stuck one to block on a heartbeat.
            tokio::time::sleep(Duration::from_millis(600)).await;
            host_node.set_chat_transfer_limit(resume);
            let fetched = tokio::time::timeout(Duration::from_secs(5), fetch).await;
            fetched.expect("held up by the other peer").unwrap().unwrap();
            honest.await.unwrap().unwrap();
            assert!(!stuck.is_finished(), "the hostile peer wasn't stuck");
            for file in [source, part] {
                std::fs::remove_file(file).unwrap();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_a_paused_download_frees_the_sender() {
        let (host, guest, host_node, _guest_node) = pair().await;
        let (source, part) = (temp("cancel-source"), temp("cancel-part"));
        std::fs::write(&source, vec![1u8; 100_000]).unwrap();
        host_node.set_chat_transfer_limit(Some(0));
        let fetch = tokio::spawn({
            let (guest, part) = (guest.clone(), part.clone());
            async move { guest.fetch_blob([1; 32], 100_000, &part, &AtomicU64::new(0)).await }
        });
        let request = request(&host).await;
        let serve = tokio::spawn({
            let source = source.clone();
            async move { request.serve(&source).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        fetch.abort();
        assert!(tokio::time::timeout(Duration::from_secs(5), serve).await.unwrap().unwrap().is_err());
        for file in [source, part] {
            let _ = std::fs::remove_file(file);
        }
    }

    /// Chat obeys the same per-connection send cap as calls, on both ends.
    #[tokio::test(flavor = "multi_thread")]
    async fn attachments_stay_under_the_send_cap() {
        const CAP_KBPS: u32 = 1_500;
        let bind = async || {
            let mut node = Node::bind_local(None).await.unwrap();
            node.chat_transport = transport_config(Some(CAP_KBPS));
            node
        };
        let (host, guest) = (bind().await, bind().await);
        let ticket = host.ticket().await.unwrap();
        let (accepted, dialed) = tokio::join!(host.accept_chat(), guest.dial_chat(&ticket));
        // The accepting end sends: its settings come from reading the ALPN ahead.
        let (host, guest) = (accepted.unwrap().unwrap(), dialed.unwrap());
        let (source, part) = (temp("cap-source"), temp("cap-part"));
        let _ = std::fs::remove_file(&part);
        std::fs::write(&source, vec![1u8; 4_000_000]).unwrap();
        let fetch = tokio::spawn({
            let (guest, part) = (guest.clone(), part.clone());
            async move { guest.fetch_blob([1; 32], 4_000_000, &part, &AtomicU64::new(0)).await }
        });
        let request = request(&host).await;
        let serve = tokio::spawn({
            let source = source.clone();
            async move { request.serve(&source).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (start, before) = (std::time::Instant::now(), host.inner.conn.stats().udp_tx.bytes);
        // A message gets past the attachment in progress.
        host.send(&ChatFrame::Received(vec![[1; 16]])).unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(1), guest.next_event()).await;
        assert!(matches!(frame, Ok(Some(ChatEvent::Frame(_)))), "text was held up");
        tokio::time::sleep(Duration::from_secs(3)).await;
        let bytes = host.inner.conn.stats().udp_tx.bytes - before;
        let kbps = bytes as f64 * 8.0 / 1000.0 / start.elapsed().as_secs_f64();
        assert!(kbps <= f64::from(CAP_KBPS) * 1.1, "{kbps:.0} kbps");
        // Not starved either. Loopback gets about half the cap at best (BBR's window is
        // tiny there), and much less on a busy PC.
        assert!(kbps >= f64::from(CAP_KBPS) * 0.1, "{kbps:.0} kbps");
        fetch.abort();
        serve.abort();
        let _ = tokio::join!(fetch, serve);
        for file in [source, part] {
            let _ = std::fs::remove_file(file);
        }
    }
}
