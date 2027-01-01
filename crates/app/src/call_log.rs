//! Low-overhead structured call diagnostic logging (JSON Lines / `.jsonl`).
//!
//! Each call produces one self-contained `.jsonl` file containing:
//! * `call_start`: environment, codecs, audio/share configuration, peer identity.
//! * Lifecycle & state events: audio device setup/restarts/errors, mute/denoise/volume
//!   changes, screen-share start/stop/errors, bitrate target changes, keyframe requests,
//!   reconnect transitions, and forwarded `WARN`/`ERROR` logs from `call_*` crates.
//! * `sample` (1 Hz): unified snapshot of QUIC transport, voice audio (jitter, PLC/FEC,
//!   ring underruns/overruns), shared audio (TX/RX), and screen-share video (TX/RX).
//! * `call_end`: call-wide summary counters (accurate across reconnects and restarts).
//!
//! Performance invariants:
//! * Callers never serialize JSON or touch disk; they push events onto a bounded
//!   non-blocking channel (`try_send`). Full queues drop events and count them rather
//!   than stalling UI, Tokio, audio, or video threads.
//! * A single dedicated OS thread (`call-log`) serializes into a buffered file writer
//!   with lazy flushing and bounded disk retention.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use call_audio::AudioDeviceInfo;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded, select};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use tracing::field::{Field, Visit};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context as LayerContext, Filter};
use tracing_subscriber::registry::LookupSpan;

use crate::config::sanitize_profile;

/// Bounded event channel capacity between callers and the background writer thread.
const CHANNEL_CAP: usize = 512;
/// File write buffer size.
const WRITE_BUF_BYTES: usize = 16 * 1024;
/// Periodic flush cadence during a call.
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
/// Grace window after `Finish` to let media threads emit final `ShareStop` / sample events.
const DRAIN_GRACE: Duration = Duration::from_millis(if cfg!(test) { 10_000 } else { 500 });
/// Maximum number of retained `call-*.jsonl` files in the log directory.
const MAX_LOG_FILES: usize = 25;
/// Maximum total size of retained previous `call-*.jsonl` files in the log directory (50 MiB).
const MAX_TOTAL_BYTES: u64 = 50 * 1024 * 1024;
/// Maximum size of a single call log file before pausing further sample writes (10 MiB).
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Prefix and suffix identifying managed call log files.
const LOG_PREFIX: &str = "call-";
const LOG_EXT: &str = ".jsonl";

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static SINK_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Read by every thread that warns, several at once; written when a call starts or ends.
static ACTIVE_SINK: OnceLock<RwLock<Option<(u64, CallLogHandle)>>> = OnceLock::new();

fn active_sink() -> &'static RwLock<Option<(u64, CallLogHandle)>> {
    ACTIVE_SINK.get_or_init(|| RwLock::new(None))
}

/// Configuration for where and whether call logs are written.
#[derive(Debug, Clone)]
pub struct CallLogConfig {
    pub dir: PathBuf,
    pub profile: Option<String>,
    /// Disables call logging regardless of `Config::call_logging` (`--no-call-log`).
    pub force_disabled: bool,
}

impl CallLogConfig {
    pub fn resolve(
        profile: Option<&str>,
        dir_override: Option<PathBuf>,
        force_disabled: bool,
    ) -> Result<Self> {
        let dir = match dir_override
            .or_else(|| std::env::var_os("CALL_APP_LOG_DIR").filter(|s| !s.is_empty()).map(PathBuf::from))
        {
            Some(d) => d,
            None => default_log_dir(profile)?,
        };
        Ok(Self {
            dir,
            profile: profile
                .map(sanitize_profile)
                .filter(|p| !p.is_empty()),
            force_disabled,
        })
    }

    pub fn enabled_for(&self, config_enabled: bool) -> bool {
        !self.force_disabled && config_enabled
    }
}

/// Platform local data directory for call logs (`logs`, or `logs-<profile>`).
pub fn default_log_dir(profile: Option<&str>) -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "call-app")
        .context("could not determine the log directory")?;
    Ok(dirs.data_local_dir().join(log_dir_name(profile)))
}

fn log_dir_name(profile: Option<&str>) -> String {
    match profile.map(sanitize_profile).filter(|p| !p.is_empty()) {
        Some(p) => format!("logs-{p}"),
        None => "logs".to_string(),
    }
}

// ---------------------------------------------------------------- schema

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceLogInfo {
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: String,
    pub buffer_size: String,
}

