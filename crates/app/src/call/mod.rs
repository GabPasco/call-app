//! The call controller: owns the network node, the current call and its media
//! pipelines, and exposes a command channel plus a shared state snapshot to the UI.
//!
//! Threads:
//! * The controller itself is one async task on the tokio runtime ([`controller`]).
//! * Each call's [`call_net::NetEvent`]s are forwarded asynchronously via a lightweight
//!   tokio task (`Call::next_event`), using zero OS threads per peer.
//! * Media (audio engine, screen sharer, video receiver, bitrate control) runs on one
//!   audio and one video thread per call ([`media`]), however many people are in it;
//!   they also drain everyone's incoming audio/video channels.
//! * The UI only sends [`Command`]s and reads [`UiState`] / the latest video frame.

mod controller;
pub mod logic;
mod media;

pub(crate) use controller::random_id;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use call_net::PathKind;
use call_proto::MAX_ROOM_SIZE;
use call_video::{CaptureSource, DecodedFrame, VideoCodec};
use tokio::sync::mpsc;

use crate::call_log::CallLogConfig;
use crate::config::{Config, ConfigStore};
use crate::sounds::{CallSounds, SoundDigest};

/// Where the app is in the call lifecycle.
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    /// Binding the network node.
    Starting,
    /// The node could not start; the UI offers a retry.
    Failed {
        error: String,
    },
    /// Online and ready; calls are accepted in the background.
    Idle,
    /// We dialed someone. `ringing` is false while connecting, true once the
    /// connection is up and we wait for them to answer.
    /// `peer_id` is the dial target, used to seed the avatar color.
    Outgoing {
        peer_label: String,
        peer_id: String,
        ringing: bool,
        since: Instant,
    },
    /// Someone is calling us and waits for Answer / Decline.
    Incoming {
        peer_name: String,
        peer_id: String,
        /// Names of the others already in the call we are invited to. Empty for a 1:1 call.
        room_peers: Vec<String>,
    },
    InCall,
    /// Every connection dropped; trying to restore them until `deadline`.
    Reconnecting {
        deadline: Instant,
    },
}

