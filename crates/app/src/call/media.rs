//! Media for one connected call: an audio thread (owns the `AudioEngine`, drains
//! incoming voice and shared audio) and a video thread (owns the `ScreenSharer`, the
//! share's `ShareAudioCapture`, `VideoReceiver` and `BitrateController`, drains
//! incoming video, polls link stats).
//!
//! The pipeline objects are created *inside* their threads, so they never need to
//! be `Send`/`Sync`, and a crash in one pipeline is caught and reported without
//! taking down the call. Dropping [`Media`] stops both threads without blocking.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use call_audio::{AudioConfig, AudioDiagnostics, AudioEngine, ShareAudioCapture, ShareAudioTarget};
use call_net::{Call, ConnStats, Control};
use call_video::{
    BitrateController, CaptureSource, ScreenSharer, ShareSettings, SourceKind, VideoCodec,
    VideoReceiver,
};
use crossbeam_channel::{Receiver, Sender, never, select, tick, unbounded};

use super::logic::{
    ShareUpdateAction, choose_share_codec, decide_share_update, kbps, link_sample, loss_pct,
    share_bitrate_bounds, video_kbps,
};
use super::{NoticeKind, Shared, lock};
use crate::call_log::{
    AudioSample, CallLogHandle, CallSample, CounterGens, DeviceLogInfo, LogEvent, NetSample,
    ShareAudioRxSample, ShareAudioTxSample, VideoRxSample, VideoTxSample, round1, round3,
};

static NEXT_MEDIA_GEN: AtomicU64 = AtomicU64::new(1);
static NEXT_AUDIO_GEN: AtomicU64 = AtomicU64::new(1);
static NEXT_SHARE_GEN: AtomicU64 = AtomicU64::new(1);

pub enum AudioCmd {
    SetMuted(bool),
    SetDeafened(bool),
    SetDenoise(bool),
    SetVolume(f32),
    SetShareVolume(f32),
    /// The peer's share started or stopped: drop the playback state of its sound.
    EndShareAudio,
    Restart(AudioConfig),
    Stop,
}

/// What to share and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareRequest {
    pub source: CaptureSource,
    pub settings: ShareSettings,
    /// Optional preferred codec (`None` = best common).
    pub codec_pref: Option<VideoCodec>,
    /// Optional manual bitrate cap in kbps (`None` = automatic).
    pub max_bitrate_kbps: Option<u32>,
    /// Also send the sound of the window (its process) or screen (everything but us).
    pub audio: bool,
}

pub enum VideoCmd {
    StartShare(ShareRequest),
    /// Re-apply share settings to the active share (live audio toggle or clean restart).
    UpdateShareSettings(ShareRequest),
    /// The codecs the peer can decode (sent once per connection).
    PeerDecoders(Vec<VideoCodec>),
    StopShare,
    RequestKeyframe,
    ResetReceiver,
    Stop,
}

pub struct MediaParams {
    pub call: Call,
    pub shared: Shared,
    pub audio: AudioConfig,
    pub volume: f32,
    pub share_volume: f32,
    pub muted: bool,
    pub deafened: bool,
    /// Start sharing right away (resuming a share after a reconnect).
    pub share: Option<ShareRequest>,
    pub call_log: Option<CallLogHandle>,
}

/// Latest audio diagnostics snapshot passed from the audio thread to the 1 Hz logger.
#[derive(Debug, Clone, Copy)]
struct AudioSnapshot {
    /// Incremented whenever the `AudioEngine` is (re)started so byte baselines reset cleanly.
    generation: u64,
    input_level: f32,
    output_level: f32,
    diag: AudioDiagnostics,
}

type SharedAudioSnapshot = Arc<Mutex<Option<AudioSnapshot>>>;

/// Handle to the media threads of one call.
pub struct Media {
    audio: Sender<AudioCmd>,
    video: Sender<VideoCmd>,
}

impl Media {
    pub fn start(p: MediaParams) -> Media {
        let (audio_tx, audio_rx) = unbounded();
        let (video_tx, video_rx) = unbounded();
        let audio_snap: SharedAudioSnapshot = Arc::new(Mutex::new(None));
        if let Some(req) = p.share {
            let _ = video_tx.send(VideoCmd::StartShare(req));
        }

        {
            let (call, shared, call_log, audio_snap) = (
                p.call.clone(),
                p.shared.clone(),
                p.call_log.clone(),
                audio_snap.clone(),
            );
            let levels = Levels {
                volume: p.volume,
                share_volume: p.share_volume,
                muted: p.muted,
                deafened: p.deafened,
            };
            let cfg = p.audio;
            spawn_guarded(
                "audio",
                shared.clone(),
                "The audio pipeline crashed",
                move || audio_thread(call, shared, cfg, levels, audio_rx, call_log, audio_snap),
            );
        }
        {
            let (call, shared, call_log) = (p.call, p.shared.clone(), p.call_log);
            spawn_guarded(
                "video",
                shared.clone(),
                "Screen sharing crashed",
                move || video_thread(call, shared, video_rx, call_log, audio_snap),
            );
        }
        Media {
            audio: audio_tx,
            video: video_tx,
        }
    }

    pub fn audio(&self, cmd: AudioCmd) {
        let _ = self.audio.send(cmd);
    }

    pub fn video(&self, cmd: VideoCmd) {
        let _ = self.video.send(cmd);
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        let _ = self.audio.send(AudioCmd::Stop);
        let _ = self.video.send(VideoCmd::Stop);
    }
}

/// Run `f` on a named thread; a panic is turned into a notice instead of vanishing.
fn spawn_guarded(
    name: &str,
    shared: Shared,
    crash_msg: &'static str,
    f: impl FnOnce() + Send + 'static,
) {
    let res = thread::Builder::new()
        .name(format!("call-{name}"))
        .spawn(move || {
            if catch_unwind(AssertUnwindSafe(f)).is_err() {
                tracing::error!("{crash_msg}");
                shared.update_call(|c| {
                    c.share_starting = false;
                    c.sharing = None;
                    c.sharing_source = None;
                    c.sharing_resolution = None;
                    c.sharing_fps = 0;
                    c.sharing_audio = false;
                });
                shared.notify(NoticeKind::Error, crash_msg);
            }
        });
    if let Err(e) = res {
        tracing::error!("could not spawn {name} thread: {e}");
    }
}

