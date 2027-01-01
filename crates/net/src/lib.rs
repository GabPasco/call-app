//! P2P transport: an iroh endpoint that dials or accepts one QUIC connection
//! per call and carries control messages, audio datagrams and video frames.
//!
//! CONTRACT: the public API below is used by `call-app`. Keep every signature;
//! adding new items is fine.
//!
//! Threading: [`Node`] methods are async and need a tokio runtime. [`Call`]
//! methods are **sync and non-blocking**. They are called from the audio thread,
//! the video encode thread and the egui UI thread, so `Call` holds a tokio
//! `Handle` internally and bridges to async tasks. `Call` is `Clone + Send + Sync`.
//!
//! Wire details beyond `call-proto`: the dialer opens the control stream and
//! immediately writes the 4-byte [`CONTROL_PREAMBLE`] so the acceptor's `accept_bi`
//! returns; after that both directions carry length-prefixed [`Control`] messages.

mod rate_cap;
mod tasks;

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
pub use call_proto::{AudioPacket, AudioStream, Control, EncodedFrame};
use crossbeam_channel::Receiver;
use iroh::endpoint::{Connection, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey, TransportAddr, Watcher};
use iroh_tickets::endpoint::EndpointTicket;
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use tasks::WriterCmd;

/// Magic bytes the dialer writes first on the control stream.
pub const CONTROL_PREAMBLE: &[u8; 4] = b"CALL";
/// How long [`Node::dial`] waits for the connection and control stream.
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an accepted connection may take to open the control stream and send the preamble.
pub const PREAMBLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Incoming connections that may be in their handshake at once; more wait their turn.
const MAX_PENDING_HANDSHAKES: usize = 32;
/// Upper bound for [`Node::ticket`] waiting on address discovery.
pub const TICKET_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard ceiling on what one call sends, in kbps of QUIC packets (voice, shared audio,
/// video, control and retransmissions together). Sized for the public relays, which
/// carry about 1.5 Mbps. The app budgets its media below this (see `call-app`); the
/// transport enforces it by capping BBRv3's pacing rate, so even a keyframe burst or
/// an encoder overshoot cannot exceed it.
pub const MAX_SEND_KBPS: u32 = 1_500;

/// Capacity of the incoming control event channel (1 slot reserved for `Closed`).
const EVENTS_CHANNEL_CAP: usize = 256;
/// Capacity of the incoming audio channel (packets). About 1.3 s of 20 ms frames.
const AUDIO_CHANNEL_CAP: usize = 64;
/// Capacity of the incoming video channel (frames).
const VIDEO_CHANNEL_CAP: usize = 16;
/// Maximum simultaneous incoming unidirectional QUIC streams (video frames) per peer. A
/// frame holds its stream until it's all here, a round trip or more, and QUIC only tells
/// the sender about freed ones a few at a time: 60 fps at 300 ms takes over 20, and twice
/// that while a lost packet is resent or a relay stalls.
const MAX_CONCURRENT_UNI_STREAMS: u32 = 64;
/// Audio waiting to go out while the link is blocked, bytes (noq counts ~32 more for each
/// packet). The oldest is dropped first: this holds 0.6 to 2.7 s, where QUIC's default of
/// 1 MiB would keep a whole outage of stale voice and send it before anything new.
const AUDIO_SEND_BUFFER: usize = 16 * 1024;
/// Maximum direct IP addresses kept from an untrusted peer ticket.
const MAX_TICKET_IPS: usize = 8;
/// Force-close a connection this long after `close()` if the graceful path stalls.
const CLOSE_FALLBACK: Duration = Duration::from_secs(1);

/// How packets currently reach the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PathKind {
    #[default]
    Unknown,
    /// Direct UDP path (hole punched or same LAN).
    Direct,
    /// Forwarded through an iroh relay server (still end-to-end encrypted).
    Relay,
}

impl std::fmt::Display for PathKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PathKind::Unknown => "unknown",
            PathKind::Direct => "direct",
            PathKind::Relay => "relay",
        })
    }
}

/// Snapshot of connection health, polled about once per second by the app.
#[derive(Debug, Clone, Default)]
pub struct ConnStats {
    pub rtt_ms: u32,
    pub path: PathKind,
    /// Cumulative lost UDP packets reported by QUIC.
    pub lost_packets: u64,
    /// Cumulative sent UDP packets (to compute a loss ratio).
    pub sent_packets: u64,
    pub sent_bytes: u64,
    pub recv_bytes: u64,
    pub congestion_window: u64,
    /// Video frames dropped due to congestion: replaced in the send queue by a newer
    /// frame, or reset in flight because they were late or the link was backlogged
    /// (excludes healthy deltas superseded by a new keyframe).
    pub video_frames_dropped: u64,
}

