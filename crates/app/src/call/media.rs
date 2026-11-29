//! Media for one connected call: an audio thread (owns the `AudioEngine`, drains
//! incoming voice and shared audio) and a video thread (owns the `ScreenSharer`, the
//! share's `ShareAudioCapture`, `VideoReceiver` and `BitrateController`, drains
//! incoming video, polls link stats).
//!
//! The pipeline objects are created *inside* their threads, so they never need to
//! be `Send`/`Sync`, and a crash in one pipeline is caught and reported without
//! taking down the call. Dropping [`Media`] stops both threads without blocking.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use call_audio::{AudioConfig, AudioEngine, ShareAudioCapture, ShareAudioTarget};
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
use super::{NoticeKind, Shared};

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
}

/// Handle to the media threads of one call.
pub struct Media {
    audio: Sender<AudioCmd>,
    video: Sender<VideoCmd>,
}

impl Media {
    pub fn start(p: MediaParams) -> Media {
        let (audio_tx, audio_rx) = unbounded();
        let (video_tx, video_rx) = unbounded();
        if let Some(req) = p.share {
            let _ = video_tx.send(VideoCmd::StartShare(req));
        }

        {
            let (call, shared) = (p.call.clone(), p.shared.clone());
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
                move || audio_thread(call, shared, cfg, levels, audio_rx),
            );
        }
        {
            let (call, shared) = (p.call, p.shared.clone());
            spawn_guarded(
                "video",
                shared.clone(),
                "Screen sharing crashed",
                move || video_thread(call, shared, video_rx),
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

fn start_engine(call: &Call, shared: &Shared, cfg: AudioConfig, l: Levels) -> Option<AudioEngine> {
    let net = call.clone();
    let on_packet = Box::new(move |pkt| net.send_audio(&pkt));
    match AudioEngine::start(cfg, on_packet) {
        Ok(engine) => {
            engine.set_muted(l.muted);
            engine.set_output_volume(l.effective_volume());
            engine.set_share_volume(l.share_volume);
            shared.update_call(|c| c.audio_error = None);
            Some(engine)
        }
        Err(e) => {
            let msg = format!("{e:#}");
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

fn audio_thread(
    call: Call,
    shared: Shared,
    cfg: AudioConfig,
    mut levels: Levels,
    cmds: Receiver<AudioCmd>,
) {
    let mut engine = start_engine(&call, &shared, cfg, levels);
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
                Ok(AudioCmd::SetDenoise(on)) => if let Some(e) = &engine { e.set_denoise(on) },
                Ok(AudioCmd::SetVolume(v)) => {
                    levels.volume = v;
                    if let Some(e) = &engine { e.set_output_volume(levels.effective_volume()) }
                }
                Ok(AudioCmd::SetShareVolume(v)) => {
                    levels.share_volume = v;
                    if let Some(e) = &engine { e.set_share_volume(v) }
                }
                Ok(AudioCmd::EndShareAudio) => if let Some(e) = &engine { e.end_share_audio() },
                Ok(AudioCmd::Restart(cfg)) => {
                    drop(engine.take());
                    engine = start_engine(&call, &shared, cfg, levels);
                }
                Ok(AudioCmd::Stop) | Err(_) => break,
            },
            recv(ticker) -> _ => {
                let (input, output, stats) = match &engine {
                    Some(e) => (e.input_level(), e.output_level(), e.stats()),
                    None => (0.0, 0.0, Default::default()),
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
    sharer: ScreenSharer,
    /// Estimates the whole link budget; the video gets it minus the audio's part.
    bitrate: BitrateController,
    /// Capture of the shared sound, if requested and available.
    audio: Option<ShareAudioCapture>,
}

impl ActiveShare {
    fn stop(mut self) {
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
) -> Option<ShareAudioCapture> {
    let target = match src.kind {
        // A whole screen: everything that plays, except the call itself (the peer's
        // voice would echo back to them).
        SourceKind::Monitor => ShareAudioTarget::AllExcept(std::process::id()),
        SourceKind::Window => match src.process_id() {
            Some(pid) => ShareAudioTarget::Process(pid),
            None => {
                tracing::warn!("no process found for window {}", src.name);
                shared.notify(
                    NoticeKind::Info,
                    format!(
                        "Sharing {} without sound: its app couldn't be found.",
                        src.name
                    ),
                );
                return None;
            }
        },
    };
    let net = call.clone();
    let on_packet = Box::new(move |pkt: call_net::AudioPacket| net.send_share_audio(&pkt));
    match ShareAudioCapture::start(target, on_packet) {
        Ok(capture) => Some(capture),
        Err(e) => {
            tracing::warn!("could not capture shared audio: {e:#}");
            shared.notify_detail(
                NoticeKind::Info,
                "Sharing without sound: capturing an app's sound needs Windows 11.",
                Some(format!("{e:#}")),
            );
            None
        }
    }
}

fn start_share(
    call: &Call,
    shared: &Shared,
    counters: &Arc<Counters>,
    req: &ShareRequest,
    peer_decoders: &[VideoCodec],
) -> Option<ActiveShare> {
    let src = &req.source;
    let codec = choose_share_codec(req.codec_pref, &call_video::encodable_codecs(), peer_decoders);
    let hardware = call_video::has_hardware_encoder();
    let (start_kbps, max_kbps) = share_bitrate_bounds(
        hardware,
        req.settings.max_width,
        req.settings.max_height,
        req.settings.fps,
        codec,
        req.settings.bitrate_kbps,
        req.max_bitrate_kbps,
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
    let audio = if req.audio {
        start_share_audio(call, shared, src)
    } else {
        None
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
            // by its receiver reset; a fresh keyframe gets it going immediately.
            sharer.request_keyframe();
            tracing::info!(
                "sharing {} at {width}x{height}@{actual_fps}, {} via {} (audio: {with_audio})",
                src.name,
                sharer.codec().name(),
                sharer.encoder_name(),
            );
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
            let bitrate = if sharer.is_hardware() {
                BitrateController::with_max_kbps(settings, max_kbps)
            } else {
                let (_, sw_max) = share_bitrate_bounds(
                    false,
                    req.settings.max_width,
                    req.settings.max_height,
                    actual_fps,
                    VideoCodec::H264,
                    req.settings.bitrate_kbps,
                    req.max_bitrate_kbps,
                );
                BitrateController::with_max_kbps(
                    ShareSettings {
                        fps: actual_fps,
                        bitrate_kbps: settings.bitrate_kbps.min(sw_max),
                        ..settings
                    },
                    sw_max,
                )
            };
            Some(ActiveShare {
                sharer,
                bitrate,
                audio,
            })
        }
        Err(e) => {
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
                Some(format!("{e:#}")),
            );
            None
        }
    }
}

fn video_thread(call: Call, shared: Shared, cmds: Receiver<VideoCmd>) {
    let counters = Arc::new(Counters::default());
    let receiver = {
        let (slot_shared, c) = (shared.clone(), counters.clone());
        let on_decoded = Box::new(move |frame| {
            c.decoded_frames.fetch_add(1, Ordering::Relaxed);
            slot_shared.frame.put(frame);
            slot_shared.repaint();
        });
        let net = call.clone();
        let on_need_keyframe = Box::new(move || {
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
                        old.stop();
                    }
                    share = start_share(&call, &shared, &counters, &req, &peer_decoders);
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
                                    s.audio = start_share_audio(&call, &shared, &req.source);
                                } else if let Some(mut a) = s.audio.take() {
                                    a.stop();
                                }
                                let with_audio = s.audio.is_some();
                                let video = video_kbps(s.bitrate.bitrate_kbps(), with_audio);
                                s.sharer.set_bitrate_kbps(video);
                                shared.update_call(|c| c.sharing_audio = with_audio);
                                last_request = Some(req);
                            }
                            ShareUpdateAction::Restart => {
                                if let Some(old) = share.take() {
                                    old.stop();
                                }
                                share = start_share(&call, &shared, &counters, &req, &peer_decoders);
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
                                old.stop();
                            }
                            share = start_share(&call, &shared, &counters, req, &peer_decoders);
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
                        old.stop();
                        let _ = call.send_control(Control::ScreenShareStopped);
                    }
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
                        && let Some((kbps, fps)) = s.bitrate.update(sample)
                    {
                        let video = video_kbps(kbps, with_audio);
                        tracing::debug!("link target {kbps} kbps, video {video} kbps @ {fps} fps");
                        s.sharer.set_bitrate_kbps(video);
                        s.sharer.set_fps(fps);
                    }
                    targets = (video_kbps(s.bitrate.bitrate_kbps(), with_audio), s.bitrate.fps());
                }

                if let Some(c) = shared.state().call.as_mut() {
                    let st = &mut c.stats;
                    st.path = cur.path;
                    st.rtt_ms = cur.rtt_ms;
                    st.loss_pct = loss_pct(&sample);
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
                }
                prev_stats = Some(cur);
            },
        }
    }
    if let Some(s) = share.take() {
        s.stop();
    }
    drop(receiver);
    tracing::debug!("video thread stopped");
}

fn per_sec(count: u64, interval: Duration) -> u32 {
    let secs = interval.as_secs_f64();
    if secs <= 0.0 {
        0
    } else {
        (count as f64 / secs).round() as u32
    }
}