// ---------------------------------------------------------------- audio

/// Live playback and mute settings, re-applied when the engine restarts.
#[derive(Debug, Clone, Copy)]
struct Levels {
    volume: f32,
    share_volume: f32,
    muted: bool,
    deafened: bool,
}

impl Levels {
    fn effective_volume(self) -> f32 {
        if self.deafened { 0.0 } else { self.volume }
    }
}

fn start_engine(
    call: &Call,
    shared: &Shared,
    cfg: AudioConfig,
    l: Levels,
    restarted: bool,
    call_log: Option<&CallLogHandle>,
) -> Option<AudioEngine> {
    let denoise = cfg.denoise;
    let net = call.clone();
    let on_packet = Box::new(move |pkt| net.send_audio(&pkt));
    match AudioEngine::start(cfg, on_packet) {
        Ok(engine) => {
            engine.set_muted(l.muted);
            engine.set_output_volume(l.effective_volume());
            engine.set_share_volume(l.share_volume);
            shared.update_call(|c| c.audio_error = None);
            if let Some(log) = call_log {
                let info = engine.device_info();
                log.record(LogEvent::AudioStarted {
                    restarted,
                    has_input: engine.has_input(),
                    input: info.input.as_ref().map(DeviceLogInfo::from),
                    output: DeviceLogInfo::from(&info.output),
                    denoise,
                    muted: l.muted,
                    deafened: l.deafened,
                    output_volume: round3(l.effective_volume()),
                    share_volume: round3(l.share_volume),
                });
            }
            Some(engine)
        }
        Err(e) => {
            let msg = format!("{e:#}");
            if let Some(log) = call_log {
                log.record(LogEvent::AudioError { error: msg.clone() });
            }
            shared.update_call(|c| c.audio_error = Some(msg.clone()));
            shared.notify_detail(
                NoticeKind::Error,
                "Your microphone or speaker couldn't start. Check the audio devices, then try again.",
                Some(msg),
            );
            None
        }
    }
}

/// Restarts the engine to follow audio devices: when a stream reports its device lost
/// (unplugged, default switched) or the device watcher publishes a change that the
/// running engine doesn't match (configured device plugged back in, new default, a mic
/// appeared). Throttled so a flapping device can't thrash the engine.
struct DeviceFollow {
    seen_gen: u64,
    last_restart: Option<Instant>,
}

impl DeviceFollow {
    /// Minimum time between automatic restarts.
    const MIN_GAP: Duration = Duration::from_millis(1500);

    fn new(generation: u64) -> Self {
        Self {
            seen_gen: generation,
            last_restart: None,
        }
    }

    /// Why to restart now, if at all. `worth_it` (see [`worth_restart`]) only runs when
    /// the device generation changed.
    fn check(
        &mut self,
        now: Instant,
        generation: u64,
        lost: bool,
        worth_it: impl FnOnce() -> bool,
    ) -> Option<&'static str> {
        let changed = generation != self.seen_gen;
        if !changed && !lost {
            return None;
        }
        if self
            .last_restart
            .is_some_and(|t| now.duration_since(t) < Self::MIN_GAP)
        {
            // Leave `seen_gen` alone so the change is looked at once the gap passes.
            return None;
        }
        self.seen_gen = generation;
        let reason = if lost {
            Some("device lost")
        } else if worth_it() {
            Some("device change")
        } else {
            None
        };
        if reason.is_some() {
            self.last_restart = Some(now);
        }
        reason
    }
}

/// Whether a device change is worth restarting the engine for: the running engine no
/// longer matches the devices, or there is no engine (it failed to start) and some
/// output device now exists. Without one a restart is bound to fail again.
fn worth_restart(engine: Option<&AudioEngine>, devs: &call_audio::AudioDevices) -> bool {
    match engine {
        Some(e) => e.needs_restart(devs),
        None => !devs.outputs.is_empty() || devs.default_output.is_some(),
    }
}

/// Stop `engine` (logging why) and start a new one with `cfg`.
#[allow(clippy::too_many_arguments)]
fn restart_engine(
    engine: &mut Option<AudioEngine>,
    engine_gen: &mut u64,
    reason: &str,
    call: &Call,
    shared: &Shared,
    cfg: AudioConfig,
    levels: Levels,
    call_log: Option<&CallLogHandle>,
    audio_snap: &SharedAudioSnapshot,
) {
    if let Some(old) = engine.take() {
        if let Some(log) = call_log {
            let d = old.diagnostics();
            log.record_with_gens(
                LogEvent::AudioStopped {
                    reason: reason.into(),
                    tx_packets: d.packets_sent,
                    rx_packets: d.packets_received,
                    packets_lost: d.packets_lost,
                    packets_late: d.packets_late,
                    packets_dropped: d.packets_dropped,
                    fec_recovered: d.fec_recovered,
                    plc_frames: d.plc_frames,
                    input_overruns: d.input_overruns,
                    output_underruns: d.output_underruns,
                },
                CounterGens {
                    media: 0,
                    audio: *engine_gen,
                    share: 0,
                },
            );
        }
        drop(old);
    }
    *lock(audio_snap) = None;
    *engine_gen = NEXT_AUDIO_GEN.fetch_add(1, Ordering::Relaxed);
    *engine = start_engine(call, shared, cfg, levels, true, call_log);
}