impl From<&AudioDeviceInfo> for DeviceLogInfo {
    fn from(d: &AudioDeviceInfo) -> Self {
        Self {
            name: d.name.clone(),
            sample_rate: d.sample_rate,
            channels: d.channels,
            sample_format: d.sample_format.clone(),
            buffer_size: d.buffer_size.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioConfigSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_device: Option<String>,
    pub denoise: bool,
    pub output_volume: f32,
    pub share_volume: f32,
    pub muted: bool,
    #[serde(default)]
    pub deafened: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareConfigSnapshot {
    pub max_resolution: String,
    pub fps: u32,
    pub share_audio: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareAudioTxSample {
    pub tx_packets: u64,
    pub tx_kbps: u32,
    pub silence_padded_frames: u64,
    pub backlog_drops: u64,
    pub reopens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareAudioRxSample {
    pub active: bool,
    pub jitter_buffered_ms: u32,
    pub jitter_target_ms: u32,
    pub rx_packets: u64,
    pub rx_kbps: u32,
    pub packets_lost: u64,
    pub packets_late: u64,
    pub packets_dropped: u64,
    pub resets: u64,
    pub fec_recovered: u64,
    pub plc_frames: u64,
    pub silence_frames: u64,
    pub compressed_frames: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetSample {
    pub path: String,
    pub rtt_ms: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ping_ms: Option<u32>,
    pub loss_pct: f32,
    pub sent_kbps: u32,
    pub recv_kbps: u32,
    pub cwnd: u64,
    pub sent_packets_delta: u64,
    pub lost_packets_delta: u64,
    pub audio_tx_dropped: u64,
    pub audio_rx_dropped: u64,
    pub video_tx_queued_dropped: u64,
    pub video_tx_inflight_reset: u64,
    #[serde(default)]
    pub video_tx_inflight_reset_late: u64,
    #[serde(default)]
    pub video_tx_inflight_reset_backlog: u64,
    #[serde(default)]
    pub video_tx_inflight_reset_keyframe: u64,
    pub video_rx_reset: u64,
    pub video_rx_dropped: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioSample {
    pub input_level: f32,
    pub output_level: f32,
    pub muted: bool,
    #[serde(default)]
    pub deafened: bool,
    pub peer_muted: bool,
    pub jitter_buffer_ms: u32,
    pub jitter_buffered_ms: u32,
    pub jitter_target_ms: u32,
    pub output_ring_ms: u32,
    pub output_callback_frames: u32,
    pub tx_packets: u64,
    pub tx_kbps: u32,
    pub rx_packets: u64,
    pub rx_kbps: u32,
    pub packets_lost: u64,
    pub packets_late: u64,
    pub packets_dropped: u64,
    pub jitter_resets: u64,
    pub fec_recovered: u64,
    pub plc_frames: u64,
    pub silence_frames: u64,
    pub compressed_frames: u64,
    pub input_overruns: u64,
    pub output_underruns: u64,
    pub capture_backlog_drops: u64,
    pub incoming_queue_drops: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_rx: Option<ShareAudioRxSample>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoTxSample {
    pub fps: u32,
    pub kbps: u32,
    pub target_kbps: u32,
    pub target_fps: u32,
    pub captured_frames: u64,
    pub capture_dropped: u64,
    pub encoded_frames: u64,
    pub keyframes: u64,
    pub capturing: bool,
    pub net_dropped: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watchers: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_audio_tx: Option<ShareAudioTxSample>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoRxSample {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decoder: Option<String>,
    pub received_frames: u64,
    pub decoded_frames: u64,
    pub keyframes_decoded: u64,
    pub stale_frames: u64,
    pub queue_dropped: u64,
    pub decode_errors: u64,
    /// Decoders replaced because a call into them never returned.
    #[serde(default)]
    pub decoder_stalls: u64,
    pub keyframe_requests: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerNetSample {
    pub peer_id: String,
    pub path: String,
    pub rtt_ms: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ping_ms: Option<u32>,
    pub loss_pct: f32,
    pub sent_kbps: u32,
    pub recv_kbps: u32,
    pub watching_our_share: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallSample {
    pub net: NetSample,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<PeerNetSample>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioSample>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_tx: Option<VideoTxSample>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_rx: Option<VideoRxSample>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CallSummary {
    pub avg_rtt_ms: u32,
    pub max_rtt_ms: u32,
    pub max_loss_pct: f32,
    pub direct_samples: u64,
    pub relay_samples: u64,
    pub max_jitter_buffer_ms: u32,
    pub audio_packets_lost: u64,
    pub audio_packets_late: u64,
    pub audio_packets_dropped: u64,
    pub audio_plc_frames: u64,
    pub audio_fec_recovered: u64,
    pub audio_output_underruns: u64,
    pub audio_input_overruns: u64,
    pub video_tx_frames: u64,
    pub video_tx_capture_dropped: u64,
    pub video_tx_net_dropped: u64,
    pub video_rx_frames: u64,
    pub video_rx_decode_errors: u64,
    #[serde(default)]
    pub video_rx_decoder_stalls: u64,
    pub video_rx_keyframe_requests: u64,
    pub warn_count: u64,
    pub error_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallStartInfo {
    pub app_version: String,
    pub protocol_version: u16,
    pub os: String,
    pub arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_id: Option<String>,
    pub peer_id: String,
    pub peer_name: String,
    pub audio_config: AudioConfigSnapshot,
    pub share_config: ShareConfigSnapshot,
    pub encodable_codecs: Vec<String>,
    pub decodable_codecs: Vec<String>,
    pub has_hardware_encoder: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LogEvent {
    CallStart(Box<CallStartInfo>),
    AudioStarted {
        restarted: bool,
        has_input: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<DeviceLogInfo>,
        output: DeviceLogInfo,
        denoise: bool,
        muted: bool,
        #[serde(default)]
        deafened: bool,
        output_volume: f32,
        share_volume: f32,
    },
    AudioStopped {
        reason: String,
        tx_packets: u64,
        rx_packets: u64,
        packets_lost: u64,
        packets_late: u64,
        packets_dropped: u64,
        fec_recovered: u64,
        plc_frames: u64,
        input_overruns: u64,
        output_underruns: u64,
    },
    AudioError {
        error: String,
    },
    AudioSettingChanged {
        source: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        muted: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        deafened: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        denoise: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_volume: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        share_volume: Option<f32>,
    },
    PeerJoined {
        peer_id: String,
        peer_name: String,
        how: String,
    },
    PeerLeft {
        peer_id: String,
        peer_name: String,
        reason: String,
    },
    WatchedShareChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_name: Option<String>,
    },
    PeerDecoders {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_id: Option<String>,
        codecs: Vec<String>,
    },
    ShareStart {
        source_name: String,
        source_kind: String,
        width: u32,
        height: u32,
        requested_fps: u32,
        start_bitrate_kbps: u32,
        max_bitrate_kbps: u32,
        codec: String,
        encoder: String,
        hardware: bool,
        with_audio: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        audio_target: Option<String>,
    },
    ShareError {
        component: String,
        source_name: String,
        error: String,
    },
    ShareStop {
        reason: String,
        captured_frames: u64,
        dropped_frames: u64,
        encoded_frames: u64,
        keyframes: u64,
        encoded_bytes: u64,
        capturing: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        share_audio: Option<ShareAudioTxSample>,
    },
    BitrateChange {
        link_target_kbps: u32,
        video_target_kbps: u32,
        target_fps: u32,
        rtt_ms: u32,
        loss_pct: f32,
        dropped_frames_delta: u64,
    },
    RemoteShareStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_id: Option<String>,
        width: u32,
        height: u32,
        fps: u32,
        audio: bool,
    },
    RemoteShareStop {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_id: Option<String>,
    },
    KeyframeRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_id: Option<String>,
        direction: String,
    },
    Reconnect {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_id: Option<String>,
        phase: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        attempt: Option<u32>,
    },
    /// Voice to this peer started or stopped being sent twice because of packet loss.
    VoiceCopies {
        peer_id: String,
        on: bool,
        loss_pct: f32,
    },
    Sample(Box<CallSample>),
    Log {
        level: String,
        target: String,
        message: String,
    },
    CallEnd {
        reason: String,
        duration_ms: u64,
        samples: u64,
        reconnects: u32,
        dropped_log_events: u64,
        truncated: bool,
        summary: CallSummary,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct LogEnvelope {
    ts: String,
    elapsed_ms: u64,
    #[serde(flatten)]
    event: LogEvent,
}

// ---------------------------------------------------------------- session & handle

/// Internal counter-source generations attached to [`RecordMsg`] (not serialized to JSONL).
/// Non-zero values key each [`MonotonicSum`] so trailing samples from a tearing-down
/// media/audio/share instance never double-count after a reconnect or restart.
#[derive(Debug, Clone, Copy, Default)]
pub struct CounterGens {
    pub media: u64,
    pub audio: u64,
    pub share: u64,
}

struct RecordMsg {
    at: SystemTime,
    elapsed_ms: u64,
    gens: CounterGens,
    event: LogEvent,
}

struct FinishMsg {
    at: SystemTime,
    elapsed_ms: u64,
    reason: String,
    done: Option<oneshot::Sender<()>>,
}

/// Lightweight, non-blocking handle for recording events into the active call log.
#[derive(Clone)]
pub struct CallLogHandle {
    tx: Sender<RecordMsg>,
    started: Instant,
    dropped: Arc<AtomicU64>,
}

impl CallLogHandle {
    /// Enqueue `event` without blocking. Drops the event if the bounded channel is full.
    pub fn record(&self, event: LogEvent) {
        self.record_with_gens(event, CounterGens::default());
    }

    /// Enqueue `event` tagged with counter-source generations for reconnect/restart-safe summaries.
    pub fn record_with_gens(&self, event: LogEvent, gens: CounterGens) {
        let msg = RecordMsg {
            at: SystemTime::now(),
            elapsed_ms: self.started.elapsed().as_millis() as u64,
            gens,
            event,
        };
        if let Err(TrySendError::Full(_)) = self.tx.try_send(msg) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Owns the active call log file and background writer thread for one logical call.
pub struct CallLogSession {
    session_id: u64,
    handle: Option<CallLogHandle>,
    finish_tx: Option<Sender<FinishMsg>>,
    path: Arc<PathBuf>,
    started: Instant,
}

impl CallLogSession {
    /// Start a new call log file in `dir` and spawn its dedicated writer thread.
    /// Filesystem creation and retention pruning run on the background `call-log` thread
    /// so the caller (e.g. Tokio controller) never blocks on disk I/O.
    pub fn start(dir: &Path, start: CallStartInfo) -> Result<Self> {
        Self::start_with_options(
            dir,
            start,
            MAX_LOG_FILES,
            MAX_TOTAL_BYTES,
            MAX_FILE_BYTES,
            true,
        )
    }

    fn start_with_options(
        dir: &Path,
        start: CallStartInfo,
        max_files: usize,
        max_total_bytes: u64,
        max_file_bytes: u64,
        register_tracing_sink: bool,
    ) -> Result<Self> {
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now();
        let stamp = format_utc_filename(now);
        let pid = std::process::id();
        let file_name = format!("{LOG_PREFIX}{stamp}-{session_id:04}-{pid}{LOG_EXT}");
        let path = Arc::new(dir.join(file_name));
        let dir_owned = dir.to_path_buf();

        let (event_tx, event_rx) = bounded(CHANNEL_CAP);
        let (finish_tx, finish_rx) = bounded(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let started = Instant::now();
        let handle = CallLogHandle {
            tx: event_tx,
            started,
            dropped: dropped.clone(),
        };

        let writer_path = path.clone();
        thread::Builder::new()
            .name("call-log".into())
            .spawn(move || {
                run_writer(
                    dir_owned,
                    writer_path,
                    event_rx,
                    finish_rx,
                    dropped,
                    max_files,
                    max_total_bytes,
                    max_file_bytes,
                );
            })
            .context("spawning call-log writer thread")?;

        handle.record(LogEvent::CallStart(Box::new(start)));
        if register_tracing_sink {
            register_active_sink(session_id, handle.clone());
        }

        Ok(Self {
            session_id,
            handle: Some(handle),
            finish_tx: Some(finish_tx),
            path,
            started,
        })
    }

    pub fn handle(&self) -> Option<CallLogHandle> {
        self.handle.clone()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn record(&self, event: LogEvent) {
        if let Some(handle) = &self.handle {
            handle.record(event);
        }
    }

    /// Finish the call log asynchronously (never blocks the caller).
    pub fn finish(&mut self, reason: impl Into<String>) {
        let _ = self.send_finish(reason.into(), false);
    }

    /// Finish the call log and return a oneshot that resolves once remaining media events
    /// are drained and `call_end` is flushed to disk.
    pub fn finish_and_flush(&mut self, reason: impl Into<String>) -> Option<oneshot::Receiver<()>> {
        self.send_finish(reason.into(), true)
    }

    fn send_finish(&mut self, reason: String, wait: bool) -> Option<oneshot::Receiver<()>> {
        let finish_tx = self.finish_tx.take()?;
        unregister_active_sink(self.session_id);
        let (done_tx, done_rx) = if wait {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let msg = FinishMsg {
            at: SystemTime::now(),
            elapsed_ms: self.started.elapsed().as_millis() as u64,
            reason,
            done: done_tx,
        };
        // Enqueue FinishMsg BEFORE dropping our event sender so the writer cannot observe
        // event_rx disconnection while finish_rx is still empty.
        let sent = finish_tx.try_send(msg).is_ok();
        // Drop our event sender so the writer knows when all media handles have also exited.
        self.handle = None;
        if !sent {
            return None;
        }
        done_rx
    }
}

impl Drop for CallLogSession {
    fn drop(&mut self) {
        if self.finish_tx.is_some() {
            self.finish("call ended");
        }
    }
}

fn register_active_sink(session_id: u64, handle: CallLogHandle) {
    if let Ok(mut guard) = active_sink().write() {
        *guard = Some((session_id, handle));
        SINK_ACTIVE.store(true, Ordering::Release);
    }
}

fn unregister_active_sink(session_id: u64) {
    let ours = |sink: &Option<(u64, CallLogHandle)>| {
        sink.as_ref().is_some_and(|(id, _)| *id == session_id)
    };
    // Look first: taking it for writing makes others lose what they warn of meanwhile.
    if !active_sink().read().is_ok_and(|guard| ours(&guard)) {
        return;
    }
    if let Ok(mut guard) = active_sink().write()
        && ours(&guard)
    {
        *guard = None;
        SINK_ACTIVE.store(false, Ordering::Release);
    }
}

// ---------------------------------------------------------------- writer thread

#[derive(Default)]
struct MonotonicSum {
    /// Baseline for untagged (`gen == 0`) events (e.g. direct unit tests).
    untagged_last: Option<u64>,
    /// Per-generation high-water mark so interleaved/trailing teardown samples never double-count.
    by_gen: Vec<(u64, u64)>,
    total: u64,
}

impl MonotonicSum {
    fn observe(&mut self, generation: u64, cur: u64) {
        if generation == 0 {
            let delta = match self.untagged_last {
                Some(prev) if cur >= prev => cur - prev,
                Some(_) => cur, // counter reset after reconnect or restart
                None => cur,
            };
            self.total += delta;
            self.untagged_last = Some(cur);
            return;
        }
        if let Some((_, prev)) = self.by_gen.iter_mut().find(|(g, _)| *g == generation) {
            if cur > *prev {
                self.total += cur - *prev;
                *prev = cur;
            }
        } else {
            self.total += cur;
            if self.by_gen.len() >= 16 {
                self.by_gen.remove(0);
            }
            self.by_gen.push((generation, cur));
        }
    }

    fn reset_untagged(&mut self) {
        self.untagged_last = None;
    }
}

#[derive(Default)]
struct SummaryBuilder {
    samples: u64,
    rtt_sum: u64,
    rtt_samples: u64,
    max_rtt_ms: u32,
    max_loss_pct: f32,
    direct_samples: u64,
    relay_samples: u64,
    max_jitter_buffer_ms: u32,
    audio_packets_lost: MonotonicSum,
    audio_packets_late: MonotonicSum,
    audio_packets_dropped: MonotonicSum,
    audio_plc_frames: MonotonicSum,
    audio_fec_recovered: MonotonicSum,
    audio_output_underruns: MonotonicSum,
    audio_input_overruns: MonotonicSum,
    video_tx_frames: MonotonicSum,
    video_tx_capture_dropped: MonotonicSum,
    video_tx_net_dropped: MonotonicSum,
    video_rx_frames: MonotonicSum,
    video_rx_decode_errors: MonotonicSum,
    video_rx_decoder_stalls: MonotonicSum,
    video_rx_keyframe_requests: MonotonicSum,
    reconnects: u32,
    warn_count: u64,
    error_count: u64,
}

impl SummaryBuilder {
    fn observe(&mut self, event: &LogEvent, gens: CounterGens) {
        match event {
            LogEvent::Sample(s) => {
                self.samples += 1;
                if s.net.rtt_ms > 0 {
                    self.rtt_sum += u64::from(s.net.rtt_ms);
                    self.rtt_samples += 1;
                    self.max_rtt_ms = self.max_rtt_ms.max(s.net.rtt_ms);
                }
                if s.net.loss_pct > self.max_loss_pct {
                    self.max_loss_pct = s.net.loss_pct;
                }
                match s.net.path.as_str() {
                    "direct" => self.direct_samples += 1,
                    "relay" => self.relay_samples += 1,
                    _ => {}
                }
                if let Some(a) = &s.audio {
                    self.max_jitter_buffer_ms = self.max_jitter_buffer_ms.max(a.jitter_buffer_ms);
                    self.audio_packets_lost.observe(gens.audio, a.packets_lost);
                    self.audio_packets_late.observe(gens.audio, a.packets_late);
                    self.audio_packets_dropped
                        .observe(gens.audio, a.packets_dropped);
                    self.audio_plc_frames.observe(gens.audio, a.plc_frames);
                    self.audio_fec_recovered
                        .observe(gens.audio, a.fec_recovered);
                    self.audio_output_underruns
                        .observe(gens.audio, a.output_underruns);
                    self.audio_input_overruns
                        .observe(gens.audio, a.input_overruns);
                }
                if let Some(v) = &s.video_tx {
                    self.video_tx_frames.observe(gens.share, v.encoded_frames);
                    self.video_tx_capture_dropped
                        .observe(gens.share, v.capture_dropped);
                    self.video_tx_net_dropped.observe(gens.media, v.net_dropped);
                }
                if let Some(v) = &s.video_rx {
                    self.video_rx_frames.observe(gens.media, v.decoded_frames);
                    self.video_rx_decode_errors
                        .observe(gens.media, v.decode_errors);
                    self.video_rx_decoder_stalls
                        .observe(gens.media, v.decoder_stalls);
                    self.video_rx_keyframe_requests
                        .observe(gens.media, v.keyframe_requests);
                }
            }
            LogEvent::AudioStarted { .. } => {
                self.audio_packets_lost.reset_untagged();
                self.audio_packets_late.reset_untagged();
                self.audio_packets_dropped.reset_untagged();
                self.audio_plc_frames.reset_untagged();
                self.audio_fec_recovered.reset_untagged();
                self.audio_output_underruns.reset_untagged();
                self.audio_input_overruns.reset_untagged();
            }
            LogEvent::AudioStopped {
                packets_lost,
                packets_late,
                packets_dropped,
                fec_recovered,
                plc_frames,
                input_overruns,
                output_underruns,
                ..
            } => {
                self.audio_packets_lost.observe(gens.audio, *packets_lost);
                self.audio_packets_late.observe(gens.audio, *packets_late);
                self.audio_packets_dropped
                    .observe(gens.audio, *packets_dropped);
                self.audio_fec_recovered.observe(gens.audio, *fec_recovered);
                self.audio_plc_frames.observe(gens.audio, *plc_frames);
                self.audio_input_overruns
                    .observe(gens.audio, *input_overruns);
                self.audio_output_underruns
                    .observe(gens.audio, *output_underruns);
            }
            LogEvent::ShareStart { .. } => {
                self.video_tx_frames.reset_untagged();
                self.video_tx_capture_dropped.reset_untagged();
            }
            LogEvent::ShareStop {
                encoded_frames,
                dropped_frames,
                ..
            } => {
                self.video_tx_frames.observe(gens.share, *encoded_frames);
                self.video_tx_capture_dropped
                    .observe(gens.share, *dropped_frames);
            }
            LogEvent::Reconnect { phase, .. } => {
                if phase == "started" {
                    self.reconnects += 1;
                }
                if phase == "started" || phase == "resumed" {
                    self.audio_packets_lost.reset_untagged();
                    self.audio_packets_late.reset_untagged();
                    self.audio_packets_dropped.reset_untagged();
                    self.audio_plc_frames.reset_untagged();
                    self.audio_fec_recovered.reset_untagged();
                    self.audio_output_underruns.reset_untagged();
                    self.audio_input_overruns.reset_untagged();
                    self.video_tx_frames.reset_untagged();
                    self.video_tx_capture_dropped.reset_untagged();
                    self.video_tx_net_dropped.reset_untagged();
                    self.video_rx_frames.reset_untagged();
                    self.video_rx_decode_errors.reset_untagged();
                    self.video_rx_decoder_stalls.reset_untagged();
                    self.video_rx_keyframe_requests.reset_untagged();
                }
            }
            LogEvent::Log { level, .. } => match level.as_str() {
                "warn" => self.warn_count += 1,
                "error" => self.error_count += 1,
                _ => {}
            },
            LogEvent::AudioError { .. } | LogEvent::ShareError { .. } => {
                self.error_count += 1;
            }
            _ => {}
        }
    }

    fn build(&self) -> CallSummary {
        let avg_rtt_ms = self
            .rtt_sum
            .checked_div(self.rtt_samples)
            .map_or(0, |v| v.min(u64::from(u32::MAX)) as u32);
        CallSummary {
            avg_rtt_ms,
            max_rtt_ms: self.max_rtt_ms,
            max_loss_pct: round1(self.max_loss_pct),
            direct_samples: self.direct_samples,
            relay_samples: self.relay_samples,
            max_jitter_buffer_ms: self.max_jitter_buffer_ms,
            audio_packets_lost: self.audio_packets_lost.total,
            audio_packets_late: self.audio_packets_late.total,
            audio_packets_dropped: self.audio_packets_dropped.total,
            audio_plc_frames: self.audio_plc_frames.total,
            audio_fec_recovered: self.audio_fec_recovered.total,
            audio_output_underruns: self.audio_output_underruns.total,
            audio_input_overruns: self.audio_input_overruns.total,
            video_tx_frames: self.video_tx_frames.total,
            video_tx_capture_dropped: self.video_tx_capture_dropped.total,
            video_tx_net_dropped: self.video_tx_net_dropped.total,
            video_rx_frames: self.video_rx_frames.total,
            video_rx_decode_errors: self.video_rx_decode_errors.total,
            video_rx_decoder_stalls: self.video_rx_decoder_stalls.total,
            video_rx_keyframe_requests: self.video_rx_keyframe_requests.total,
            warn_count: self.warn_count,
            error_count: self.error_count,
        }
    }
}

struct LogWriter {
    writer: BufWriter<File>,
    summary: SummaryBuilder,
    bytes_written: u64,
    max_file_bytes: u64,
    truncated: bool,
    dirty: bool,
    last_flush: Instant,
    last_elapsed_ms: u64,
}

impl LogWriter {
    fn new(file: File, max_file_bytes: u64) -> Self {
        Self {
            writer: BufWriter::with_capacity(WRITE_BUF_BYTES, file),
            summary: SummaryBuilder::default(),
            bytes_written: 0,
            max_file_bytes,
            truncated: false,
            dirty: false,
            last_flush: Instant::now(),
            last_elapsed_ms: 0,
        }
    }

    fn write_envelope(&mut self, env: &LogEnvelope) -> std::io::Result<()> {
        let line = serde_json::to_string(env)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.bytes_written += line.len() as u64 + 1;
        Ok(())
    }

    fn handle_record(&mut self, rec: RecordMsg) {
        self.last_elapsed_ms = self.last_elapsed_ms.max(rec.elapsed_ms);
        self.summary.observe(&rec.event, rec.gens);
        if !self.truncated {
            let env = LogEnvelope {
                ts: format_utc_iso(rec.at),
                elapsed_ms: rec.elapsed_ms,
                event: rec.event,
            };
            if self.write_envelope(&env).is_ok() {
                self.dirty = true;
                if self.bytes_written >= self.max_file_bytes {
                    self.truncated = true;
                }
            }
        }
        if self.dirty && self.last_flush.elapsed() >= FLUSH_INTERVAL {
            self.flush_if_dirty();
        }
    }

    fn flush_if_dirty(&mut self) {
        if self.dirty {
            let _ = self.writer.flush();
            self.dirty = false;
            self.last_flush = Instant::now();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_writer(
    dir: PathBuf,
    path: Arc<PathBuf>,
    event_rx: Receiver<RecordMsg>,
    finish_rx: Receiver<FinishMsg>,
    dropped: Arc<AtomicU64>,
    max_files: usize,
    max_total_bytes: u64,
    max_file_bytes: u64,
) {
    if let Err(e) = fs::create_dir_all(&dir) {
        tracing::warn!(
            target: "call_app::call_log",
            "could not create call log dir {}: {e}",
            dir.display()
        );
        return;
    }
    let file = match File::create(&*path) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(
                target: "call_app::call_log",
                "could not create call log {}: {e}",
                path.display()
            );
            return;
        }
    };
    prune_old_logs(&dir, &path, max_files, max_total_bytes);

    let mut state = LogWriter::new(file, max_file_bytes);

    let finish = loop {
        select! {
            recv(event_rx) -> msg => match msg {
                Ok(rec) => state.handle_record(rec),
                Err(_) => {
                    // All event senders dropped: check whether FinishMsg is already waiting.
                    break finish_rx.try_recv().ok();
                }
            },
            recv(finish_rx) -> fin => match fin {
                Ok(f) => break Some(f),
                Err(_) => break None,
            },
            default(FLUSH_INTERVAL) => state.flush_if_dirty(),
        }
    };

    // Drain any already-queued events plus trailing media teardown events (`ShareStop`,
    // final sample) until media threads drop their handles or the grace deadline expires.
    let deadline = Instant::now() + DRAIN_GRACE;
    loop {
        while let Ok(rec) = event_rx.try_recv() {
            state.handle_record(rec);
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        match event_rx.recv_timeout(rem) {
            Ok(rec) => state.handle_record(rec),
            Err(RecvTimeoutError::Disconnected | RecvTimeoutError::Timeout) => break,
        }
    }

    let (end_at, end_elapsed, reason, done) = match finish {
        Some(f) => (
            f.at,
            f.elapsed_ms.max(state.last_elapsed_ms),
            f.reason,
            f.done,
        ),
        None => (
            SystemTime::now(),
            state.last_elapsed_ms,
            "disconnected".into(),
            None,
        ),
    };
    let end = LogEnvelope {
        ts: format_utc_iso(end_at),
        elapsed_ms: end_elapsed,
        event: LogEvent::CallEnd {
            reason,
            duration_ms: end_elapsed,
            samples: state.summary.samples,
            reconnects: state.summary.reconnects,
            dropped_log_events: dropped.load(Ordering::Relaxed),
            truncated: state.truncated,
            summary: state.summary.build(),
        },
    };
    let _ = state.write_envelope(&end);
    let _ = state.writer.flush();
    if let Some(tx) = done {
        let _ = tx.send(());
    }
}

/// Prune oldest managed `call-*.jsonl` files beyond `max_files` or `max_total_bytes`.
fn prune_old_logs(dir: &Path, keep_path: &Path, max_files: usize, max_total_bytes: u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(String, PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep_path {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(LOG_PREFIX) || !name.ends_with(LOG_EXT) {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        files.push((name.to_string(), path, size));
    }
    // Filenames start with UTC timestamp `call-YYYYMMDD-HHMMSS-...`, so descending = newest first.
    files.sort_by(|a, b| b.0.cmp(&a.0));

    let keep_others = max_files.saturating_sub(1);
    let mut total = 0u64;
    for (idx, (_, path, size)) in files.into_iter().enumerate() {
        let over_count = idx >= keep_others;
        let over_size = total.saturating_add(size) > max_total_bytes;
        if over_count || over_size {
            let _ = fs::remove_file(path);
        } else {
            total = total.saturating_add(size);
        }
    }
}

// ---------------------------------------------------------------- tracing forwarding layer

/// Per-layer filter for [`CallLogTracingLayer`]. Using `Filter` (instead of overriding
/// `Layer::enabled`) ensures sibling console layers keep receiving all events normally.
struct CallLogTracingFilter;

impl<S: Subscriber> Filter<S> for CallLogTracingFilter {
    fn callsite_enabled(&self, metadata: &'static Metadata<'static>) -> Interest {
        if is_forwarded_metadata(metadata) {
            Interest::sometimes()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>, _ctx: &LayerContext<'_, S>) -> bool {
        SINK_ACTIVE.load(Ordering::Relaxed) && is_forwarded_metadata(metadata)
    }
}

struct CallLogTracingLayer;

impl<S: Subscriber> Layer<S> for CallLogTracingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: LayerContext<'_, S>) {
        if !SINK_ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        let meta = event.metadata();
        if !is_forwarded_metadata(meta) {
            return;
        }
        let Ok(guard) = active_sink().try_read() else {
            return;
        };
        let Some((_, handle)) = guard.as_ref() else {
            return;
        };
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let level = match *meta.level() {
            Level::ERROR => "error",
            _ => "warn",
        };
        handle.record(LogEvent::Log {
            level: level.to_string(),
            target: meta.target().to_string(),
            message: visitor.finish(),
        });
    }
}

/// Per-layer filtered tracing layer that forwards `WARN`/`ERROR` events from `call_*`
/// crates into the active call log without suppressing sibling layers.
pub fn tracing_layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    CallLogTracingLayer.with_filter(CallLogTracingFilter)
}

fn is_forwarded_metadata(meta: &Metadata<'_>) -> bool {
    matches!(*meta.level(), Level::ERROR | Level::WARN)
        && meta.target().starts_with("call_")
        && !meta.target().starts_with("call_app::call_log")
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
    fields: String,
}

impl MessageVisitor {
    fn finish(mut self) -> String {
        if self.message.is_empty() {
            self.fields
        } else if self.fields.is_empty() {
            self.message
        } else {
            let _ = write!(self.message, " ({})", self.fields);
            self.message
        }
    }

    fn push_field(&mut self, name: &str, value: &str) {
        if name == "message" {
            self.message = value.to_string();
        } else {
            if !self.fields.is_empty() {
                self.fields.push_str(", ");
            }
            let _ = write!(self.fields, "{name}={value}");
        }
    }
}

impl Visit for MessageVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push_field(field.name(), value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.push_field(field.name(), &format!("{value:?}"));
    }
}

// ---------------------------------------------------------------- log inspection (`call-app logs`)

/// Metadata extracted from a saved `call-*.jsonl` file (first + last line only).
#[derive(Debug, Clone)]
pub struct LogFileSummary {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub started_ts: Option<String>,
    pub role: Option<String>,
    pub peer_name: Option<String>,
    pub peer_id: Option<String>,
    pub end_reason: Option<String>,
    pub duration_ms: Option<u64>,
    pub summary: Option<CallSummary>,
}

/// List recent call logs in `dir`, newest first, up to `limit`.
pub fn list_logs(dir: &Path, limit: usize) -> Result<Vec<LogFileSummary>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut files: Vec<(String, PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(LOG_PREFIX) || !name.ends_with(LOG_EXT) {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        files.push((name.to_string(), path, size));
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.truncate(limit);

    Ok(files
        .into_iter()
        .map(|(_, path, size_bytes)| summarize_log_file(path, size_bytes))
        .collect())
}

fn summarize_log_file(path: PathBuf, size_bytes: u64) -> LogFileSummary {
    let mut out = LogFileSummary {
        path: path.clone(),
        size_bytes,
        started_ts: None,
        role: None,
        peer_name: None,
        peer_id: None,
        end_reason: None,
        duration_ms: None,
        summary: None,
    };
    let Ok(mut file) = File::open(&path) else {
        return out;
    };
    let mut first_line = String::new();
    {
        let mut reader = BufReader::new(&file);
        let _ = reader.read_line(&mut first_line);
    }
    if let Ok(env) = serde_json::from_str::<LogEnvelope>(first_line.trim()) {
        out.started_ts = Some(env.ts);
        if let LogEvent::CallStart(start) = env.event {
            out.role = Some(start.role);
            out.peer_name = Some(start.peer_name);
            out.peer_id = Some(start.peer_id);
        }
    }
    if let Some(last_line) = read_last_line(&mut file, size_bytes)
        && let Ok(env) = serde_json::from_str::<LogEnvelope>(last_line.trim())
        && let LogEvent::CallEnd {
            reason,
            duration_ms,
            summary,
            ..
        } = env.event
    {
        out.end_reason = Some(reason);
        out.duration_ms = Some(duration_ms);
        out.summary = Some(summary);
    }
    out
}

/// Read the last non-empty line of a file by scanning at most the trailing 16 KiB.
fn read_last_line(file: &mut File, size_bytes: u64) -> Option<String> {
    if size_bytes == 0 {
        return None;
    }
    let tail = size_bytes.min(16 * 1024);
    file.seek(SeekFrom::Start(size_bytes - tail)).ok()?;
    let mut buf = Vec::with_capacity(tail as usize);
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    text.lines().rev().find(|l| !l.trim().is_empty()).map(str::to_string)
}

// ---------------------------------------------------------------- formatting helpers

pub fn round1(v: f32) -> f32 {
    if v.is_finite() {
        (v * 10.0).round() / 10.0
    } else {
        0.0
    }
}

pub fn round3(v: f32) -> f32 {
    if v.is_finite() {
        (v * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

/// Derive a deterministic, one-way log correlation tag from a [`call_proto::RoomId`].
///
/// The raw `RoomId` is a bearer secret that authorizes silent `JoinMesh` entry, so
/// diagnostic logs record only the first 8 bytes of `SHA-256("call-log-room-id:" || id)`
/// (16 lowercase hex chars). Every participant in the same room logs the same tag
/// without leaking the secret if a log file is shared.
pub fn format_room_id(id: &call_proto::RoomId) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"call-log-room-id:");
    hasher.update(id);
    let digest = hasher.finalize();
    let mut s = String::with_capacity(16);
    for b in &digest[..8] {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Format a `SystemTime` as ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_utc_iso(t: SystemTime) -> String {
    let (y, m, d, hh, mm, ss, ms) = split_utc(t);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{ms:03}Z")
}

/// Format a `SystemTime` as a filename-safe UTC stamp with milliseconds (`YYYYMMDD-HHMMSSmmm`).
pub fn format_utc_filename(t: SystemTime) -> String {
    let (y, m, d, hh, mm, ss, ms) = split_utc(t);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}{ms:03}")
}

fn split_utc(t: SystemTime) -> (i32, u32, u32, u32, u32, u32, u32) {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs();
    let ms = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let rem = (total_secs % 86_400) as u32;
    let (y, m, d) = civil_from_days(days);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    (y, m, d, hh, mm, ss, ms)
}

/// Howard Hinnant's algorithm: days since 1970-01-01 → `(year, month, day)`.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y as i32, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// There is one sink for the whole process, so tests that use it take turns.
    static SINK_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("call-app-log-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn dummy_start() -> CallStartInfo {
        CallStartInfo {
            app_version: "0.2.0".into(),
            protocol_version: 2,
            os: "windows".into(),
            arch: "x86_64".into(),
            profile: Some("test".into()),
            role: "caller".into(),
            room_id: Some(format_room_id(&[
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
            ])),
            local_id: Some("local123".into()),
            peer_id: "peer456".into(),
            peer_name: "Bob".into(),
            audio_config: AudioConfigSnapshot {
                input_device: None,
                output_device: None,
                denoise: true,
                output_volume: 1.0,
                share_volume: 1.0,
                muted: false,
                deafened: false,
            },
            share_config: ShareConfigSnapshot {
                max_resolution: "1080p".into(),
                fps: 60,
                share_audio: true,
            },
            encodable_codecs: vec!["AV1".into(), "H.264".into()],
            decodable_codecs: vec!["AV1".into(), "H.264".into()],
            has_hardware_encoder: true,
        }
    }

    fn dummy_sample(rtt_ms: u32, lost: u64, underruns: u64, vtx: u64) -> CallSample {
        CallSample {
            net: NetSample {
                path: "direct".into(),
                rtt_ms,
                ping_ms: Some(rtt_ms + 2),
                loss_pct: 1.5,
                sent_kbps: 2500,
                recv_kbps: 100,
                cwnd: 65536,
                sent_packets_delta: 200,
                lost_packets_delta: 3,
                audio_tx_dropped: 0,
                audio_rx_dropped: 0,
                video_tx_queued_dropped: 0,
                video_tx_inflight_reset: 1,
                video_tx_inflight_reset_late: 1,
                video_tx_inflight_reset_backlog: 0,
                video_tx_inflight_reset_keyframe: 0,
                video_rx_reset: 0,
                video_rx_dropped: 0,
            },
            peers: Vec::new(),
            audio: Some(AudioSample {
                input_level: 0.25,
                output_level: 0.1,
                muted: false,
                deafened: false,
                peer_muted: false,
                jitter_buffer_ms: 65,
                jitter_buffered_ms: 40,
                jitter_target_ms: 40,
                output_ring_ms: 25,
                output_callback_frames: 480,
                tx_packets: 50,
                tx_kbps: 32,
                rx_packets: 50,
                rx_kbps: 32,
                packets_lost: lost,
                packets_late: 1,
                packets_dropped: 0,
                jitter_resets: 0,
                fec_recovered: 1,
                plc_frames: 2,
                silence_frames: 0,
                compressed_frames: 0,
                input_overruns: 0,
                output_underruns: underruns,
                capture_backlog_drops: 0,
                incoming_queue_drops: 0,
                share_rx: None,
            }),
            video_tx: Some(VideoTxSample {
                fps: 60,
                kbps: 2400,
                target_kbps: 2500,
                target_fps: 60,
                captured_frames: vtx,
                capture_dropped: 1,
                encoded_frames: vtx,
                keyframes: 1,
                capturing: true,
                net_dropped: 1,
                watchers: Some(1),
                share_audio_tx: None,
            }),
            video_rx: None,
        }
    }

    #[test]
    fn utc_formatting_epoch_and_leap_day() {
        assert_eq!(format_utc_iso(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_utc_filename(UNIX_EPOCH), "19700101-000000000");
        // 2024-02-29T12:34:56.789Z = 19782 days * 86400 + 12*3600 + 34*60 + 56 = 1709210096 s
        let leap = UNIX_EPOCH + Duration::new(1_709_210_096, 789_000_000);
        assert_eq!(format_utc_iso(leap), "2024-02-29T12:34:56.789Z");
        assert_eq!(format_utc_filename(leap), "20240229-123456789");
    }

    #[test]
    fn writes_valid_jsonl_and_summarizes_across_reconnect() {
        let dir = temp_dir("roundtrip");
        let mut session = CallLogSession::start_with_options(
            &dir,
            dummy_start(),
            MAX_LOG_FILES,
            MAX_TOTAL_BYTES,
            MAX_FILE_BYTES,
            false,
        )
        .unwrap();
        let path = session.path().to_path_buf();

        session.record(LogEvent::Sample(Box::new(dummy_sample(20, 2, 1, 60))));
        session.record(LogEvent::Reconnect {
            peer_id: None,
            phase: "started".into(),
            reason: Some("timed out".into()),
            attempt: None,
        });
        // Counters reset after reconnect (1 < 2, 0 < 1, 30 < 60): summary must add, not underflow.
        session.record(LogEvent::Sample(Box::new(dummy_sample(40, 1, 2, 30))));
        session.record(LogEvent::Log {
            level: "warn".into(),
            target: "call_audio::engine".into(),
            message: "test warning".into(),
        });

        let rx = session.finish_and_flush("hung up").unwrap();
        rx.blocking_recv().unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 6, "start + 2 samples + reconnect + log + end");
        let parsed: Vec<LogEnvelope> = lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(matches!(parsed[0].event, LogEvent::CallStart(_)));
        match &parsed[5].event {
            LogEvent::CallEnd {
                reason,
                samples,
                reconnects,
                dropped_log_events,
                truncated,
                summary,
                ..
            } => {
                assert_eq!(reason, "hung up");
                assert_eq!(*samples, 2);
                assert_eq!(*reconnects, 1);
                assert_eq!(*dropped_log_events, 0);
                assert!(!truncated);
                assert_eq!(summary.avg_rtt_ms, 30);
                assert_eq!(summary.max_rtt_ms, 40);
                assert_eq!(summary.direct_samples, 2);
                assert_eq!(summary.audio_packets_lost, 3);
                assert_eq!(summary.audio_output_underruns, 3);
                assert_eq!(summary.video_tx_frames, 90);
                assert_eq!(summary.warn_count, 1);
            }
            other => panic!("expected CallEnd, got {other:?}"),
        }

        let listed = list_logs(&dir, 10).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].peer_name.as_deref(), Some("Bob"));
        assert_eq!(listed[0].end_reason.as_deref(), Some("hung up"));
        assert_eq!(listed[0].summary.as_ref().unwrap().audio_packets_lost, 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prunes_old_logs_by_count_and_size() {
        let dir = temp_dir("prune");
        for i in 1..=5 {
            let p = dir.join(format!("call-2026010{i}-000000-1-{i}.jsonl"));
            fs::write(&p, vec![b'x'; 100]).unwrap();
        }
        let keep = dir.join("call-20260109-000000-1-9.jsonl");
        fs::write(&keep, b"").unwrap();
        prune_old_logs(&dir, &keep, 3, 10_000);
        let remaining: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        // Kept: current + 2 newest others (04, 05)
        assert_eq!(remaining.len(), 3, "{remaining:?}");
        assert!(remaining.contains(&"call-20260109-000000-1-9.jsonl".to_string()));
        assert!(remaining.contains(&"call-20260105-000000-1-5.jsonl".to_string()));
        assert!(remaining.contains(&"call-20260104-000000-1-4.jsonl".to_string()));

        // Now prune by total byte budget (keep at most 150 bytes of older files -> only 05 survives).
        prune_old_logs(&dir, &keep, 10, 150);
        let remaining: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(remaining.len(), 2, "{remaining:?}");
        assert!(remaining.contains(&"call-20260105-000000-1-5.jsonl".to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn caps_single_file_size_but_still_writes_call_end() {
        let dir = temp_dir("cap");
        let mut session = CallLogSession::start_with_options(
            &dir,
            dummy_start(),
            10,
            10_000_000,
            1200,
            false,
        )
        .unwrap();
        let path = session.path().to_path_buf();
        for i in 0..20 {
            session.record(LogEvent::Sample(Box::new(dummy_sample(20 + i, i as u64, 0, i as u64))));
        }
        let rx = session.finish_and_flush("done").unwrap();
        rx.blocking_recv().unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() < 10, "expected truncation, got {} lines", lines.len());
        let last: LogEnvelope = serde_json::from_str(lines.last().unwrap()).unwrap();
        match last.event {
            LogEvent::CallEnd {
                truncated,
                samples,
                ..
            } => {
                assert!(truncated);
                assert_eq!(samples, 20, "summary still counts all samples");
            }
            other => panic!("expected CallEnd, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tracing_layer_forwards_call_warnings_without_suppressing_sibling_layers() {
        use tracing_subscriber::EnvFilter;
        use tracing_subscriber::layer::SubscriberExt;

        struct CountingLayer(Arc<AtomicU64>);
        impl<S: Subscriber> Layer<S> for CountingLayer {
            fn on_event(&self, _event: &Event<'_>, _ctx: LayerContext<'_, S>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let dir = temp_dir("tracing");
        let _one_at_a_time = SINK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let console_count = Arc::new(AtomicU64::new(0));
        let subscriber = tracing_subscriber::registry()
            .with(CountingLayer(console_count.clone()).with_filter(EnvFilter::new("info")))
            .with(tracing_layer());

        // Even with NO active call, sibling console layer must still receive INFO/WARN events.
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "call_app::main", "startup info while idle");
            tracing::warn!(target: "other_crate::net", "foreign warn while idle");
            assert_eq!(
                console_count.load(Ordering::Relaxed),
                2,
                "sibling layer suppressed while idle"
            );

            let mut session = CallLogSession::start(&dir, dummy_start()).unwrap();
            let path = session.path().to_path_buf();

            tracing::info!(target: "call_audio::engine", "info ignored by call log");
            tracing::warn!(target: "other_crate::net", "foreign warn ignored by call log");
            tracing::warn!(target: "call_app::call_log", "self warn ignored");
            tracing::warn!(target: "call_audio::engine", code = 42, "mic hiccup");
            tracing::error!(target: "call_video::decoder", "decode fail");

            assert_eq!(
                console_count.load(Ordering::Relaxed),
                7,
                "sibling layer must see all 5 in-call events too"
            );

            let rx = session.finish_and_flush("done").unwrap();
            rx.blocking_recv().unwrap();

            let text = fs::read_to_string(&path).unwrap();
            let logs: Vec<(String, String, String)> = text
                .lines()
                .filter_map(|l| serde_json::from_str::<LogEnvelope>(l).ok())
                .filter_map(|env| match env.event {
                    LogEvent::Log {
                        level,
                        target,
                        message,
                    } => Some((level, target, message)),
                    _ => None,
                })
                .collect();
            assert_eq!(logs.len(), 2, "{logs:?}");
            assert_eq!(logs[0].0, "warn");
            assert_eq!(logs[0].1, "call_audio::engine");
            assert!(logs[0].2.contains("mic hiccup") && logs[0].2.contains("code=42"));
            assert_eq!(logs[1].0, "error");
            assert_eq!(logs[1].1, "call_video::decoder");
            assert!(logs[1].2.contains("decode fail"));
        });

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn warnings_from_several_threads_are_all_kept() {
        use tracing_subscriber::layer::SubscriberExt;

        let dir = temp_dir("threads");
        let _one_at_a_time = SINK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = CallLogSession::start(&dir, dummy_start()).unwrap();
        let path = session.path().to_path_buf();
        let start = std::sync::Barrier::new(4);
        thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let subscriber = tracing_subscriber::registry().with(tracing_layer());
                    tracing::subscriber::with_default(subscriber, || {
                        start.wait();
                        for n in 0..50 {
                            tracing::warn!(target: "call_net::peer", n, "late");
                        }
                    });
                });
            }
        });
        session.finish_and_flush("done").unwrap().blocking_recv().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().filter(|l| l.contains("call_net::peer")).count(), 200);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_drains_media_handle_events_and_counts_short_share() {
        let dir = temp_dir("drain");
        let mut session = CallLogSession::start_with_options(
            &dir,
            dummy_start(),
            MAX_LOG_FILES,
            MAX_TOTAL_BYTES,
            MAX_FILE_BYTES,
            false,
        )
        .unwrap();
        let path = session.path().to_path_buf();
        let media_handle = session.handle().unwrap();

        // Simulate controller calling finish BEFORE media thread emits ShareStop and exits.
        let done = session.finish_and_flush("hung up").unwrap();
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            media_handle.record(LogEvent::ShareStop {
                reason: "media_stop".into(),
                captured_frames: 15,
                dropped_frames: 2,
                encoded_frames: 12,
                keyframes: 1,
                encoded_bytes: 50_000,
                capturing: true,
                share_audio: None,
            });
            // media_handle drops here, allowing the writer to finish draining.
        });

        done.blocking_recv().unwrap();
        worker.join().unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let parsed: Vec<LogEnvelope> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            parsed
                .iter()
                .any(|e| matches!(e.event, LogEvent::ShareStop { encoded_frames: 12, .. })),
            "ShareStop emitted during teardown must be preserved"
        );
        match &parsed.last().unwrap().event {
            LogEvent::CallEnd {
                reason, summary, ..
            } => {
                assert_eq!(reason, "hung up");
                assert_eq!(summary.video_tx_frames, 12);
                assert_eq!(summary.video_tx_capture_dropped, 2);
            }
            other => panic!("expected CallEnd last, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Both people share at once: the peer starting/stopping its share must not touch
    /// our share's counters, and restarting ours must not touch what we received.
    #[test]
    fn concurrent_local_and_remote_shares_are_summarized_independently() {
        let mut b = SummaryBuilder::default();
        let gens = |share| CounterGens {
            media: 1,
            audio: 1,
            share,
        };
        let rx = |decoded| VideoRxSample {
            width: 1920,
            height: 1080,
            fps: 30,
            kbps: 900,
            codec: Some("AV1".into()),
            decoder: Some("test".into()),
            received_frames: decoded,
            decoded_frames: decoded,
            keyframes_decoded: 1,
            stale_frames: 0,
            queue_dropped: 0,
            decode_errors: 0,
            decoder_stalls: 0,
            keyframe_requests: 0,
        };
        let sample = |tx_frames: Option<u64>, rx_frames| {
            let mut s = dummy_sample(20, 0, 0, tx_frames.unwrap_or(0));
            if tx_frames.is_none() {
                s.video_tx = None;
            }
            s.video_rx = Some(rx(rx_frames));
            LogEvent::Sample(Box::new(s))
        };
        let remote_start = LogEvent::RemoteShareStart {
            peer_id: Some("peer456".into()),
            width: 1920,
            height: 1080,
            fps: 30,
            audio: true,
        };

        b.observe(&remote_start, gens(0));
        b.observe(&sample(None, 100), gens(0));
        b.observe(&sample(Some(50), 130), gens(1));
        // They stop and start again while ours keeps running.
        b.observe(&LogEvent::RemoteShareStop { peer_id: Some("peer456".into()) }, gens(0));
        b.observe(&remote_start, gens(0));
        b.observe(&sample(Some(80), 160), gens(1));
        // We switch sources (a new share generation) while theirs keeps running.
        b.observe(
            &LogEvent::ShareStop {
                reason: "replaced".into(),
                captured_frames: 90,
                dropped_frames: 0,
                encoded_frames: 90,
                keyframes: 1,
                encoded_bytes: 1,
                capturing: true,
                share_audio: None,
            },
            gens(1),
        );
        b.observe(&sample(Some(10), 190), gens(2));

        let s = b.build();
        assert_eq!(s.video_tx_frames, 100, "90 from the first share + 10 from the second");
        assert_eq!(s.video_rx_frames, 190, "the receiver ran through both of their shares");
    }

    #[test]
    fn tagged_generations_prevent_double_counting_across_reconnect_and_audio_restart() {
        let dir = temp_dir("gen-reconnect");
        let mut session = CallLogSession::start_with_options(
            &dir,
            dummy_start(),
            MAX_LOG_FILES,
            MAX_TOTAL_BYTES,
            MAX_FILE_BYTES,
            false,
        )
        .unwrap();
        let path = session.path().to_path_buf();
        let handle = session.handle().unwrap();

        let gen1 = CounterGens {
            media: 1,
            audio: 1,
            share: 1,
        };
        let gen2 = CounterGens {
            media: 2,
            audio: 2,
            share: 2,
        };

        // Connection 1 emits a normal sample.
        let mut s1 = dummy_sample(20, 5, 2, 300);
        s1.video_rx = Some(VideoRxSample {
            width: 1920,
            height: 1080,
            fps: 60,
            kbps: 2000,
            codec: Some("H.264".into()),
            decoder: Some("test".into()),
            received_frames: 600,
            decoded_frames: 600,
            keyframes_decoded: 2,
            stale_frames: 0,
            queue_dropped: 0,
            decode_errors: 1,
            decoder_stalls: 1,
            keyframe_requests: 1,
        });
        handle.record_with_gens(LogEvent::Sample(Box::new(s1)), gen1);

        // Controller logs Reconnect("started") BEFORE old video_thread emits its final sample.
        session.record(LogEvent::Reconnect {
            peer_id: None,
            phase: "started".into(),
            reason: Some("timed out".into()),
            attempt: None,
        });

        // Old video_thread emits its final cumulative sample + ShareStop AFTER Reconnect("started").
        let mut s1_final = dummy_sample(20, 6, 3, 305);
        s1_final.video_rx = Some(VideoRxSample {
            width: 1920,
            height: 1080,
            fps: 60,
            kbps: 2000,
            codec: Some("H.264".into()),
            decoder: Some("test".into()),
            received_frames: 602,
            decoded_frames: 602,
            keyframes_decoded: 2,
            stale_frames: 0,
            queue_dropped: 0,
            decode_errors: 1,
            decoder_stalls: 1,
            keyframe_requests: 1,
        });
        handle.record_with_gens(LogEvent::Sample(Box::new(s1_final)), gen1);
        handle.record_with_gens(
            LogEvent::ShareStop {
                reason: "media_stop".into(),
                captured_frames: 305,
                dropped_frames: 1,
                encoded_frames: 305,
                keyframes: 1,
                encoded_bytes: 100_000,
                capturing: true,
                share_audio: None,
            },
            CounterGens {
                media: 1,
                audio: 0,
                share: 1,
            },
        );

        // Connection 2 resumes and emits samples, then audio restarts with trailing counters
        // captured via AudioStopped (plus an out-of-order stale gen-2 audio sample afterwards).
        session.record(LogEvent::Reconnect {
            peer_id: None,
            phase: "resumed".into(),
            reason: None,
            attempt: Some(1),
        });
        let mut s2 = dummy_sample(25, 2, 1, 40);
        s2.video_rx = Some(VideoRxSample {
            width: 1920,
            height: 1080,
            fps: 60,
            kbps: 2000,
            codec: Some("H.264".into()),
            decoder: Some("test".into()),
            received_frames: 50,
            decoded_frames: 50,
            keyframes_decoded: 1,
            stale_frames: 0,
            queue_dropped: 0,
            decode_errors: 2,
            decoder_stalls: 2,
            keyframe_requests: 1,
        });
        handle.record_with_gens(LogEvent::Sample(Box::new(s2.clone())), gen2);
        handle.record_with_gens(
            LogEvent::AudioStopped {
                reason: "restart".into(),
                tx_packets: 100,
                rx_packets: 100,
                packets_lost: 4,
                packets_late: 1,
                packets_dropped: 0,
                fec_recovered: 1,
                plc_frames: 2,
                input_overruns: 0,
                output_underruns: 5,
            },
            CounterGens {
                media: 0,
                audio: 2,
                share: 0,
            },
        );
        // Out-of-order stale sample from audio gen 2 (lower than AudioStopped) must not re-add.
        handle.record_with_gens(LogEvent::Sample(Box::new(s2)), gen2);
        drop(handle);

        let rx = session.finish_and_flush("hung up").unwrap();
        rx.blocking_recv().unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let last: LogEnvelope = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        match last.event {
            LogEvent::CallEnd {
                reason, summary, ..
            } => {
                assert_eq!(reason, "hung up");
                assert_eq!(summary.video_rx_frames, 652);
                assert_eq!(summary.video_rx_decode_errors, 3);
                assert_eq!(summary.video_rx_decoder_stalls, 3);
                assert_eq!(summary.video_tx_frames, 345);
                assert_eq!(summary.audio_packets_lost, 10);
                assert_eq!(summary.audio_output_underruns, 8);
            }
            other => panic!("expected CallEnd, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn logs_from_before_decoder_stalls_still_parse() {
        fn without(value: serde_json::Value, key: &str) -> serde_json::Value {
            let serde_json::Value::Object(mut map) = value else {
                panic!("not an object");
            };
            assert!(map.remove(key).is_some(), "{key} is written");
            map.into()
        }

        let rx = VideoRxSample {
            width: 1920,
            height: 1080,
            fps: 60,
            kbps: 900,
            codec: Some("HEVC".into()),
            decoder: Some("test".into()),
            received_frames: 10,
            decoded_frames: 9,
            keyframes_decoded: 1,
            stale_frames: 0,
            queue_dropped: 0,
            decode_errors: 0,
            decoder_stalls: 7,
            keyframe_requests: 0,
        };
        let old = without(serde_json::to_value(rx).unwrap(), "decoder_stalls");
        let rx: VideoRxSample = serde_json::from_value(old).unwrap();
        assert_eq!((rx.decoded_frames, rx.decoder_stalls), (9, 0));

        let summary = SummaryBuilder::default().build();
        let old = without(
            serde_json::to_value(summary).unwrap(),
            "video_rx_decoder_stalls",
        );
        let summary: CallSummary = serde_json::from_value(old).unwrap();
        assert_eq!(summary.video_rx_decoder_stalls, 0);
    }

    #[test]
    fn finish_without_extra_handles_never_reports_disconnected() {
        let dir = temp_dir("finish-race");
        for i in 0..20 {
            let mut session = CallLogSession::start_with_options(
                &dir,
                dummy_start(),
                50,
                MAX_TOTAL_BYTES,
                MAX_FILE_BYTES,
                false,
            )
            .unwrap();
            let path = session.path().to_path_buf();
            let expected = format!("hung up #{i}");
            let rx = session.finish_and_flush(expected.clone()).unwrap();
            rx.blocking_recv().unwrap();
            let text = fs::read_to_string(&path).unwrap();
            let last: LogEnvelope = serde_json::from_str(text.lines().last().unwrap()).unwrap();
            match last.event {
                LogEvent::CallEnd { reason, .. } => assert_eq!(reason, expected),
                other => panic!("expected CallEnd, got {other:?}"),
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn group_events_and_peer_samples_roundtrip() {
        let dir = temp_dir("group-events");
        let mut session = CallLogSession::start_with_options(
            &dir,
            dummy_start(),
            MAX_LOG_FILES,
            MAX_TOTAL_BYTES,
            MAX_FILE_BYTES,
            false,
        )
        .unwrap();
        let path = session.path().to_path_buf();

        session.record(LogEvent::PeerJoined {
            peer_id: "carol-id".into(),
            peer_name: "Carol".into(),
            how: "mesh".into(),
        });
        session.record(LogEvent::WatchedShareChanged {
            peer_id: Some("carol-id".into()),
            peer_name: Some("Carol".into()),
        });
        let mut s = dummy_sample(30, 0, 0, 30);
        s.peers = vec![
            PeerNetSample {
                peer_id: "bob-id".into(),
                path: "direct".into(),
                rtt_ms: 20,
                ping_ms: Some(21),
                loss_pct: 0.0,
                sent_kbps: 500,
                recv_kbps: 40,
                watching_our_share: true,
            },
            PeerNetSample {
                peer_id: "carol-id".into(),
                path: "relay".into(),
                rtt_ms: 85,
                ping_ms: Some(90),
                loss_pct: 1.0,
                sent_kbps: 40,
                recv_kbps: 900,
                watching_our_share: false,
            },
        ];
        session.record(LogEvent::Sample(Box::new(s)));
        session.record(LogEvent::PeerLeft {
            peer_id: "carol-id".into(),
            peer_name: "Carol".into(),
            reason: "peer hung up".into(),
        });
        let rx = session.finish_and_flush("hung up").unwrap();
        rx.blocking_recv().unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let parsed: Vec<LogEnvelope> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let expected_tag = format_room_id(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        assert!(matches!(
            &parsed[0].event,
            LogEvent::CallStart(start) if start.room_id.as_deref() == Some(expected_tag.as_str())
        ));
        // Must be deterministic, 16 hex chars, and never contain the raw room_id bytes.
        assert_eq!(expected_tag.len(), 16);
        assert!(expected_tag.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(expected_tag, "0102030405060708");
        assert!(matches!(&parsed[1].event, LogEvent::PeerJoined { peer_id, .. } if peer_id == "carol-id"));
        assert!(matches!(
            &parsed[2].event,
            LogEvent::WatchedShareChanged { peer_id: Some(id), .. } if id == "carol-id"
        ));
        assert!(matches!(&parsed[3].event, LogEvent::Sample(s) if s.peers.len() == 2));
        assert!(matches!(&parsed[4].event, LogEvent::PeerLeft { peer_id, .. } if peer_id == "carol-id"));
        assert_ne!(
            format_room_id(&[0x0a, 0xff, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]),
            format_room_id(&[0x0a, 0xff, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14]),
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