/// Extra diagnostic counters for call logging and debugging (cumulative per connection).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetDiagnostics {
    /// Outgoing audio datagrams dropped locally (oversized or QUIC send error).
    pub audio_tx_dropped: u64,
    /// Incoming audio datagrams dropped because the consumer channel was full.
    pub audio_rx_dropped: u64,
    /// Outgoing video frames dropped in the send queue before opening a stream.
    pub video_tx_queued_dropped: u64,
    /// Total outgoing in-flight video streams reset by the sender (late + backlog + keyframe).
    pub video_tx_inflight_reset: u64,
    /// Outgoing in-flight delta streams reset because they exceeded expected send time + slack.
    pub video_tx_inflight_reset_late: u64,
    /// Outgoing in-flight delta streams reset because unsent delta backlog exceeded the limit.
    pub video_tx_inflight_reset_backlog: u64,
    /// Outgoing in-flight streams reset because a newer keyframe superseded them.
    pub video_tx_inflight_reset_keyframe: u64,
    /// Incoming video streams reset by the peer before finishing.
    pub video_rx_reset: u64,
    /// Incoming video frames dropped because the consumer channel was full.
    pub video_rx_dropped: u64,
}

/// Events from the connection, other than media.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetEvent {
    Control(Control),
    /// The connection closed (peer hung up, timed out, or `close` was called).
    /// Sent exactly once; no events follow it.
    Closed { reason: String },
}

/// How long a connection may go silent before it is considered dead. iroh sends
/// keepalives every few seconds, so this only fires when the peer is really gone
/// (crash, network loss). QUIC's 30 s default is too long to leave a call hanging.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// QUIC settings for a call.
///
/// Congestion control is BBRv3 instead of the default Cubic. Cubic grows its window until
/// packets are lost, so it fills router buffers first: that adds queueing delay before it
/// backs off, and the loss it causes lands on video frames. BBR paces at the measured
/// bottleneck bandwidth and keeps queues short, which is what interactive video needs.
/// Its pacing rate is capped at [`MAX_SEND_KBPS`], so a call never sends more than that.
fn call_transport_config() -> iroh::endpoint::QuicTransportConfig {
    call_transport_config_with_cap(MAX_SEND_KBPS)
}

fn call_transport_config_with_cap(max_kbps: u32) -> iroh::endpoint::QuicTransportConfig {
    let idle = iroh::endpoint::IdleTimeout::try_from(IDLE_TIMEOUT).expect("10 s fits in a VarInt");
    iroh::endpoint::QuicTransportConfig::builder()
        .max_idle_timeout(Some(idle))
        .max_concurrent_uni_streams(iroh::endpoint::VarInt::from_u32(MAX_CONCURRENT_UNI_STREAMS))
        .datagram_send_buffer_size(AUDIO_SEND_BUFFER)
        .congestion_controller_factory(Arc::new(rate_cap::CappedBbr3Config::new(max_kbps)))
        .build()
}

/// The local P2P node. Cheap to clone.
#[derive(Clone)]
pub struct Node {
    endpoint: Endpoint,
    /// Whether relays are configured (so `ticket` should wait to be online).
    relays: bool,
    /// Incoming connections still in their handshake. They run side by side, so a peer
    /// that stalls can't hold up the others joining a group call at the same moment.
    handshakes: Arc<tokio::sync::Mutex<JoinSet<Result<Call>>>>,
}

impl Node {
    /// Bind an iroh endpoint with our ALPN ([`call_proto::ALPN`]), using the public
    /// n0 relays. `secret_key` is the saved 32-byte identity; `None` generates a new one.
    pub async fn bind(secret_key: Option<[u8; 32]>) -> Result<Node> {
        let endpoint = Endpoint::builder(presets::N0)
            .alpns(vec![call_proto::ALPN.to_vec()])
            .secret_key(make_key(secret_key))
            .transport_config(call_transport_config())
            .bind()
            .await
            .context("binding iroh endpoint")?;
        info!(id = %endpoint.id(), "node bound");
        Ok(Node::from_endpoint(endpoint, true))
    }

    /// Like [`Node::bind`] but fully offline: no relays, no address lookup, bound to
    /// `127.0.0.1` only. Peers must dial it with a [`Node::ticket`] (which then holds
    /// the loopback address). Meant for tests and local experiments.
    ///
    /// Unlike [`Node::bind`], the send rate is not capped at [`MAX_SEND_KBPS`], so local
    /// tests can move large frames quickly.
    pub async fn bind_local(secret_key: Option<[u8; 32]>) -> Result<Node> {
        Self::bind_local_with(secret_key, None).await
    }

    async fn bind_local_with(
        secret_key: Option<[u8; 32]>,
        transport: Option<iroh::endpoint::QuicTransportConfig>,
    ) -> Result<Node> {
        let mut builder = Endpoint::builder(presets::Minimal);
        if let Some(transport) = transport {
            builder = builder.transport_config(transport);
        }
        let endpoint = builder
            .alpns(vec![call_proto::ALPN.to_vec()])
            .secret_key(make_key(secret_key))
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .map_err(|e| anyhow!("invalid bind address: {e}"))?
            .bind()
            .await
            .context("binding local iroh endpoint")?;
        debug!(id = %endpoint.id(), "local node bound");
        Ok(Node::from_endpoint(endpoint, false))
    }

    /// Wrap an endpoint configured elsewhere (advanced use and tests). It must accept
    /// [`call_proto::ALPN`]. `has_relays` makes [`Node::ticket`] wait for a relay connection.
    pub fn from_endpoint(endpoint: Endpoint, has_relays: bool) -> Node {
        Node { endpoint, relays: has_relays, handshakes: Arc::default() }
    }

    /// The 32-byte secret key, so the app can save it and keep the same identity.
    pub fn secret_key(&self) -> [u8; 32] {
        self.endpoint.secret_key().to_bytes()
    }