fn audio_thread(
    call: Call,
    shared: Shared,
    mut cfg: AudioConfig,
    mut levels: Levels,
    cmds: Receiver<AudioCmd>,
    call_log: Option<CallLogHandle>,
    audio_snap: SharedAudioSnapshot,
) {
    let mut engine_gen = NEXT_AUDIO_GEN.fetch_add(1, Ordering::Relaxed);
    let mut engine = start_engine(&call, &shared, cfg.clone(), levels, false, call_log.as_ref());
    // After the start, which waited for the first device scan: that scan is not a change.
    let mut follow = DeviceFollow::new(call_audio::audio_devices_generation());
    let (voice_in, share_in) = (call.audio_rx(), call.share_audio_rx());
    let (mut voice_open, mut share_open) = (true, true);
    let closed: Receiver<call_net::AudioPacket> = never();
    let ticker = tick(Duration::from_millis(50));

    loop {
        let voice = if voice_open { &voice_in } else { &closed };
        let share = if share_open { &share_in } else { &closed };
        select! {
            recv(voice) -> pkt => match pkt {
                Ok(pkt) => if let Some(e) = &engine { e.push_incoming(pkt) },
                Err(_) => voice_open = false,
            },
            recv(share) -> pkt => match pkt {
                Ok(pkt) => if let Some(e) = &engine { e.push_share_audio(pkt) },
                Err(_) => share_open = false,
            },
            recv(cmds) -> cmd => match cmd {
                Ok(AudioCmd::SetMuted(m)) => {
                    levels.muted = m;
                    if let Some(e) = &engine { e.set_muted(m) }
                }
                Ok(AudioCmd::SetDeafened(d)) => {
                    levels.deafened = d;
                    if let Some(e) = &engine { e.set_output_volume(levels.effective_volume()) }
                }
                Ok(AudioCmd::SetDenoise(on)) => {
                    cfg.denoise = on;
                    if let Some(e) = &engine { e.set_denoise(on) }
                }
                Ok(AudioCmd::SetVolume(v)) => {
                    levels.volume = v;
                    if let Some(e) = &engine { e.set_output_volume(levels.effective_volume()) }
                }
                Ok(AudioCmd::SetShareVolume(v)) => {
                    levels.share_volume = v;
                    if let Some(e) = &engine { e.set_share_volume(v) }
                }
                Ok(AudioCmd::EndShareAudio) => if let Some(e) = &engine { e.end_share_audio() },
                Ok(AudioCmd::Restart(new_cfg)) => {
                    cfg = new_cfg;
                    restart_engine(
                        &mut engine, &mut engine_gen, "restart", &call, &shared,
                        cfg.clone(), levels, call_log.as_ref(), &audio_snap,
                    );
                }
                Ok(AudioCmd::Stop) | Err(_) => break,
            },
            recv(ticker) -> _ => {
                // Follow hot-plugged/unplugged devices and default-device switches.
                let reason = follow.check(
                    Instant::now(),
                    call_audio::audio_devices_generation(),
                    engine.as_ref().is_some_and(|e| e.device_lost()),
                    || worth_restart(engine.as_ref(), &call_audio::audio_devices()),
                );
                if let Some(reason) = reason {
                    tracing::info!("restarting audio: {reason}");
                    restart_engine(
                        &mut engine, &mut engine_gen, reason, &call, &shared,
                        cfg.clone(), levels, call_log.as_ref(), &audio_snap,
                    );
                }
                let (input, output, stats) = match &engine {
                    Some(e) => {
                        let input = e.input_level();
                        let output = e.output_level();
                        if call_log.is_some() {
                            let diag = e.diagnostics();
                            *lock(&audio_snap) = Some(AudioSnapshot {
                                generation: engine_gen,
                                input_level: input,
                                output_level: output,
                                diag,
                            });
                        }
                        (input, output, e.stats())
                    }
                    None => {
                        if call_log.is_some() {
                            *lock(&audio_snap) = None;
                        }
                        (0.0, 0.0, Default::default())
                    }
                };
                // Levels refresh often; the UI repaints on its own timer during calls.
                if let Some(c) = shared.state().call.as_mut() {
                    c.input_level = input;
                    c.output_level = output;
                    c.stats.jitter_buffer_ms = stats.jitter_buffer_ms;
                    c.stats.packets_lost = stats.packets_lost;
                    c.stats.packets_late = stats.packets_late;
                }
            },
        }
    }
    if call_log.is_some()
        && let Some(e) = &engine
    {
        *lock(&audio_snap) = Some(AudioSnapshot {
            generation: engine_gen,
            input_level: e.input_level(),
            output_level: e.output_level(),
            diag: e.diagnostics(),
        });
    }
    drop(engine);
    tracing::debug!("audio thread stopped");
}

// ---------------------------------------------------------------- video

#[derive(Default)]
struct Counters {
    sent_bytes: AtomicU64,
    sent_frames: AtomicU64,
    decoded_frames: AtomicU64,
}

struct ActiveShare {
    share_gen: u64,
    sharer: ScreenSharer,
    /// Estimates the whole link budget; the video gets it minus the audio's part.
    bitrate: BitrateController,
    /// Capture of the shared sound, if requested and available.
    audio: Option<ShareAudioCapture>,
}

impl ActiveShare {
    fn stop(mut self, reason: &str, media_gen: u64, call_log: Option<&CallLogHandle>) {
        if let Some(log) = call_log {
            let st = self.sharer.stats();
            let share_audio = self.audio.as_ref().map(|a| {
                let sa = a.stats();
                ShareAudioTxSample {
                    tx_packets: sa.packets_sent,
                    tx_kbps: 0,
                    silence_padded_frames: sa.silence_padded_frames,
                    backlog_drops: sa.backlog_drops,
                    reopens: sa.reopens,
                }
            });
            log.record_with_gens(
                LogEvent::ShareStop {
                    reason: reason.to_string(),
                    captured_frames: st.captured_frames,
                    dropped_frames: st.dropped_frames,
                    encoded_frames: st.encoded_frames,
                    keyframes: st.keyframes,
                    encoded_bytes: st.encoded_bytes,
                    capturing: st.capturing,
                    share_audio,
                },
                CounterGens {
                    media: media_gen,
                    audio: 0,
                    share: self.share_gen,
                },
            );
        }
        self.sharer.stop();
        if let Some(mut a) = self.audio.take() {
            a.stop();
        }
    }
}