impl Phase {
    pub fn is_in_call(&self) -> bool {
        matches!(self, Phase::InCall | Phase::Reconnecting { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Error,
}

/// A message for the user ("Call ended: …", errors).
#[derive(Debug, Clone)]
pub struct Notice {
    pub text: String,
    /// Technical detail (e.g. the raw network error), shown on demand.
    pub detail: Option<String>,
    pub kind: NoticeKind,
    pub at: Instant,
}

/// Numbers for the in-call stats overlay. Refreshed about once per second.
#[derive(Debug, Clone, Default)]
pub struct CallStats {
    pub path: PathKind,
    /// QUIC's RTT estimate.
    pub rtt_ms: u32,
    /// Our own Ping/Pong round trip.
    pub ping_ms: Option<u32>,
    /// Packet loss over the last second, percent.
    pub loss_pct: f32,
    pub sent_kbps: u32,
    pub recv_kbps: u32,
    /// Outgoing video (while sharing).
    pub video_send_kbps: u32,
    pub video_send_fps: u32,
    /// Bitrate controller targets (while sharing).
    pub video_target_kbps: u32,
    pub video_target_fps: u32,
    /// Codec and encoder of our share, e.g. "AV1 · NVIDIA AV1 Encoder MFT".
    pub video_encoder: Option<String>,
    /// Incoming video.
    pub video_recv_kbps: u32,
    pub video_recv_fps: u32,
    pub frames_dropped: u64,
    pub jitter_buffer_ms: u32,
    pub packets_lost: u64,
    pub packets_late: u64,
}

/// How far along the connection to someone in the call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerStatus {
    /// We invited them; their device isn't reached yet.
    Inviting,
    /// We invited them; it rings at their end.
    Ringing,
    /// Someone else let them in (or us): connecting directly.
    Connecting,
    Connected,
    /// The connection dropped; trying to restore it until `deadline`.
    Reconnecting { deadline: Instant },
}

/// Link numbers for one person, refreshed about once per second.
#[derive(Debug, Clone, Copy, Default)]
pub struct PeerStats {
    pub path: PathKind,
    pub rtt_ms: u32,
    /// Our own Ping/Pong round trip.
    pub ping_ms: Option<u32>,
    /// Packet loss over the last second, percent.
    pub loss_pct: f32,
    pub sent_kbps: u32,
    pub recv_kbps: u32,
}

/// Someone else in the call.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub id: String,
    pub name: String,
    pub status: PeerStatus,
    pub muted: bool,
    /// How loud they are right now (0–1), before `volume`.
    pub audio_level: f32,
    /// Playback volume for this person (0–2).
    pub volume: f32,
    /// They share their screen at this resolution.
    pub remote_share: Option<(u32, u32)>,
    /// Target frame rate announced for their share.
    pub remote_share_fps: u32,
    /// Codecs they can decode (H.264 until announced).
    pub decoders: Vec<VideoCodec>,
    pub stats: PeerStats,
}

impl PeerInfo {
    pub fn new(id: String, name: String, status: PeerStatus) -> Self {
        Self {
            id,
            name,
            status,
            muted: false,
            audio_level: 0.0,
            volume: 1.0,
            remote_share: None,
            remote_share_fps: 0,
            decoders: vec![VideoCodec::H264],
            stats: PeerStats::default(),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.status == PeerStatus::Connected
    }

    /// Forget what belonged to a connection that dropped.
    fn disconnected(&mut self) {
        self.muted = false;
        self.audio_level = 0.0;
        self.remote_share = None;
        self.remote_share_fps = 0;
        self.stats = PeerStats::default();
    }
}

/// Someone calling us while we are in a call, waiting to be let in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingJoinInfo {
    pub peer_id: String,
    pub peer_name: String,
}

/// Everything the UI shows about the current call.
#[derive(Debug, Clone)]
pub struct CallInfo {
    /// Everyone else, in the order they came in. One entry in a 1:1 call.
    pub peers: Vec<PeerInfo>,
    /// Whose screen share we watch (a peer id).
    pub watched_share: Option<String>,
    /// People asking to join.
    pub incoming_joins: Vec<IncomingJoinInfo>,
    pub started: Instant,
    pub muted: bool,
    pub deafened: bool,
    /// Name of the source we share, if sharing.
    pub sharing: Option<String>,
    /// The capture source currently shared (used to pre-select when switching).
    pub sharing_source: Option<CaptureSource>,
    /// Encoded output resolution of our active share.
    pub sharing_resolution: Option<(u32, u32)>,
    /// Target frame rate of our active share.
    pub sharing_fps: u32,
    /// Our share includes the sound of what is shared.
    pub sharing_audio: bool,
    /// How many people watch our share.
    pub share_watchers: usize,
    /// A share is being started (picker closed, capture not running yet).
    pub share_starting: bool,
    pub input_level: f32,
    pub output_level: f32,
    /// Set when the audio pipeline failed; the call continues without it.
    pub audio_error: Option<String>,
    /// Path to this call's JSONL diagnostic log, if call logging is enabled.
    pub log_path: Option<PathBuf>,
    /// The call as a whole: totals for bandwidth, the worst link for the rest.
    pub stats: CallStats,
}

impl CallInfo {
    /// A call with one person, just connected.
    pub fn new(peer_name: String, peer_id: String, muted: bool) -> Self {
        Self {
            peers: vec![PeerInfo::new(peer_id, peer_name, PeerStatus::Connected)],
            watched_share: None,
            incoming_joins: Vec::new(),
            started: Instant::now(),
            muted,
            deafened: false,
            sharing: None,
            sharing_source: None,
            sharing_resolution: None,
            sharing_fps: 0,
            sharing_audio: false,
            share_watchers: 0,
            share_starting: false,
            input_level: 0.0,
            output_level: 0.0,
            audio_error: None,
            log_path: None,
            stats: CallStats::default(),
        }
    }