    /// Our public id (the endpoint's public key in its standard string form).
    pub fn id(&self) -> String {
        self.endpoint.id().to_string()
    }

    /// Whether this node uses public relays (`true` for [`Node::bind`], `false` for [`Node::bind_local`]).
    pub fn uses_relays(&self) -> bool {
        self.relays
    }

    /// A ticket string a peer can paste to dial us. Waits (bounded, ~10 s) until the
    /// endpoint knows its relay URL and/or direct addresses so the ticket is useful.
    pub async fn ticket(&self) -> Result<String> {
        let deadline = tokio::time::Instant::now() + TICKET_TIMEOUT;
        if self.relays && tokio::time::timeout_at(deadline, self.endpoint.online()).await.is_err() {
            warn!("no relay connection after {TICKET_TIMEOUT:?}; ticket may only work on the local network");
        }
        let mut watcher = self.endpoint.watch_addr();
        let wait_addrs = async {
            loop {
                let addr = watcher.get();
                if !addr.is_empty() {
                    return addr;
                }
                if watcher.updated().await.is_err() {
                    return watcher.get();
                }
            }
        };
        let addr = match tokio::time::timeout_at(deadline, wait_addrs).await {
            Ok(addr) => addr,
            Err(_) => self.endpoint.addr(),
        };
        if addr.is_empty() {
            bail!("endpoint has no relay or direct addresses yet; check the network connection");
        }
        debug!(?addr, "ticket address");
        Ok(EndpointTicket::new(addr).to_string())
    }

    /// Wait for the next incoming call. Returns `Ok(None)` once the node is shut down.
    /// The returned `Call` already has its control stream open.
    ///
    /// Incoming connections that fail the handshake or don't send the control
    /// preamble within [`PREAMBLE_TIMEOUT`] are logged and skipped.
    pub async fn accept(&self) -> Result<Option<Call>> {
        let mut handshakes = self.handshakes.lock().await;
        loop {
            tokio::select! {
                Some(done) = handshakes.join_next() => match done {
                    Ok(Ok(call)) => return Ok(Some(call)),
                    Ok(Err(e)) => warn!("rejected incoming connection: {e:#}"),
                    Err(e) => warn!("incoming handshake failed: {e}"),
                },
                incoming = self.endpoint.accept(), if handshakes.len() < MAX_PENDING_HANDSHAKES => {
                    let Some(incoming) = incoming else {
                        handshakes.abort_all();
                        return Ok(None);
                    };
                    handshakes.spawn(accept_incoming(incoming));
                }
            }
        }
    }

    /// Dial a peer. `target` is a ticket from [`Node::ticket`] or a bare public id
    /// (resolved through iroh discovery). Returns once the control stream is open.
    pub async fn dial(&self, target: &str) -> Result<Call> {
        let addr = sanitize_addr(parse_target(target)?, !self.relays);
        if addr.id == self.endpoint.id() {
            bail!("cannot call yourself");
        }
        info!(remote = %addr.id.fmt_short(), "dialing");
        let fut = async {
            let conn = self
                .endpoint
                .connect(addr, call_proto::ALPN)
                .await
                .context("connecting to peer")?;
            let (mut send, recv) = conn.open_bi().await.context("opening control stream")?;
            send.write_all(CONTROL_PREAMBLE).await.context("writing control preamble")?;
            anyhow::Ok((conn, send, recv))
        };
        let (conn, send, recv) = tokio::time::timeout(DIAL_TIMEOUT, fut)
            .await
            .map_err(|_| anyhow!("timed out after {DIAL_TIMEOUT:?} connecting to peer"))??;
        info!(remote = %conn.remote_id().fmt_short(), "call connected (outgoing)");
        Ok(Call::start(conn, send, recv))
    }

    /// Close the endpoint gracefully.
    pub async fn shutdown(&self) {
        self.endpoint.close().await;
        if let Ok(mut handshakes) = self.handshakes.try_lock() {
            handshakes.abort_all();
        }
    }

    /// The underlying iroh endpoint, for advanced use.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
}

/// The public id that a ticket or bare id (as accepted by [`Node::dial`]) leads to,
/// without connecting. Errors if `target` is neither.
pub fn target_id(target: &str) -> Result<String> {
    Ok(parse_target(target)?.id.to_string())
}

/// Validate and sanitize a peer-supplied ticket (from `Hello` or `Roster`).
///
/// Ensures `target` is an [`EndpointTicket`] (not a bare ID) whose public key matches
/// `expected_id`, strips untrusted `RelayUrl`s, `Custom` addresses, port-0/unspecified/
/// multicast/broadcast IPs, loopback/link-local IPs (when `!allow_local`), and caps direct
/// IPs to [`MAX_TICKET_IPS`]. Returns `None` if invalid or no safe addresses remain.
pub fn sanitize_peer_ticket(target: &str, expected_id: &str, allow_local: bool) -> Option<String> {
    let ticket = EndpointTicket::from_str(target.trim()).ok()?;
    let addr: EndpointAddr = ticket.into();
    if addr.id.to_string() != expected_id {
        return None;
    }
    let clean = sanitize_addr(addr, allow_local);
    if clean.is_empty() {
        return None;
    }
    Some(EndpointTicket::new(clean).to_string())
}

fn is_trusted_relay(url: &RelayUrl) -> bool {
    let trusted = iroh::defaults::prod::default_relay_map();
    trusted.contains(url)
}