/// Start capturing the sound of `src`; on failure the share goes on without it.
fn start_share_audio(
    call: &Call,
    shared: &Shared,
    src: &CaptureSource,
    call_log: Option<&CallLogHandle>,
) -> (Option<ShareAudioCapture>, Option<String>) {
    let (target, label) = match src.kind {
        // A whole screen: everything that plays, except the call itself (the peer's
        // voice would echo back to them).
        SourceKind::Monitor => (
            ShareAudioTarget::AllExcept(std::process::id()),
            "all_except_self".to_string(),
        ),
        SourceKind::Window => match src.process_id() {
            Some(pid) => (ShareAudioTarget::Process(pid), format!("process:{pid}")),
            None => {
                tracing::warn!("no process found for window {}", src.name);
                if let Some(log) = call_log {
                    log.record(LogEvent::ShareError {
                        component: "audio".into(),
                        source_name: src.name.clone(),
                        error: "no process found for window".into(),
                    });
                }
                shared.notify(
                    NoticeKind::Info,
                    format!(
                        "Sharing {} without sound: its app couldn't be found.",
                        src.name
                    ),
                );
                return (None, None);
            }
        },
    };
    let net = call.clone();
    let on_packet = Box::new(move |pkt: call_net::AudioPacket| net.send_share_audio(&pkt));
    match ShareAudioCapture::start(target, on_packet) {
        Ok(capture) => (Some(capture), Some(label)),
        Err(e) => {
            let err = format!("{e:#}");
            tracing::warn!("could not capture shared audio: {err}");
            if let Some(log) = call_log {
                log.record(LogEvent::ShareError {
                    component: "audio".into(),
                    source_name: src.name.clone(),
                    error: err.clone(),
                });
            }
            shared.notify_detail(
                NoticeKind::Info,
                "Sharing without sound: capturing an app's sound needs Windows 11.",
                Some(err),
            );
            (None, None)
        }
    }
}

fn start_share(
    call: &Call,
    shared: &Shared,
    counters: &Arc<Counters>,
    req: &ShareRequest,
    peer_decoders: &[VideoCodec],
    call_log: Option<&CallLogHandle>,
) -> Option<ActiveShare> {
    let src = &req.source;
    let codec = choose_share_codec(req.codec_pref, &call_video::encodable_codecs(), peer_decoders);
    let hardware = call_video::has_hardware_encoder();
    let relayed = call.stats().path == call_net::PathKind::Relay;
    let (start_kbps, max_kbps) = share_bitrate_bounds(
        hardware,
        req.settings.max_width,
        req.settings.max_height,
        req.settings.fps,
        codec,
        req.max_bitrate_kbps,
        relayed,
    );
    let settings = ShareSettings {
        codec,
        bitrate_kbps: start_kbps,
        ..req.settings
    };
    let net = call.clone();
    let c = counters.clone();
    let on_frame = Box::new(move |frame: call_net::EncodedFrame| {
        c.sent_bytes
            .fetch_add(frame.data.len() as u64, Ordering::Relaxed);
        c.sent_frames.fetch_add(1, Ordering::Relaxed);
        net.send_video(frame);
    });
    let (audio, audio_target) = if req.audio {
        start_share_audio(call, shared, src, call_log)
    } else {
        (None, None)
    };
    let with_audio = audio.is_some();
    let video_settings = ShareSettings {
        bitrate_kbps: video_kbps(settings.bitrate_kbps, with_audio),
        ..settings
    };
    match ScreenSharer::start(src, video_settings, on_frame) {
        Ok(sharer) => {
            let (width, height) = sharer.resolution();
            let actual_fps = if sharer.is_hardware() {
                req.settings.fps
            } else {
                req.settings.fps.min(call_video::SOFTWARE_MAX_FPS)
            };
            if let Err(e) = call.send_control(Control::ScreenShareStarted {
                width,
                height,
                fps: actual_fps,
                audio: with_audio,
            }) {
                tracing::warn!("could not announce screen share: {e:#}");
            }
            // Frames encoded before the peer saw the announcement may be discarded
            // by its receiver reset; a fresh keyframe gets it going immediately. (The
            // sharer ignores this if its first keyframe is already on the way: the
            // small announcement on the higher-priority control stream gets there
            // first, and the peer asks again if it didn't.)
            sharer.request_keyframe();
            tracing::info!(
                "sharing {} at {width}x{height}@{actual_fps}, {} via {} (audio: {with_audio})",
                src.name,
                sharer.codec().name(),
                sharer.encoder_name(),
            );
            let (effective_max_kbps, bitrate) = if sharer.is_hardware() {
                (max_kbps, BitrateController::with_max_kbps(settings, max_kbps))
            } else {
                let (_, sw_max) = share_bitrate_bounds(
                    false,
                    req.settings.max_width,
                    req.settings.max_height,
                    actual_fps,
                    VideoCodec::H264,
                    req.max_bitrate_kbps,
                    relayed,
                );
                (
                    sw_max,
                    BitrateController::with_max_kbps(
                        ShareSettings {
                            fps: actual_fps,
                            bitrate_kbps: settings.bitrate_kbps.min(sw_max),
                            ..settings
                        },
                        sw_max,
                    ),
                )
            };
            // If the initial bitrate already puts the controller on a lower fps step
            // (e.g. relay start or low manual cap), apply that pacing right away.
            if bitrate.fps() != actual_fps {
                sharer.set_fps(bitrate.fps());
            }
            if let Some(log) = call_log {
                let kind = match src.kind {
                    SourceKind::Monitor => "monitor",
                    SourceKind::Window => "window",
                };
                log.record(LogEvent::ShareStart {
                    source_name: src.name.clone(),
                    source_kind: kind.to_string(),
                    width,
                    height,
                    requested_fps: req.settings.fps,
                    start_bitrate_kbps: video_settings.bitrate_kbps,
                    max_bitrate_kbps: effective_max_kbps,
                    codec: sharer.codec().name().to_string(),
                    encoder: sharer.encoder_name().to_string(),
                    hardware: sharer.is_hardware(),
                    with_audio,
                    audio_target,
                });
            }
            let name = src.name.clone();
            let source = src.clone();
            shared.update_call(|c| {
                c.share_starting = false;
                c.sharing = Some(name);
                c.sharing_source = Some(source);
                c.sharing_resolution = Some((width, height));
                c.sharing_fps = actual_fps;
                c.sharing_audio = with_audio;
            });
            Some(ActiveShare {
                share_gen: NEXT_SHARE_GEN.fetch_add(1, Ordering::Relaxed),
                sharer,
                bitrate,
                audio,
            })
        }
        Err(e) => {
            let err = format!("{e:#}");
            if let Some(log) = call_log {
                log.record(LogEvent::ShareError {
                    component: "video".into(),
                    source_name: src.name.clone(),
                    error: err.clone(),
                });
            }
            // `audio` (if any) stops as it drops.
            shared.update_call(|c| {
                c.share_starting = false;
                c.sharing = None;
                c.sharing_source = None;
                c.sharing_resolution = None;
                c.sharing_fps = 0;
                c.sharing_audio = false;
            });
            shared.notify_detail(
                NoticeKind::Error,
                format!(
                    "Couldn't share {}. It may have closed or be protected; try another screen or window.",
                    src.name
                ),
                Some(err),
            );
            None
        }
    }
}

