//! Media for one connected call: an audio thread (owns the `AudioEngine`, drains
//! incoming audio) and a video thread (owns the `ScreenSharer`, `VideoReceiver`
//! and `BitrateController`, drains incoming video, polls link stats).
//!
//! The pipeline objects are created *inside* their threads, so they never need to
//! be `Send`/`Sync`, and a crash in one pipeline is caught and reported without
//! taking down the call. Dropping [`Media`] stops both threads without blocking.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use call_audio::{AudioConfig, AudioEngine};
use call_net::{Call, ConnStats, Control};
use call_video::{BitrateController, CaptureSource, ScreenSharer, ShareSettings, VideoReceiver};
use crossbeam_channel::{Receiver, Sender, never, select, tick, unbounded};

use super::logic::{kbps, link_sample, loss_pct};
use super::{NoticeKind, Shared};

pub enum AudioCmd {
    SetMuted(bool),
    SetDenoise(bool),
    SetVolume(f32),
    Restart(AudioConfig),
    Stop,
}

pub enum VideoCmd {
    StartShare(CaptureSource, ShareSettings),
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
    pub muted: bool,
    /// Start sharing right away (resuming a share after a reconnect).
    pub share: Option<(CaptureSource, ShareSettings)>,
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
        if let Some((src, settings)) = p.share {
            let _ = video_tx.send(VideoCmd::StartShare(src, settings));
        }

        {
            let (call, shared) = (p.call.clone(), p.shared.clone());
            let (cfg, volume, muted) = (p.audio, p.volume, p.muted);
            spawn_guarded(
                "audio",
                shared.clone(),
                "The audio pipeline crashed",
                move || audio_thread(call, shared, cfg, volume, muted, audio_rx),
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
                });
                shared.notify(NoticeKind::Error, crash_msg);
            }
        });
    if let Err(e) = res {
        tracing::error!("could not spawn {name} thread: {e}");
    }
}

// ---------------------------------------------------------------- audio

fn start_engine(
    call: &Call,
    shared: &Shared,
    cfg: AudioConfig,
    volume: f32,
    muted: bool,
) -> Option<AudioEngine> {
    let net = call.clone();
    let on_packet = Box::new(move |pkt| net.send_audio(&pkt));
    match AudioEngine::start(cfg, on_packet) {
        Ok(engine) => {
            engine.set_muted(muted);
            engine.set_output_volume(volume);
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
    volume: f32,
    mut muted: bool,
    cmds: Receiver<AudioCmd>,
) {
    let mut engine = start_engine(&call, &shared, cfg, volume, muted);
    let mut volume = volume;
    let incoming = call.audio_rx();
    let mut incoming_open = true;
    let closed: Receiver<call_net::AudioPacket> = never();
    let ticker = tick(Duration::from_millis(50));

    loop {
        let src = if incoming_open { &incoming } else { &closed };
        select! {
            recv(src) -> pkt => match pkt {
                Ok(pkt) => if let Some(e) = &engine { e.push_incoming(pkt) },
                Err(_) => incoming_open = false,
            },
            recv(cmds) -> cmd => match cmd {
                Ok(AudioCmd::SetMuted(m)) => {
                    muted = m;
                    if let Some(e) = &engine { e.set_muted(m) }
                }
                Ok(AudioCmd::SetDenoise(on)) => if let Some(e) = &engine { e.set_denoise(on) },
                Ok(AudioCmd::SetVolume(v)) => {
                    volume = v;
                    if let Some(e) = &engine { e.set_output_volume(v) }
                }
                Ok(AudioCmd::Restart(cfg)) => {
                    drop(engine.take());
                    engine = start_engine(&call, &shared, cfg, volume, muted);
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
    bitrate: BitrateController,
}

fn start_share(
    call: &Call,
    shared: &Shared,
    counters: &Arc<Counters>,
    src: &CaptureSource,
    settings: ShareSettings,
) -> Option<ActiveShare> {
    let net = call.clone();
    let c = counters.clone();
    let on_frame = Box::new(move |frame: call_net::EncodedFrame| {
        c.sent_bytes
            .fetch_add(frame.data.len() as u64, Ordering::Relaxed);
        c.sent_frames.fetch_add(1, Ordering::Relaxed);
        net.send_video(frame);
    });
    match ScreenSharer::start(src, settings, on_frame) {
        Ok(sharer) => {
            let (width, height) = sharer.resolution();
            if let Err(e) = call.send_control(Control::ScreenShareStarted {
                width,
                height,
                fps: settings.fps,
            }) {
                tracing::warn!("could not announce screen share: {e:#}");
            }
            // Frames encoded before the peer saw the announcement may be discarded
            // by its receiver reset; a fresh keyframe gets it going immediately.
            sharer.request_keyframe();
            tracing::info!("sharing {} at {width}x{height}", src.name);
            let name = src.name.clone();
            shared.update_call(|c| {
                c.share_starting = false;
                c.sharing = Some(name);
            });
            Some(ActiveShare {
                sharer,
                bitrate: BitrateController::new(settings),
            })
        }
        Err(e) => {
            shared.update_call(|c| {
                c.share_starting = false;
                c.sharing = None;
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
                Ok(VideoCmd::StartShare(src, settings)) => {
                    if let Some(mut old) = share.take() {
                        old.sharer.stop();
                    }
                    share = start_share(&call, &shared, &counters, &src, settings);
                }
                Ok(VideoCmd::StopShare) => {
                    if let Some(mut old) = share.take() {
                        old.sharer.stop();
                        let _ = call.send_control(Control::ScreenShareStopped);
                    }
                    shared.update_call(|c| {
                        c.sharing = None;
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
                if let Some(s) = share.as_mut() {
                    if prev_stats.is_some()
                        && let Some((kbps, fps)) = s.bitrate.update(sample)
                    {
                        tracing::debug!("video target {kbps} kbps @ {fps} fps");
                        s.sharer.set_bitrate_kbps(kbps);
                        s.sharer.set_fps(fps);
                    }
                    targets = (s.bitrate.bitrate_kbps(), s.bitrate.fps());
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
                    st.video_recv_kbps = video_recv_kbps;
                    st.video_recv_fps = video_recv_fps;
                }
                prev_stats = Some(cur);
            },
        }
    }
    if let Some(mut s) = share.take() {
        s.sharer.stop();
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