fn is_safe_ip(ip: IpAddr, allow_local: bool) -> bool {
    if ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_broadcast() {
                return false;
            }
            if !allow_local && (v4.is_loopback() || v4.is_link_local()) {
                return false;
            }
        }
        IpAddr::V6(v6) => {
            let link_local = (v6.segments()[0] & 0xffc0) == 0xfe80;
            if !allow_local && (v6.is_loopback() || link_local) {
                return false;
            }
        }
    }
    true
}

fn sanitize_addr(addr: EndpointAddr, allow_local: bool) -> EndpointAddr {
    let mut kept = BTreeSet::new();
    let mut ip_count = 0usize;
    for ta in addr.addrs {
        match ta {
            TransportAddr::Relay(url) if is_trusted_relay(&url) => {
                kept.insert(TransportAddr::Relay(url));
            }
            TransportAddr::Ip(sock)
                if sock.port() != 0 && is_safe_ip(sock.ip(), allow_local) && ip_count < MAX_TICKET_IPS =>
            {
                kept.insert(TransportAddr::Ip(sock));
                ip_count += 1;
            }
            _ => {}
        }
    }
    EndpointAddr::from_parts(addr.id, kept)
}

fn make_key(bytes: Option<[u8; 32]>) -> SecretKey {
    match bytes {
        Some(b) => SecretKey::from_bytes(&b),
        None => SecretKey::generate(),
    }
}

/// Parse a ticket or a bare endpoint id.
fn parse_target(target: &str) -> Result<EndpointAddr> {
    let target = target.trim();
    if let Ok(ticket) = EndpointTicket::from_str(target) {
        return Ok(ticket.into());
    }
    match EndpointId::from_str(target) {
        Ok(id) => Ok(EndpointAddr::from(id)),
        Err(_) => bail!("not a valid ticket or peer id"),
    }
}

async fn accept_incoming(incoming: iroh::endpoint::Incoming) -> Result<Call> {
    let connecting = incoming.accept().context("accepting connection")?;
    let conn = tokio::time::timeout(PREAMBLE_TIMEOUT, connecting)
        .await
        .map_err(|_| anyhow!("handshake timed out"))?
        .context("handshake failed")?;
    let remote = conn.remote_id();
    let fut = async {
        let (send, mut recv) = conn.accept_bi().await.context("accepting control stream")?;
        let mut preamble = [0u8; 4];
        recv.read_exact(&mut preamble).await.context("reading control preamble")?;
        if &preamble != CONTROL_PREAMBLE {
            bail!("bad control preamble {preamble:?}");
        }
        anyhow::Ok((send, recv))
    };
    let res = match tokio::time::timeout(PREAMBLE_TIMEOUT, fut).await {
        Ok(r) => r,
        Err(_) => Err(anyhow!("peer did not open the control stream within {PREAMBLE_TIMEOUT:?}")),
    };
    match res {
        Ok((send, recv)) => {
            info!(remote = %remote.fmt_short(), "call connected (incoming)");
            Ok(Call::start(conn, send, recv))
        }
        Err(e) => {
            conn.close(iroh::endpoint::VarInt::from_u32(tasks::CLOSE_PROTOCOL_ERROR), b"protocol error");
            Err(e)
        }
    }
}

/// State shared between a call's handle and its background tasks.
pub(crate) struct Shared {
    /// Reason given to `close()` (or a local protocol error), reported in `Closed`.
    pub(crate) local_reason: Mutex<Option<String>>,
    pub(crate) video_dropped: AtomicU64,
    pub(crate) audio_tx_dropped: AtomicU64,
    pub(crate) audio_rx_dropped: AtomicU64,
    pub(crate) video_tx_queued_dropped: AtomicU64,
    pub(crate) video_tx_inflight_reset: AtomicU64,
    pub(crate) video_tx_inflight_reset_late: AtomicU64,
    pub(crate) video_tx_inflight_reset_backlog: AtomicU64,
    pub(crate) video_tx_inflight_reset_keyframe: AtomicU64,
    pub(crate) video_rx_reset: AtomicU64,
    pub(crate) video_rx_dropped: AtomicU64,
    /// Whether incoming unidirectional video streams are read (`false` rejects them immediately).
    pub(crate) accept_video: AtomicBool,
    /// Wakes async consumers waiting in [`Call::next_event`].
    pub(crate) events_notify: Notify,
    /// Set once the connection has fully closed.
    pub(crate) closed: AtomicBool,
    /// Set as soon as `close()` was called.
    pub(crate) closing: AtomicBool,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            local_reason: Mutex::new(None),
            video_dropped: AtomicU64::new(0),
            audio_tx_dropped: AtomicU64::new(0),
            audio_rx_dropped: AtomicU64::new(0),
            video_tx_queued_dropped: AtomicU64::new(0),
            video_tx_inflight_reset: AtomicU64::new(0),
            video_tx_inflight_reset_late: AtomicU64::new(0),
            video_tx_inflight_reset_backlog: AtomicU64::new(0),
            video_tx_inflight_reset_keyframe: AtomicU64::new(0),
            video_rx_reset: AtomicU64::new(0),
            video_rx_dropped: AtomicU64::new(0),
            accept_video: AtomicBool::new(true),
            events_notify: Notify::new(),
            closed: AtomicBool::new(false),
            closing: AtomicBool::new(false),
        }
    }
}

