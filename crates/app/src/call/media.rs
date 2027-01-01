//! Media for one call ("room"): one audio thread (owns the `AudioEngine`, mixes
//! incoming voice from all connected peers and shared audio from the watched sharer)
//! and one video thread (owns the `ScreenSharer`, the share's `ShareAudioCapture`,
//! the single `VideoReceiver` and `BitrateController`, drains incoming video from
//! all peers, polls per-peer link stats).
//!
//! Both pipelines stay alive across peer joins, leaves, and reconnects without
//! restarting, and zero extra per-peer threads are spawned. Dropping [`Media`]
//! stops both threads without blocking.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use call_audio::{AudioConfig, AudioDiagnostics, AudioEngine, ShareAudioCapture, ShareAudioTarget};
use call_net::{Call, ConnStats, Control, NetDiagnostics, PathKind};
use call_video::{
    BitrateController, CaptureSource, LinkSample, RttTracker, ScreenSharer, ShareSettings,
    SourceKind, VideoCodec, VideoReceiver,
};
use crossbeam_channel::{Receiver, Select, Sender, tick, unbounded};

use super::logic::{
    LossWatch, OutageWatch, ShareUpdateAction, VoiceCopies, aggregate_link_sample,
    choose_group_share_codec, decide_share_update, kbps, link_sample, loss_pct,
    share_bitrate_bounds, video_kbps,
};
use super::{NoticeKind, PeerStats, Shared, lock};
use crate::call_log::{
    AudioSample, CallLogHandle, CallSample, CounterGens, DeviceLogInfo, LogEvent, NetSample,
    PeerNetSample, ShareAudioRxSample, ShareAudioTxSample, VideoRxSample, VideoTxSample, round1,
    round3,
};

static NEXT_MEDIA_GEN: AtomicU64 = AtomicU64::new(1);
static NEXT_AUDIO_GEN: AtomicU64 = AtomicU64::new(1);
static NEXT_SHARE_GEN: AtomicU64 = AtomicU64::new(1);

pub enum AudioCmd {
    AddPeer {
        peer_id: String,
        call: Call,
        volume: f32,
    },
    RemovePeer(String),
    SetPeerVolume {
        peer_id: String,
        volume: f32,
    },
    /// Only shared audio from this peer is forwarded to playback; others are discarded.
    SetWatchedSharePeer(Option<String>),
    SetMuted(bool),
    SetDeafened(bool),
    SetDenoise(bool),
    SetVolume(f32),
    SetShareVolume(f32),
    /// The watched peer's share started or stopped: drop the playback state of its sound.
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
    AddPeer {
        peer_id: String,
        call: Call,
    },
    RemovePeer(String),
    /// The codecs this peer can decode (sent once per connection).
    PeerDecoders {
        peer_id: String,
        codecs: Vec<VideoCodec>,
    },
    /// Whether this peer wants our screen share (`Control::WatchShare`).
    SetPeerWatching {
        peer_id: String,
        watching: bool,
    },
    /// Decode video only from this peer (at most one remote share decoded at a time).
    /// `watch_gen` matches `FrameSlot::advance_generation` so frames from a previous
    /// sharer decoded in flight are discarded.
    WatchPeer {
        peer_id: Option<String>,
        watch_gen: u64,
    },
    StartShare(ShareRequest),
    /// Re-apply share settings to the active share (live audio toggle or clean restart).
    UpdateShareSettings(ShareRequest),
    StopShare,
    /// Keyframe requested by `peer_id` (ignored unless that peer is watching our share).
    RequestKeyframe(String),
    ResetReceiver,
    Stop,
}

pub struct MediaParams {
    pub shared: Shared,
    pub audio: AudioConfig,
    pub volume: f32,
    pub share_volume: f32,
    pub muted: bool,
    pub deafened: bool,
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

/// Snapshot of outgoing `Call` handles shared with encoder/capture worker threads.
/// Readers only clone the inner `Arc` under the lock and release it before sending.
type CallTargets = Arc<Mutex<Arc<Vec<Call>>>>;

/// Everyone who gets our microphone, read like [`CallTargets`].
type VoiceTargets = Arc<Mutex<Arc<Vec<VoiceTarget>>>>;

struct VoiceTarget {
    call: Call,
    /// Their link loses packets: send each one twice (see [`VoiceCopies`]).
    copies: bool,
}

/// Currently watched remote sharer `(peer_id, call)`, used by the decoder's
/// `on_need_keyframe` callback to request keyframes only from that peer.
type WatchedTarget = Arc<Mutex<Option<(String, Call)>>>;

/// Handle to the room-scoped media threads of one call.
pub struct Media {
    audio: Sender<AudioCmd>,
    video: Sender<VideoCmd>,
}

impl Media {
    pub fn start(p: MediaParams) -> Media {
        let (audio_tx, audio_rx) = unbounded();
        let (video_tx, video_rx) = unbounded();
        let audio_snap: SharedAudioSnapshot = Arc::new(Mutex::new(None));

        {
            let (shared, call_log, audio_snap) =
                (p.shared.clone(), p.call_log.clone(), audio_snap.clone());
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
                move || audio_thread(shared, cfg, levels, audio_rx, call_log, audio_snap),
            );
        }
        {
            let (shared, call_log) = (p.shared.clone(), p.call_log);
            spawn_guarded(
                "video",
                shared.clone(),
                "Screen sharing crashed",
                move || video_thread(shared, video_rx, call_log, audio_snap),
            );
        }
        Media {
            audio: audio_tx,
            video: video_tx,
        }
    }

    pub fn add_peer(&self, peer_id: String, call: Call, volume: f32) {
        self.audio(AudioCmd::AddPeer {
            peer_id: peer_id.clone(),
            call: call.clone(),
            volume,
        });
        self.video(VideoCmd::AddPeer { peer_id, call });
    }

    pub fn remove_peer(&self, peer_id: String) {
        self.audio(AudioCmd::RemovePeer(peer_id.clone()));
        self.video(VideoCmd::RemovePeer(peer_id));
    }

