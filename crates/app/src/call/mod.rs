//! The call controller: owns the network node, the current call and its media
//! pipelines, and exposes a command channel plus a shared state snapshot to the UI.
//!
//! Threads:
//! * The controller itself is one async task on the tokio runtime ([`controller`]).
//! * Each call's [`call_net::NetEvent`]s are pumped from their crossbeam channel into the
//!   controller by a small forwarding thread.
//! * Media (audio engine, screen sharer, video receiver, bitrate control) runs on one
//!   dedicated thread per connected call ([`media`]), which also drains the
//!   incoming audio/video channels.
//! * The UI only sends [`Command`]s and reads [`UiState`] / the latest video frame.

mod controller;
pub mod logic;
mod media;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use call_net::PathKind;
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
    /// Someone is calling us and waits for Accept / Decline.
    Incoming {
        peer_name: String,
        peer_id: String,
    },
    InCall,
    /// The connection dropped; trying to restore it until `deadline`.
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

/// Everything the UI shows about the current call.
#[derive(Debug, Clone)]
pub struct CallInfo {
    pub peer_name: String,
    pub peer_id: String,
    pub started: Instant,
    pub muted: bool,
    pub deafened: bool,
    pub peer_muted: bool,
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
    /// A share is being started (picker closed, capture not running yet).
    pub share_starting: bool,
    /// The peer shares its screen at this resolution.
    pub remote_share: Option<(u32, u32)>,
    /// Target frame rate announced by the peer for its share.
    pub remote_share_fps: u32,
    /// Whether the peer announced audio along with its share.
    pub remote_share_audio: bool,
    /// Codecs the peer can decode (once announced).
    pub peer_decoders: Vec<VideoCodec>,
    pub input_level: f32,
    pub output_level: f32,
    /// Set when the audio pipeline failed; the call continues without it.
    pub audio_error: Option<String>,
    /// Path to this call's JSONL diagnostic log, if call logging is enabled.
    pub log_path: Option<PathBuf>,
    pub stats: CallStats,
}

impl CallInfo {
    pub fn new(peer_name: String, peer_id: String, muted: bool) -> Self {
        Self {
            peer_name,
            peer_id,
            started: Instant::now(),
            muted,
            deafened: false,
            peer_muted: false,
            sharing: None,
            sharing_source: None,
            sharing_resolution: None,
            sharing_fps: 0,
            sharing_audio: false,
            share_starting: false,
            remote_share: None,
            remote_share_fps: 0,
            remote_share_audio: false,
            peer_decoders: vec![VideoCodec::H264],
            input_level: 0.0,
            output_level: 0.0,
            audio_error: None,
            log_path: None,
            stats: CallStats::default(),
        }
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
    HangUp,
    SetMuted(bool),
    SetDeafened(bool),
    StartShare(CaptureSource),
    StopShare,
    /// Re-read screen-sharing settings from config and apply them live if currently sharing.
    ApplyShareSettings,
    /// Ask the peer's active share for a fresh keyframe.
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
#[derive(Clone, Default)]
pub struct FrameSlot(Arc<Mutex<Option<DecodedFrame>>>);

impl FrameSlot {
    pub fn put(&self, frame: DecodedFrame) {
        *lock(&self.0) = Some(frame);
    }

    pub fn take(&self) -> Option<DecodedFrame> {
        lock(&self.0).take()
    }

    pub fn clear(&self) {
        *lock(&self.0) = None;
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
            repaint,
            sounds: None,
        }
    }

    /// Turn on the ringtone and sound cues (the GUI does; the CLI stays silent).
    pub fn with_sounds(mut self) -> Self {
        self.sounds = CallSounds::start(self.config.clone()).map(Arc::new);
        self
    }

    /// The connection is being resumed: its shares restart without share cues.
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