struct CallInner {
    conn: Connection,
    handle: Handle,
    shared: Arc<Shared>,
    control_tx: mpsc::UnboundedSender<WriterCmd>,
    video_tx: mpsc::UnboundedSender<EncodedFrame>,
    events_rx: Receiver<NetEvent>,
    audio_rx: Receiver<AudioPacket>,
    share_audio_rx: Receiver<AudioPacket>,
    video_rx: Receiver<EncodedFrame>,
}

impl Drop for CallInner {
    fn drop(&mut self) {
        // The last handle is gone: nobody can use the call any more.
        if self.conn.close_reason().is_none() {
            tasks::close_conn(&self.conn, &self.shared, tasks::CLOSE_NORMAL, "call dropped");
        }
    }
}

/// One established connection to a peer. Clone-able handle; all methods are
/// sync, non-blocking and safe to call from any thread.
#[derive(Clone)]
pub struct Call {
    inner: Arc<CallInner>,
}

impl Call {
    /// Spawn the background tasks on the current runtime. Must be called inside tokio.
    fn start(conn: Connection, control_send: SendStream, control_recv: RecvStream) -> Call {
        let handle = Handle::current();
        let shared = Arc::new(Shared::default());
        let _ = control_send.set_priority(tasks::CONTROL_PRIORITY);

        let (events_tx, events_rx) = crossbeam_channel::bounded(EVENTS_CHANNEL_CAP);
        let (audio_tx, audio_rx) = crossbeam_channel::bounded(AUDIO_CHANNEL_CAP);
        let (share_audio_tx, share_audio_rx) = crossbeam_channel::bounded(AUDIO_CHANNEL_CAP);
        let (video_in_tx, video_rx) = crossbeam_channel::bounded(VIDEO_CHANNEL_CAP);
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (video_tx, video_out_rx) = mpsc::unbounded_channel();

        handle.spawn(tasks::control_reader(conn.clone(), control_recv, events_tx, shared.clone()));
        handle.spawn(tasks::control_writer(conn.clone(), control_send, control_rx, shared.clone()));
        handle.spawn(tasks::audio_receiver(conn.clone(), audio_tx, share_audio_tx, shared.clone()));
        handle.spawn(tasks::video_receiver(conn.clone(), video_in_tx, shared.clone()));
        handle.spawn(tasks::video_sender(conn.clone(), video_out_rx, shared.clone()));

        Call {
            inner: Arc::new(CallInner {
                conn,
                handle,
                shared,
                control_tx,
                video_tx,
                events_rx,
                audio_rx,
                share_audio_rx,
                video_rx,
            }),
        }
    }

    /// The peer's public id.
    pub fn remote_id(&self) -> String {
        self.inner.conn.remote_id().to_string()
    }

    /// Current connection stats.
    pub fn stats(&self) -> ConnStats {
        let conn = &self.inner.conn;
        let s = conn.stats();
        let mut out = ConnStats {
            lost_packets: s.lost_packets,
            sent_packets: s.sent_packets,
            sent_bytes: s.udp_tx.bytes,
            recv_bytes: s.udp_rx.bytes,
            video_frames_dropped: self.inner.shared.video_dropped.load(Ordering::Relaxed),
            ..Default::default()
        };
        let paths = conn.paths();
        if let Some(path) = paths.iter().find(|p| p.is_selected()) {
            let ps = path.stats();
            out.rtt_ms = ps.rtt.as_millis().min(u32::MAX as u128) as u32;
            out.congestion_window = ps.cwnd;
            out.path = if path.is_relay() {
                PathKind::Relay
            } else if path.is_ip() {
                PathKind::Direct
            } else {
                PathKind::Unknown
            };
        }
        out
    }

    /// Extra diagnostic counters for call logging.
    pub fn diagnostics(&self) -> NetDiagnostics {
        let s = &self.inner.shared;
        NetDiagnostics {
            audio_tx_dropped: s.audio_tx_dropped.load(Ordering::Relaxed),
            audio_rx_dropped: s.audio_rx_dropped.load(Ordering::Relaxed),
            video_tx_queued_dropped: s.video_tx_queued_dropped.load(Ordering::Relaxed),
            video_tx_inflight_reset: s.video_tx_inflight_reset.load(Ordering::Relaxed),
            video_tx_inflight_reset_late: s.video_tx_inflight_reset_late.load(Ordering::Relaxed),
            video_tx_inflight_reset_backlog: s.video_tx_inflight_reset_backlog.load(Ordering::Relaxed),
            video_tx_inflight_reset_keyframe: s.video_tx_inflight_reset_keyframe.load(Ordering::Relaxed),
            video_rx_reset: s.video_rx_reset.load(Ordering::Relaxed),
            video_rx_dropped: s.video_rx_dropped.load(Ordering::Relaxed),
        }
    }

    /// Queue a control message for the control stream. Errors only if the call is closed.
    pub fn send_control(&self, msg: Control) -> Result<()> {
        if self.is_closed() {
            bail!("call is closed");
        }
        self.inner
            .control_tx
            .send(WriterCmd::Send(msg))
            .map_err(|_| anyhow!("call is closed"))
    }

    /// Control messages and the final `Closed` event. Every clone returns the same receiver.
    pub fn events(&self) -> Receiver<NetEvent> {
        self.inner.events_rx.clone()
    }

