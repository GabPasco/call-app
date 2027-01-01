//! The controller task: a single async loop that owns the node and the call session.
//!
//! Everything that can take time (binding, dialing, fetching the ticket, accepting)
//! runs in spawned tasks that report back through an internal channel, so the loop
//! itself never blocks and commands are always handled promptly.
//!
//! A call is a full-mesh [`RoomSession`] of 2 to [`MAX_ROOM_SIZE`] people. A single
//! [`Media`] instance (one audio thread + one video thread) runs for the whole room
//! while peers join, leave, and reconnect independently.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use call_net::{Call, Control, NetEvent, Node};
use call_proto::{MAX_ROOM_SIZE, MAX_ROSTER_MEMBERS, PROTOCOL_VERSION, PeerMember, RoomId};
use call_video::CaptureSource;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::logic::{
    Activity, CloseAction, HELLO_TIMEOUT, IncomingCtx, IncomingDecision, LEFT_PEER_TTL,
    RECONNECT_WINDOW, RING_TIMEOUT, choose_watched_share, clean_name, clean_ticket_for,
    deafen_transition, decide_incoming, dial_staggered, is_transient_mesh_decline, keep_own_dial,
    mesh_dial_delay, normalize_decoders, on_close, reconcile_roster, room_phase, short_id,
    should_dial_mesh_peer,
};
use super::media::{AudioCmd, Media, MediaParams, ShareRequest, VideoCmd};
use super::{
    CallInfo, Command, IncomingJoinInfo, NoticeKind, PeerInfo, PeerStatus, Phase, Shared,
};
use crate::call_log::{
    AudioConfigSnapshot, CallLogSession, CallStartInfo, LogEvent, ShareConfigSnapshot,
    format_room_id, round3,
};

/// Time given to a final control message (Bye / Decline) to reach the peer before closing.
const FLUSH_DELAY: Duration = Duration::from_millis(400);
const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
/// One round of redialing: this many dials, [`REDIAL_STAGGER`] apart, in this much time.
const REDIAL_TIMEOUT: Duration = Duration::from_secs(10);
const REDIAL_DIALS: u32 = 4;
const REDIAL_STAGGER: Duration = Duration::from_millis(2_500);
/// Pause before redialing someone who was reached but refused or hung up early.
const REDIAL_BACKOFF: Duration = Duration::from_secs(2);
/// Pause between rounds when they couldn't be reached at all. A round takes long enough by
/// itself not to hammer anyone.
const REDIAL_PAUSE: Duration = Duration::from_millis(500);
const TICKET_REFRESH: Duration = Duration::from_secs(60);
/// Cap simultaneous unaccepted join requests so a flood cannot grow memory.
const MAX_PENDING_JOINS: usize = 8;
/// Cap incoming connections still waiting for `Control::Hello`.
const MAX_PENDING_HELLOS: usize = 32;
/// Cap pending pre-Hello connections from any single peer so one peer cannot exhaust all slots.
const MAX_PENDING_PER_PEER: usize = 2;
/// Cap concurrent delayed `send_and_close` flush tasks; beyond this, close immediately.
const MAX_CLOSING_CALLS: usize = 32;
/// Cap retained `left_peers` tombstones so high churn cannot grow memory unboundedly.
const MAX_LEFT_PEERS: usize = 64;
/// Suppress further `Roster` introductions from a peer after this many failed/declined
/// roster-suggested connections within `ROSTER_FAILURE_WINDOW`.
const MAX_ROSTER_FAILURES_PER_SENDER: u32 = 6;
const ROSTER_FAILURE_WINDOW: Duration = Duration::from_secs(60);

enum Internal {
    Bound(Result<Node>),
    Ticket(Result<String>),
    Incoming(Call),
    Net {
        key: u64,
        ev: NetEvent,
    },
    /// Initial 1:1 dial while outside a room.
    Dialed {
        attempt: u64,
        result: Result<Call>,
    },
    /// Invite, mesh, or reconnect dial for a specific peer in the active room.
    RoomDialed {
        peer_id: String,
        attempt: u64,
        result: Result<Call>,
    },
}

#[derive(Debug, Clone)]
struct Peer {
    id: String,
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Caller,
    Callee,
}

/// An incoming connection that hasn't sent its `Hello` yet.
struct Pending {
    call: Call,
    deadline: Instant,
}

/// Someone calling us while we are already in a room, waiting for AcceptJoin / DeclineJoin.
struct PendingJoin {
    key: u64,
    call: Call,
    peer: Peer,
    ticket: Option<String>,
    since: Instant,
}

enum PeerConnState {
    /// We invited them (`Command::InvitePeer`); dial in flight.
    Inviting {
        attempt: u64,
        task: JoinHandle<()>,
        since: Instant,
    },
    /// We invited them and sent our `Hello` (`rejoin: false`); waiting for theirs.
    Ringing {
        key: u64,
        call: Call,
        since: Instant,
    },
    /// Connecting directly to a peer learned from a `Roster` (mesh).
    MeshConnecting {
        dial: Option<(u64, JoinHandle<()>)>,
        call: Option<(u64, Call)>,
        hello_sent: bool,
        attempts: u32,
        deadline: Instant,
        /// Which connected peer's `Roster` introduced this peer (for failure throttling).
        introduced_by: Option<String>,
    },
    /// Active peer in the room.
    Connected {
        key: u64,
        call: Call,
        got_bye: bool,
        /// `Control::VideoDecoders` is accepted at most once per connection.
        decoders_received: bool,
    },
    /// Connection dropped; symmetric reconnect (`my_id < peer_id` redials with `rejoin: true`).
    Reconnecting {
        deadline: Instant,
        redial: Option<(u64, JoinHandle<()>)>,
        call: Option<(u64, Call)>,
        hello_sent: bool,
        attempts: u32,
        we_dial: bool,
    },
}

impl PeerConnState {
    fn status(&self) -> PeerStatus {
        match self {
            PeerConnState::Inviting { .. } => PeerStatus::Inviting,
            PeerConnState::Ringing { .. } => PeerStatus::Ringing,
            PeerConnState::MeshConnecting { .. } => PeerStatus::Connecting,
            PeerConnState::Connected { .. } => PeerStatus::Connected,
            PeerConnState::Reconnecting { deadline, .. } => {
                PeerStatus::Reconnecting { deadline: *deadline }
            }
        }
    }

    fn connected_call(&self) -> Option<&Call> {
        match self {
            PeerConnState::Connected { call, .. } => Some(call),
            _ => None,
        }
    }

    fn matches_key(&self, key: u64) -> bool {
        match self {
            PeerConnState::Ringing { key: k, .. } | PeerConnState::Connected { key: k, .. } => {
                *k == key
            }
            PeerConnState::MeshConnecting {
                call: Some((k, _)), ..
            }
            | PeerConnState::Reconnecting {
                call: Some((k, _)), ..
            } => *k == key,
            _ => false,
        }
    }

    fn abort_and_close(self, reason: &str) {
        self.abort_and_close_except(None, reason);
    }

    fn abort_and_close_except(self, keep_key: Option<u64>, reason: &str) {
        match self {
            PeerConnState::Inviting { task, .. } => task.abort(),
            PeerConnState::Ringing { key, call, .. }
            | PeerConnState::Connected { key, call, .. } => {
                if keep_key != Some(key) {
                    call.close(reason);
                }
            }
            PeerConnState::MeshConnecting { dial, call, .. } => {
                if let Some((_, t)) = dial {
                    t.abort();
                }
                if let Some((k, c)) = call
                    && keep_key != Some(k)
                {
                    c.close(reason);
                }
            }
            PeerConnState::Reconnecting { redial, call, .. } => {
                if let Some((_, t)) = redial {
                    t.abort();
                }
                if let Some((k, c)) = call
                    && keep_key != Some(k)
                {
                    c.close(reason);
                }
            }
        }
    }
}

struct RoomPeer {
    id: String,
    name: String,
    /// Best known ticket (or dial target) to reach this peer.
    ticket: Option<String>,
    state: PeerConnState,
}

struct RoomSession {
    room_id: RoomId,
    media: Media,
    peers: HashMap<String, RoomPeer>,
    /// Peers who recently left cleanly or timed out, so stale `Roster` broadcasts
    /// don't ghost-redial them.
    left_peers: HashMap<String, Instant>,
    pending_joins: HashMap<String, PendingJoin>,
    /// Currently watched remote sharer (`peer_id`).
    watched_share: Option<String>,
    /// True after the user explicitly clicked "Stop watching"; stays set until they
    /// pick a share again or all remote shares end.
    watch_dismissed: bool,
    /// Active remote sharers in start order (drives sticky fallback).
    sharer_order: Vec<String>,
    /// Per-peer playback volume overrides (0.0–2.0), kept across reconnects.
    peer_volumes: HashMap<String, f32>,
    /// Per-sender count of failed/declined `Roster`-introduced dials in the current window.
    roster_failures: HashMap<String, (u32, Instant)>,
}

impl RoomSession {
    fn size(&self) -> usize {
        self.peers.len() + 1
    }

    fn other_peer_names(&self, exclude: Option<&str>) -> Vec<String> {
        self.peers
            .values()
            .filter(|p| {
                exclude != Some(p.id.as_str())
                    && matches!(
                        p.state,
                        PeerConnState::Connected { .. } | PeerConnState::Reconnecting { .. }
                    )
            })
            .map(|p| p.name.clone())
            .collect()
    }

    fn statuses(&self) -> Vec<PeerStatus> {
        self.peers.values().map(|p| p.state.status()).collect()
    }

    fn prune_left_peers(&mut self, now: Instant) {
        self.left_peers
            .retain(|_, at| now.saturating_duration_since(*at) < LEFT_PEER_TTL);
    }

    fn record_left_peer(&mut self, peer_id: String, now: Instant) {
        self.prune_left_peers(now);
        while self.left_peers.len() >= MAX_LEFT_PEERS && !self.left_peers.contains_key(&peer_id) {
            if let Some(oldest) = self
                .left_peers
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(k, _)| k.clone())
            {
                self.left_peers.remove(&oldest);
            } else {
                break;
            }
        }
        self.left_peers.insert(peer_id, now);
    }

    fn record_roster_failure(&mut self, sender_id: &str, now: Instant) {
        self.roster_failures
            .retain(|_, (_, since)| now.saturating_duration_since(*since) < ROSTER_FAILURE_WINDOW);
        let entry = self
            .roster_failures
            .entry(sender_id.to_string())
            .or_insert((0, now));
        entry.0 = entry.0.saturating_add(1);
    }

    fn roster_sender_throttled(&mut self, sender_id: &str, now: Instant) -> bool {
        self.roster_failures
            .retain(|_, (_, since)| now.saturating_duration_since(*since) < ROSTER_FAILURE_WINDOW);
        self.roster_failures
            .get(sender_id)
            .is_some_and(|(count, _)| *count >= MAX_ROSTER_FAILURES_PER_SENDER)
    }

    fn volume_for(&self, peer_id: &str) -> f32 {
        self.peer_volumes.get(peer_id).copied().unwrap_or(1.0)
    }
}

enum Session {
    None,
    /// Initial `dial` in progress (outside a room).
    Dialing {
        attempt: u64,
        task: JoinHandle<()>,
        target: String,
        label: String,
        since: Instant,
    },
    /// Initial outgoing call connected and sent our Hello; waiting for theirs (or Decline).
    Ringing {
        key: u64,
        call: Call,
        target: String,
        label: String,
        since: Instant,
    },
    /// Someone called us while idle; waiting for Answer / Decline.
    Incoming {
        key: u64,
        call: Call,
        peer: Peer,
        room_id: Option<RoomId>,
        ticket: Option<String>,
        since: Instant,
    },
    /// Active call ("room") with 1..MAX_ROOM_SIZE-1 peers.
    Room(Box<RoomSession>),
}