    pub fn peer(&self, id: &str) -> Option<&PeerInfo> {
        self.peers.iter().find(|p| p.id == id)
    }

    pub fn peer_mut(&mut self, id: &str) -> Option<&mut PeerInfo> {
        self.peers.iter_mut().find(|p| p.id == id)
    }

    /// More than one other person, counting those still being invited.
    pub fn is_group(&self) -> bool {
        self.peers.len() > 1
    }

    /// People in the call, ourselves included.
    pub fn size(&self) -> usize {
        self.peers.len() + 1
    }

    pub fn is_full(&self) -> bool {
        self.size() >= MAX_ROOM_SIZE
    }

    /// Who the call is with: "Bob", or "Bob, Carol +2" in a group.
    pub fn title(&self) -> String {
        let names: Vec<&str> = self.peers.iter().map(|p| p.name.as_str()).collect();
        logic::join_names(&names, 2)
    }

    /// People sharing their screen.
    pub fn sharers(&self) -> impl Iterator<Item = &PeerInfo> {
        self.peers.iter().filter(|p| p.remote_share.is_some())
    }

    /// The person whose share we watch, while they share.
    pub fn watched(&self) -> Option<&PeerInfo> {
        self.peer(self.watched_share.as_deref()?)
            .filter(|p| p.remote_share.is_some())
    }

    /// Resolution of the share we watch.
    pub fn watched_size(&self) -> Option<(u32, u32)> {
        self.watched()?.remote_share
    }

    /// Codecs everyone connected can decode: what our share may use.
    pub fn common_decoders(&self) -> Vec<VideoCodec> {
        VideoCodec::PREFERENCE
            .into_iter()
            .filter(|c| {
                *c == VideoCodec::H264
                    || self
                        .peers
                        .iter()
                        .filter(|p| p.is_connected())
                        .all(|p| p.decoders.contains(c))
            })
            .collect()
    }

    /// Our share is over (or never started).
    fn clear_sharing(&mut self) {
        self.share_starting = false;
        self.sharing = None;
        self.sharing_source = None;
        self.sharing_resolution = None;
        self.sharing_fps = 0;
        self.sharing_audio = false;
        self.share_watchers = 0;
    }
}

/// Snapshot shared between the controller and the UI.
#[derive(Debug, Clone)]
pub struct UiState {
    pub phase: Phase,
    /// Our public id, once the node is up.
    pub my_id: Option<String>,
    /// Our invite ticket, once known (fetched in the background after binding).
    pub ticket: Option<String>,
    /// Why the ticket isn't available yet, if creating it failed.
    pub ticket_error: Option<String>,
    /// Present while connected, reconnecting, and briefly after.
    pub call: Option<CallInfo>,
    pub notice: Option<Notice>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            phase: Phase::Starting,
            my_id: None,
            ticket: None,
            ticket_error: None,
            call: None,
            notice: None,
        }
    }
}

/// Requests from the UI (or the CLI) to the controller.
#[derive(Debug, Clone)]
pub enum Command {
    /// Call a ticket or a public id. `label` is what to show while calling.
    Dial {
        target: String,
        label: String,
    },
    /// Cancel an outgoing call.
    Cancel,
    Accept,
    Decline,
    /// Leave the call. The others stay in it.
    HangUp,
    /// Invite someone into the current call, by ticket or public id.
    InvitePeer {
        target: String,
        label: String,
    },
    /// Let someone who called us during the call in, by peer id.
    AcceptJoin(String),
    DeclineJoin(String),
    /// Watch this person's screen share, or none.
    WatchShare(Option<String>),
    /// Playback volume for one person (0–2).
    SetPeerVolume {
        peer_id: String,
        volume: f32,
    },
    SetMuted(bool),
    SetDeafened(bool),
    StartShare(CaptureSource),
    StopShare,
    /// Re-read screen-sharing settings from config and apply them live if currently sharing.
    ApplyShareSettings,
    /// Ask the share we watch for a fresh keyframe.
    RequestKeyframe,
    /// Re-read audio settings (denoise, volumes) from the config and apply them live.
    ApplyAudioSettings,
    /// Restart the audio engine with the configured devices (device changed mid-call).
    RestartAudio,
    /// Retry binding the node after a failure.
    Retry,
    /// Hang up, close the node and stop.
    Shutdown,
}