fn video_thread(
    call: Call,
    shared: Shared,
    cmds: Receiver<VideoCmd>,
    call_log: Option<CallLogHandle>,
    audio_snap: SharedAudioSnapshot,
) {
    let media_gen = NEXT_MEDIA_GEN.fetch_add(1, Ordering::Relaxed);
    let counters = Arc::new(Counters::default());
    let receiver = {
        let (slot_shared, c) = (shared.clone(), counters.clone());
        let on_decoded = Box::new(move |frame| {
            c.decoded_frames.fetch_add(1, Ordering::Relaxed);
            slot_shared.frame.put(frame);
            // Hidden in the tray: keep only the latest frame, don't wake the UI.
            if !crate::desktop::window::is_hidden() {
                slot_shared.repaint();
            }
        });
        let net = call.clone();
        let log = call_log.clone();
        let on_need_keyframe = Box::new(move || {
            if let Some(l) = &log {
                l.record(LogEvent::KeyframeRequest {
                    direction: "sent".into(),
                });
            }
            let _ = net.send_control(Control::RequestKeyframe);
        });
        VideoReceiver::start(on_decoded, on_need_keyframe)
    };

    let mut share: Option<ActiveShare> = None;
    // Until the peer says otherwise, assume only H.264 (every build decodes it).
    let mut peer_decoders = vec![VideoCodec::H264];
    let mut last_request: Option<ShareRequest> = None;
    let incoming = call.video_rx();
    let mut incoming_open = true;
    let closed: Receiver<call_net::EncodedFrame> = never();
    let ticker = tick(Duration::from_secs(1));

    let mut prev_stats: Option<ConnStats> = None;
    let mut last_tick = Instant::now();
    let (mut recv_bytes, mut prev_sent_bytes, mut prev_sent_frames, mut prev_decoded) =
        (0u64, 0u64, 0u64, 0u64);
    let mut sample_logger = SampleLogger::default();

    loop {
        let src = if incoming_open { &incoming } else { &closed };
        select! {
            recv(src) -> frame => match frame {
                Ok(frame) => {
                    recv_bytes += frame.data.len() as u64;
                    receiver.push(frame);
                }
                Err(_) => incoming_open = false,
            },
            recv(cmds) -> cmd => match cmd {
                Ok(VideoCmd::StartShare(req)) => {
                    let had_share = share.is_some();
                    if let Some(old) = share.take() {
                        old.stop("replaced", media_gen, call_log.as_ref());
                    }
                    sample_logger.reset_share_tx();
                    share = start_share(
                        &call,
                        &shared,
                        &counters,
                        &req,
                        &peer_decoders,
                        call_log.as_ref(),
                    );
                    if share.is_some() {
                        last_request = Some(req);
                    } else {
                        last_request = None;
                        if had_share {
                            let _ = call.send_control(Control::ScreenShareStopped);
                        }
                    }
                }
                Ok(VideoCmd::UpdateShareSettings(req)) => {
                    let same_video = last_request.as_ref().is_some_and(|prev| {
                        prev.source == req.source
                            && prev.settings == req.settings
                            && prev.codec_pref == req.codec_pref
                            && prev.max_bitrate_kbps == req.max_bitrate_kbps
                    });
                    if let Some(s) = share.as_mut() {
                        match decide_share_update(same_video, s.audio.is_some(), req.audio) {
                            ShareUpdateAction::Noop => {
                                last_request = Some(req);
                            }
                            ShareUpdateAction::ToggleAudio(enable) => {
                                if enable {
                                    let (audio, _) = start_share_audio(
                                        &call,
                                        &shared,
                                        &req.source,
                                        call_log.as_ref(),
                                    );
                                    s.audio = audio;
                                } else if let Some(mut a) = s.audio.take() {
                                    a.stop();
                                }
                                sample_logger.reset_share_tx();
                                let with_audio = s.audio.is_some();
                                let video = video_kbps(s.bitrate.bitrate_kbps(), with_audio);
                                s.sharer.set_bitrate_kbps(video);
                                shared.update_call(|c| c.sharing_audio = with_audio);
                                last_request = Some(req);
                            }
                            ShareUpdateAction::Restart => {
                                if let Some(old) = share.take() {
                                    old.stop("settings_changed", media_gen, call_log.as_ref());
                                }
                                sample_logger.reset_share_tx();
                                share = start_share(
                                    &call,
                                    &shared,
                                    &counters,
                                    &req,
                                    &peer_decoders,
                                    call_log.as_ref(),
                                );
                                if share.is_some() {
                                    last_request = Some(req);
                                } else {
                                    last_request = None;
                                    let _ = call.send_control(Control::ScreenShareStopped);
                                }
                            }
                        }
                    }
                }
                Ok(VideoCmd::PeerDecoders(codecs)) => {
                    peer_decoders = codecs;
                    peer_decoders.push(VideoCodec::H264);
                    // A share started before we knew (resumed after a reconnect) runs in
                    // H.264: restart it in the preferred/best common codec.
                    if let (Some(s), Some(req)) = (&share, &last_request) {
                        let wanted = choose_share_codec(
                            req.codec_pref,
                            &call_video::encodable_codecs(),
                            &peer_decoders,
                        );
                        if s.sharer.codec() != wanted && s.sharer.is_hardware() {
                            tracing::info!("restarting the share in {}", wanted.name());
                            if let Some(old) = share.take() {
                                old.stop("codec_switch", media_gen, call_log.as_ref());
                            }
                            sample_logger.reset_share_tx();
                            share = start_share(
                                &call,
                                &shared,
                                &counters,
                                req,
                                &peer_decoders,
                                call_log.as_ref(),
                            );
                            if share.is_none() {
                                last_request = None;
                                let _ = call.send_control(Control::ScreenShareStopped);
                            }
                        }
                    }
                }
                Ok(VideoCmd::StopShare) => {
                    last_request = None;
                    if let Some(old) = share.take() {
                        old.stop("user", media_gen, call_log.as_ref());
                        let _ = call.send_control(Control::ScreenShareStopped);
                    }
                    sample_logger.reset_share_tx();
                    shared.update_call(|c| {
                        c.sharing = None;
                        c.sharing_source = None;
                        c.sharing_resolution = None;
                        c.sharing_fps = 0;
                        c.sharing_audio = false;
                        c.share_starting = false;
                    });
                }
                Ok(VideoCmd::RequestKeyframe) => if let Some(s) = &share { s.sharer.request_keyframe() },
                Ok(VideoCmd::ResetReceiver) => receiver.reset(),
                Ok(VideoCmd::Stop) | Err(_) => break,
            },
            recv(ticker) -> _ => {
                let now = Instant::now();
                let interval = now - last_tick;
                last_tick = now;

                let cur = call.stats();
                let sample = link_sample(prev_stats.as_ref(), &cur);
                let cur_loss_pct = loss_pct(&sample);
                let (sent_kbps, recv_kbps) = match &prev_stats {
                    Some(p) => (
                        kbps(cur.sent_bytes.saturating_sub(p.sent_bytes), interval),
                        kbps(cur.recv_bytes.saturating_sub(p.recv_bytes), interval),
                    ),
                    None => (0, 0),
                };

                let sent_bytes = counters.sent_bytes.load(Ordering::Relaxed);
                let sent_frames = counters.sent_frames.load(Ordering::Relaxed);
                let decoded = counters.decoded_frames.load(Ordering::Relaxed);
                let video_send_kbps = kbps(sent_bytes - prev_sent_bytes, interval);
                let video_send_fps = per_sec(sent_frames - prev_sent_frames, interval);
                let video_recv_kbps = kbps(recv_bytes, interval);
                let video_recv_fps = per_sec(decoded - prev_decoded, interval);
                (prev_sent_bytes, prev_sent_frames, prev_decoded, recv_bytes) = (sent_bytes, sent_frames, decoded, 0);

                let mut targets = (0, 0);
                let encoder = share
                    .as_ref()
                    .map(|s| format!("{} · {}", s.sharer.codec().name(), s.sharer.encoder_name()));
                if let Some(s) = share.as_mut() {
                    let with_audio = s.audio.is_some();
                    if prev_stats.is_some()
                        && let Some((link_kbps, fps)) = s.bitrate.update(sample)
                    {
                        let video = video_kbps(link_kbps, with_audio);
                        tracing::debug!("link target {link_kbps} kbps, video {video} kbps @ {fps} fps");
                        s.sharer.set_bitrate_kbps(video);
                        s.sharer.set_fps(fps);
                        if let Some(log) = &call_log {
                            log.record(LogEvent::BitrateChange {
                                link_target_kbps: link_kbps,
                                video_target_kbps: video,
                                target_fps: fps,
                                rtt_ms: sample.rtt_ms,
                                loss_pct: round1(cur_loss_pct),
                                dropped_frames_delta: sample.dropped_frames_delta,
                            });
                        }
                    }
                    targets = (video_kbps(s.bitrate.bitrate_kbps(), with_audio), s.bitrate.fps());
                }

                let (mut ping_ms, mut muted, mut deafened, mut peer_muted, mut remote_share) =
                    (None, false, false, false, None);
                if let Some(c) = shared.state().call.as_mut() {
                    let st = &mut c.stats;
                    st.path = cur.path;
                    st.rtt_ms = cur.rtt_ms;
                    st.loss_pct = cur_loss_pct;
                    st.sent_kbps = sent_kbps;
                    st.recv_kbps = recv_kbps;
                    st.frames_dropped = cur.video_frames_dropped;
                    st.video_send_kbps = video_send_kbps;
                    st.video_send_fps = video_send_fps;
                    st.video_target_kbps = targets.0;
                    st.video_target_fps = targets.1;
                    st.video_encoder = encoder;
                    st.video_recv_kbps = video_recv_kbps;
                    st.video_recv_fps = video_recv_fps;
                    ping_ms = st.ping_ms;
                    muted = c.muted;
                    deafened = c.deafened;
                    peer_muted = c.peer_muted;
                    remote_share = c.remote_share;
                }

                if let Some(log) = &call_log {
                    sample_logger.record(
                        log,
                        media_gen,
                        &call,
                        &audio_snap,
                        share.as_ref(),
                        &receiver,
                        &cur,
                        &sample,
                        cur_loss_pct,
                        interval,
                        (sent_kbps, recv_kbps),
                        (video_send_kbps, video_send_fps),
                        targets,
                        (video_recv_kbps, video_recv_fps),
                        (ping_ms, muted, deafened, peer_muted, remote_share),
                    );
                }
                prev_stats = Some(cur);
            },
        }
    }
    // Emit one final snapshot so trailing audio/video/net counters since the last 1 Hz tick
    // are captured before stopping the pipelines.
    if let Some(log) = &call_log {
        let interval = Instant::now() - last_tick;
        let cur = call.stats();
        let sample = link_sample(prev_stats.as_ref(), &cur);
        let cur_loss_pct = loss_pct(&sample);
        let (sent_kbps, recv_kbps) = match &prev_stats {
            Some(p) => (
                kbps(cur.sent_bytes.saturating_sub(p.sent_bytes), interval),
                kbps(cur.recv_bytes.saturating_sub(p.recv_bytes), interval),
            ),
            None => (0, 0),
        };
        let sent_bytes = counters.sent_bytes.load(Ordering::Relaxed);
        let sent_frames = counters.sent_frames.load(Ordering::Relaxed);
        let decoded = counters.decoded_frames.load(Ordering::Relaxed);
        let video_send = (
            kbps(sent_bytes.saturating_sub(prev_sent_bytes), interval),
            per_sec(sent_frames.saturating_sub(prev_sent_frames), interval),
        );
        let video_recv = (
            kbps(recv_bytes, interval),
            per_sec(decoded.saturating_sub(prev_decoded), interval),
        );
        let targets = share
            .as_ref()
            .map(|s| {
                (
                    video_kbps(s.bitrate.bitrate_kbps(), s.audio.is_some()),
                    s.bitrate.fps(),
                )
            })
            .unwrap_or((0, 0));
        let call_meta = shared
            .state()
            .call
            .as_ref()
            .map(|c| {
                (
                    c.stats.ping_ms,
                    c.muted,
                    c.deafened,
                    c.peer_muted,
                    c.remote_share,
                )
            })
            .unwrap_or((None, false, false, false, None));
        sample_logger.record(
            log,
            media_gen,
            &call,
            &audio_snap,
            share.as_ref(),
            &receiver,
            &cur,
            &sample,
            cur_loss_pct,
            interval,
            (sent_kbps, recv_kbps),
            video_send,
            targets,
            video_recv,
            call_meta,
        );
    }
    if let Some(s) = share.take() {
        s.stop("media_stop", media_gen, call_log.as_ref());
    }
    drop(receiver);
    tracing::debug!("video thread stopped");
}