    pub fn set_watched_peer(&self, peer_id: Option<String>, watch_gen: u64) {
        self.audio(AudioCmd::SetWatchedSharePeer(peer_id.clone()));
        self.video(VideoCmd::WatchPeer { peer_id, watch_gen });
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
    let is_video = name == "video";
    let res = thread::Builder::new()
        .name(format!("call-{name}"))
        .spawn(move || {
            if catch_unwind(AssertUnwindSafe(f)).is_err() {
                tracing::error!("{crash_msg}");
                if is_video {
                    shared.update_call(|c| c.clear_sharing());
                }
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

struct AudioPeer {
    id: String,
    slot: u64,
    volume: f32,
    call: Call,
    voice_rx: Receiver<call_net::AudioPacket>,
    voice_open: bool,
    share_rx: Receiver<call_net::AudioPacket>,
    share_open: bool,
    loss: LossWatch,
    copies: bool,
}

fn start_engine(
    targets: &VoiceTargets,
    shared: &Shared,
    cfg: AudioConfig,
    l: Levels,
    peer_volumes: &[(u64, f32)],
    restarted: bool,
    call_log: Option<&CallLogHandle>,
) -> Option<AudioEngine> {
    let denoise = cfg.denoise;
    let targets = targets.clone();
    let mut copies = VoiceCopies::default();
    let on_packet = Box::new(move |pkt| {
        let peers = Arc::clone(&lock(&targets));
        let copy = copies.next(&pkt);
        for p in peers.iter() {
            p.call.send_audio(&pkt);
            if let Some(copy) = copy.as_ref().filter(|_| p.copies) {
                p.call.send_audio(copy);
            }
        }
    });
    match AudioEngine::start(cfg, on_packet) {
        Ok(engine) => {
            engine.set_muted(l.muted);
            engine.set_output_volume(l.effective_volume());
            engine.set_share_volume(l.share_volume);
            for &(slot, vol) in peer_volumes {
                engine.set_peer_volume(slot, vol);
            }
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
    targets: &VoiceTargets,
    shared: &Shared,
    cfg: AudioConfig,
    levels: Levels,
    peer_volumes: &[(u64, f32)],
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
    *engine = start_engine(
        targets,
        shared,
        cfg,
        levels,
        peer_volumes,
        true,
        call_log,
    );
}

fn update_audio_targets(targets: &VoiceTargets, peers: &[AudioPeer]) {
    let list: Vec<VoiceTarget> = peers
        .iter()
        .map(|p| VoiceTarget { call: p.call.clone(), copies: p.copies })
        .collect();
    *lock(targets) = Arc::new(list);
}

/// About once a second: turn copies of the voice on or off for each peer, by the loss
/// measured on the way to them.
fn update_voice_copies(
    targets: &VoiceTargets,
    peers: &mut [AudioPeer],
    call_log: Option<&CallLogHandle>,
) {
    let mut changed = false;
    LossWatch::update_all(peers.iter_mut().map(|p| (&mut p.loss, p.call.stats())));
    for p in peers.iter_mut() {
        let copies = p.loss.copies();
        if copies == p.copies {
            continue;
        }
        p.copies = copies;
        changed = true;
        tracing::debug!("voice copies to {}: {copies}", p.id);
        if let Some(log) = call_log {
            log.record(LogEvent::VoiceCopies {
                peer_id: p.id.clone(),
                on: copies,
                loss_pct: round1(p.loss.loss_pct()),
            });
        }
    }
    if changed {
        update_audio_targets(targets, peers);
    }
}

fn peer_slot_volumes(peers: &[AudioPeer]) -> Vec<(u64, f32)> {
    peers.iter().map(|p| (p.slot, p.volume)).collect()
}

fn audio_thread(
    shared: Shared,
    mut cfg: AudioConfig,
    mut levels: Levels,
    cmds: Receiver<AudioCmd>,
    call_log: Option<CallLogHandle>,
    audio_snap: SharedAudioSnapshot,
) {
    let targets: VoiceTargets = Arc::default();
    let mut peers: Vec<AudioPeer> = Vec::new();
    let mut watched_share: Option<String> = None;
    let mut next_slot: u64 = 1;

    let mut engine_gen = NEXT_AUDIO_GEN.fetch_add(1, Ordering::Relaxed);
    let mut engine = start_engine(
        &targets,
        &shared,
        cfg.clone(),
        levels,
        &[],
        false,
        call_log.as_ref(),
    );
    // After the start, which waited for the first device scan: that scan is not a change.
    let mut follow = DeviceFollow::new(call_audio::audio_devices_generation());
    let ticker = tick(Duration::from_millis(50));
    let mut last_loss_check = Instant::now();

    enum AudioEvent {
        Cmd(Result<AudioCmd, crossbeam_channel::RecvError>),
        Tick,
        Voice(usize, Result<call_net::AudioPacket, crossbeam_channel::RecvError>),
        Share(usize, Result<call_net::AudioPacket, crossbeam_channel::RecvError>),
    }

    let mut entries: Vec<(usize, usize, bool)> = Vec::new();
    loop {
        let ev = {
            let mut sel = Select::new();
            let cmd_idx = sel.recv(&cmds);
            let tick_idx = sel.recv(&ticker);
            entries.clear();
            for (i, p) in peers.iter().enumerate() {
                if p.voice_open {
                    entries.push((sel.recv(&p.voice_rx), i, true));
                }
                if p.share_open {
                    entries.push((sel.recv(&p.share_rx), i, false));
                }
            }
            let oper = sel.select();
            let idx = oper.index();
            if idx == cmd_idx {
                AudioEvent::Cmd(oper.recv(&cmds))
            } else if idx == tick_idx {
                let _ = oper.recv(&ticker);
                AudioEvent::Tick
            } else {
                let &(_, peer_idx, is_voice) = entries
                    .iter()
                    .find(|&&(op_idx, _, _)| op_idx == idx)
                    .expect("selected index came from entries");
                if is_voice {
                    AudioEvent::Voice(peer_idx, oper.recv(&peers[peer_idx].voice_rx))
                } else {
                    AudioEvent::Share(peer_idx, oper.recv(&peers[peer_idx].share_rx))
                }
            }
        };

        match ev {
            AudioEvent::Voice(peer_idx, Ok(pkt)) => {
                if let Some(e) = &engine {
                    e.push_peer_audio(peers[peer_idx].slot, pkt);
                }
            }
            AudioEvent::Voice(peer_idx, Err(_)) => {
                peers[peer_idx].voice_open = false;
            }
            AudioEvent::Share(peer_idx, Ok(pkt)) => {
                if watched_share.as_deref() == Some(peers[peer_idx].id.as_str())
                    && let Some(e) = &engine
                {
                    e.push_share_audio(pkt);
                }
            }
            AudioEvent::Share(peer_idx, Err(_)) => {
                peers[peer_idx].share_open = false;
            }
            AudioEvent::Cmd(Ok(cmd)) => match cmd {
                AudioCmd::AddPeer {
                    peer_id,
                    call,
                    volume,
                } => {
                    let voice_rx = call.audio_rx();
                    let share_rx = call.share_audio_rx();
                    let (slot, replaced) =
                        if let Some(existing) = peers.iter_mut().find(|p| p.id == peer_id) {
                            existing.volume = volume;
                            existing.call = call;
                            existing.voice_rx = voice_rx;
                            existing.voice_open = true;
                            existing.share_rx = share_rx;
                            existing.share_open = true;
                            existing.loss = LossWatch::default();
                            existing.copies = false;
                            (existing.slot, true)
                        } else {
                            let slot = next_slot;
                            next_slot += 1;
                            peers.push(AudioPeer {
                                id: peer_id.clone(),
                                slot,
                                volume,
                                call,
                                voice_rx,
                                voice_open: true,
                                share_rx,
                                share_open: true,
                                loss: LossWatch::default(),
                                copies: false,
                            });
                            (slot, false)
                        };
                    if let Some(e) = &engine {
                        if replaced {
                            // Reset old jitter buffer and decoder before accepting the new stream.
                            e.remove_peer(slot);
                            if watched_share.as_deref() == Some(peer_id.as_str()) {
                                e.end_share_audio();
                            }
                        }
                        e.set_peer_volume(slot, volume);
                    }
                    update_audio_targets(&targets, &peers);
                }
                AudioCmd::RemovePeer(peer_id) => {
                    if let Some(pos) = peers.iter().position(|p| p.id == peer_id) {
                        let removed = peers.swap_remove(pos);
                        if let Some(e) = &engine {
                            e.remove_peer(removed.slot);
                        }
                        if watched_share.as_deref() == Some(removed.id.as_str()) {
                            watched_share = None;
                            if let Some(e) = &engine {
                                e.end_share_audio();
                            }
                        }
                        update_audio_targets(&targets, &peers);
                    }
                }
                AudioCmd::SetPeerVolume { peer_id, volume } => {
                    if let Some(p) = peers.iter_mut().find(|p| p.id == peer_id) {
                        p.volume = volume;
                        if let Some(e) = &engine {
                            e.set_peer_volume(p.slot, volume);
                        }
                    }
                }
                AudioCmd::SetWatchedSharePeer(next) => {
                    if watched_share != next {
                        watched_share = next;
                        if let Some(e) = &engine {
                            e.end_share_audio();
                        }
                    }
                }
                AudioCmd::SetMuted(m) => {
                    levels.muted = m;
                    if let Some(e) = &engine {
                        e.set_muted(m);
                    }
                }
                AudioCmd::SetDeafened(d) => {
                    levels.deafened = d;
                    if let Some(e) = &engine {
                        e.set_output_volume(levels.effective_volume());
                    }
                }
                AudioCmd::SetDenoise(on) => {
                    cfg.denoise = on;
                    if let Some(e) = &engine {
                        e.set_denoise(on);
                    }
                }
                AudioCmd::SetVolume(v) => {
                    levels.volume = v;
                    if let Some(e) = &engine {
                        e.set_output_volume(levels.effective_volume());
                    }
                }
                AudioCmd::SetShareVolume(v) => {
                    levels.share_volume = v;
                    if let Some(e) = &engine {
                        e.set_share_volume(v);
                    }
                }
                AudioCmd::EndShareAudio => {
                    if let Some(e) = &engine {
                        e.end_share_audio();
                    }
                }
                AudioCmd::Restart(new_cfg) => {
                    cfg = new_cfg;
                    let vols = peer_slot_volumes(&peers);
                    restart_engine(
                        &mut engine,
                        &mut engine_gen,
                        "restart",
                        &targets,
                        &shared,
                        cfg.clone(),
                        levels,
                        &vols,
                        call_log.as_ref(),
                        &audio_snap,
                    );
                }
                AudioCmd::Stop => break,
            },
            AudioEvent::Cmd(Err(_)) => break,
            AudioEvent::Tick => {
                if last_loss_check.elapsed() >= Duration::from_secs(1) {
                    last_loss_check = Instant::now();
                    update_voice_copies(&targets, &mut peers, call_log.as_ref());
                }
                // Follow hot-plugged/unplugged devices and default-device switches.
                let reason = follow.check(
                    Instant::now(),
                    call_audio::audio_devices_generation(),
                    engine.as_ref().is_some_and(|e| e.device_lost()),
                    || worth_restart(engine.as_ref(), &call_audio::audio_devices()),
                );
                if let Some(reason) = reason {
                    tracing::info!("restarting audio: {reason}");
                    let vols = peer_slot_volumes(&peers);
                    restart_engine(
                        &mut engine,
                        &mut engine_gen,
                        reason,
                        &targets,
                        &shared,
                        cfg.clone(),
                        levels,
                        &vols,
                        call_log.as_ref(),
                        &audio_snap,
                    );
                }
                let (input, output, stats, levels_by_slot) = match &engine {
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
                        (input, output, e.stats(), e.peer_levels())
                    }
                    None => {
                        if call_log.is_some() {
                            *lock(&audio_snap) = None;
                        }
                        (0.0, 0.0, Default::default(), Vec::new())
                    }
                };
                // Levels refresh often; the UI repaints on its own timer during calls.
                if let Some(c) = shared.state().call.as_mut() {
                    c.input_level = input;
                    c.output_level = output;
                    c.stats.jitter_buffer_ms = stats.jitter_buffer_ms;
                    c.stats.packets_lost = stats.packets_lost;
                    c.stats.packets_late = stats.packets_late;
                    for p in &mut c.peers {
                        let lvl = peers
                            .iter()
                            .find(|ap| ap.id == p.id)
                            .and_then(|ap| {
                                levels_by_slot
                                    .binary_search_by_key(&ap.slot, |&(s, _)| s)
                                    .ok()
                                    .map(|idx| levels_by_slot[idx].1)
                            })
                            .unwrap_or(0.0);
                        p.audio_level = lvl;
                    }
                }
            }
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

/// Minimum time between forced IDR keyframes per peer on `WatchShare(false -> true)`
/// toggles, preventing a peer from spamming forced keyframes and resetting other viewers.
const WATCH_FORCE_KF_COOLDOWN: Duration = Duration::from_secs(2);

struct VideoPeer {
    id: String,
    call: Call,
    video_rx: Receiver<call_net::EncodedFrame>,
    video_open: bool,
    decoders: Vec<VideoCodec>,
    watching_us: bool,
    last_forced_kf: Option<Instant>,
    rtt_tracker: RttTracker,
    outage: OutageWatch,
    prev_stats: Option<ConnStats>,
}

struct ActiveShare {
    share_gen: u64,
    sharer: ScreenSharer,
    actual_fps: u32,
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
    watchers: &CallTargets,
    shared: &Shared,
    src: &CaptureSource,
    call_log: Option<&CallLogHandle>,
) -> (Option<ShareAudioCapture>, Option<String>) {
    let (target, label) = match src.kind {
        // A whole screen: everything that plays, except the call itself (the peers'
        // voices would echo back to them).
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
    let targets = watchers.clone();
    let on_packet = Box::new(move |pkt: call_net::AudioPacket| {
        let peers = Arc::clone(&lock(&targets));
        for call in peers.iter() {
            call.send_share_audio(&pkt);
        }
    });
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

fn broadcast_control(peers: &[VideoPeer], msg: &Control) {
    for p in peers {
        if let Err(e) = p.call.send_control(msg.clone()) {
            tracing::debug!("send_control to {} failed: {e:#}", p.id);
        }
    }
}

fn choose_codec_for_peers(req: &ShareRequest, peers: &[VideoPeer]) -> VideoCodec {
    let peer_slices: Vec<&[VideoCodec]> = peers.iter().map(|p| p.decoders.as_slice()).collect();
    choose_group_share_codec(req.codec_pref, &call_video::encodable_codecs(), &peer_slices)
}

fn update_watcher_targets(
    watcher_targets: &CallTargets,
    peers: &[VideoPeer],
    shared: &Shared,
) -> usize {
    let list: Vec<Call> = peers
        .iter()
        .filter(|p| p.watching_us)
        .map(|p| p.call.clone())
        .collect();
    let count = list.len();
    *lock(watcher_targets) = Arc::new(list);
    shared.update_call(|c| c.share_watchers = count);
    count
}

fn clear_watchers(peers: &mut [VideoPeer], watcher_targets: &CallTargets, shared: &Shared) {
    for p in peers.iter_mut() {
        p.watching_us = false;
    }
    update_watcher_targets(watcher_targets, peers, shared);
}

fn update_watched_target(
    watched_target: &WatchedTarget,
    watched_peer_id: Option<&str>,
    peers: &[VideoPeer],
) {
    let target = watched_peer_id.and_then(|id| {
        peers
            .iter()
            .find(|p| p.id == id)
            .map(|p| (p.id.clone(), p.call.clone()))
    });
    *lock(watched_target) = target;
}

#[allow(clippy::too_many_arguments)]
fn start_share(
    peers: &[VideoPeer],
    watcher_targets: &CallTargets,
    shared: &Shared,
    counters: &Arc<Counters>,
    req: &ShareRequest,
    call_log: Option<&CallLogHandle>,
) -> Option<ActiveShare> {
    let src = &req.source;
    let codec = choose_codec_for_peers(req, peers);
    let hardware = call_video::has_hardware_encoder();
    let relayed = peers.iter().any(|p| p.call.stats().path == PathKind::Relay);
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
    let targets = watcher_targets.clone();
    let c = counters.clone();
    let on_frame = Box::new(move |frame: call_net::EncodedFrame| {
        let list = Arc::clone(&lock(&targets));
        if list.is_empty() {
            return;
        }
        c.sent_bytes
            .fetch_add(frame.data.len() as u64, Ordering::Relaxed);
        c.sent_frames.fetch_add(1, Ordering::Relaxed);
        // Avoid cloning EncodedFrame when there is only one watcher (including all 1:1 calls).
        if let Some((last, rest)) = list.split_last() {
            for call in rest {
                call.send_video(frame.clone());
            }
            last.send_video(frame);
        }
    });
    let (audio, audio_target) = if req.audio {
        start_share_audio(watcher_targets, shared, src, call_log)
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
            broadcast_control(
                peers,
                &Control::ScreenShareStarted {
                    width,
                    height,
                    fps: actual_fps,
                    audio: with_audio,
                },
            );
            // Pause encoding until at least one peer sends `WatchShare(true)`, avoiding
            // wasted CPU/GPU work and ghost pacing backlog from discarded frames.
            if peers.iter().all(|p| !p.watching_us) {
                sharer.set_paused(true);
            }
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
                actual_fps,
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
            shared.update_call(|c| c.clear_sharing());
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

/// If we are actively sharing and the best common codec across all connected peers
/// changed (e.g. a peer's decoder list arrived, or an H.264-only peer left), restart
/// the hardware share in the new codec.
#[allow(clippy::too_many_arguments)]
fn maybe_renegotiate_codec(
    share: &mut Option<ActiveShare>,
    last_request: &mut Option<ShareRequest>,
    peers: &mut [VideoPeer],
    watcher_targets: &CallTargets,
    shared: &Shared,
    counters: &Arc<Counters>,
    media_gen: u64,
    sample_logger: &mut SampleLogger,
    call_log: Option<&CallLogHandle>,
) {
    let (Some(s), Some(req)) = (share.as_ref(), last_request.as_ref()) else {
        return;
    };
    if !s.sharer.is_hardware() {
        return;
    }
    let wanted = choose_codec_for_peers(req, peers);
    if s.sharer.codec() == wanted {
        return;
    }
    tracing::info!("restarting the share in {}", wanted.name());
    if let Some(old) = share.take() {
        old.stop("codec_switch", media_gen, call_log);
    }
    clear_watchers(peers, watcher_targets, shared);
    sample_logger.reset_share_tx();
    *share = start_share(peers, watcher_targets, shared, counters, req, call_log);
    if share.is_none() {
        *last_request = None;
        broadcast_control(peers, &Control::ScreenShareStopped);
    }
}

fn worst_path(a: PathKind, b: PathKind) -> PathKind {
    match (a, b) {
        (PathKind::Relay, _) | (_, PathKind::Relay) => PathKind::Relay,
        (PathKind::Direct, _) | (_, PathKind::Direct) => PathKind::Direct,
        (PathKind::Unknown, PathKind::Unknown) => PathKind::Unknown,
    }
}

fn video_thread(
    shared: Shared,
    cmds: Receiver<VideoCmd>,
    call_log: Option<CallLogHandle>,
    audio_snap: SharedAudioSnapshot,
) {
    let media_gen = NEXT_MEDIA_GEN.fetch_add(1, Ordering::Relaxed);
    let counters = Arc::new(Counters::default());
    let watcher_targets: CallTargets = Arc::new(Mutex::new(Arc::new(Vec::new())));
    let watched_target: WatchedTarget = Arc::new(Mutex::new(None));
    let active_watch_gen = Arc::new(AtomicU64::new(0));

    let receiver = {
        let (slot_shared, c, decode_gen) = (
            shared.clone(),
            counters.clone(),
            active_watch_gen.clone(),
        );
        let on_decoded = Box::new(move |frame| {
            let generation = decode_gen.load(Ordering::Acquire);
            if slot_shared.frame.put_for(generation, frame) {
                c.decoded_frames.fetch_add(1, Ordering::Relaxed);
                // Hidden in the tray: keep only the latest frame, don't wake the UI.
                if !crate::desktop::window::is_hidden() {
                    slot_shared.repaint();
                }
            }
        });
        let target_slot = watched_target.clone();
        let log = call_log.clone();
        let on_need_keyframe = Box::new(move || {
            let target = lock(&target_slot).clone();
            if let Some((peer_id, call)) = target {
                if let Some(l) = &log {
                    l.record(LogEvent::KeyframeRequest {
                        peer_id: Some(peer_id),
                        direction: "sent".into(),
                    });
                }
                let _ = call.send_control(Control::RequestKeyframe);
            }
        });
        VideoReceiver::start(on_decoded, on_need_keyframe)
    };

    let mut peers: Vec<VideoPeer> = Vec::new();
    let mut retired_video_dropped: u64 = 0;
    let mut watched_peer_id: Option<String> = None;
    let mut share: Option<ActiveShare> = None;
    let mut last_request: Option<ShareRequest> = None;
    let ticker = tick(Duration::from_secs(1));

    let mut last_tick = Instant::now();
    let (mut recv_bytes, mut prev_sent_bytes, mut prev_sent_frames, mut prev_decoded) =
        (0u64, 0u64, 0u64, 0u64);
    let mut sample_logger = SampleLogger::default();

    enum VideoEvent {
        Cmd(Result<VideoCmd, crossbeam_channel::RecvError>),
        Tick,
        Frame(usize, Result<call_net::EncodedFrame, crossbeam_channel::RecvError>),
    }

    let mut entries: Vec<(usize, usize)> = Vec::new();
    loop {
        let ev = {
            let mut sel = Select::new();
            let cmd_idx = sel.recv(&cmds);
            let tick_idx = sel.recv(&ticker);
            entries.clear();
            for (i, p) in peers.iter().enumerate() {
                if p.video_open {
                    entries.push((sel.recv(&p.video_rx), i));
                }
            }
            let oper = sel.select();
            let idx = oper.index();
            if idx == cmd_idx {
                VideoEvent::Cmd(oper.recv(&cmds))
            } else if idx == tick_idx {
                let _ = oper.recv(&ticker);
                VideoEvent::Tick
            } else {
                let &(_, peer_idx) = entries
                    .iter()
                    .find(|&&(op_idx, _)| op_idx == idx)
                    .expect("selected index came from entries");
                VideoEvent::Frame(peer_idx, oper.recv(&peers[peer_idx].video_rx))
            }
        };

        match ev {
            VideoEvent::Frame(peer_idx, Ok(frame)) => {
                if watched_peer_id.as_deref() == Some(peers[peer_idx].id.as_str()) {
                    recv_bytes += frame.data.len() as u64;
                    receiver.push(frame);
                }
            }
            VideoEvent::Frame(peer_idx, Err(_)) => {
                peers[peer_idx].video_open = false;
            }
            VideoEvent::Cmd(Ok(cmd)) => match cmd {
                VideoCmd::AddPeer { peer_id, call } => {
                    let video_rx = call.video_rx();
                    if let Some(s) = &share {
                        let (width, height) = s.sharer.resolution();
                        let _ = call.send_control(Control::ScreenShareStarted {
                            width,
                            height,
                            fps: s.actual_fps,
                            audio: s.audio.is_some(),
                        });
                    }
                    let replaced = if let Some(existing) = peers.iter_mut().find(|p| p.id == peer_id) {
                        retired_video_dropped = retired_video_dropped
                            .saturating_add(existing.call.stats().video_frames_dropped);
                        existing.call = call;
                        existing.video_rx = video_rx;
                        existing.video_open = true;
                        existing.decoders = vec![VideoCodec::H264];
                        existing.watching_us = false;
                        existing.last_forced_kf = None;
                        existing.rtt_tracker.reset();
                        existing.outage = OutageWatch::default();
                        existing.prev_stats = None;
                        true
                    } else {
                        peers.push(VideoPeer {
                            id: peer_id.clone(),
                            call,
                            video_rx,
                            video_open: true,
                            decoders: vec![VideoCodec::H264],
                            watching_us: false,
                            last_forced_kf: None,
                            rtt_tracker: RttTracker::default(),
                            outage: OutageWatch::default(),
                            prev_stats: None,
                        });
                        false
                    };
                    if replaced && watched_peer_id.as_deref() == Some(peer_id.as_str()) {
                        receiver.reset();
                        receiver.set_rtt(0);
                        shared.frame.clear();
                        recv_bytes = 0;
                    }
                    let count = update_watcher_targets(&watcher_targets, &peers, &shared);
                    if let Some(s) = &share {
                        s.sharer.set_paused(count == 0);
                    }
                    update_watched_target(&watched_target, watched_peer_id.as_deref(), &peers);
                }
                VideoCmd::RemovePeer(peer_id) => {
                    if let Some(pos) = peers.iter().position(|p| p.id == peer_id) {
                        let removed = peers.swap_remove(pos);
                        retired_video_dropped = retired_video_dropped
                            .saturating_add(removed.call.stats().video_frames_dropped);
                        let count = update_watcher_targets(&watcher_targets, &peers, &shared);
                        if let Some(s) = &share {
                            s.sharer.set_paused(count == 0);
                        }
                        if watched_peer_id.as_deref() == Some(peer_id.as_str()) {
                            watched_peer_id = None;
                            receiver.reset();
                            shared.frame.clear();
                            recv_bytes = 0;
                        }
                        update_watched_target(&watched_target, watched_peer_id.as_deref(), &peers);
                        maybe_renegotiate_codec(
                            &mut share,
                            &mut last_request,
                            &mut peers,
                            &watcher_targets,
                            &shared,
                            &counters,
                            media_gen,
                            &mut sample_logger,
                            call_log.as_ref(),
                        );
                    }
                }
                VideoCmd::PeerDecoders {
                    peer_id,
                    mut codecs,
                } => {
                    if !codecs.contains(&VideoCodec::H264) {
                        codecs.push(VideoCodec::H264);
                    }
                    if let Some(p) = peers.iter_mut().find(|p| p.id == peer_id) {
                        p.decoders = codecs;
                        maybe_renegotiate_codec(
                            &mut share,
                            &mut last_request,
                            &mut peers,
                            &watcher_targets,
                            &shared,
                            &counters,
                            media_gen,
                            &mut sample_logger,
                            call_log.as_ref(),
                        );
                    }
                }
                VideoCmd::SetPeerWatching { peer_id, watching } => {
                    let mut changed = false;
                    let mut should_force_kf = false;
                    let mut should_request_kf = false;
                    if let Some(p) = peers.iter_mut().find(|p| p.id == peer_id)
                        && p.watching_us != watching
                    {
                        p.watching_us = watching;
                        changed = true;
                        if watching {
                            p.rtt_tracker.reset();
                            let now = Instant::now();
                            if p.last_forced_kf.is_none_or(|t| {
                                now.saturating_duration_since(t) >= WATCH_FORCE_KF_COOLDOWN
                            }) {
                                p.last_forced_kf = Some(now);
                                should_force_kf = true;
                            } else {
                                should_request_kf = true;
                            }
                        }
                    }
                    if changed {
                        let count = update_watcher_targets(&watcher_targets, &peers, &shared);
                        if let Some(s) = &share {
                            s.sharer.set_paused(count == 0);
                            if should_force_kf {
                                // A new viewer hasn't seen our previous keyframe: force one now.
                                s.sharer.force_keyframe();
                            } else if should_request_kf {
                                // Rate-limited fallback when the same peer toggles rapidly.
                                s.sharer.request_keyframe();
                            }
                        }
                    }
                }
                VideoCmd::WatchPeer {
                    peer_id: next,
                    watch_gen,
                } => {
                    let changed = watched_peer_id != next;
                    watched_peer_id = next;
                    if changed {
                        update_watched_target(&watched_target, watched_peer_id.as_deref(), &peers);
                        receiver.reset();
                        let rtt = peers.iter().find(|p| watched_peer_id.as_ref() == Some(&p.id));
                        receiver.set_rtt(rtt.map_or(0, |p| p.call.stats().rtt_ms));
                        recv_bytes = 0;
                    }
                    active_watch_gen.store(watch_gen, Ordering::Release);
                }
                VideoCmd::StartShare(req) => {
                    let had_share = share.is_some();
                    if let Some(old) = share.take() {
                        old.stop("replaced", media_gen, call_log.as_ref());
                    }
                    clear_watchers(&mut peers, &watcher_targets, &shared);
                    sample_logger.reset_share_tx();
                    share = start_share(
                        &peers,
                        &watcher_targets,
                        &shared,
                        &counters,
                        &req,
                        call_log.as_ref(),
                    );
                    if share.is_some() {
                        last_request = Some(req);
                    } else {
                        last_request = None;
                        if had_share {
                            broadcast_control(&peers, &Control::ScreenShareStopped);
                        }
                    }
                }
                VideoCmd::UpdateShareSettings(req) => {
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
                                        &watcher_targets,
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
                                clear_watchers(&mut peers, &watcher_targets, &shared);
                                sample_logger.reset_share_tx();
                                share = start_share(
                                    &peers,
                                    &watcher_targets,
                                    &shared,
                                    &counters,
                                    &req,
                                    call_log.as_ref(),
                                );
                                if share.is_some() {
                                    last_request = Some(req);
                                } else {
                                    last_request = None;
                                    broadcast_control(&peers, &Control::ScreenShareStopped);
                                }
                            }
                        }
                    }
                }
                VideoCmd::StopShare => {
                    last_request = None;
                    if let Some(old) = share.take() {
                        old.stop("user", media_gen, call_log.as_ref());
                        broadcast_control(&peers, &Control::ScreenShareStopped);
                    }
                    clear_watchers(&mut peers, &watcher_targets, &shared);
                    sample_logger.reset_share_tx();
                    shared.update_call(|c| c.clear_sharing());
                }
                VideoCmd::RequestKeyframe(peer_id) => {
                    if peers.iter().any(|p| p.id == peer_id && p.watching_us)
                        && let Some(s) = &share
                    {
                        if let Some(log) = &call_log {
                            log.record(LogEvent::KeyframeRequest {
                                peer_id: Some(peer_id),
                                direction: "received".into(),
                            });
                        }
                        s.sharer.request_keyframe();
                    }
                }
                VideoCmd::ResetReceiver => receiver.reset(),
                VideoCmd::Stop => break,
            },
            VideoEvent::Cmd(Err(_)) => break,
            VideoEvent::Tick => {
                let now = Instant::now();
                let interval = now - last_tick;
                last_tick = now;

                let sent_bytes = counters.sent_bytes.load(Ordering::Relaxed);
                let sent_frames = counters.sent_frames.load(Ordering::Relaxed);
                let decoded = counters.decoded_frames.load(Ordering::Relaxed);
                let video_send_kbps = kbps(sent_bytes - prev_sent_bytes, interval);
                let video_send_fps = per_sec(sent_frames - prev_sent_frames, interval);
                let video_recv_kbps = kbps(recv_bytes, interval);
                let video_recv_fps = per_sec(decoded - prev_decoded, interval);
                (prev_sent_bytes, prev_sent_frames, prev_decoded, recv_bytes) =
                    (sent_bytes, sent_frames, decoded, 0);

                let poll = poll_peers(&mut peers, interval, retired_video_dropped);
                let watched = |e: &&PeerPollEntry| watched_peer_id.as_ref() == Some(&e.id);
                if let Some(e) = poll.entries.iter().find(watched) {
                    receiver.set_rtt(e.rtt_ms);
                }

                let mut targets = (0, 0);
                let encoder = share
                    .as_ref()
                    .map(|s| format!("{} · {}", s.sharer.codec().name(), s.sharer.encoder_name()));
                if let Some(s) = share.as_mut() {
                    let with_audio = s.audio.is_some();
                    // Adapt only to peers actively watching our share; 0 watchers pauses adaptation.
                    // Per-peer RTT baselines avoid treating a healthy higher-RTT joiner as congestion.
                    if let Some(agg) = aggregate_link_sample(&poll.watcher_samples)
                        && let Some((link_kbps, fps)) =
                            s.bitrate.update_with_rtt(agg, poll.any_watcher_rtt_rising)
                    {
                        let video = video_kbps(link_kbps, with_audio);
                        tracing::debug!(
                            "link target {link_kbps} kbps, video {video} kbps @ {fps} fps"
                        );
                        s.sharer.set_bitrate_kbps(video);
                        s.sharer.set_fps(fps);
                        if let Some(log) = &call_log {
                            log.record(LogEvent::BitrateChange {
                                link_target_kbps: link_kbps,
                                video_target_kbps: video,
                                target_fps: fps,
                                rtt_ms: agg.rtt_ms,
                                loss_pct: round1(loss_pct(&agg)),
                                dropped_frames_delta: agg.dropped_frames_delta,
                            });
                        }
                    }
                    targets = (video_kbps(s.bitrate.bitrate_kbps(), with_audio), s.bitrate.fps());
                }

                let meta = apply_stats_to_ui(
                    &shared,
                    &poll,
                    (video_send_kbps, video_send_fps),
                    targets,
                    encoder,
                    (video_recv_kbps, video_recv_fps),
                );

                if let Some(log) = &call_log {
                    sample_logger.record(
                        log,
                        media_gen,
                        &poll,
                        &audio_snap,
                        share.as_ref(),
                        &receiver,
                        interval,
                        (video_send_kbps, video_send_fps),
                        targets,
                        (video_recv_kbps, video_recv_fps),
                        meta,
                    );
                }
            }
        }
    }

    // Emit one final snapshot so trailing audio/video/net counters since the last 1 Hz tick
    // are captured before stopping the pipelines.
    if let Some(log) = &call_log {
        let interval = Instant::now() - last_tick;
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
        let poll = poll_peers(&mut peers, interval, retired_video_dropped);
        let meta = read_ui_meta(&shared, &poll);
        sample_logger.record(
            log,
            media_gen,
            &poll,
            &audio_snap,
            share.as_ref(),
            &receiver,
            interval,
            video_send,
            targets,
            video_recv,
            meta,
        );
    }

    if let Some(s) = share.take() {
        s.stop("media_stop", media_gen, call_log.as_ref());
    }
    drop(receiver);
    tracing::debug!("video thread stopped");
}

struct PeerPollEntry {
    id: String,
    watching_us: bool,
    path: PathKind,
    rtt_ms: u32,
    loss_pct: f32,
    sent_kbps: u32,
    recv_kbps: u32,
    outage: OutageWatch,
}

struct PollResult {
    entries: Vec<PeerPollEntry>,
    watcher_samples: Vec<LinkSample>,
    any_watcher_rtt_rising: bool,
    watcher_count: usize,
    agg_path: PathKind,
    agg_rtt_ms: u32,
    agg_loss_pct: f32,
    total_sent_kbps: u32,
    total_recv_kbps: u32,
    min_cwnd: u64,
    total_sent_packets_delta: u64,
    total_lost_packets_delta: u64,
    total_frames_dropped: u64,
    diag: NetDiagnostics,
}

fn poll_peers(peers: &mut [VideoPeer], interval: Duration, retired_video_dropped: u64) -> PollResult {
    let mut entries = Vec::with_capacity(peers.len());
    let mut watcher_samples = Vec::new();
    let mut any_watcher_rtt_rising = false;
    let mut watcher_count = 0usize;
    let mut agg_path = PathKind::Unknown;
    let mut agg_rtt_ms = 0u32;
    let mut agg_loss_pct = 0.0f32;
    let mut total_sent_kbps = 0u32;
    let mut total_recv_kbps = 0u32;
    let mut min_cwnd: Option<u64> = None;
    let mut total_sent_packets_delta = 0u64;
    let mut total_lost_packets_delta = 0u64;
    let mut total_frames_dropped = retired_video_dropped;
    let mut diag = NetDiagnostics::default();

    for p in peers.iter_mut() {
        let cur = p.call.stats();
        let d = p.call.diagnostics();
        let sample = link_sample(p.prev_stats.as_ref(), &cur);
        let lp = loss_pct(&sample);
        let (sent_kbps, recv_kbps) = match &p.prev_stats {
            Some(prev) => (
                kbps(cur.sent_bytes.saturating_sub(prev.sent_bytes), interval),
                kbps(cur.recv_bytes.saturating_sub(prev.recv_bytes), interval),
            ),
            None => (0, 0),
        };
        let outage = p.prev_stats.as_ref().is_some_and(|prev| {
            p.outage.is_outage(cur.recv_bytes.saturating_sub(prev.recv_bytes), interval)
        });
        if p.watching_us {
            watcher_count += 1;
            if p.prev_stats.is_some() && !outage {
                any_watcher_rtt_rising |= p.rtt_tracker.observe(cur.rtt_ms);
                watcher_samples.push(sample);
            }
        }
        agg_path = worst_path(agg_path, cur.path);
        agg_rtt_ms = agg_rtt_ms.max(cur.rtt_ms);
        agg_loss_pct = agg_loss_pct.max(lp);
        total_sent_kbps = total_sent_kbps.saturating_add(sent_kbps);
        total_recv_kbps = total_recv_kbps.saturating_add(recv_kbps);
        if cur.congestion_window > 0 {
            min_cwnd = Some(min_cwnd.map_or(cur.congestion_window, |m| m.min(cur.congestion_window)));
        }
        total_sent_packets_delta += sample.sent_delta;
        total_lost_packets_delta += sample.lost_delta;
        total_frames_dropped += cur.video_frames_dropped;

        diag.audio_tx_dropped += d.audio_tx_dropped;
        diag.audio_rx_dropped += d.audio_rx_dropped;
        diag.video_tx_queued_dropped += d.video_tx_queued_dropped;
        diag.video_tx_inflight_reset += d.video_tx_inflight_reset;
        diag.video_tx_inflight_reset_late += d.video_tx_inflight_reset_late;
        diag.video_tx_inflight_reset_backlog += d.video_tx_inflight_reset_backlog;
        diag.video_tx_inflight_reset_keyframe += d.video_tx_inflight_reset_keyframe;
        diag.video_rx_reset += d.video_rx_reset;
        diag.video_rx_dropped += d.video_rx_dropped;

        entries.push(PeerPollEntry {
            id: p.id.clone(),
            watching_us: p.watching_us,
            path: cur.path,
            rtt_ms: cur.rtt_ms,
            loss_pct: lp,
            sent_kbps,
            recv_kbps,
            outage: p.outage,
        });
        p.prev_stats = Some(cur);
    }

    PollResult {
        entries,
        watcher_samples,
        any_watcher_rtt_rising,
        watcher_count,
        agg_path,
        agg_rtt_ms,
        agg_loss_pct,
        total_sent_kbps,
        total_recv_kbps,
        min_cwnd: min_cwnd.unwrap_or(0),
        total_sent_packets_delta,
        total_lost_packets_delta,
        total_frames_dropped,
        diag,
    }
}

struct UiSampleMeta {
    ping_ms: Option<u32>,
    peer_pings: Vec<(String, Option<u32>)>,
    muted: bool,
    deafened: bool,
    any_peer_muted: bool,
    watched_size: Option<(u32, u32)>,
}

fn apply_stats_to_ui(
    shared: &Shared,
    poll: &PollResult,
    (video_send_kbps, video_send_fps): (u32, u32),
    targets: (u32, u32),
    encoder: Option<String>,
    (video_recv_kbps, video_recv_fps): (u32, u32),
) -> UiSampleMeta {
    let mut meta = UiSampleMeta {
        ping_ms: None,
        peer_pings: Vec::with_capacity(poll.entries.len()),
        muted: false,
        deafened: false,
        any_peer_muted: false,
        watched_size: None,
    };
    if let Some(c) = shared.state().call.as_mut() {
        let mut worst_ping: Option<u32> = None;
        for e in &poll.entries {
            if let Some(p) = c.peer_mut(&e.id) {
                let ping = e.outage.ping_ms(p.stats.ping_ms);
                p.stats = PeerStats {
                    path: e.path,
                    rtt_ms: e.rtt_ms,
                    ping_ms: ping,
                    loss_pct: e.loss_pct,
                    sent_kbps: e.sent_kbps,
                    recv_kbps: e.recv_kbps,
                };
                if let Some(ms) = ping {
                    worst_ping = Some(worst_ping.map_or(ms, |w| w.max(ms)));
                }
                meta.peer_pings.push((e.id.clone(), ping));
            }
        }
        c.share_watchers = poll.watcher_count;
        let st = &mut c.stats;
        st.path = poll.agg_path;
        st.rtt_ms = poll.agg_rtt_ms;
        st.ping_ms = worst_ping;
        st.loss_pct = poll.agg_loss_pct;
        st.sent_kbps = poll.total_sent_kbps;
        st.recv_kbps = poll.total_recv_kbps;
        st.frames_dropped = poll.total_frames_dropped;
        st.video_send_kbps = video_send_kbps;
        st.video_send_fps = video_send_fps;
        st.video_target_kbps = targets.0;
        st.video_target_fps = targets.1;
        st.video_encoder = encoder;
        st.video_recv_kbps = video_recv_kbps;
        st.video_recv_fps = video_recv_fps;

        meta.ping_ms = st.ping_ms;
        meta.muted = c.muted;
        meta.deafened = c.deafened;
        meta.any_peer_muted = c.peers.iter().any(|p| p.is_connected() && p.muted);
        meta.watched_size = c.watched_size();
    }
    meta
}

fn read_ui_meta(shared: &Shared, poll: &PollResult) -> UiSampleMeta {
    let mut meta = UiSampleMeta {
        ping_ms: None,
        peer_pings: Vec::with_capacity(poll.entries.len()),
        muted: false,
        deafened: false,
        any_peer_muted: false,
        watched_size: None,
    };
    if let Some(c) = shared.state().call.as_ref() {
        for e in &poll.entries {
            let ping = c.peer(&e.id).and_then(|p| p.stats.ping_ms);
            meta.peer_pings.push((e.id.clone(), ping));
        }
        meta.ping_ms = c.stats.ping_ms;
        meta.muted = c.muted;
        meta.deafened = c.deafened;
        meta.any_peer_muted = c.peers.iter().any(|p| p.is_connected() && p.muted);
        meta.watched_size = c.watched_size();
    }
    meta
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
        poll: &PollResult,
        audio_snap: &SharedAudioSnapshot,
        share: Option<&ActiveShare>,
        receiver: &VideoReceiver,
        interval: Duration,
        (video_send_kbps, video_send_fps): (u32, u32),
        targets: (u32, u32),
        (video_recv_kbps, video_recv_fps): (u32, u32),
        meta: UiSampleMeta,
    ) {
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
            let share_rx = (d.share.active || d.share.packets_received > 0).then_some(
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
                },
            );
            AudioSample {
                input_level: round3(snap.input_level),
                output_level: round3(snap.output_level),
                muted: meta.muted,
                deafened: meta.deafened,
                peer_muted: meta.any_peer_muted,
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
                net_dropped: poll.total_frames_dropped,
                watchers: Some(poll.watcher_count),
                share_audio_tx,
            }
        });

        let rx_st = receiver.stats();
        let video_rx =
            (meta.watched_size.is_some() || rx_st.received_frames > 0 || video_recv_fps > 0).then(
                || {
                    let (w, h) = if rx_st.width > 0 && rx_st.height > 0 {
                        (rx_st.width, rx_st.height)
                    } else {
                        meta.watched_size.unwrap_or((0, 0))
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

        let peer_samples: Vec<PeerNetSample> = poll
            .entries
            .iter()
            .map(|e| {
                let ping_ms = meta
                    .peer_pings
                    .iter()
                    .find(|(id, _)| id == &e.id)
                    .and_then(|&(_, p)| p);
                PeerNetSample {
                    peer_id: e.id.clone(),
                    path: e.path.to_string(),
                    rtt_ms: e.rtt_ms,
                    ping_ms,
                    loss_pct: round1(e.loss_pct),
                    sent_kbps: e.sent_kbps,
                    recv_kbps: e.recv_kbps,
                    watching_our_share: e.watching_us,
                }
            })
            .collect();

        log.record_with_gens(
            LogEvent::Sample(Box::new(CallSample {
                net: NetSample {
                    path: poll.agg_path.to_string(),
                    rtt_ms: poll.agg_rtt_ms,
                    ping_ms: meta.ping_ms,
                    loss_pct: round1(poll.agg_loss_pct),
                    sent_kbps: poll.total_sent_kbps,
                    recv_kbps: poll.total_recv_kbps,
                    cwnd: poll.min_cwnd,
                    sent_packets_delta: poll.total_sent_packets_delta,
                    lost_packets_delta: poll.total_lost_packets_delta,
                    audio_tx_dropped: poll.diag.audio_tx_dropped,
                    audio_rx_dropped: poll.diag.audio_rx_dropped,
                    video_tx_queued_dropped: poll.diag.video_tx_queued_dropped,
                    video_tx_inflight_reset: poll.diag.video_tx_inflight_reset,
                    video_tx_inflight_reset_late: poll.diag.video_tx_inflight_reset_late,
                    video_tx_inflight_reset_backlog: poll.diag.video_tx_inflight_reset_backlog,
                    video_tx_inflight_reset_keyframe: poll.diag.video_tx_inflight_reset_keyframe,
                    video_rx_reset: poll.diag.video_rx_reset,
                    video_rx_dropped: poll.diag.video_rx_dropped,
                },
                peers: peer_samples,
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
        assert_eq!(
            f.check(t0 + Duration::from_millis(100), 1, true, || false),
            None
        );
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
        assert!(
            !worth_restart(None, &none),
            "nothing to play on: don't retry"
        );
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
        assert_eq!(
            f.check(t0 + Duration::from_millis(500), 2, false, || true),
            None
        );
        assert_eq!(
            f.check(t0 + Duration::from_secs(2), 2, false, || true),
            Some("device change")
        );
    }

    #[test]
    fn worst_path_prefers_relay_then_direct_then_unknown() {
        assert_eq!(worst_path(PathKind::Unknown, PathKind::Unknown), PathKind::Unknown);
        assert_eq!(worst_path(PathKind::Unknown, PathKind::Direct), PathKind::Direct);
        assert_eq!(worst_path(PathKind::Direct, PathKind::Unknown), PathKind::Direct);
        assert_eq!(worst_path(PathKind::Direct, PathKind::Relay), PathKind::Relay);
        assert_eq!(worst_path(PathKind::Relay, PathKind::Direct), PathKind::Relay);
        assert_eq!(worst_path(PathKind::Relay, PathKind::Unknown), PathKind::Relay);
    }
}