/// The most recent decoded remote frame. The UI takes it, so each frame is uploaded once.
///
/// Tagged with a monotonic `generation` bumped whenever the watched remote sharer changes,
/// so stale frames decoded from a previous sharer during the async switch window are
/// dropped rather than shown under the new sharer's name.
#[derive(Clone, Default)]
pub struct FrameSlot(Arc<Mutex<FrameSlotInner>>);

#[derive(Default)]
struct FrameSlotInner {
    generation: u64,
    frame: Option<DecodedFrame>,
}

impl FrameSlot {
    /// Store `frame` only if `generation` matches the slot's current watched-sharer generation.
    pub fn put_for(&self, generation: u64, frame: DecodedFrame) -> bool {
        let mut inner = lock(&self.0);
        if inner.generation != generation {
            return false;
        }
        inner.frame = Some(frame);
        true
    }

    /// Bump the watched-sharer generation and clear any buffered frame. Returns the new generation.
    pub fn advance_generation(&self) -> u64 {
        let mut inner = lock(&self.0);
        inner.generation = inner.generation.wrapping_add(1);
        inner.frame = None;
        inner.generation
    }

    pub fn take(&self) -> Option<DecodedFrame> {
        lock(&self.0).frame.take()
    }

    pub fn clear(&self) {
        lock(&self.0).frame = None;
    }
}

pub type RepaintFn = Arc<dyn Fn() + Send + Sync>;

/// State and resources shared by the controller, media thread and UI.
#[derive(Clone)]
pub struct Shared {
    pub state: Arc<Mutex<UiState>>,
    pub config: Arc<Mutex<Config>>,
    pub store: ConfigStore,
    pub log_config: CallLogConfig,
    pub frame: FrameSlot,
    /// Chat service handle. Detached (does nothing) until [`Shared::with_chat`].
    pub chat: crate::chat::ChatHandle,
    repaint: RepaintFn,
    /// Ringtone and cues, driven by state changes in [`Shared::update`]. `None` in
    /// the headless CLI.
    sounds: Option<Arc<CallSounds>>,
}