#[derive(Default)]
struct SampleLogger {
    prev_audio_gen: Option<u64>,
    prev_audio_tx_bytes: u64,
    prev_audio_rx_bytes: u64,
    prev_share_rx_bytes: u64,
    prev_share_tx_bytes: u64,
}

impl SampleLogger {
    fn reset_share_tx(&mut self) {
        self.prev_share_tx_bytes = 0;
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        log: &CallLogHandle,
        media_gen: u64,
        call: &Call,
        audio_snap: &SharedAudioSnapshot,
        share: Option<&ActiveShare>,
        receiver: &VideoReceiver,
        cur: &ConnStats,
        sample: &call_video::LinkSample,
        cur_loss_pct: f32,
        interval: Duration,
        (sent_kbps, recv_kbps): (u32, u32),
        (video_send_kbps, video_send_fps): (u32, u32),
        targets: (u32, u32),
        (video_recv_kbps, video_recv_fps): (u32, u32),
        (ping_ms, muted, deafened, peer_muted, remote_share): (
            Option<u32>,
            bool,
            bool,
            bool,
            Option<(u32, u32)>,
        ),
    ) {
        let net_diag = call.diagnostics();
        let mut audio_gen = 0u64;
        let audio = lock(audio_snap).map(|snap| {
            audio_gen = snap.generation;
            if self.prev_audio_gen != Some(snap.generation) {
                self.prev_audio_gen = Some(snap.generation);
                self.prev_audio_tx_bytes = 0;
                self.prev_audio_rx_bytes = 0;
                self.prev_share_rx_bytes = 0;
            }
            let d = snap.diag;
            let tx_kbps = kbps(d.bytes_sent.saturating_sub(self.prev_audio_tx_bytes), interval);
            let rx_kbps = kbps(
                d.bytes_received.saturating_sub(self.prev_audio_rx_bytes),
                interval,
            );
            let share_rx_kbps = kbps(
                d.share
                    .bytes_received
                    .saturating_sub(self.prev_share_rx_bytes),
                interval,
            );
            self.prev_audio_tx_bytes = d.bytes_sent;
            self.prev_audio_rx_bytes = d.bytes_received;
            self.prev_share_rx_bytes = d.share.bytes_received;
            let share_rx = (d.share.active || d.share.packets_received > 0).then(|| {
                ShareAudioRxSample {
                    active: d.share.active,
                    jitter_buffered_ms: d.share.jitter_buffered_ms,
                    jitter_target_ms: d.share.jitter_target_ms,
                    rx_packets: d.share.packets_received,
                    rx_kbps: share_rx_kbps,
                    packets_lost: d.share.packets_lost,
                    packets_late: d.share.packets_late,
                    packets_dropped: d.share.packets_dropped,
                    resets: d.share.resets,
                    fec_recovered: d.share.fec_recovered,
                    plc_frames: d.share.plc_frames,
                    silence_frames: d.share.silence_frames,
                    compressed_frames: d.share.compressed_frames,
                }
            });
            AudioSample {
                input_level: round3(snap.input_level),
                output_level: round3(snap.output_level),
                muted,
                deafened,
                peer_muted,
                jitter_buffer_ms: d.jitter_buffer_ms,
                jitter_buffered_ms: d.jitter_buffered_ms,
                jitter_target_ms: d.jitter_target_ms,
                output_ring_ms: d.output_ring_ms,
                output_callback_frames: d.output_callback_frames,
                tx_packets: d.packets_sent,
                tx_kbps,
                rx_packets: d.packets_received,
                rx_kbps,
                packets_lost: d.packets_lost,
                packets_late: d.packets_late,
                packets_dropped: d.packets_dropped,
                jitter_resets: d.jitter_resets,
                fec_recovered: d.fec_recovered,
                plc_frames: d.plc_frames,
                silence_frames: d.silence_frames,
                compressed_frames: d.compressed_frames,
                input_overruns: d.input_overruns,
                output_underruns: d.output_underruns,
                capture_backlog_drops: d.capture_backlog_drops,
                incoming_queue_drops: d.incoming_queue_drops,
                share_rx,
            }
        });

        let share_gen = share.map_or(0, |s| s.share_gen);
        let video_tx = share.map(|s| {
            let st = s.sharer.stats();
            let share_audio_tx = s.audio.as_ref().map(|a| {
                let sa = a.stats();
                let tx_kbps = kbps(
                    sa.bytes_sent.saturating_sub(self.prev_share_tx_bytes),
                    interval,
                );
                self.prev_share_tx_bytes = sa.bytes_sent;
                ShareAudioTxSample {
                    tx_packets: sa.packets_sent,
                    tx_kbps,
                    silence_padded_frames: sa.silence_padded_frames,
                    backlog_drops: sa.backlog_drops,
                    reopens: sa.reopens,
                }
            });
            VideoTxSample {
                fps: video_send_fps,
                kbps: video_send_kbps,
                target_kbps: targets.0,
                target_fps: targets.1,
                captured_frames: st.captured_frames,
                capture_dropped: st.dropped_frames,
                encoded_frames: st.encoded_frames,
                keyframes: st.keyframes,
                capturing: st.capturing,
                net_dropped: cur.video_frames_dropped,
                share_audio_tx,
            }
        });

        let rx_st = receiver.stats();
        let video_rx =
            (remote_share.is_some() || rx_st.received_frames > 0 || video_recv_fps > 0).then(
                || {
                    let (w, h) = if rx_st.width > 0 && rx_st.height > 0 {
                        (rx_st.width, rx_st.height)
                    } else {
                        remote_share.unwrap_or((0, 0))
                    };
                    VideoRxSample {
                        width: w,
                        height: h,
                        fps: video_recv_fps,
                        kbps: video_recv_kbps,
                        codec: rx_st.codec.map(|c| c.name().to_string()),
                        decoder: rx_st.decoder_name,
                        received_frames: rx_st.received_frames,
                        decoded_frames: rx_st.decoded_frames,
                        keyframes_decoded: rx_st.keyframes_decoded,
                        stale_frames: rx_st.stale_frames,
                        queue_dropped: rx_st.queue_dropped_frames,
                        decode_errors: rx_st.decode_errors,
                        decoder_stalls: rx_st.decoder_stalls,
                        keyframe_requests: rx_st.keyframe_requests,
                    }
                },
            );

        log.record_with_gens(
            LogEvent::Sample(Box::new(CallSample {
                net: NetSample {
                    path: cur.path.to_string(),
                    rtt_ms: cur.rtt_ms,
                    ping_ms,
                    loss_pct: round1(cur_loss_pct),
                    sent_kbps,
                    recv_kbps,
                    cwnd: cur.congestion_window,
                    sent_packets_delta: sample.sent_delta,
                    lost_packets_delta: sample.lost_delta,
                    audio_tx_dropped: net_diag.audio_tx_dropped,
                    audio_rx_dropped: net_diag.audio_rx_dropped,
                    video_tx_queued_dropped: net_diag.video_tx_queued_dropped,
                    video_tx_inflight_reset: net_diag.video_tx_inflight_reset,
                    video_tx_inflight_reset_late: net_diag.video_tx_inflight_reset_late,
                    video_tx_inflight_reset_backlog: net_diag.video_tx_inflight_reset_backlog,
                    video_tx_inflight_reset_keyframe: net_diag.video_tx_inflight_reset_keyframe,
                    video_rx_reset: net_diag.video_rx_reset,
                    video_rx_dropped: net_diag.video_rx_dropped,
                },
                audio,
                video_tx,
                video_rx,
            })),
            CounterGens {
                media: media_gen,
                audio: audio_gen,
                share: share_gen,
            },
        );
    }
}