    /// Wait asynchronously for the next [`NetEvent`], returning `None` once the
    /// connection closes and all queued events have been drained.
    pub async fn next_event(&self) -> Option<NetEvent> {
        loop {
            let notified = self.inner.shared.events_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.inner.events_rx.try_recv() {
                Ok(ev) => return Some(ev),
                Err(crossbeam_channel::TryRecvError::Disconnected) => return None,
                Err(crossbeam_channel::TryRecvError::Empty) => notified.await,
            }
        }
    }

    /// Allow or reject incoming unidirectional video streams on this connection.
    /// Defaults to `true`. Set to `false` on unaccepted or unwatched peers so they
    /// cannot allocate video buffers before being watched.
    pub fn set_accept_video(&self, accept: bool) {
        self.inner.shared.accept_video.store(accept, Ordering::Release);
    }

    /// Send one audio packet as a QUIC datagram. Never blocks; if the datagram
    /// can't be sent it is dropped (audio must not be retransmitted).
    pub fn send_audio(&self, pkt: &AudioPacket) {
        self.send_audio_datagram(pkt, AudioStream::Voice);
    }

    /// Send one packet of screen-share audio as a QUIC datagram. Same semantics as
    /// [`Call::send_audio`]; the peer receives it on [`Call::share_audio_rx`].
    pub fn send_share_audio(&self, pkt: &AudioPacket) {
        self.send_audio_datagram(pkt, AudioStream::Share);
    }

    fn send_audio_datagram(&self, pkt: &AudioPacket, stream: AudioStream) {
        let conn = &self.inner.conn;
        let bytes = pkt.to_datagram(stream);
        match conn.max_datagram_size() {
            Some(max) if bytes.len() <= max => {}
            Some(max) => {
                self.inner.shared.audio_tx_dropped.fetch_add(1, Ordering::Relaxed);
                tracing::trace!(len = bytes.len(), max, "audio packet too large, dropping");
                return;
            }
            None => {
                self.inner.shared.audio_tx_dropped.fetch_add(1, Ordering::Relaxed);
                return; // datagrams unsupported or connection closed
            }
        }
        if let Err(e) = conn.send_datagram(bytes::Bytes::from(bytes)) {
            self.inner.shared.audio_tx_dropped.fetch_add(1, Ordering::Relaxed);
            tracing::trace!("audio datagram dropped: {e}");
        }
    }

    /// Incoming audio packets.
    pub fn audio_rx(&self) -> Receiver<AudioPacket> {
        self.inner.audio_rx.clone()
    }

    /// Incoming screen-share audio packets (see [`Call::send_share_audio`]).
    pub fn share_audio_rx(&self) -> Receiver<AudioPacket> {
        self.inner.share_audio_rx.clone()
    }

    /// Send one encoded video frame on its own unidirectional stream. Never blocks.
    /// Drop-old semantics: if earlier frames are still being sent when a newer one
    /// arrives, reset their streams (unless the in-flight frame is a keyframe and the
    /// new one is not: let keyframes finish).
    pub fn send_video(&self, frame: EncodedFrame) {
        // Fails only once the sender task is gone (connection closed): drop the frame.
        let _ = self.inner.video_tx.send(frame);
    }

    /// Incoming fully-received video frames, in arrival order. Frames whose stream
    /// was reset by the sender are never delivered.
    pub fn video_rx(&self) -> Receiver<EncodedFrame> {
        self.inner.video_rx.clone()
    }

    /// Close the connection with a reason. Idempotent.
    ///
    /// Control messages queued before the call (e.g. `Bye`) are flushed first, for at
    /// most about half a second; the connection is force-closed after one second.
    pub fn close(&self, reason: &str) {
        let inner = &self.inner;
        if inner.shared.closing.swap(true, Ordering::SeqCst) || inner.conn.close_reason().is_some() {
            return;
        }
        info!(%reason, "closing call");
        {
            let mut local = inner.shared.local_reason.lock().expect("poisoned");
            if local.is_none() {
                *local = Some(reason.to_string());
            }
        }
        if inner.control_tx.send(WriterCmd::Close(reason.to_string())).is_err() {
            tasks::close_conn(&inner.conn, &inner.shared, tasks::CLOSE_NORMAL, reason);
            return;
        }
        let conn = inner.conn.clone();
        let shared = inner.shared.clone();
        let reason = reason.to_string();
        inner.handle.spawn(async move {
            tokio::select! {
                _ = conn.closed() => {}
                _ = tokio::time::sleep(CLOSE_FALLBACK) => {
                    tasks::close_conn(&conn, &shared, tasks::CLOSE_NORMAL, &reason);
                }
            }
        });
    }

    /// True once the connection has closed.
    ///
    /// Also true right after [`Call::close`] was called, while the close is in progress.
    pub fn is_closed(&self) -> bool {
        self.inner.shared.closing.load(Ordering::SeqCst)
            || self.inner.shared.closed.load(Ordering::SeqCst)
            || self.inner.conn.close_reason().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: u32, len: usize) -> EncodedFrame {
        EncodedFrame {
            frame_id: id,
            timestamp_ms: id * 16,
            keyframe: id == 0,
            codec: Default::default(),
            data: vec![id as u8; len],
        }
    }