pub(super) struct Controller {
    shared: Shared,
    cmd_rx: Option<mpsc::UnboundedReceiver<Command>>,
    tx: mpsc::UnboundedSender<Internal>,
    rx: Option<mpsc::UnboundedReceiver<Internal>>,
    node: Option<Node>,
    binding: bool,
    background: Vec<JoinHandle<()>>,
    session: Session,
    pending: HashMap<u64, Pending>,
    closing_calls: Arc<AtomicUsize>,
    next_key: u64,
    next_attempt: u64,
    epoch: Instant,
    last_ping: Instant,
    muted: bool,
    deafened: bool,
    muted_before_deafen: bool,
    /// What we are sharing, so `ApplyShareSettings` knows the active source.
    last_share: Option<CaptureSource>,
    /// The last room we left, so a peer who missed our `Bye` and redials with
    /// `rejoin: true` gets declined instead of ringing us again.
    left_room: Option<RoomId>,
    /// Active JSONL diagnostic log for the current call.
    call_log: Option<CallLogSession>,
}

fn build_roster_msg(
    my_id: &str,
    my_ticket: Option<String>,
    my_name: String,
    room: &RoomSession,
) -> Control {
    let mut members = Vec::with_capacity(room.peers.len() + 1);
    if !my_id.is_empty() {
        members.push(PeerMember {
            id: my_id.to_string(),
            ticket: my_ticket,
            display_name: my_name,
        });
    }
    for p in room.peers.values() {
        if matches!(p.state, PeerConnState::Connected { .. }) {
            members.push(PeerMember {
                id: p.id.clone(),
                ticket: p.ticket.clone(),
                display_name: p.name.clone(),
            });
        }
    }
    Control::Roster {
        room_id: room.room_id,
        members,
    }
}

/// A fresh random id (rooms, chat groups and messages).
pub(crate) fn random_id() -> [u8; 16] {
    let mut id = [0u8; 16];
    if rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut id)
        .is_ok()
        && id != [0u8; 16]
    {
        return id;
    }
    // Fallback if CSPRNG ever failed: hash two independent RandomStates + timestamp.
    for chunk in id.as_chunks_mut::<8>().0 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    id
}