fn per_sec(count: u64, interval: Duration) -> u32 {
    let secs = interval.as_secs_f64();
    if secs <= 0.0 {
        0
    } else {
        (count as f64 / secs).round() as u32
    }
}

#[cfg(test)]
mod device_follow_tests {
    use super::*;

    #[test]
    fn restarts_when_a_stream_loses_its_device() {
        let t0 = Instant::now();
        let mut f = DeviceFollow::new(1);
        assert_eq!(f.check(t0, 1, false, || true), None, "nothing changed");
        assert_eq!(f.check(t0, 1, true, || false), Some("device lost"));
        // Throttled right after a restart, then allowed again.
        assert_eq!(f.check(t0 + Duration::from_millis(100), 1, true, || false), None);
        assert_eq!(
            f.check(t0 + Duration::from_secs(2), 1, true, || false),
            Some("device lost")
        );
    }

    #[test]
    fn restarts_on_device_change_only_if_the_engine_does_not_match() {
        let t0 = Instant::now();
        let mut f = DeviceFollow::new(1);
        assert_eq!(f.check(t0, 2, false, || false), None);
        // The change was consumed: no re-check until the next generation.
        assert_eq!(f.check(t0, 2, false, || panic!("not re-checked")), None);
        assert_eq!(f.check(t0, 3, false, || true), Some("device change"));
        // No engine (it failed to start): retried when `worth_restart` says so.
        let later = t0 + Duration::from_secs(5);
        assert_eq!(f.check(later, 4, false, || true), Some("device change"));
    }

    #[test]
    fn no_engine_retries_only_once_an_output_exists() {
        let none = call_audio::AudioDevices::default();
        assert!(!worth_restart(None, &none), "nothing to play on: don't retry");
        let speaker = call_audio::AudioDevices {
            outputs: vec!["Speakers".into()],
            ..Default::default()
        };
        assert!(worth_restart(None, &speaker));
        let default_only = call_audio::AudioDevices {
            default_output: Some("Speakers".into()),
            ..Default::default()
        };
        assert!(worth_restart(None, &default_only));
    }

    #[test]
    fn a_throttled_change_is_checked_after_the_gap() {
        let t0 = Instant::now();
        let mut f = DeviceFollow::new(1);
        assert_eq!(f.check(t0, 1, true, || false), Some("device lost"));
        assert_eq!(f.check(t0 + Duration::from_millis(500), 2, false, || true), None);
        assert_eq!(
            f.check(t0 + Duration::from_secs(2), 2, false, || true),
            Some("device change")
        );
    }
}