impl Shared {
    pub fn new(
        config: Config,
        store: ConfigStore,
        log_config: CallLogConfig,
        repaint: RepaintFn,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(UiState::default())),
            config: Arc::new(Mutex::new(config)),
            store,
            log_config,
            frame: FrameSlot::default(),
            chat: crate::chat::ChatHandle::detached(),
            repaint,
            sounds: None,
        }
    }

    /// Turn on the ringtone and sound cues (the GUI does; the CLI stays silent).
    pub fn with_sounds(mut self) -> Self {
        self.sounds = CallSounds::start(self.config.clone()).map(Arc::new);
        self
    }

    /// Start the chat service on `rt`, keeping its data in `dir` (the GUI does; the CLI
    /// has no chat). Call it last: the service gets a copy of `self`.
    pub fn with_chat(mut self, rt: &tokio::runtime::Handle, dir: PathBuf) -> Self {
        self.chat = crate::chat::ChatHandle::start(rt, self.clone(), dir);
        self
    }

    /// A chat message arrived. Silent while deafened, like the other cues.
    pub fn play_message_sound(&self) {
        let deafened = self.state().call.as_ref().is_some_and(|c| c.deafened);
        if let Some(s) = self.sounds.as_ref().filter(|_| !deafened) {
            s.message();
        }
    }

    /// A connection dropped or is being resumed: its shares stop and restart without
    /// share cues.
    pub fn quiet_share_sounds(&self) {
        if let Some(s) = &self.sounds {
            s.quiet_shares();
        }
    }

    /// The app is closing: stop any ringtone/ringback and play no further cues.
    pub fn silence_sounds(&self) {
        if let Some(s) = &self.sounds {
            s.silence();
        }
    }

    pub fn repaint(&self) {
        (self.repaint)();
    }

    pub fn state(&self) -> MutexGuard<'_, UiState> {
        lock(&self.state)
    }

    pub fn snapshot(&self) -> UiState {
        self.state().clone()
    }

    pub fn config(&self) -> MutexGuard<'_, Config> {
        lock(&self.config)
    }

    /// Mutate state and request a repaint.
    pub fn update(&self, f: impl FnOnce(&mut UiState)) {
        {
            let mut s = self.state();
            match &self.sounds {
                Some(sounds) => {
                    let before = SoundDigest::of(&s);
                    f(&mut s);
                    // Under the state lock so cues keep the order of the changes.
                    // Non-blocking: only a channel send.
                    sounds.on_change(before, SoundDigest::of(&s));
                }
                None => f(&mut s),
            }
            self.chat.follow_call(&s);
        }
        self.repaint();
    }

    /// Mutate the current call's info, if any.
    pub fn update_call(&self, f: impl FnOnce(&mut CallInfo)) {
        self.update(|s| {
            if let Some(c) = s.call.as_mut() {
                f(c);
            }
        });
    }

    pub fn notify(&self, kind: NoticeKind, text: impl Into<String>) {
        self.notify_detail(kind, text, None);
    }

    /// Like [`Shared::notify`], with technical detail the user can reveal.
    pub fn notify_detail(&self, kind: NoticeKind, text: impl Into<String>, detail: Option<String>) {
        let text = text.into();
        let extra = detail
            .as_deref()
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        match kind {
            NoticeKind::Info => tracing::info!("{text}{extra}"),
            NoticeKind::Error => tracing::warn!("{text}{extra}"),
        }
        self.update(|s| {
            s.notice = Some(Notice {
                text,
                detail,
                kind,
                at: Instant::now(),
            })
        });
    }

    /// Change the config and save it. Errors are reported as a notice.
    pub fn edit_config(&self, f: impl FnOnce(&mut Config)) {
        let snapshot = {
            let mut cfg = self.config();
            f(&mut cfg);
            cfg.clone()
        };
        self.chat.config_changed();
        if let Err(e) = self.store.save(&snapshot) {
            self.notify_detail(
                NoticeKind::Error,
                "Couldn't save your settings. Changes work for now but may be lost when you close the app.",
                Some(format!("{e:#}")),
            );
        }
    }
}

/// Lock a mutex, recovering from poisoning (a panicked holder must not take the app down).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The UI's handle to a running controller.
#[derive(Clone)]
pub struct ControllerHandle {
    tx: mpsc::UnboundedSender<Command>,
    pub shared: Shared,
    done: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
}

impl ControllerHandle {
    /// Spawn the controller on `rt`. It starts binding the node immediately.
    pub fn spawn(rt: &tokio::runtime::Handle, shared: Shared) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let ctl = controller::Controller::new(shared.clone(), rx);
        rt.spawn(async move {
            ctl.run().await;
            let _ = done_tx.send(());
        });
        Self {
            tx,
            shared,
            done: Arc::new(Mutex::new(Some(done_rx))),
        }
    }

    /// A handle with no controller behind it, so UI tests can draw any state.
    /// Commands go nowhere.
    #[cfg(test)]
    pub fn detached(shared: Shared) -> Self {
        Self {
            tx: mpsc::unbounded_channel().0,
            shared,
            done: Arc::default(),
        }
    }

    pub fn send(&self, cmd: Command) {
        if self.tx.send(cmd).is_err() {
            tracing::warn!("controller is not running");
        }
    }

    /// Ask the controller to hang up and shut down, waiting at most `timeout`.
    pub fn shutdown(&self, timeout: Duration) {
        self.send(Command::Shutdown);
        if let Some(rx) = lock(&self.done).take() {
            let _ = rx.recv_timeout(timeout);
        }
    }
}