impl Controller {
    pub fn new(shared: Shared, cmd_rx: mpsc::UnboundedReceiver<Command>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            shared,
            cmd_rx: Some(cmd_rx),
            tx,
            rx: Some(rx),
            node: None,
            binding: false,
            background: Vec::new(),
            session: Session::None,
            pending: HashMap::new(),
            closing_calls: Arc::new(AtomicUsize::new(0)),
            next_key: 1,
            next_attempt: 1,
            epoch: Instant::now(),
            last_ping: Instant::now(),
            muted: false,
            deafened: false,
            muted_before_deafen: false,
            last_share: None,
            left_room: None,
            call_log: None,
        }
    }

    pub async fn run(mut self) {
        let (Some(mut cmd_rx), Some(mut rx)) = (self.cmd_rx.take(), self.rx.take()) else {
            return;
        };
        self.start_bind();
        let mut ticker = tokio::time::interval(Duration::from_millis(250));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    Some(Command::Shutdown) | None => break,
                    Some(cmd) => self.on_command(cmd),
                },
                Some(msg) = rx.recv() => self.on_internal(msg),
                _ = ticker.tick() => self.on_tick(),
            }
        }
        self.shutdown().await;
    }

    // ------------------------------------------------------------ helpers

    fn my_id(&self) -> String {
        self.node.as_ref().map(Node::id).unwrap_or_default()
    }

    fn my_ticket(&self) -> Option<String> {
        self.shared.state().ticket.clone()
    }

    fn allow_local_tickets(&self) -> bool {
        self.node.as_ref().is_some_and(|n| !n.uses_relays())
    }

    fn record_log(&self, event: LogEvent) {
        if let Some(log) = &self.call_log {
            log.record(event);
        }
    }

    fn start_call_log(&mut self, role: Role, room_id: RoomId, peer: &Peer) -> Option<PathBuf> {
        if let Some(mut old) = self.call_log.take() {
            old.finish("replaced");
        }
        let cfg = self.shared.config().clone();
        if !self.shared.log_config.enabled_for(cfg.call_logging) {
            return None;
        }
        let local_id = self.node.as_ref().map(Node::id);
        let start = CallStartInfo {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol_version: PROTOCOL_VERSION,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            profile: self.shared.log_config.profile.clone(),
            role: match role {
                Role::Caller => "caller".to_string(),
                Role::Callee => "callee".to_string(),
            },
            room_id: Some(format_room_id(&room_id)),
            local_id,
            peer_id: peer.id.clone(),
            peer_name: peer.name.clone(),
            audio_config: AudioConfigSnapshot {
                input_device: cfg.input_device.clone(),
                output_device: cfg.output_device.clone(),
                denoise: cfg.denoise,
                output_volume: round3(cfg.output_volume),
                share_volume: round3(cfg.share_volume),
                muted: self.muted,
                deafened: self.deafened,
            },
            share_config: ShareConfigSnapshot {
                max_resolution: cfg.share_max_resolution.label().to_string(),
                fps: cfg.share_fps,
                share_audio: cfg.share_audio,
            },
            encodable_codecs: call_video::encodable_codecs()
                .into_iter()
                .map(|c| c.name().to_string())
                .collect(),
            decodable_codecs: call_video::decodable_codecs()
                .into_iter()
                .map(|c| c.name().to_string())
                .collect(),
            has_hardware_encoder: call_video::has_hardware_encoder(),
        };
        match CallLogSession::start(&self.shared.log_config.dir, start) {
            Ok(session) => {
                let path = session.path().to_path_buf();
                tracing::info!("call log: {}", path.display());
                self.call_log = Some(session);
                Some(path)
            }
            Err(e) => {
                tracing::warn!("could not start call log: {e:#}");
                None
            }
        }
    }

    fn set_phase(&self, phase: Phase) {
        self.shared.update(|s| s.phase = phase);
    }

    fn display_name(&self) -> String {
        self.shared.config().display_name.clone()
    }

    fn make_hello(
        &self,
        room_id: Option<RoomId>,
        rejoin: bool,
        room_peers: Vec<String>,
    ) -> Control {
        Control::Hello {
            version: PROTOCOL_VERSION,
            display_name: self.display_name(),
            room_id,
            ticket: self.my_ticket(),
            rejoin,
            room_peers,
        }
    }

    /// A contact's saved name wins over the name the peer announces.
    fn peer_name(&self, id: &str, announced: &str) -> String {
        if let Some(c) = self.shared.config().contact(id) {
            return c.name.clone();
        }
        let cleaned = clean_name(announced);
        if cleaned.is_empty() {
            short_id(id)
        } else {
            cleaned
        }
    }

    fn new_key(&mut self) -> u64 {
        let k = self.next_key;
        self.next_key += 1;
        k
    }

    fn new_attempt(&mut self) -> u64 {
        let a = self.next_attempt;
        self.next_attempt += 1;
        a
    }

    /// Forward a call's events into the controller loop asynchronously, tagged with `key`.
    fn pump(&mut self, call: &Call) -> u64 {
        let key = self.new_key();
        let tx = self.tx.clone();
        let watched = call.clone();
        tokio::spawn(async move {
            let mut closed_since: Option<Instant> = None;
            loop {
                match tokio::time::timeout(Duration::from_millis(500), watched.next_event()).await {
                    Ok(Some(ev)) => {
                        let last = matches!(ev, NetEvent::Closed { .. });
                        if tx.send(Internal::Net { key, ev }).is_err() || last {
                            return;
                        }
                    }
                    Ok(None) => {
                        let _ = tx.send(Internal::Net {
                            key,
                            ev: NetEvent::Closed {
                                reason: "connection lost".into(),
                            },
                        });
                        return;
                    }
                    Err(_) => {
                        if tx.is_closed() {
                            return;
                        }
                        if watched.is_closed() {
                            let since = *closed_since.get_or_insert_with(Instant::now);
                            if since.elapsed() > Duration::from_secs(3) {
                                let _ = tx.send(Internal::Net {
                                    key,
                                    ev: NetEvent::Closed {
                                        reason: "connection closed".into(),
                                    },
                                });
                                return;
                            }
                        }
                    }
                }
            }
        });
        key
    }

    fn send(&self, call: &Call, msg: Control) {
        if let Err(e) = call.send_control(msg) {
            tracing::debug!("send_control failed: {e:#}");
        }
    }

    /// Send a final message, then close once it had time to go out.
    fn send_and_close(&self, call: Call, msg: Option<Control>, reason: &'static str) {
        if let Some(msg) = msg {
            self.send(&call, msg);
        }
        let prev = self.closing_calls.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_CLOSING_CALLS {
            self.closing_calls.fetch_sub(1, Ordering::AcqRel);
            call.close(reason);
            return;
        }
        let closing = self.closing_calls.clone();
        tokio::spawn(async move {
            tokio::time::sleep(FLUSH_DELAY).await;
            call.close(reason);
            closing.fetch_sub(1, Ordering::AcqRel);
        });
    }

    fn activity_for(&self, peer_id: &str) -> Activity {
        if self.node.is_none() {
            return Activity::Unavailable;
        }
        match &self.session {
            Session::None => Activity::Idle,
            Session::Dialing { .. } | Session::Ringing { .. } | Session::Incoming { .. } => {
                Activity::Busy
            }
            Session::Room(room) => {
                let now = Instant::now();
                let was_left = room
                    .left_peers
                    .get(peer_id)
                    .is_some_and(|at| now.saturating_duration_since(*at) < LEFT_PEER_TTL);
                Activity::InRoom {
                    room_id: room.room_id,
                    is_member: room.peers.contains_key(peer_id),
                    was_left,
                    size: room.size(),
                }
            }
        }
    }

    fn share_request(&self, source: CaptureSource) -> ShareRequest {
        let c = self.shared.config();
        ShareRequest {
            source,
            settings: c.share_settings(),
            codec_pref: c.share_codec.video_codec(),
            max_bitrate_kbps: c.share_max_bitrate_kbps,
            audio: c.share_audio,
        }
    }

    fn sync_room_phase(&self) {
        if let Session::Room(room) = &self.session {
            let phase = room_phase(&room.statuses());
            self.shared.update(|s| s.phase = phase);
        }
    }

    /// Update which peer's remote screen share we are watching, sending
    /// `Control::WatchShare` and re-routing media/audio accordingly.
    fn set_watched_share(&mut self, desired: Option<String>) {
        let Session::Room(room) = &mut self.session else {
            return;
        };
        if room.watched_share == desired {
            return;
        }
        let prev = room.watched_share.take();
        if let Some(old_id) = prev
            && let Some(p) = room.peers.get(&old_id)
            && let Some(call) = p.state.connected_call()
        {
            call.set_accept_video(false);
            let _ = call.send_control(Control::WatchShare(false));
        }

        let watch_gen = self.shared.frame.advance_generation();
        room.watched_share = desired.clone();
        room.media.set_watched_peer(desired.clone(), watch_gen);

        let watched_name = desired.as_ref().and_then(|id| {
            let p = room.peers.get(id)?;
            if let Some(call) = p.state.connected_call() {
                call.set_accept_video(true);
                let _ = call.send_control(Control::WatchShare(true));
            }
            Some(p.name.clone())
        });

        self.shared.update_call(|c| c.watched_share = desired.clone());
        self.record_log(LogEvent::WatchedShareChanged {
            peer_id: desired,
            peer_name: watched_name,
        });
    }

    /// Re-evaluate watched share after `sharer_order` changed (someone started or stopped).
    fn reconcile_watched_share(&mut self) {
        let next = match &mut self.session {
            Session::Room(room) => {
                if room.sharer_order.is_empty() {
                    room.watch_dismissed = false;
                }
                if room.watch_dismissed {
                    None
                } else {
                    let refs: Vec<&str> = room.sharer_order.iter().map(String::as_str).collect();
                    choose_watched_share(room.watched_share.as_deref(), &refs)
                }
            }
            _ => return,
        };
        self.set_watched_share(next);
    }

    // ------------------------------------------------------------ node lifecycle

    fn start_bind(&mut self) {
        if self.binding || self.node.is_some() {
            return;
        }
        self.binding = true;
        self.set_phase(Phase::Starting);
        let key = self.shared.config().secret_key_bytes();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let res = Node::bind(key).await;
            let _ = tx.send(Internal::Bound(res));
        });
    }

    fn on_bound(&mut self, node: Node) {
        self.binding = false;
        let key = node.secret_key();
        if self.shared.config().secret_key_bytes() != Some(key) {
            self.shared.edit_config(|c| c.set_secret_key(&key));
        }
        let id = node.id();
        tracing::info!("node online, id {id}");
        self.shared.update(|s| {
            s.my_id = Some(id);
            s.phase = Phase::Idle;
        });

        // Ticket: fetch now, then refresh in case our addresses change.
        let (n, tx) = (node.clone(), self.tx.clone());
        self.background.push(tokio::spawn(async move {
            loop {
                let res = n.ticket().await;
                let ok = res.is_ok();
                if tx.send(Internal::Ticket(res)).is_err() {
                    return;
                }
                tokio::time::sleep(if ok {
                    TICKET_REFRESH
                } else {
                    Duration::from_secs(5)
                })
                .await;
            }
        }));

        // Accept loop: runs for the node's whole life.
        let (n, tx) = (node.clone(), self.tx.clone());
        self.background.push(tokio::spawn(async move {
            loop {
                match n.accept().await {
                    Ok(Some(call)) => {
                        if tx.send(Internal::Incoming(call)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(e) => {
                        tracing::warn!("accept failed: {e:#}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }));
        self.shared.chat.set_node(Some(node.clone()));
        self.node = Some(node);
    }

    async fn shutdown(&mut self) {
        self.shared.silence_sounds();
        self.shared.chat.set_node(None);
        match std::mem::replace(&mut self.session, Session::None) {
            Session::Room(room) => {
                self.left_room = Some(room.room_id);
                drop(room.media);
                let mut to_close = Vec::new();
                for (_, p) in room.peers {
                    match p.state {
                        PeerConnState::Connected { call, .. } => {
                            self.send(&call, Control::Bye);
                            to_close.push(call);
                        }
                        other => other.abort_and_close("hung up"),
                    }
                }
                for (_, pj) in room.pending_joins {
                    self.send(
                        &pj.call,
                        Control::Decline {
                            reason: "app closed".into(),
                        },
                    );
                    to_close.push(pj.call);
                }
                if !to_close.is_empty() {
                    tokio::time::sleep(FLUSH_DELAY).await;
                    for c in to_close {
                        c.close("hung up");
                    }
                }
            }
            Session::Incoming { call, .. } => {
                self.send(
                    &call,
                    Control::Decline {
                        reason: "app closed".into(),
                    },
                );
                tokio::time::sleep(FLUSH_DELAY).await;
                call.close("declined");
            }
            Session::Ringing { call, .. } => call.close("cancelled"),
            Session::Dialing { task, .. } => task.abort(),
            Session::None => {}
        }
        for (_, p) in self.pending.drain() {
            p.call.close("shutting down");
        }
        for t in self.background.drain(..) {
            t.abort();
        }
        if let Some(mut log) = self.call_log.take()
            && let Some(done) = log.finish_and_flush("app shutdown")
        {
            let _ = tokio::time::timeout(Duration::from_secs(1), done).await;
        }
        if let Some(node) = self.node.take()
            && tokio::time::timeout(Duration::from_secs(2), node.shutdown())
                .await
                .is_err()
        {
            tracing::warn!("node shutdown timed out");
        }
        tracing::info!("controller stopped");
    }

    // ------------------------------------------------------------ commands

    fn on_command(&mut self, cmd: Command) {
        tracing::debug!(?cmd, "command");
        match cmd {
            Command::Dial { target, label } => self.dial(target, label),
            Command::Cancel => self.cancel(),
            Command::Accept => self.accept(),
            Command::Decline => {
                if let Session::Incoming { .. } = self.session
                    && let Session::Incoming { call, .. } =
                        std::mem::replace(&mut self.session, Session::None)
                {
                    self.send_and_close(
                        call,
                        Some(Control::Decline {
                            reason: "declined".into(),
                        }),
                        "declined",
                    );
                    self.set_phase(Phase::Idle);
                }
            }
            Command::HangUp => self.hang_up(),
            Command::InvitePeer { target, label } => self.invite_peer(target, label),
            Command::AcceptJoin(peer_id) => self.accept_join(&peer_id),
            Command::DeclineJoin(peer_id) => self.decline_join(&peer_id),
            Command::WatchShare(target) => {
                let valid = match (&mut self.session, &target) {
                    (Session::Room(room), Some(id)) => {
                        if room.sharer_order.contains(id) {
                            room.watch_dismissed = false;
                            true
                        } else {
                            false
                        }
                    }
                    (Session::Room(room), None) => {
                        room.watch_dismissed = true;
                        true
                    }
                    _ => false,
                };
                if valid {
                    self.set_watched_share(target);
                }
            }
            Command::SetPeerVolume { peer_id, volume } => {
                let vol = if volume.is_finite() {
                    volume.clamp(0.0, 2.0)
                } else {
                    1.0
                };
                if let Session::Room(room) = &mut self.session {
                    room.peer_volumes.insert(peer_id.clone(), vol);
                    room.media.audio(AudioCmd::SetPeerVolume {
                        peer_id: peer_id.clone(),
                        volume: vol,
                    });
                    self.shared.update_call(|c| {
                        if let Some(p) = c.peer_mut(&peer_id) {
                            p.volume = vol;
                        }
                    });
                }
            }
            Command::SetMuted(m) => {
                let prev_deafened = self.deafened;
                self.muted = m;
                if !m && self.deafened {
                    self.deafened = false;
                    self.muted_before_deafen = false;
                }
                if let Session::Room(room) = &self.session {
                    room.media.audio(AudioCmd::SetMuted(m));
                    if prev_deafened != self.deafened {
                        room.media.audio(AudioCmd::SetDeafened(self.deafened));
                    }
                    for p in room.peers.values() {
                        if let Some(call) = p.state.connected_call() {
                            self.send(call, Control::Muted(m));
                        }
                    }
                }
                self.record_log(LogEvent::AudioSettingChanged {
                    source: "local".into(),
                    muted: Some(m),
                    deafened: (prev_deafened != self.deafened).then_some(self.deafened),
                    denoise: None,
                    output_volume: None,
                    share_volume: None,
                });
                let deafened = self.deafened;
                self.shared.update_call(|c| {
                    c.muted = m;
                    c.deafened = deafened;
                });
            }
            Command::SetDeafened(want) => {
                let (prev_d, prev_m) = (self.deafened, self.muted);
                let (d, m, before) =
                    deafen_transition(self.deafened, self.muted, self.muted_before_deafen, want);
                self.deafened = d;
                self.muted = m;
                self.muted_before_deafen = before;
                if let Session::Room(room) = &self.session {
                    if d != prev_d {
                        room.media.audio(AudioCmd::SetDeafened(d));
                    }
                    if m != prev_m {
                        room.media.audio(AudioCmd::SetMuted(m));
                        for p in room.peers.values() {
                            if let Some(call) = p.state.connected_call() {
                                self.send(call, Control::Muted(m));
                            }
                        }
                    }
                }
                if d != prev_d || m != prev_m {
                    self.record_log(LogEvent::AudioSettingChanged {
                        source: "local".into(),
                        muted: (m != prev_m).then_some(m),
                        deafened: (d != prev_d).then_some(d),
                        denoise: None,
                        output_volume: None,
                        share_volume: None,
                    });
                }
                self.shared.update_call(|c| {
                    c.deafened = d;
                    c.muted = m;
                });
            }
            Command::StartShare(src) => {
                if let Session::Room(room) = &self.session {
                    let req = self.share_request(src.clone());
                    self.last_share = Some(src);
                    self.shared.update_call(|c| c.share_starting = true);
                    room.media.video(VideoCmd::StartShare(req));
                }
            }
            Command::StopShare => {
                self.last_share = None;
                if let Session::Room(room) = &self.session {
                    room.media.video(VideoCmd::StopShare);
                }
            }
            Command::ApplyShareSettings => {
                if let Some(src) = self.last_share.clone()
                    && let Session::Room(room) = &self.session
                {
                    let req = self.share_request(src);
                    room.media.video(VideoCmd::UpdateShareSettings(req));
                }
            }
            Command::RequestKeyframe => {
                if let Session::Room(room) = &self.session
                    && let Some(watched_id) = &room.watched_share
                    && let Some(p) = room.peers.get(watched_id)
                    && let Some(call) = p.state.connected_call()
                {
                    self.record_log(LogEvent::KeyframeRequest {
                        peer_id: Some(watched_id.clone()),
                        direction: "sent".into(),
                    });
                    self.send(call, Control::RequestKeyframe);
                }
            }
            Command::ApplyAudioSettings => {
                if let Session::Room(room) = &self.session {
                    let (denoise, volume, share_volume) = {
                        let c = self.shared.config();
                        (c.denoise, c.output_volume, c.share_volume)
                    };
                    room.media.audio(AudioCmd::SetDenoise(denoise));
                    room.media.audio(AudioCmd::SetVolume(volume));
                    room.media.audio(AudioCmd::SetShareVolume(share_volume));
                    self.record_log(LogEvent::AudioSettingChanged {
                        source: "local".into(),
                        muted: None,
                        deafened: None,
                        denoise: Some(denoise),
                        output_volume: Some(round3(volume)),
                        share_volume: Some(round3(share_volume)),
                    });
                }
            }
            Command::RestartAudio => {
                if let Session::Room(room) = &self.session {
                    room.media
                        .audio(AudioCmd::Restart(self.shared.config().audio_config()));
                }
            }
            Command::Retry => self.start_bind(),
            Command::Shutdown => {}
        }
    }

    fn dial(&mut self, target: String, label: String) {
        let Some(node) = self.node.clone() else {
            self.shared.notify(
                NoticeKind::Error,
                "Still connecting to the network, try again in a moment.",
            );
            return;
        };
        if !matches!(self.session, Session::None) {
            self.shared
                .notify(NoticeKind::Error, "Finish the current call first.");
            return;
        }
        let attempt = self.new_attempt();
        let tx = self.tx.clone();
        let t = target.clone();
        let task = tokio::spawn(async move {
            let result = match tokio::time::timeout(DIAL_TIMEOUT, node.dial(&t)).await {
                Ok(r) => r,
                Err(_) => Err(anyhow::anyhow!("timed out")),
            };
            let _ = tx.send(Internal::Dialed { attempt, result });
        });
        let since = Instant::now();
        tracing::info!("dialing {label}");
        self.set_phase(Phase::Outgoing {
            peer_label: label.clone(),
            peer_id: target.clone(),
            ringing: false,
            since,
        });
        self.session = Session::Dialing {
            attempt,
            task,
            target,
            label,
            since,
        };
    }

    fn cancel(&mut self) {
        let label = match std::mem::replace(&mut self.session, Session::None) {
            Session::Dialing { task, label, .. } => {
                task.abort();
                label
            }
            Session::Ringing { call, label, .. } => {
                call.close("cancelled");
                label
            }
            other => {
                self.session = other;
                if matches!(self.session, Session::Room(_)) {
                    self.hang_up();
                }
                return;
            }
        };
        self.set_phase(Phase::Idle);
        self.shared
            .notify(NoticeKind::Info, format!("Call to {label} cancelled"));
    }

    fn accept(&mut self) {
        if !matches!(self.session, Session::Incoming { .. }) {
            return;
        }
        let Session::Incoming {
            key,
            call,
            peer,
            room_id,
            ticket,
            ..
        } = std::mem::replace(&mut self.session, Session::None)
        else {
            return;
        };
        let room_id = room_id.unwrap_or_else(random_id);
        self.send(&call, self.make_hello(Some(room_id), false, Vec::new()));
        self.enter_room(room_id, Role::Callee, key, call, peer, ticket);
    }

    fn hang_up(&mut self) {
        match std::mem::replace(&mut self.session, Session::None) {
            Session::Room(room) => {
                self.left_room = Some(room.room_id);
                drop(room.media);
                for (_, p) in room.peers {
                    match p.state {
                        PeerConnState::Connected { call, .. } => {
                            self.send_and_close(call, Some(Control::Bye), "hung up");
                        }
                        PeerConnState::Reconnecting { redial, call, .. } => {
                            if let Some((_, t)) = redial {
                                t.abort();
                            }
                            if let Some((_, c)) = call {
                                self.send_and_close(c, Some(Control::Bye), "hung up");
                            }
                        }
                        other => other.abort_and_close("hung up"),
                    }
                }
                for (_, pj) in room.pending_joins {
                    self.send_and_close(
                        pj.call,
                        Some(Control::Decline {
                            reason: "call ended".into(),
                        }),
                        "declined",
                    );
                }
            }
            Session::Incoming { call, .. } => {
                self.send_and_close(
                    call,
                    Some(Control::Decline {
                        reason: "declined".into(),
                    }),
                    "declined",
                );
            }
            Session::Dialing { task, .. } => task.abort(),
            Session::Ringing { call, .. } => call.close("cancelled"),
            Session::None => return,
        }
        self.finish_with_reason(Some((NoticeKind::Info, "Call ended".to_string())), "hung up");
    }

    fn invite_peer(&mut self, target: String, label: String) {
        let Some(node) = self.node.clone() else {
            return;
        };
        let peer_id = match call_net::target_id(&target) {
            Ok(id) => id,
            Err(e) => {
                self.shared.notify_detail(
                    NoticeKind::Error,
                    "That invite code or ID isn't valid.",
                    Some(format!("{e:#}")),
                );
                return;
            }
        };
        if peer_id == self.my_id() {
            self.shared
                .notify(NoticeKind::Error, "You're already in this call.");
            return;
        }
        let already_pending = matches!(
            &self.session,
            Session::Room(room) if room.pending_joins.contains_key(&peer_id)
        );
        if already_pending {
            self.accept_join(&peer_id);
            return;
        }
        let name = self.peer_name(&peer_id, &label);
        let attempt = self.new_attempt();
        let Session::Room(room) = &mut self.session else {
            return;
        };
        if room.peers.contains_key(&peer_id) {
            self.shared
                .notify(NoticeKind::Info, format!("{name} is already in the call"));
            return;
        }
        if room.size() >= MAX_ROOM_SIZE {
            self.shared.notify(
                NoticeKind::Error,
                format!("The call is full (up to {MAX_ROOM_SIZE} people)."),
            );
            return;
        }
        room.left_peers.remove(&peer_id);

        let allow_local = !node.uses_relays();
        let tx = self.tx.clone();
        let dial_target = target.clone();
        let pid = peer_id.clone();
        let task = tokio::spawn(async move {
            let result = match tokio::time::timeout(DIAL_TIMEOUT, node.dial(&dial_target)).await {
                Ok(r) => r,
                Err(_) => Err(anyhow::anyhow!("timed out")),
            };
            let _ = tx.send(Internal::RoomDialed {
                peer_id: pid,
                attempt,
                result,
            });
        });

        let ticket = clean_ticket_for(&peer_id, Some(target), allow_local);
        let since = Instant::now();
        let vol = room.volume_for(&peer_id);
        room.peers.insert(
            peer_id.clone(),
            RoomPeer {
                id: peer_id.clone(),
                name: name.clone(),
                ticket,
                state: PeerConnState::Inviting {
                    attempt,
                    task,
                    since,
                },
            },
        );
        self.shared.update_call(|c| {
            let mut info = PeerInfo::new(peer_id.clone(), name.clone(), PeerStatus::Inviting);
            info.volume = vol;
            c.peers.push(info);
        });
        tracing::info!("inviting {name} ({peer_id}) to the call");
    }

    fn accept_join(&mut self, peer_id: &str) {
        let pj = match &mut self.session {
            Session::Room(room) => room.pending_joins.remove(peer_id),
            _ => None,
        };
        let Some(pj) = pj else {
            return;
        };
        self.shared.update_call(|c| {
            c.incoming_joins.retain(|j| j.peer_id != peer_id);
        });

        let (room_id, full, room_peers) = match &self.session {
            Session::Room(room) => (
                room.room_id,
                room.size() >= MAX_ROOM_SIZE,
                room.other_peer_names(Some(peer_id)),
            ),
            _ => return,
        };
        if full {
            self.send_and_close(
                pj.call,
                Some(Control::Decline {
                    reason: "the call is full".into(),
                }),
                "room full",
            );
            self.shared.notify(
                NoticeKind::Error,
                format!("The call is full (up to {MAX_ROOM_SIZE} people)."),
            );
            return;
        }
        self.send(&pj.call, self.make_hello(Some(room_id), false, room_peers));
        self.connect_room_peer(pj.key, pj.call, pj.peer, pj.ticket, "accepted_join");
    }

    fn decline_join(&mut self, peer_id: &str) {
        let pj = match &mut self.session {
            Session::Room(room) => room.pending_joins.remove(peer_id),
            _ => None,
        };
        if let Some(pj) = pj {
            self.shared.update_call(|c| {
                c.incoming_joins.retain(|j| j.peer_id != peer_id);
            });
            self.send_and_close(
                pj.call,
                Some(Control::Decline {
                    reason: "declined".into(),
                }),
                "declined",
            );
        }
    }

    // ------------------------------------------------------------ room lifecycle

    /// Back to idle after a call: clear call state and show `notice`.
    fn finish(&mut self, notice: Option<(NoticeKind, String)>) {
        self.finish_with_reason(notice, "call ended");
    }

    fn finish_with_reason(&mut self, notice: Option<(NoticeKind, String)>, reason: &str) {
        if let Some(mut log) = self.call_log.take() {
            log.finish(reason);
        }
        // Cleanly decline any pending join requests (and close any leftover peers) when
        // tearing down a room (e.g. when the last peer leaves via `remove_room_peer`).
        if let Session::Room(room) = std::mem::replace(&mut self.session, Session::None) {
            drop(room.media);
            for (_, p) in room.peers {
                p.state.abort_and_close(reason);
            }
            for (_, pj) in room.pending_joins {
                self.send_and_close(
                    pj.call,
                    Some(Control::Decline {
                        reason: "call ended".into(),
                    }),
                    "declined",
                );
            }
        }
        self.muted = false;
        self.deafened = false;
        self.muted_before_deafen = false;
        self.last_share = None;
        self.shared.frame.advance_generation();
        self.shared.update(|s| {
            s.call = None;
            s.phase = Phase::Idle;
        });
        if let Some((kind, text)) = notice {
            self.shared.notify(kind, text);
        }
    }

    /// Start a new [`RoomSession`] with our first connected peer.
    fn enter_room(
        &mut self,
        room_id: RoomId,
        role: Role,
        key: u64,
        call: Call,
        mut peer: Peer,
        ticket: Option<String>,
    ) {
        peer.name = self.peer_name(&peer.id, &peer.name);
        self.left_room = None;
        self.muted = false;
        self.deafened = false;
        self.muted_before_deafen = false;
        self.last_share = None;
        self.shared.frame.clear();

        let log_path = self.start_call_log(role, room_id, &peer);
        let (audio, volume, share_volume) = {
            let c = self.shared.config();
            (c.audio_config(), c.output_volume, c.share_volume)
        };
        let media = Media::start(MediaParams {
            shared: self.shared.clone(),
            audio,
            volume,
            share_volume,
            muted: false,
            deafened: false,
            call_log: self.call_log.as_ref().and_then(CallLogSession::handle),
        });

        let mut info = CallInfo::new(peer.name.clone(), peer.id.clone(), false);
        info.log_path = log_path;
        self.shared.update(|s| {
            s.call = Some(info);
            s.phase = Phase::InCall;
        });

        let room = RoomSession {
            room_id,
            media,
            peers: HashMap::new(),
            left_peers: HashMap::new(),
            pending_joins: HashMap::new(),
            watched_share: None,
            watch_dismissed: false,
            sharer_order: Vec::new(),
            peer_volumes: HashMap::new(),
            roster_failures: HashMap::new(),
        };
        self.session = Session::Room(Box::new(room));
        self.last_ping = Instant::now() - Duration::from_secs(1);
        self.connect_room_peer(key, call, peer, ticket, "initial");
    }

    /// Put `peer` into `PeerConnState::Connected` in the active room, wire up media,
    /// announce our capabilities/mute state, and sync `Roster` across the mesh.
    fn connect_room_peer(
        &mut self,
        key: u64,
        call: Call,
        mut peer: Peer,
        ticket: Option<String>,
        how: &str,
    ) {
        peer.name = self.peer_name(&peer.id, &peer.name);
        let peer_id = peer.id.clone();
        let peer_name = peer.name.clone();

        let my_id = self.my_id();
        let my_ticket = self.my_ticket();
        let my_name = self.display_name();
        let allow_local = self.allow_local_tickets();

        // Video streams stay rejected until we explicitly watch this peer's screen share.
        call.set_accept_video(false);

        let (roster_for_all, other_calls, was_connected) = {
            let Session::Room(room) = &mut self.session else {
                call.close("no active room");
                return;
            };
            room.left_peers.remove(&peer_id);
            if let Some(pj) = room.pending_joins.remove(&peer_id)
                && pj.key != key
            {
                pj.call.close("already connected");
            }
            let vol = room.volume_for(&peer_id);
            let best_ticket = clean_ticket_for(&peer_id, ticket, allow_local).or_else(|| {
                room.peers
                    .get(&peer_id)
                    .and_then(|existing| existing.ticket.clone())
            });
            let mut was_connected = false;
            if let Some(old) = room.peers.remove(&peer_id) {
                was_connected = matches!(old.state, PeerConnState::Connected { .. });
                old.state
                    .abort_and_close_except(Some(key), "replaced by a new connection");
            }
            if was_connected {
                room.sharer_order.retain(|id| id != &peer_id);
            }
            room.peers.insert(
                peer_id.clone(),
                RoomPeer {
                    id: peer_id.clone(),
                    name: peer_name.clone(),
                    ticket: best_ticket,
                    state: PeerConnState::Connected {
                        key,
                        call: call.clone(),
                        got_bye: false,
                        decoders_received: false,
                    },
                },
            );

            // Tell the peer what we can decode and whether we're muted.
            let _ = call.send_control(Control::VideoDecoders(call_video::decodable_codecs()));
            if self.muted {
                let _ = call.send_control(Control::Muted(true));
            }
            // Add to media (also announces ScreenShareStarted if we are currently sharing).
            room.media.add_peer(peer_id.clone(), call.clone(), vol);

            let others: Vec<Call> = room
                .peers
                .values()
                .filter(|p| p.id != peer_id)
                .filter_map(|p| p.state.connected_call().cloned())
                .collect();
            (
                build_roster_msg(&my_id, my_ticket, my_name, room),
                others,
                was_connected,
            )
        };

        if was_connected {
            self.shared.quiet_share_sounds();
            self.reconcile_watched_share();
        }

        // Send full roster to the newcomer and broadcast updated roster to everyone else.
        self.send(&call, roster_for_all.clone());
        for other in other_calls {
            self.send(&other, roster_for_all.clone());
        }

        let phase = match &self.session {
            Session::Room(room) => room_phase(&room.statuses()),
            _ => Phase::InCall,
        };
        let vol = match &self.session {
            Session::Room(room) => room.volume_for(&peer_id),
            _ => 1.0,
        };
        self.shared.update(|s| {
            if let Some(c) = s.call.as_mut() {
                c.incoming_joins.retain(|j| j.peer_id != peer_id);
                if let Some(existing) = c.peer_mut(&peer_id) {
                    if was_connected {
                        existing.disconnected();
                        existing.decoders = vec![call_video::VideoCodec::H264];
                    }
                    existing.name = peer_name.clone();
                    existing.status = PeerStatus::Connected;
                    existing.volume = vol;
                } else {
                    let mut p =
                        PeerInfo::new(peer_id.clone(), peer_name.clone(), PeerStatus::Connected);
                    p.volume = vol;
                    c.peers.push(p);
                }
            }
            s.phase = phase;
        });

        tracing::info!("peer connected ({how}): {peer_name} ({peer_id})");
        self.record_log(LogEvent::PeerJoined {
            peer_id,
            peer_name,
            how: how.into(),
        });
    }

    /// Remove `peer_id` from the room cleanly (they hung up, declined an invite, or
    /// timed out). Ends the room if nobody is left.
    fn remove_room_peer(
        &mut self,
        peer_id: &str,
        record_tombstone: bool,
        log_reason: &str,
        notice_if_others: Option<(NoticeKind, String)>,
        notice_if_last: Option<(NoticeKind, String)>,
    ) {
        let removed = match &mut self.session {
            Session::Room(room) => {
                room.media.remove_peer(peer_id.to_string());
                room.sharer_order.retain(|id| id != peer_id);
                if record_tombstone {
                    room.record_left_peer(peer_id.to_string(), Instant::now());
                }
                room.peers.remove(peer_id)
            }
            _ => None,
        };
        let Some(removed) = removed else {
            return;
        };
        removed.state.abort_and_close(log_reason);
        self.reconcile_watched_share();
        self.record_log(LogEvent::PeerLeft {
            peer_id: removed.id.clone(),
            peer_name: removed.name.clone(),
            reason: log_reason.into(),
        });

        let empty = matches!(&self.session, Session::Room(room) if room.peers.is_empty());
        if empty {
            if let Session::Room(room) = &self.session {
                self.left_room = Some(room.room_id);
            }
            self.finish_with_reason(notice_if_last, log_reason);
            return;
        }

        let phase = match &self.session {
            Session::Room(room) => room_phase(&room.statuses()),
            _ => Phase::InCall,
        };
        self.shared.update(|s| {
            if let Some(c) = s.call.as_mut() {
                c.peers.retain(|p| p.id != peer_id);
            }
            s.phase = phase;
        });
        if let Some((kind, text)) = notice_if_others {
            self.shared.notify(kind, text);
        }
    }

    /// Schedule a round of dials for `peer_id` in `MeshConnecting` or `Reconnecting`,
    /// alternating between the peer's ticket (direct addresses) and their bare id (discovery).
    fn schedule_peer_dial(&mut self, peer_id: &str, delay: Duration) {
        let Some(node) = self.node.clone() else {
            return;
        };
        let attempt = self.new_attempt();
        let Session::Room(room) = &mut self.session else {
            return;
        };
        let Some(peer) = room.peers.get_mut(peer_id) else {
            return;
        };
        let (attempts, deadline, slot) = match &mut peer.state {
            PeerConnState::MeshConnecting {
                dial,
                attempts,
                deadline,
                ..
            } => (attempts, *deadline, dial),
            PeerConnState::Reconnecting {
                redial,
                attempts,
                deadline,
                we_dial: true,
                ..
            } => (attempts, *deadline, redial),
            _ => return,
        };
        if Instant::now() + delay >= deadline {
            return;
        }
        let targets = (0..REDIAL_DIALS)
            .map(|i| match &peer.ticket {
                Some(t) if i.is_multiple_of(2) => t.clone(),
                _ => peer.id.clone(),
            })
            .collect();
        *attempts += 1;
        let tx = self.tx.clone();
        let pid = peer.id.clone();
        let task = tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let dial = |target: String| {
                let node = node.clone();
                async move { node.dial(&target).await }
            };
            let discard = |call: Call| call.close("duplicate connection");
            let dials = dial_staggered(targets, REDIAL_STAGGER, dial, discard);
            let result = match tokio::time::timeout(REDIAL_TIMEOUT, dials).await {
                Ok(r) => r,
                Err(_) => Err(anyhow::anyhow!("timed out")),
            };
            let _ = tx.send(Internal::RoomDialed {
                peer_id: pid,
                attempt,
                result,
            });
        });
        if let Some((_, old)) = slot.replace((attempt, task)) {
            old.abort();
        }
    }

    // ------------------------------------------------------------ internal events

    fn on_internal(&mut self, msg: Internal) {
        match msg {
            Internal::Bound(Ok(node)) => self.on_bound(node),
            Internal::Bound(Err(e)) => {
                self.binding = false;
                tracing::error!("could not start node: {e:#}");
                self.set_phase(Phase::Failed {
                    error: format!("{e:#}"),
                });
            }
            Internal::Ticket(Ok(t)) => self.shared.update(|s| {
                s.ticket = Some(t);
                s.ticket_error = None;
            }),
            Internal::Ticket(Err(e)) => {
                tracing::warn!("could not create ticket: {e:#}");
                self.shared
                    .update(|s| s.ticket_error = Some(format!("{e:#}")));
            }
            Internal::Incoming(call) => {
                // Reject incoming video streams until the peer is accepted and watched.
                call.set_accept_video(false);
                let remote = call.remote_id();
                let per_peer = self
                    .pending
                    .values()
                    .filter(|p| p.call.remote_id() == remote)
                    .count();
                if self.pending.len() >= MAX_PENDING_HELLOS || per_peer >= MAX_PENDING_PER_PEER {
                    tracing::warn!(
                        "rejecting incoming connection from {remote}: too many pending hellos"
                    );
                    call.close("too many pending connections");
                    return;
                }
                let key = self.pump(&call);
                tracing::info!("incoming connection from {remote}");
                self.pending.insert(
                    key,
                    Pending {
                        call,
                        deadline: Instant::now() + HELLO_TIMEOUT,
                    },
                );
            }
            Internal::Net { key, ev } => self.on_net(key, ev),
            Internal::Dialed { attempt, result } => self.on_dialed(attempt, result),
            Internal::RoomDialed {
                peer_id,
                attempt,
                result,
            } => self.on_room_dialed(peer_id, attempt, result),
        }
    }

    fn on_dialed(&mut self, attempt: u64, result: Result<Call>) {
        if !matches!(self.session, Session::Dialing { attempt: a, .. } if a == attempt) {
            if let Ok(call) = result {
                call.close("cancelled");
            }
            return;
        }
        let Session::Dialing {
            target,
            label,
            since,
            ..
        } = std::mem::replace(&mut self.session, Session::None)
        else {
            return;
        };
        match result {
            Ok(call) => {
                call.set_accept_video(false);
                let key = self.pump(&call);
                self.send(&call, self.make_hello(None, false, Vec::new()));
                tracing::info!("connected to {label}, ringing");
                self.set_phase(Phase::Outgoing {
                    peer_label: label.clone(),
                    peer_id: target.clone(),
                    ringing: true,
                    since,
                });
                self.session = Session::Ringing {
                    key,
                    call,
                    target,
                    label,
                    since,
                };
            }
            Err(e) => {
                let detail = format!("{e:#}");
                let text = if detail.contains("timed out") {
                    format!("Couldn't reach {label}. Their device didn't answer in time.")
                } else {
                    format!(
                        "Couldn't reach {label}. They may be offline or have the app closed."
                    )
                };
                self.finish(None);
                self.shared
                    .notify_detail(NoticeKind::Error, text, Some(detail));
            }
        }
    }

    fn on_room_dialed(&mut self, peer_id: String, attempt: u64, result: Result<Call>) {
        enum Kind {
            Inviting {
                since: Instant,
                name: String,
            },
            Mesh,
            Reconnecting {
                attempts: u32,
            },
            Stale,
        }

        let (kind, room_id, room_peers) = match &mut self.session {
            Session::Room(room) => {
                let room_id = room.room_id;
                let room_peers = room.other_peer_names(Some(&peer_id));
                let kind = match room.peers.get_mut(&peer_id) {
                    Some(p) => match &mut p.state {
                        PeerConnState::Inviting {
                            attempt: a, since, ..
                        } if *a == attempt => Kind::Inviting {
                            since: *since,
                            name: p.name.clone(),
                        },
                        PeerConnState::MeshConnecting {
                            dial: Some((a, _)), ..
                        } if *a == attempt => {
                            if let PeerConnState::MeshConnecting { dial, .. } = &mut p.state {
                                *dial = None;
                            }
                            Kind::Mesh
                        }
                        PeerConnState::Reconnecting {
                            redial: Some((a, _)),
                            attempts,
                            ..
                        } if *a == attempt => {
                            let n = *attempts;
                            if let PeerConnState::Reconnecting { redial, .. } = &mut p.state {
                                *redial = None;
                            }
                            Kind::Reconnecting { attempts: n }
                        }
                        _ => Kind::Stale,
                    },
                    None => Kind::Stale,
                };
                (kind, room_id, room_peers)
            }
            _ => (Kind::Stale, [0; 16], Vec::new()),
        };

        match (kind, result) {
            (Kind::Stale, Ok(call)) => call.close("cancelled"),
            (Kind::Stale, Err(_)) => {}
            (Kind::Inviting { since, name }, Ok(call)) => {
                call.set_accept_video(false);
                if call.remote_id() != peer_id {
                    tracing::warn!(
                        "invite dial connected to unexpected peer {} (expected {peer_id})",
                        call.remote_id()
                    );
                    call.close("peer id mismatch");
                    self.remove_room_peer(&peer_id, false, "peer id mismatch", None, None);
                    self.shared.notify(
                        NoticeKind::Error,
                        format!("Couldn't reach {name}: unexpected peer identity."),
                    );
                    return;
                }
                let key = self.pump(&call);
                self.send(&call, self.make_hello(Some(room_id), false, room_peers));
                if let Session::Room(room) = &mut self.session
                    && let Some(p) = room.peers.get_mut(&peer_id)
                {
                    p.state = PeerConnState::Ringing { key, call, since };
                }
                self.shared.update_call(|c| {
                    if let Some(p) = c.peer_mut(&peer_id) {
                        p.status = PeerStatus::Ringing;
                    }
                });
                tracing::info!("invited {name} ({peer_id}), ringing");
            }
            (Kind::Inviting { name, .. }, Err(e)) => {
                let detail = format!("{e:#}");
                let text = if detail.contains("timed out") {
                    format!("Couldn't reach {name}. Their device didn't answer in time.")
                } else {
                    format!("Couldn't reach {name}. They may be offline or have the app closed.")
                };
                self.remove_room_peer(&peer_id, false, "invite failed", None, None);
                self.shared
                    .notify_detail(NoticeKind::Error, text, Some(detail));
            }
            (Kind::Mesh, Ok(call)) => {
                call.set_accept_video(false);
                if call.remote_id() != peer_id {
                    tracing::warn!(
                        "mesh dial connected to unexpected peer {} (expected {peer_id})",
                        call.remote_id()
                    );
                    call.close("peer id mismatch");
                    if let Session::Room(room) = &mut self.session
                        && let Some(p) = room.peers.get_mut(&peer_id)
                    {
                        p.ticket = None;
                    }
                    self.schedule_peer_dial(&peer_id, REDIAL_BACKOFF);
                    return;
                }
                let key = self.pump(&call);
                self.send(&call, self.make_hello(Some(room_id), true, Vec::new()));
                if let Session::Room(room) = &mut self.session
                    && let Some(p) = room.peers.get_mut(&peer_id)
                    && let PeerConnState::MeshConnecting {
                        call: slot,
                        hello_sent,
                        ..
                    } = &mut p.state
                {
                    *slot = Some((key, call));
                    *hello_sent = true;
                }
                tracing::debug!("mesh dialed {peer_id}; waiting for hello");
            }
            (Kind::Mesh, Err(e)) => {
                tracing::debug!("mesh dial to {peer_id} failed: {e:#}");
                self.schedule_peer_dial(&peer_id, REDIAL_BACKOFF);
            }
            (Kind::Reconnecting { .. }, Ok(call)) => {
                call.set_accept_video(false);
                if call.remote_id() != peer_id {
                    tracing::warn!(
                        "redial connected to unexpected peer {} (expected {peer_id})",
                        call.remote_id()
                    );
                    call.close("peer id mismatch");
                    if let Session::Room(room) = &mut self.session
                        && let Some(p) = room.peers.get_mut(&peer_id)
                    {
                        p.ticket = None;
                    }
                    self.schedule_peer_dial(&peer_id, REDIAL_BACKOFF);
                    return;
                }
                let key = self.pump(&call);
                self.send(&call, self.make_hello(Some(room_id), true, Vec::new()));
                if let Session::Room(room) = &mut self.session
                    && let Some(p) = room.peers.get_mut(&peer_id)
                    && let PeerConnState::Reconnecting {
                        call: slot,
                        hello_sent,
                        ..
                    } = &mut p.state
                {
                    *slot = Some((key, call));
                    *hello_sent = true;
                }
                tracing::info!("redialed {peer_id}; waiting for hello");
            }
            (Kind::Reconnecting { attempts }, Err(e)) => {
                tracing::info!("redial to {peer_id} failed: {e:#}");
                self.record_log(LogEvent::Reconnect {
                    peer_id: Some(peer_id.clone()),
                    phase: "redial_failed".into(),
                    reason: Some(format!("{e:#}")),
                    attempt: Some(attempts),
                });
                self.schedule_peer_dial(&peer_id, REDIAL_PAUSE);
            }
        }
    }

    fn on_net(&mut self, key: u64, ev: NetEvent) {
        if self.pending.contains_key(&key) {
            match ev {
                NetEvent::Control(Control::Hello {
                    version,
                    display_name,
                    room_id,
                    ticket,
                    rejoin,
                    room_peers,
                }) => {
                    if let Some(p) = self.pending.remove(&key) {
                        self.on_incoming_hello(
                            key,
                            p.call,
                            version,
                            &display_name,
                            room_id,
                            ticket,
                            rejoin,
                            room_peers,
                        );
                    }
                }
                NetEvent::Closed { reason } => {
                    tracing::debug!("pending incoming closed: {reason}");
                    self.pending.remove(&key);
                }
                NetEvent::Control(other) => tracing::debug!("ignoring {other:?} before hello"),
            }
            return;
        }

        match &self.session {
            Session::Ringing { key: k, .. } if *k == key => self.on_ringing_event(ev),
            Session::Incoming { key: k, .. } if *k == key => {
                if let NetEvent::Closed { .. } | NetEvent::Control(Control::Bye) = ev
                    && let Session::Incoming { call, peer, .. } =
                        std::mem::replace(&mut self.session, Session::None)
                {
                    call.close("cancelled");
                    self.finish(Some((
                        NoticeKind::Info,
                        format!("Missed call from {}", peer.name),
                    )));
                }
            }
            Session::Room(_) => self.on_room_net(key, ev),
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_incoming_hello(
        &mut self,
        key: u64,
        call: Call,
        version: u16,
        announced: &str,
        room_id: Option<RoomId>,
        ticket: Option<String>,
        rejoin: bool,
        room_peers: Vec<String>,
    ) {
        let peer_id = call.remote_id();
        let name = self.peer_name(&peer_id, announced);
        let allow_local = self.allow_local_tickets();
        let ticket = clean_ticket_for(&peer_id, ticket, allow_local);
        let room_peers: Vec<String> = room_peers
            .into_iter()
            .take(MAX_ROOM_SIZE)
            .map(|n| clean_name(&n))
            .filter(|n| !n.is_empty())
            .collect();
        let (only_contacts, is_contact) = {
            let c = self.shared.config();
            (c.only_contacts_can_call, c.is_contact(&peer_id))
        };
        let activity = self.activity_for(&peer_id);
        let decision = decide_incoming(IncomingCtx {
            activity,
            peer_version: version,
            our_version: PROTOCOL_VERSION,
            only_contacts,
            is_contact,
            room_id,
            rejoin,
            left_room: self.left_room,
        });
        tracing::info!("incoming call from {name} ({peer_id}): {decision:?}");
        match decision {
            IncomingDecision::Ring => {
                // Don't adopt a caller-supplied `room_id` if they presented the call as 1:1
                // (`room_peers` empty): otherwise a caller could hide an existing room whose
                // `room_id` lets third parties silently enter via `JoinMesh` once we accept.
                let adopted_room_id = if room_peers.is_empty() { None } else { room_id };
                self.shared.update(|s| {
                    s.phase = Phase::Incoming {
                        peer_name: name.clone(),
                        peer_id: peer_id.clone(),
                        room_peers,
                    }
                });
                crate::desktop::window::reveal_for_incoming_call();
                self.session = Session::Incoming {
                    key,
                    call,
                    peer: Peer { id: peer_id, name },
                    room_id: adopted_room_id,
                    ticket,
                    since: Instant::now(),
                };
            }
            IncomingDecision::JoinMesh => {
                let our_room = match &self.session {
                    Session::Room(r) => r.room_id,
                    _ => return,
                };
                self.send(&call, self.make_hello(Some(our_room), true, Vec::new()));
                self.connect_room_peer(key, call, Peer { id: peer_id, name }, ticket, "mesh");
            }
            IncomingDecision::JoinRequest => {
                let too_many = matches!(
                    &self.session,
                    Session::Room(r) if r.pending_joins.len() >= MAX_PENDING_JOINS && !r.pending_joins.contains_key(&peer_id)
                );
                if too_many {
                    self.send_and_close(
                        call,
                        Some(Control::Decline {
                            reason: "busy in another call".into(),
                        }),
                        "too many join requests",
                    );
                    return;
                }
                let since = Instant::now();
                if let Session::Room(room) = &mut self.session {
                    if let Some(old) = room.pending_joins.remove(&peer_id) {
                        old.call.close("replaced");
                    }
                    room.pending_joins.insert(
                        peer_id.clone(),
                        PendingJoin {
                            key,
                            call,
                            peer: Peer {
                                id: peer_id.clone(),
                                name: name.clone(),
                            },
                            ticket,
                            since,
                        },
                    );
                }
                self.shared.update_call(|c| {
                    c.incoming_joins.retain(|j| j.peer_id != peer_id);
                    c.incoming_joins.push(IncomingJoinInfo {
                        peer_id,
                        peer_name: name,
                    });
                });
            }
            IncomingDecision::Resume => {
                let my_id = self.my_id();
                let (our_room, keep_ours, was_reconnecting) = match &self.session {
                    Session::Room(room) => {
                        // Only apply the symmetric glare tie-breaker when the peer's Hello
                        // also names our room; if `room_id` is `None` (peer restarted or
                        // called us from outside a room), they are in `Activity::Busy` and
                        // will decline our outgoing dial, so always accept theirs.
                        let same_room = room_id == Some(room.room_id);
                        let (keep, reconn) = match room.peers.get(&peer_id).map(|p| &p.state) {
                            Some(PeerConnState::MeshConnecting { hello_sent, .. }) => {
                                (same_room && keep_own_dial(&my_id, &peer_id, *hello_sent), false)
                            }
                            Some(PeerConnState::Reconnecting { hello_sent, .. }) => {
                                (same_room && keep_own_dial(&my_id, &peer_id, *hello_sent), true)
                            }
                            Some(PeerConnState::Inviting { .. }) => {
                                (same_room && keep_own_dial(&my_id, &peer_id, false), false)
                            }
                            Some(PeerConnState::Ringing { .. }) => {
                                (same_room && keep_own_dial(&my_id, &peer_id, true), false)
                            }
                            Some(PeerConnState::Connected { .. }) | None => (false, false),
                        };
                        (room.room_id, keep, reconn)
                    }
                    _ => return,
                };
                if keep_ours {
                    tracing::debug!(
                        "glare with {peer_id}: keeping our outgoing connection, closing theirs"
                    );
                    call.close("duplicate connection");
                    return;
                }
                self.send(&call, self.make_hello(Some(our_room), true, Vec::new()));
                if was_reconnecting {
                    self.record_log(LogEvent::Reconnect {
                        peer_id: Some(peer_id.clone()),
                        phase: "resumed".into(),
                        reason: Some("peer redialed".into()),
                        attempt: None,
                    });
                }
                self.connect_room_peer(
                    key,
                    call,
                    Peer {
                        id: peer_id,
                        name: name.clone(),
                    },
                    ticket,
                    if was_reconnecting { "resumed" } else { "mesh" },
                );
                if was_reconnecting {
                    self.shared
                        .notify(NoticeKind::Info, format!("Reconnected to {name}"));
                }
            }
            IncomingDecision::Decline(reason) => {
                let notice = match activity {
                    Activity::Idle => Some(format!("Blocked a call from {name}: {reason}")),
                    Activity::Busy | Activity::InRoom { .. } => {
                        Some(format!("Missed a call from {name} ({reason})"))
                    }
                    Activity::Unavailable => None,
                };
                self.send_and_close(call, Some(Control::Decline { reason }), "declined");
                if let Some(n) = notice {
                    self.shared.notify(NoticeKind::Info, n);
                }
            }
        }
    }

    fn on_ringing_event(&mut self, ev: NetEvent) {
        let Session::Ringing { label, .. } = &self.session else {
            return;
        };
        let label = label.clone();
        match ev {
            NetEvent::Control(Control::Hello {
                version,
                display_name,
                room_id,
                ticket,
                ..
            }) => {
                let Session::Ringing {
                    key, call, target, ..
                } = std::mem::replace(&mut self.session, Session::None)
                else {
                    return;
                };
                if version != PROTOCOL_VERSION {
                    call.close("incompatible version");
                    self.finish(Some((
                        NoticeKind::Error,
                        format!(
                            "{label} uses an incompatible app version (protocol v{version}, we use v{PROTOCOL_VERSION})"
                        ),
                    )));
                    return;
                }
                let id = call.remote_id();
                let name = self.peer_name(&id, &display_name);
                let room_id = room_id.unwrap_or_else(random_id);
                let allow_local = self.allow_local_tickets();
                let best_ticket = clean_ticket_for(&id, ticket, allow_local)
                    .or_else(|| clean_ticket_for(&id, Some(target), allow_local));
                self.enter_room(room_id, Role::Caller, key, call, Peer { id, name }, best_ticket);
            }
            NetEvent::Control(Control::Decline { reason }) => {
                let reason = clean_name(&reason);
                if let Session::Ringing { call, .. } =
                    std::mem::replace(&mut self.session, Session::None)
                {
                    call.close("declined");
                }
                self.finish(Some((
                    NoticeKind::Info,
                    format!("{label} declined the call: {reason}"),
                )));
            }
            NetEvent::Closed { reason } => {
                self.session = Session::None;
                self.finish(None);
                self.shared.notify_detail(
                    NoticeKind::Error,
                    format!(
                        "Call to {label} didn't go through. The connection closed before they answered."
                    ),
                    Some(reason),
                );
            }
            NetEvent::Control(_) => {}
        }
    }

    fn on_room_net(&mut self, key: u64, ev: NetEvent) {
        // Check pending join requests first.
        let pending_id = match &self.session {
            Session::Room(room) => room
                .pending_joins
                .iter()
                .find(|(_, pj)| pj.key == key)
                .map(|(id, _)| id.clone()),
            _ => None,
        };
        if let Some(pid) = pending_id {
            if matches!(ev, NetEvent::Closed { .. } | NetEvent::Control(Control::Bye)) {
                if let Session::Room(room) = &mut self.session
                    && let Some(pj) = room.pending_joins.remove(&pid)
                {
                    pj.call.close("cancelled");
                }
                self.shared.update_call(|c| {
                    c.incoming_joins.retain(|j| j.peer_id != pid);
                });
            }
            return;
        }

        // Locate which peer in the room owns this connection key.
        let peer_id = match &self.session {
            Session::Room(room) => room
                .peers
                .iter()
                .find(|(_, p)| p.state.matches_key(key))
                .map(|(id, _)| id.clone()),
            _ => None,
        };
        let Some(peer_id) = peer_id else {
            return; // stale connection
        };

        let is_connected = matches!(
            &self.session,
            Session::Room(room) if matches!(room.peers.get(&peer_id).map(|p| &p.state), Some(PeerConnState::Connected { .. }))
        );
        if is_connected {
            self.on_connected_peer_event(&peer_id, ev);
        } else {
            self.on_connecting_peer_event(&peer_id, key, ev);
        }
    }

    /// Events for a peer in `Ringing`, `MeshConnecting`, or `Reconnecting` waiting for `Hello`.
    fn on_connecting_peer_event(&mut self, peer_id: &str, key: u64, ev: NetEvent) {
        enum Kind {
            Ringing(String),
            Mesh(String),
            Reconnecting(String, u32),
            Other,
        }
        let kind = match &self.session {
            Session::Room(room) => match room.peers.get(peer_id) {
                Some(p) => match &p.state {
                    PeerConnState::Ringing { .. } => Kind::Ringing(p.name.clone()),
                    PeerConnState::MeshConnecting { .. } => Kind::Mesh(p.name.clone()),
                    PeerConnState::Reconnecting { attempts, .. } => {
                        Kind::Reconnecting(p.name.clone(), *attempts)
                    }
                    _ => Kind::Other,
                },
                None => Kind::Other,
            },
            _ => Kind::Other,
        };

        match ev {
            NetEvent::Control(Control::Hello {
                version,
                display_name,
                ticket,
                ..
            }) => {
                let Some((call, peer_name)) = (match &mut self.session {
                    Session::Room(room) => room.peers.get_mut(peer_id).and_then(|p| {
                        let c = match &mut p.state {
                            PeerConnState::Ringing { key: k, call, .. } if *k == key => {
                                Some(call.clone())
                            }
                            PeerConnState::MeshConnecting { call: slot, .. }
                            | PeerConnState::Reconnecting { call: slot, .. }
                                if slot.as_ref().is_some_and(|(k, _)| *k == key) =>
                            {
                                slot.take().map(|(_, c)| c)
                            }
                            _ => None,
                        };
                        c.map(|c| (c, p.name.clone()))
                    }),
                    _ => None,
                }) else {
                    return;
                };
                if version != PROTOCOL_VERSION {
                    call.close("incompatible version");
                    let msg = format!(
                        "{peer_name} uses an incompatible app version (protocol v{version}, we use v{PROTOCOL_VERSION})"
                    );
                    self.remove_room_peer(
                        peer_id,
                        true,
                        "incompatible version",
                        Some((NoticeKind::Error, msg.clone())),
                        Some((NoticeKind::Error, msg)),
                    );
                    return;
                }
                let name = self.peer_name(peer_id, &display_name);
                let how = match kind {
                    Kind::Ringing(_) => "invited",
                    Kind::Mesh(_) => "mesh",
                    Kind::Reconnecting(_, attempts) => {
                        self.record_log(LogEvent::Reconnect {
                            peer_id: Some(peer_id.to_string()),
                            phase: "resumed".into(),
                            reason: None,
                            attempt: Some(attempts),
                        });
                        "resumed"
                    }
                    Kind::Other => return,
                };
                self.connect_room_peer(
                    key,
                    call,
                    Peer {
                        id: peer_id.to_string(),
                        name: name.clone(),
                    },
                    ticket,
                    how,
                );
                if matches!(kind, Kind::Reconnecting(..)) {
                    self.shared
                        .notify(NoticeKind::Info, format!("Reconnected to {name}"));
                }
            }
            NetEvent::Control(Control::Decline { reason }) => {
                let clean_reason = clean_name(&reason);
                match kind {
                    Kind::Ringing(name) => {
                        let text = format!("{name} declined the invite: {clean_reason}");
                        self.remove_room_peer(
                            peer_id,
                            false,
                            "invite declined",
                            Some((NoticeKind::Info, text.clone())),
                            Some((NoticeKind::Info, text)),
                        );
                    }
                    Kind::Mesh(name) => {
                        if is_transient_mesh_decline(&reason) {
                            tracing::debug!(
                                "mesh dial to {name} transiently declined ({clean_reason}); retrying"
                            );
                            if let Session::Room(room) = &mut self.session
                                && let Some(p) = room.peers.get_mut(peer_id)
                                && let PeerConnState::MeshConnecting {
                                    call, hello_sent, ..
                                } = &mut p.state
                            {
                                if let Some((_, c)) = call.take() {
                                    c.close("transient decline");
                                }
                                *hello_sent = false;
                            }
                            self.schedule_peer_dial(peer_id, REDIAL_BACKOFF);
                        } else {
                            tracing::info!("mesh dial to {name} declined: {clean_reason}");
                            if let Session::Room(room) = &mut self.session
                                && let Some(PeerConnState::MeshConnecting {
                                    introduced_by: Some(sender),
                                    ..
                                }) = room.peers.get(peer_id).map(|p| &p.state)
                            {
                                let sender = sender.clone();
                                room.record_roster_failure(&sender, Instant::now());
                            }
                            self.remove_room_peer(peer_id, true, "mesh declined", None, None);
                        }
                    }
                    Kind::Reconnecting(name, _) => {
                        let text = format!("{name} left the call ({clean_reason})");
                        self.remove_room_peer(
                            peer_id,
                            true,
                            "peer declined reconnect",
                            Some((NoticeKind::Info, text.clone())),
                            Some((
                                NoticeKind::Info,
                                format!("{name} ended the call ({clean_reason})"),
                            )),
                        );
                    }
                    Kind::Other => {}
                }
            }
            NetEvent::Closed { reason } => match kind {
                Kind::Ringing(name) => {
                    let text = format!("Invite to {name} didn't go through.");
                    self.remove_room_peer(peer_id, false, "invite closed", None, None);
                    self.shared
                        .notify_detail(NoticeKind::Error, text, Some(reason));
                }
                Kind::Mesh(_) => {
                    if let Session::Room(room) = &mut self.session
                        && let Some(p) = room.peers.get_mut(peer_id)
                        && let PeerConnState::MeshConnecting {
                            call, hello_sent, ..
                        } = &mut p.state
                    {
                        *call = None;
                        *hello_sent = false;
                    }
                    self.schedule_peer_dial(peer_id, REDIAL_BACKOFF);
                }
                Kind::Reconnecting(_, attempts) => {
                    tracing::info!("redialed connection to {peer_id} closed: {reason}");
                    if let Session::Room(room) = &mut self.session
                        && let Some(p) = room.peers.get_mut(peer_id)
                        && let PeerConnState::Reconnecting {
                            call, hello_sent, ..
                        } = &mut p.state
                    {
                        *call = None;
                        *hello_sent = false;
                    }
                    self.record_log(LogEvent::Reconnect {
                        peer_id: Some(peer_id.to_string()),
                        phase: "redial_failed".into(),
                        reason: Some(reason),
                        attempt: Some(attempts),
                    });
                    self.schedule_peer_dial(peer_id, REDIAL_BACKOFF);
                }
                Kind::Other => {}
            },
            NetEvent::Control(_) => {}
        }
    }

    fn on_connected_peer_event(&mut self, peer_id: &str, ev: NetEvent) {
        match ev {
            NetEvent::Control(msg) => match msg {
                Control::ScreenShareStarted {
                    width,
                    height,
                    fps,
                    audio,
                } => {
                    let (peer_name, already_watching) = match &mut self.session {
                        Session::Room(room) => {
                            let name = room
                                .peers
                                .get(peer_id)
                                .map(|p| p.name.clone())
                                .unwrap_or_else(|| short_id(peer_id));
                            if !room.sharer_order.iter().any(|id| id == peer_id) {
                                room.sharer_order.push(peer_id.to_string());
                            }
                            let watching = room.watched_share.as_deref() == Some(peer_id);
                            if watching {
                                room.media.video(VideoCmd::ResetReceiver);
                                room.media.audio(AudioCmd::EndShareAudio);
                                self.shared.frame.clear();
                                if let Some(call) =
                                    room.peers.get(peer_id).and_then(|p| p.state.connected_call())
                                {
                                    call.set_accept_video(true);
                                    let _ = call.send_control(Control::WatchShare(true));
                                }
                            }
                            (name, watching)
                        }
                        _ => return,
                    };
                    tracing::info!(
                        "{peer_name} started sharing ({width}x{height}@{fps}, audio: {audio})"
                    );
                    self.record_log(LogEvent::RemoteShareStart {
                        peer_id: Some(peer_id.to_string()),
                        width,
                        height,
                        fps,
                        audio,
                    });
                    self.shared.update_call(|c| {
                        if let Some(p) = c.peer_mut(peer_id) {
                            p.remote_share = Some((width, height));
                            p.remote_share_fps = fps;
                        }
                    });
                    if !already_watching {
                        self.reconcile_watched_share();
                    }
                }
                Control::ScreenShareStopped => {
                    if let Session::Room(room) = &mut self.session {
                        room.sharer_order.retain(|id| id != peer_id);
                    }
                    self.record_log(LogEvent::RemoteShareStop {
                        peer_id: Some(peer_id.to_string()),
                    });
                    self.shared.update_call(|c| {
                        if let Some(p) = c.peer_mut(peer_id) {
                            p.remote_share = None;
                            p.remote_share_fps = 0;
                        }
                    });
                    self.reconcile_watched_share();
                }
                Control::WatchShare(watching) => {
                    if let Session::Room(room) = &self.session {
                        room.media.video(VideoCmd::SetPeerWatching {
                            peer_id: peer_id.to_string(),
                            watching,
                        });
                    }
                }
                Control::RequestKeyframe => {
                    if let Session::Room(room) = &self.session {
                        room.media
                            .video(VideoCmd::RequestKeyframe(peer_id.to_string()));
                    }
                }
                Control::VideoDecoders(codecs) => {
                    let list = normalize_decoders(&codecs);
                    let peer_name = match &mut self.session {
                        Session::Room(room) => match room.peers.get_mut(peer_id) {
                            Some(p) => {
                                if let PeerConnState::Connected {
                                    decoders_received, ..
                                } = &mut p.state
                                {
                                    if *decoders_received {
                                        tracing::debug!(
                                            "ignoring duplicate VideoDecoders from {peer_id}"
                                        );
                                        return;
                                    }
                                    *decoders_received = true;
                                }
                                p.name.clone()
                            }
                            None => return,
                        },
                        _ => return,
                    };
                    tracing::info!(codecs = ?list, "{peer_name} can decode");
                    self.record_log(LogEvent::PeerDecoders {
                        peer_id: Some(peer_id.to_string()),
                        codecs: list.iter().map(|c| c.name().to_string()).collect(),
                    });
                    self.shared.update_call(|c| {
                        if let Some(p) = c.peer_mut(peer_id) {
                            p.decoders = list.clone();
                        }
                    });
                    if let Session::Room(room) = &self.session {
                        room.media.video(VideoCmd::PeerDecoders {
                            peer_id: peer_id.to_string(),
                            codecs: list,
                        });
                    }
                }
                Control::Muted(m) => {
                    self.record_log(LogEvent::AudioSettingChanged {
                        source: format!("peer:{peer_id}"),
                        muted: Some(m),
                        deafened: None,
                        denoise: None,
                        output_volume: None,
                        share_volume: None,
                    });
                    self.shared.update_call(|c| {
                        if let Some(p) = c.peer_mut(peer_id) {
                            p.muted = m;
                        }
                    });
                }
                Control::Roster { room_id, members } => {
                    self.on_roster(peer_id, room_id, members);
                }
                Control::Ping(v) => {
                    if let Session::Room(room) = &self.session
                        && let Some(call) =
                            room.peers.get(peer_id).and_then(|p| p.state.connected_call())
                    {
                        let _ = call.send_control(Control::Pong(v));
                    }
                }
                Control::Pong(v) => {
                    let now = self.epoch.elapsed().as_millis() as u64;
                    let rtt = now.saturating_sub(v).min(u32::MAX as u64) as u32;
                    self.shared.update_call(|c| {
                        if let Some(p) = c.peer_mut(peer_id) {
                            p.stats.ping_ms = Some(rtt);
                        }
                    });
                }
                Control::Bye => {
                    if let Session::Room(room) = &mut self.session
                        && let Some(p) = room.peers.get_mut(peer_id)
                        && let PeerConnState::Connected { got_bye, call, .. } = &mut p.state
                    {
                        *got_bye = true;
                        call.close("peer hung up");
                    }
                }
                Control::Hello { .. } | Control::Decline { .. } => {}
            },
            NetEvent::Closed { reason } => {
                let my_id = self.my_id();
                let (got_bye, peer_name) = match &self.session {
                    Session::Room(room) => match room.peers.get(peer_id) {
                        Some(p) => {
                            let bye = matches!(p.state, PeerConnState::Connected { got_bye: true, .. });
                            (bye, self.peer_name(&p.id, &p.name))
                        }
                        None => return,
                    },
                    _ => return,
                };
                tracing::info!("connection to {peer_name} ({peer_id}) closed: {reason}");
                match on_close(got_bye, should_dial_mesh_peer(&my_id, peer_id)) {
                    CloseAction::End => {
                        self.remove_room_peer(
                            peer_id,
                            true,
                            "peer hung up",
                            Some((NoticeKind::Info, format!("{peer_name} left the call"))),
                            Some((NoticeKind::Info, format!("{peer_name} hung up"))),
                        );
                    }
                    action => {
                        let we_dial = action == CloseAction::Redial;
                        let deadline = Instant::now() + RECONNECT_WINDOW;
                        self.record_log(LogEvent::Reconnect {
                            peer_id: Some(peer_id.to_string()),
                            phase: "started".into(),
                            reason: Some(reason),
                            attempt: None,
                        });
                        if let Session::Room(room) = &mut self.session {
                            room.media.remove_peer(peer_id.to_string());
                            room.sharer_order.retain(|id| id != peer_id);
                            if let Some(p) = room.peers.get_mut(peer_id) {
                                p.state = PeerConnState::Reconnecting {
                                    deadline,
                                    redial: None,
                                    call: None,
                                    hello_sent: false,
                                    attempts: 0,
                                    we_dial,
                                };
                            }
                        }
                        self.reconcile_watched_share();
                        let phase = match &self.session {
                            Session::Room(room) => room_phase(&room.statuses()),
                            _ => Phase::InCall,
                        };
                        if matches!(phase, Phase::Reconnecting { .. }) {
                            self.shared.quiet_share_sounds();
                        }
                        self.shared.update(|s| {
                            if let Some(c) = s.call.as_mut()
                                && let Some(p) = c.peer_mut(peer_id)
                            {
                                p.disconnected();
                                p.status = PeerStatus::Reconnecting { deadline };
                            }
                            s.phase = phase;
                        });
                        if we_dial {
                            self.schedule_peer_dial(peer_id, Duration::from_millis(500));
                        }
                    }
                }
            }
        }
    }

    fn on_roster(&mut self, sender_id: &str, room_id: RoomId, members: Vec<PeerMember>) {
        let my_id = self.my_id();
        let allow_local = self.allow_local_tickets();
        let now = Instant::now();
        let new_members = {
            let Session::Room(room) = &mut self.session else {
                return;
            };
            if room.room_id != room_id {
                return;
            }
            room.prune_left_peers(now);
            // Update tickets for known peers if the roster supplies a fresh, verified one.
            for m in members.iter().take(MAX_ROSTER_MEMBERS) {
                if let Some(p) = room.peers.get_mut(&m.id)
                    && p.ticket.is_none()
                    && let Some(t) = clean_ticket_for(&m.id, m.ticket.clone(), allow_local)
                {
                    p.ticket = Some(t);
                }
            }
            if room.roster_sender_throttled(sender_id, now) {
                tracing::warn!(
                    "ignoring new roster peers from {sender_id}: too many failed introductions"
                );
                return;
            }
            let known: Vec<&str> = room.peers.keys().map(String::as_str).collect();
            let left: Vec<&str> = room.left_peers.keys().map(String::as_str).collect();
            reconcile_roster(&my_id, &known, &left, &members, allow_local)
        };

        for m in new_members {
            let name = self.peer_name(&m.id, &m.display_name);
            let delay = mesh_dial_delay(&my_id, &m.id);
            let deadline = now + RECONNECT_WINDOW;
            let vol = match &mut self.session {
                Session::Room(room) => {
                    let vol = room.volume_for(&m.id);
                    room.peers.insert(
                        m.id.clone(),
                        RoomPeer {
                            id: m.id.clone(),
                            name: name.clone(),
                            ticket: m.ticket,
                            state: PeerConnState::MeshConnecting {
                                dial: None,
                                call: None,
                                hello_sent: false,
                                attempts: 0,
                                deadline,
                                introduced_by: Some(sender_id.to_string()),
                            },
                        },
                    );
                    vol
                }
                _ => return,
            };
            self.shared.update_call(|c| {
                let mut info = PeerInfo::new(m.id.clone(), name.clone(), PeerStatus::Connecting);
                info.volume = vol;
                c.peers.push(info);
            });
            tracing::info!("mesh peer discovered via roster: {name} ({}), dialing in {delay:?}", m.id);
            self.schedule_peer_dial(&m.id, delay);
        }
    }

    // ------------------------------------------------------------ timers

    fn on_tick(&mut self) {
        let now = Instant::now();

        let expired: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| now >= p.deadline)
            .map(|(k, _)| *k)
            .collect();
        for k in expired {
            if let Some(p) = self.pending.remove(&k) {
                tracing::info!(
                    "incoming connection from {} sent no hello; closing",
                    p.call.remote_id()
                );
                p.call.close("no hello");
            }
        }

        match &self.session {
            Session::Dialing { since, label, .. } | Session::Ringing { since, label, .. }
                if now - *since >= RING_TIMEOUT =>
            {
                let label = label.clone();
                match std::mem::replace(&mut self.session, Session::None) {
                    Session::Dialing { task, .. } => task.abort(),
                    Session::Ringing { call, .. } => call.close("no answer"),
                    _ => {}
                }
                self.finish(Some((NoticeKind::Info, format!("No answer from {label}"))));
            }
            Session::Incoming { since, .. } if now - *since >= RING_TIMEOUT => {
                if let Session::Incoming { call, peer, .. } =
                    std::mem::replace(&mut self.session, Session::None)
                {
                    self.send_and_close(
                        call,
                        Some(Control::Decline {
                            reason: "no answer".into(),
                        }),
                        "no answer",
                    );
                    self.finish(Some((
                        NoticeKind::Info,
                        format!("Missed call from {}", peer.name),
                    )));
                }
            }
            Session::Room(_) => self.on_room_tick(now),
            _ => {}
        }
    }

    fn on_room_tick(&mut self, now: Instant) {
        let mut expired_joins = Vec::new();
        let mut expired_invites = Vec::new();
        let mut expired_mesh = Vec::new();
        let mut expired_reconn = Vec::new();
        let mut need_redial = Vec::new();
        let mut ping_calls = Vec::new();
        let do_ping = now.saturating_duration_since(self.last_ping) >= Duration::from_secs(1);

        if let Session::Room(room) = &mut self.session {
            room.prune_left_peers(now);
            for (id, pj) in &room.pending_joins {
                if now.saturating_duration_since(pj.since) >= RING_TIMEOUT {
                    expired_joins.push(id.clone());
                }
            }
            for (id, p) in &room.peers {
                match &p.state {
                    PeerConnState::Inviting { since, .. }
                    | PeerConnState::Ringing { since, .. }
                        if now.saturating_duration_since(*since) >= RING_TIMEOUT =>
                    {
                        expired_invites.push((id.clone(), p.name.clone()));
                    }
                    PeerConnState::MeshConnecting { deadline, .. } if now >= *deadline => {
                        expired_mesh.push((id.clone(), p.name.clone()));
                    }
                    PeerConnState::Reconnecting {
                        deadline, attempts, ..
                    } if now >= *deadline => {
                        expired_reconn.push((id.clone(), p.name.clone(), *attempts));
                    }
                    PeerConnState::Reconnecting {
                        we_dial: true,
                        redial: None,
                        call: None,
                        ..
                    } => {
                        need_redial.push(id.clone());
                    }
                    PeerConnState::Connected { call, .. } if do_ping => {
                        ping_calls.push(call.clone());
                    }
                    _ => {}
                }
            }
        }

        if do_ping && !ping_calls.is_empty() {
            self.last_ping = now;
            let stamp = self.epoch.elapsed().as_millis() as u64;
            for call in ping_calls {
                let _ = call.send_control(Control::Ping(stamp));
            }
        }

        for id in expired_joins {
            if let Session::Room(room) = &mut self.session
                && let Some(pj) = room.pending_joins.remove(&id)
            {
                self.send_and_close(
                    pj.call,
                    Some(Control::Decline {
                        reason: "no answer".into(),
                    }),
                    "no answer",
                );
                self.shared.update_call(|c| {
                    c.incoming_joins.retain(|j| j.peer_id != id);
                });
            }
        }

        for (id, name) in expired_invites {
            let text = format!("No answer from {name}");
            self.remove_room_peer(
                &id,
                false,
                "invite timed out",
                Some((NoticeKind::Info, text.clone())),
                Some((NoticeKind::Info, text)),
            );
        }

        for (id, name) in expired_mesh {
            tracing::info!("mesh connect to {name} ({id}) timed out");
            if let Session::Room(room) = &mut self.session
                && let Some(PeerConnState::MeshConnecting {
                    introduced_by: Some(sender),
                    ..
                }) = room.peers.get(&id).map(|p| &p.state)
            {
                let sender = sender.clone();
                room.record_roster_failure(&sender, now);
            }
            self.remove_room_peer(
                &id,
                true,
                "mesh connect timed out",
                Some((NoticeKind::Info, format!("Couldn't connect to {name}"))),
                Some((NoticeKind::Error, format!("Couldn't connect to {name}"))),
            );
        }

        for (id, name, attempts) in expired_reconn {
            self.record_log(LogEvent::Reconnect {
                peer_id: Some(id.clone()),
                phase: "gave_up".into(),
                reason: Some("reconnect window expired".into()),
                attempt: Some(attempts),
            });
            let text = format!("Lost the connection to {name}");
            self.remove_room_peer(
                &id,
                true,
                "reconnect timed out",
                Some((NoticeKind::Info, text.clone())),
                Some((NoticeKind::Error, text)),
            );
        }

        for id in need_redial {
            self.schedule_peer_dial(&id, REDIAL_BACKOFF);
        }

        self.sync_room_phase();
    }
}