    #[test]
    fn target_id_reads_tickets_and_bare_ids() {
        let id = make_key(Some([7; 32])).public();
        let ticket = EndpointTicket::new(EndpointAddr::from(id)).to_string();
        assert_eq!(target_id(&ticket).unwrap(), id.to_string());
        assert_eq!(target_id(&format!(" {id}
")).unwrap(), id.to_string());
        assert!(target_id("not a ticket").is_err());
    }

    #[test]
    fn sanitize_peer_ticket_filters_untrusted_relays_and_unsafe_ips() {
        let id = make_key(Some([9; 32])).public();
        let other = make_key(Some([10; 32])).public();
        let evil_relay: RelayUrl = "https://evil.example.com/".parse().unwrap();
        let trusted_relay = iroh::defaults::prod::default_relay_map()
            .urls::<Vec<RelayUrl>>()
            .into_iter()
            .next()
            .expect("default relay map has at least one relay");

        let mut addrs = BTreeSet::new();
        addrs.insert(TransportAddr::Relay(evil_relay));
        addrs.insert(TransportAddr::Relay(trusted_relay.clone()));
        addrs.insert(TransportAddr::Ip("127.0.0.1:4444".parse().unwrap()));
        addrs.insert(TransportAddr::Ip("169.254.169.254:80".parse().unwrap()));
        addrs.insert(TransportAddr::Ip("0.0.0.0:1234".parse().unwrap()));
        addrs.insert(TransportAddr::Ip("192.168.1.5:0".parse().unwrap()));
        addrs.insert(TransportAddr::Ip("224.0.0.1:5353".parse().unwrap()));
        addrs.insert(TransportAddr::Ip("192.168.1.5:5000".parse().unwrap()));
        let ticket = EndpointTicket::new(EndpointAddr::from_parts(id, addrs)).to_string();

        // Wrong peer ID is rejected.
        assert_eq!(sanitize_peer_ticket(&ticket, &other.to_string(), false), None);
        // Bare ID is rejected (not a ticket).
        assert_eq!(sanitize_peer_ticket(&id.to_string(), &id.to_string(), false), None);

        // Production mode (`allow_local = false`): keeps trusted relay + valid LAN IP only.
        let clean = sanitize_peer_ticket(&ticket, &id.to_string(), false).unwrap();
        let parsed: EndpointAddr = EndpointTicket::from_str(&clean).unwrap().into();
        assert_eq!(parsed.id, id);
        assert!(parsed.addrs.contains(&TransportAddr::Relay(trusted_relay)));
        assert!(parsed.addrs.contains(&TransportAddr::Ip("192.168.1.5:5000".parse().unwrap())));
        assert_eq!(parsed.addrs.len(), 2);

        // Local mode (`allow_local = true`): allows loopback too, still strips evil relay/port 0/multicast.
        let local = sanitize_peer_ticket(&ticket, &id.to_string(), true).unwrap();
        let parsed_local: EndpointAddr = EndpointTicket::from_str(&local).unwrap().into();
        assert!(parsed_local.addrs.contains(&TransportAddr::Ip("127.0.0.1:4444".parse().unwrap())));
        assert!(
            !parsed_local
                .addrs
                .iter()
                .any(|a| matches!(a, TransportAddr::Relay(u) if u.as_str().contains("evil")))
        );

        // Ticket with ONLY an untrusted relay yields None.
        let only_evil = EndpointTicket::new(EndpointAddr::from_parts(
            id,
            [TransportAddr::Relay("https://attacker.invalid/".parse().unwrap())],
        ))
        .to_string();
        assert_eq!(sanitize_peer_ticket(&only_evil, &id.to_string(), false), None);
    }

    /// A peer can't fill our memory with frames it never finishes, and the rest still work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unfinished_frames_have_a_byte_budget() {
        let host = Node::bind_local(None).await.unwrap();
        let guest = Node::bind_local(None).await.unwrap();
        let ticket = host.ticket().await.unwrap();
        let accept = tokio::spawn({
            let host = host.clone();
            async move { host.accept().await }
        });
        let call = guest.dial(&ticket).await.unwrap();
        let peer = accept.await.unwrap().unwrap().unwrap();
        // Three times 15 MiB, each within the frame limit: the budget fits two.
        let part = vec![0u8; 15 * 1024 * 1024];
        let mut open = vec![];
        for _ in 0..2 {
            let mut stream = call.inner.conn.open_uni().await.unwrap();
            stream.write_all(&part).await.unwrap();
            open.push(stream);
        }
        let mut third = call.inner.conn.open_uni().await.unwrap();
        let refused = tokio::time::timeout(Duration::from_secs(20), async {
            third.write_all(&part).await.is_err() || third.stopped().await.is_ok()
        });
        assert!(refused.await.expect("the third is refused"));
        assert_eq!(peer.diagnostics().video_rx_dropped, 1);
        call.send_video(frame(7, 1_000));
        let rx = peer.video_rx();
        let got = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(10))).await.unwrap();
        assert_eq!(got.unwrap().frame_id, 7);
        drop(open);
        call.close("done");
    }

    /// Nor can it pile up work with tiny frames that the app is slow to take.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn waiting_frames_are_limited() {
        let host = Node::bind_local(None).await.unwrap();
        let guest = Node::bind_local(None).await.unwrap();
        let ticket = host.ticket().await.unwrap();
        let accept = tokio::spawn({
            let host = host.clone();
            async move { host.accept().await }
        });
        let call = guest.dial(&ticket).await.unwrap();
        let peer = accept.await.unwrap().unwrap().unwrap();
        let tasks = || tokio::runtime::Handle::current().metrics().num_alive_tasks();
        let (before, mut most) = (tasks(), 0);
        // Nobody takes frames from the channel, which holds `VIDEO_CHANNEL_CAP`.
        let end = std::time::Instant::now() + Duration::from_millis(400);
        let mut sent = 0;
        while std::time::Instant::now() < end {
            let open = tokio::time::timeout(Duration::from_millis(50), call.inner.conn.open_uni());
            if let Ok(stream) = open.await {
                let mut stream = stream.unwrap();
                stream.write_all(&frame(sent, 1).to_bytes()).await.unwrap();
                stream.finish().unwrap();
                sent += 1;
            }
            most = most.max(tasks());
        }
        let limit = MAX_CONCURRENT_UNI_STREAMS as usize;
        assert!(sent as usize > VIDEO_CHANNEL_CAP + limit, "only {sent} sent");
        assert!(most <= before + limit + 8, "{before} tasks grew to {most}");
        // Once the app takes them, what waited arrives.
        let rx = peer.video_rx();
        let got = tokio::task::spawn_blocking(move || {
            std::iter::from_fn(|| rx.recv_timeout(Duration::from_secs(1)).ok()).count()
        });
        assert!(got.await.unwrap() > VIDEO_CHANNEL_CAP);
        call.close("done");
    }

    /// As call-video's `TimerResolution` does during a share: with Windows' default 15.6 ms
    /// ticks, which Windows 11 also goes back to for a process without a visible window,
    /// the pacer only gets to half the cap.
    #[cfg(windows)]
    fn raise_timer_resolution() {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn timeBeginPeriod(ms: u32) -> u32;
        }
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn SetProcessInformation(process: *mut std::ffi::c_void, class: i32, info: *const [u32; 3], size: u32) -> i32;
        }
        // PROCESS_POWER_THROTTLING_STATE: version 1, control IGNORE_TIMER_RESOLUTION, off.
        let state = [1u32, 4, 0];
        // SAFETY: `state` has the layout and size of the struct that class 4
        // (ProcessPowerThrottling) takes and outlives the call; the pseudo handle is always
        // valid. Both settings end with the test process.
        unsafe {
            SetProcessInformation(GetCurrentProcess(), 4, &state, size_of_val(&state) as u32);
            timeBeginPeriod(1);
        }
    }

    /// A call that tries to send ~25 Mbps of video plus voice is held to the cap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn send_rate_is_capped() {
        const CAP_KBPS: u32 = 1_500;
        #[cfg(windows)]
        raise_timer_resolution();
        let host = Node::bind_local_with(None, Some(call_transport_config_with_cap(CAP_KBPS)))
            .await
            .unwrap();
        let guest = Node::bind_local_with(None, Some(call_transport_config_with_cap(CAP_KBPS)))
            .await
            .unwrap();
        let ticket = host.ticket().await.unwrap();
        let accept = tokio::spawn({
            let host = host.clone();
            async move { host.accept().await }
        });
        let call = guest.dial(&ticket).await.unwrap();
        let peer = accept.await.unwrap().unwrap().unwrap();
        let rx = peer.video_rx();
        let voice_rx = peer.audio_rx();

        // 60 fps of 50 KB frames (~24 Mbps) plus a voice packet per frame, for 3 s;
        // measure the last 2 s so the handshake and BBR startup are out of the way.
        let mut start = None;
        let mut voice = 0;
        for i in 0..180u32 {
            if i == 60 {
                start = Some((std::time::Instant::now(), call.stats().sent_bytes));
            }
            call.send_video(frame(i, 50_000));
            call.send_audio(&AudioPacket { seq: i as u16, timestamp: i * 960, data: vec![1; 80] });
            tokio::time::sleep(Duration::from_millis(16)).await;
            voice += voice_rx.try_iter().count();
        }
        let (t0, b0) = start.unwrap();
        let secs = t0.elapsed().as_secs_f64();
        let kbps = (call.stats().sent_bytes - b0) as f64 * 8.0 / 1000.0 / secs;
        // UDP payload is counted; allow a little for UDP-level accounting and timer slack.
        assert!(kbps <= f64::from(CAP_KBPS) * 1.1, "sent {kbps:.0} kbps over {secs:.2} s");
        // The link is still used, not starved.
        assert!(kbps >= f64::from(CAP_KBPS) * 0.7, "only sent {kbps:.0} kbps, 1 ms sleeps take {:?}", {
            let t = std::time::Instant::now();
            (0..10).for_each(|_| std::thread::sleep(Duration::from_millis(1)));
            t.elapsed() / 10
        });
        eprintln!("capped at {CAP_KBPS} kbps: sent {kbps:.0} kbps over {secs:.2} s");
        // Voice keeps flowing under the cap (datagrams go out ahead of video) and
        // frames still arrive.
        tokio::time::sleep(Duration::from_millis(200)).await;
        voice += voice_rx.try_iter().count();
        assert!(voice >= 170, "only {voice} of 180 voice packets arrived");
        assert!(rx.try_iter().count() > 0, "no video frames arrived");
        call.close("done");
    }
}
