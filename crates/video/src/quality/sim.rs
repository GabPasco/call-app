//! A screen share end to end on a simulated clock: capture → [`Pacing`] → encoder →
//! a bandwidth-capped link → [`DecodeState`] → display, with the production
//! [`bitrate::Controller`] in the loop.
//!
//! What is real: the encoder and decoder (bit-exact output), the pacing policy, the
//! bitrate/fps controller, the decoder's gap and keyframe-request logic. What is
//! modelled: capture (a frame per content change, sampled at 60 Hz like
//! Windows.Graphics.Capture), the link (the share's slice of the call's 1.5 Mbps cap,
//! carrying frames in order as call-net's per-frame stream priorities make noq do,
//! with call-net's stale and backlog stream-reset rules, and its stream limit), packet
//! loss, relay stalls, and one-way delay. The queue sits at the sender (the cap is enforced
//! by the sender's pacer), so RTT stays flat and congestion shows up as reset frames, as in
//! a call.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use openh264::formats::{YUVBuffer, YUVSource};

use super::metrics;
use super::scene::{Canvas, Scene, SceneKind};
use crate::bitrate::Controller;
use crate::convert::bgra_to_i420;
use crate::decoder::{DecodeState, DecoderChoice, Outcome};
use crate::sharer::Pacing;
use crate::{EncodedFrame, LinkSample, ShareSettings, VideoCodec};

/// The picture handed to an encoder.
pub(crate) struct Source {
    pub bgra: Canvas,
    pub yuv: YUVBuffer,
}

/// An encoder under test. Encodes synchronously; returns `(bitstream, keyframe)`.
pub(crate) trait SimEncoder {
    fn label(&self) -> String;
    fn codec(&self) -> VideoCodec;
    /// `new_picture`: the source changed since the last call (else a repeat).
    fn encode(
        &mut self,
        src: &Source,
        ts_ms: u64,
        keyframe: bool,
        new_picture: bool,
        kbps: u32,
        fps: u32,
    ) -> Option<(Vec<u8>, bool)>;
}

/// What a simulated share looks like.
#[derive(Debug, Clone)]
pub(crate) struct SimConfig {
    pub scene: SceneKind,
    pub width: u32,
    pub height: u32,
    /// The share's requested frame rate.
    pub fps: u32,
    /// The share's bitrate ceiling and start (video + its sound), kbps.
    pub max_kbps: u32,
    pub start_kbps: u32,
    /// Subtracted from the controller's target for the video (0 = no shared sound).
    pub share_audio_kbps: u32,
    /// What the link carries for video, kbps (the cap minus voice, sound and overhead).
    pub link_kbps: u32,
    pub rtt_ms: u32,
    /// Refinement after each new picture, encoder backlog limit
    /// (`Duration::MAX` = off) and keyframe-request slack (`None` = honor all); see
    /// [`Pacing`].
    pub refine: Duration,
    pub max_backlog: Duration,
    pub keyframe_slack: Option<Duration>,
    /// call-net judges in-flight frames by when they should have been sent at the
    /// path's rate (`false`: by age alone, as before the call cap).
    pub rate_aware_resets: bool,
    /// The whole call's send cap, kbps: what BBR measures as the path's rate.
    pub path_kbps: u32,
    /// Software encoder settings.
    pub tuning: crate::encoder::EncoderTuning,
    /// Encode a new picture that follows a static one at the bitrate divided by this
    /// (1 = off), leaving the rest to refinement.
    pub cut_divisor: u32,
    /// Encode repeats of the current picture at the bitrate divided by this (1 = off).
    pub repeat_divisor: u32,
    /// Video frames go out whole and in order (`false`: frames in flight share the
    /// link round-robin, as noq does for streams of equal priority).
    pub fifo_frames: bool,
    /// Simulated QUIC peer ACK delay in ms (0 = instant ACK, 25 = QUIC default max).
    pub ack_delay_ms: u32,
    /// Model periodic BBRv3 ProbeRTT dips (every 5 s for 200 ms + RTT, cwnd = 5808 B).
    pub probe_rtt: bool,
    /// Use cwnd-aware rate, bounded ProbeRTT stretch, ACK-delay slack, and exclude
    /// keyframe-superseded resets from congestion drops (mirrors current `call-net`).
    pub probe_rtt_aware_resets: bool,
    /// Packets lost on the way, per thousand. QUIC resends them about a round trip
    /// later, so the frame they belong to completes after frames sent behind it.
    pub loss_permille: u32,
    /// Lost packets come in bursts of this many on average (1 = independently).
    pub loss_burst: u32,
    /// Every 5 s nothing arrives, either way, for this long, and then everything at once:
    /// what a relay does, as it carries the call over TCP.
    pub stall_ms: u32,
    /// Frames the peer lets be on their way at a time (call-net's `MAX_CONCURRENT_UNI_STREAMS`).
    pub stream_limit: u32,
    /// Give frames time to recover lost packets and not count stalls against them, and
    /// size the receiver's wait for a missing frame by the RTT (`false`: as in 0.4).
    pub patient: bool,
}

impl SimConfig {
    /// A share as the app sets it up under the 1.5 Mbps cap with shared sound on:
    /// 1300 kbps ceiling, starting there (direct path), 116 kbps of it for the sound,
    /// and ~1280 kbps of link left for video packets after voice, sound and overhead.
    pub(crate) fn capped(scene: SceneKind, width: u32, height: u32, fps: u32) -> Self {
        Self {
            scene,
            width,
            height,
            fps,
            max_kbps: 1300,
            start_kbps: 1300,
            share_audio_kbps: 116,
            link_kbps: 1280,
            rtt_ms: 40,
            refine: crate::sharer::REFINE,
            max_backlog: crate::sharer::MAX_BACKLOG,
            keyframe_slack: Some(crate::sharer::KEYFRAME_REQUEST_SLACK),
            rate_aware_resets: true,
            path_kbps: 1500,
            fifo_frames: true,
            ack_delay_ms: 0,
            probe_rtt: false,
            probe_rtt_aware_resets: true,
            loss_permille: 0,
            loss_burst: 1,
            stall_ms: 0,
            stream_limit: 64,
            patient: true,
            tuning: Default::default(),
            cut_divisor: 1,
            repeat_divisor: 1,
        }
    }

    /// The share as it was before this harness: no refinement, backlog gate or
    /// keyframe-request filter in the worker, openh264 in bitrate mode, and call-net
    /// judging frames by age with all frames in flight sharing the link.
    pub(crate) fn legacy(mut self) -> Self {
        self.tuning.rate_control = openh264::encoder::RateControlMode::Bitrate;
        self.refine = Duration::ZERO;
        self.max_backlog = Duration::MAX;
        self.keyframe_slack = None;
        self.rate_aware_resets = false;
        self.probe_rtt_aware_resets = false;
        self.fifo_frames = false;
        self.v0_4()
    }

    /// Without the allowances for lossy, distant and stalling links that came after 0.4.
    pub(crate) fn v0_4(mut self) -> Self {
        self.stream_limit = 16;
        self.patient = false;
        self
    }
}

/// Mirrors call-net's in-flight reset rules (`crates/net/src/tasks.rs`).
const SUPERSEDE_SLACK_MIN_US: f64 = 50_000.0;
const SUPERSEDE_SLACK_MAX_US: f64 = 150_000.0;
const ACK_DELAY_ALLOWANCE_US: f64 = 25_000.0;
const MAX_THROTTLE_DT_US: f64 = 100_000.0;
const MAX_THROTTLE_EXTENSION_US: f64 = 350_000.0;
const RECOVERY_ROUNDS: f64 = 3.0;
const MAX_RECOVERY_US: f64 = 1_000_000.0;
const MIN_STALL_US: u64 = 100_000;
const MAX_STALL_US: u64 = 1_000_000;
const MIN_BACKLOG_BYTES: f64 = 64.0 * 1024.0;
/// BBRv3 ProbeRTT parameters in `noq-proto`: 5 s interval, 200 ms + 1 RTT duration, 4 × 1452 B floor.
const PROBE_RTT_FIRST_US: u64 = 2_000_000;
const PROBE_RTT_INTERVAL_US: u64 = 5_000_000;
const PROBE_RTT_HOLD_US: u64 = 200_000;
const PROBE_RTT_CWND_BYTES: f64 = 5_808.0;
/// When relay stalls start: the one-second samples fall into them.
const STALL_FIRST_US: u64 = 2_800_000;
const STALL_INTERVAL_US: u64 = 5_000_000;
/// The app judges loss over at least this many packets.
const MIN_LOSS_PACKETS: u64 = 100;
/// One 60 Hz display refresh.
const REFRESH_US: u64 = 16_667;
const STEP_US: u64 = 1000;
/// Frame bytes per QUIC packet.
const PACKET_BYTES: f64 = 1_200.0;

/// Results of one run.
#[derive(Debug, Clone)]
pub(crate) struct Report {
    pub label: String,
    pub scene: SceneKind,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Encoded bitrate, and the most sent in any 1 s window, kbps.
    pub kbps: f64,
    pub peak_kbps: f64,
    pub frames: usize,
    pub keyframes: usize,
    /// Frames reset in flight (what call-net reports as dropped), those of them that
    /// never arrived, and keyframes the receiver asked for.
    pub link_drops: usize,
    pub lost: usize,
    pub keyframe_requests: usize,
    /// Time-weighted over what the viewer saw: PSNR (dB), SSIM, and the 1st
    /// percentile SSIM window averaged over time (blurred text regions).
    pub psnr: f64,
    pub ssim: f64,
    pub ssim_p1: f64,
    /// Settling after the content stops changing (averaged over settle points):
    /// time until the viewer's picture reaches SSIM 0.95 / 0.98 (None = never),
    /// and the PSNR shown 0.5 s and 2 s after the change.
    pub settle_95_ms: Option<f64>,
    pub settle_98_ms: Option<f64>,
    pub psnr_at_500ms: f64,
    pub psnr_at_2s: f64,
    /// Capture → display of new pictures, ms.
    pub latency_p50: f64,
    pub latency_p95: f64,
    /// New pictures displayed per second, and as a share of those captured.
    pub shown_fps: f64,
    pub shown_ratio: f64,
}

impl Report {
    pub(crate) fn header() -> String {
        format!(
            "{:<26} {:<15} {:>9} {:>3} | {:>5} {:>5} {:>4} {:>4} {:>3} {:>4} {:>4} | {:>5} {:>6} {:>6} | {:>6} {:>6} {:>5} {:>5} | {:>5} {:>5} | {:>5} {:>4}",
            "variant", "scene", "size", "fps", "kbps", "peak", "enc", "kf", "drp", "lost", "kreq", "psnr", "ssim", "ssimP1",
            "t95ms", "t98ms", "p@.5s", "p@2s", "lat50", "lat95", "shown", "/s",
        )
    }

    pub(crate) fn row(&self) -> String {
        let ms = |v: Option<f64>| v.map_or("never".to_string(), |v| format!("{v:.0}"));
        format!(
            "{:<26} {:<15} {:>9} {:>3} | {:>5.0} {:>5.0} {:>4} {:>4} {:>3} {:>4} {:>4} | {:>5.2} {:>6.4} {:>6.4} | {:>6} {:>6} {:>5.1} {:>5.1} | {:>5.0} {:>5.0} | {:>4.0}% {:>4.1}",
            self.label,
            self.scene.name(),
            format!("{}x{}", self.width, self.height),
            self.fps,
            self.kbps,
            self.peak_kbps,
            self.frames,
            self.keyframes,
            self.link_drops,
            self.lost,
            self.keyframe_requests,
            self.psnr,
            self.ssim,
            self.ssim_p1,
            ms(self.settle_95_ms),
            ms(self.settle_98_ms),
            self.psnr_at_500ms,
            self.psnr_at_2s,
            self.latency_p50,
            self.latency_p95,
            self.shown_ratio * 100.0,
            self.shown_fps,
        )
    }
}

/// A frame in call-net's in-flight list: from the start of sending until the peer's
/// ACK of its last byte comes back.
struct Queued {
    frame: EncodedFrame,
    enqueued_us: u64,
    /// When call-net expects it fully sent (its `expected_done`; = enqueued without
    /// rate-aware resets).
    done_us: f64,
    /// Rate (bytes/s) `done_us` was computed against (mirrors `Sending.scheduled_rate`).
    scheduled_rate: Option<f64>,
    /// Cumulative `done_us` stretch already granted during window throttling.
    extended_us: f64,
    bytes: f64,
    remaining: f64,
    /// All bytes sent at this time; the frame is delivered and only awaits its ACK.
    sent_us: Option<u64>,
    /// How long after `sent_us` the last lost packet was resent (0 = none lost).
    resend_us: u64,
    /// When the ACK of all of it is back (set with `sent_us`).
    acked_us: u64,
    /// Its stream is open, so it counts against the peer's limit.
    opened: bool,
    /// Mirror `Sending.losing` and `Sending.stalled`.
    losing: bool,
    stalled_us: u64,
}

/// Start of the stall that `t` falls into, if any, and its end.
fn stall_at(cfg: &SimConfig, t: u64) -> Option<(u64, u64)> {
    let start = t - t.checked_sub(STALL_FIRST_US)? % STALL_INTERVAL_US;
    let end = start + u64::from(cfg.stall_ms) * 1000;
    (t < end).then_some((start, end))
}

/// When something arrives that would without stalls at `t`.
fn past_stall(cfg: &SimConfig, t: u64) -> u64 {
    stall_at(cfg, t).map_or(t, |(_, end)| end)
}

/// The peer's limit on open streams: it counts one as gone once the whole frame is there,
/// and tells the sender when an eighth of the limit has gone.
struct Streams {
    limit: u64,
    opened: u64,
    /// When the receiver is done with each one, by frame id.
    ends: Vec<(u64, u32)>,
    ended: u64,
    announced: u64,
    /// Raised limits on their way to the sender: `(arrival, total)`.
    updates: VecDeque<(u64, u64)>,
    allowed: u64,
}

impl Streams {
    fn new(limit: u32) -> Self {
        let limit = u64::from(limit);
        Self { limit, opened: 0, ends: Vec::new(), ended: 0, announced: limit, updates: VecDeque::new(), allowed: limit }
    }

    fn step(&mut self, cfg: &SimConfig, t: u64, one_way_us: u64) {
        let before = self.ends.len();
        self.ends.retain(|&(at, _)| at > t);
        self.ended += (before - self.ends.len()) as u64;
        if self.ended + self.limit - self.announced > self.limit / 8 {
            self.announced = self.ended + self.limit;
            self.updates.push_back((past_stall(cfg, t + one_way_us), self.announced));
        }
        while let Some(&(at, allowed)) = self.updates.front()
            && at <= t
        {
            self.updates.pop_front();
            self.allowed = allowed;
        }
    }

    fn open(&mut self) -> bool {
        let free = self.opened < self.allowed;
        self.opened += u64::from(free);
        free
    }
}

/// Packet loss for the simulated link: a fixed pseudo-random sequence, so runs repeat.
struct Loss {
    permille: u64,
    burst: u64,
    in_burst: bool,
    state: u64,
}

impl Loss {
    fn new(permille: u32, burst: u32) -> Self {
        Self { permille: u64::from(permille), burst: burst.into(), in_burst: false, state: 0x9e37_79b9_7f4a_7c15 }
    }

    /// `first`: sent for the first time, so right behind the packet before it. What is
    /// resent goes out a round trip later, when a burst is over.
    fn lost(&mut self, first: bool) -> bool {
        if self.permille == 0 {
            return false;
        }
        // xorshift64
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        let draw = (self.state >> 16) % 1_000_000;
        if self.burst <= 1 || !first {
            return draw % 1000 < self.permille;
        }
        // Gilbert: everything in a burst is lost, and bursts start often enough to lose
        // `permille` overall.
        self.in_burst = if self.in_burst {
            draw >= 1_000_000 / self.burst
        } else {
            draw < 1_000_000 * self.permille / ((1000 - self.permille) * self.burst)
        };
        self.in_burst
    }

    /// How often a frame's unluckiest packet is lost, and how many are in all. QUIC
    /// declares a packet lost 9/8 of a round trip after sending it, and sends it again.
    fn send(&mut self, bytes: f64) -> (u64, u64) {
        let packets = (bytes / PACKET_BYTES).ceil() as u32;
        let mut total = 0;
        let rounds = (0..packets)
            .map(|_| {
                let mut n = 0;
                while self.lost(n == 0) {
                    n += 1;
                }
                total += n;
                n
            })
            .max()
            .unwrap_or(0);
        (rounds, total)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimResetReason {
    Keyframe,
    Late,
    Backlog,
}

/// The source picture behind an encoded frame.
struct Origin {
    y: Arc<Vec<u8>>,
    version: u64,
    captured_us: u64,
}

/// One decoded picture as the viewer saw it.
struct Shown {
    at_us: u64,
    psnr: f64,
    ssim: f64,
    ssim_p1: f64,
    version: u64,
}

pub(crate) fn run(cfg: &SimConfig, encoder: &mut dyn SimEncoder, decoder: DecoderChoice) -> Report {
    let scene = Scene::new(cfg.scene, cfg.width, cfg.height);
    let (w, h) = (cfg.width, cfg.height);
    let duration_us = scene.duration_ms() * 1000;
    let t0 = Instant::now();
    let at = |us: u64| t0 + Duration::from_micros(us);
    let rtt_us = u64::from(cfg.rtt_ms) * 1000;
    let trace = std::env::var_os("QUALITY_TRACE").is_some();

    let mut controller = Controller::with_max(
        ShareSettings { fps: cfg.fps, bitrate_kbps: cfg.start_kbps, ..Default::default() },
        cfg.max_kbps,
    );
    let video_kbps = |total: u32| {
        if cfg.share_audio_kbps == 0 { total } else { total.saturating_sub(cfg.share_audio_kbps).max(total / 2) }
    };
    let mut pacing = Pacing::tuned(cfg.refine, cfg.max_backlog, cfg.keyframe_slack);
    let mut decode = DecodeState::with_choice(decoder).expect("decoder");
    if cfg.patient {
        decode.set_rtt(cfg.rtt_ms);
    }

    let mut src = Source { bgra: Canvas::new(w, h, [0, 0, 0]), yuv: YUVBuffer::new(w as usize, h as usize) };
    let mut pending: Option<(Canvas, u64, u64)> = None; // captured, not yet encoded
    let mut last_captured: Option<u64> = None;
    let mut current: Option<(Arc<Vec<u8>>, u64, u64)> = None; // the encoder's picture
    let mut next_refresh = 0u64;
    let mut keyframe_requested = true;
    let mut next_id = 0u32;

    let mut queue: VecDeque<Queued> = VecDeque::new();
    let mut arriving: VecDeque<(u64, EncodedFrame)> = VecDeque::new(); // by arrival time
    let mut loss = Loss::new(cfg.loss_permille, cfg.loss_burst);
    let mut streams = Streams::new(cfg.stream_limit);
    let mut losses_noticed: VecDeque<u64> = VecDeque::new();
    let mut resend_bytes = 0.0;
    let (mut packets_sent, mut packets_lost) = (0u64, 0u64);
    let mut viewer = Viewer {
        w,
        h,
        rtt_us,
        origins: HashMap::new(),
        shown: Vec::new(),
        latencies: Vec::new(),
        versions_shown: std::collections::HashSet::new(),
        keyframe_request_at: None,
        keyframe_requests: 0,
    };
    let mut versions_captured = 0usize;

    let mut frames = 0usize;
    let mut keyframes = 0usize;
    let mut bytes_total = 0u64;
    let mut sent_log: Vec<(u64, usize)> = Vec::new();
    let mut link_drops = 0usize;
    let mut lost_on_link = 0usize;
    let mut drops_since_sample = 0u64;
    let mut next_sample = 1_000_000u64;
    let link_bytes_per_us = f64::from(cfg.link_kbps) * 1000.0 / 8.0 / 1e6;
    let ack_delay_us = u64::from(cfg.ack_delay_ms) * 1000;
    let rtt_secs = (rtt_us.max(1000)) as f64 / 1e6;
    let normal_cwnd = (f64::from(cfg.path_kbps) * 125.0 * rtt_secs * 2.0).max(PROBE_RTT_CWND_BYTES);
    let in_probe_rtt = |now_us: u64| -> bool {
        cfg.probe_rtt
            && now_us >= PROBE_RTT_FIRST_US
            && ((now_us - PROBE_RTT_FIRST_US) % PROBE_RTT_INTERVAL_US) < (PROBE_RTT_HOLD_US + rtt_us)
    };
    let mut last_send_check_us: Option<u64> = None;

    let mut t = 0u64;
    while t < duration_us {
        // Capture: a new frame whenever the content changed, at the display refresh.
        if t >= next_refresh {
            next_refresh += REFRESH_US;
            let v = scene.version_at(t / 1000);
            if last_captured != Some(v) {
                last_captured = Some(v);
                versions_captured += 1;
                let mut c = pending.take().map_or_else(|| Canvas::new(w, h, [0, 0, 0]), |(c, _, _)| c);
                scene.render(t / 1000, &mut c);
                pending = Some((c, v, t));
            }
        }
        if viewer.keyframe_request_at.is_some_and(|k| t >= k) {
            viewer.keyframe_request_at = None;
            if pacing.keyframe_request_useful(at(t)) {
                keyframe_requested = true;
            } else if trace {
                println!("{:>6.1} keyframe request ignored", t as f64 / 1000.0);
            }
        }

        // Encode when the pacing policy says so.
        let fps = controller.fps();
        let kbps = video_kbps(controller.bitrate_kbps());
        if let Some(due) = pacing.due(at(t), fps, kbps, pending.is_some(), current.is_some(), keyframe_requested)
            && due <= at(t)
        {
            let new_picture = pending.is_some();
            if let Some((c, v, captured)) = pending.take() {
                src.bgra = c;
                bgra_to_i420(&src.bgra.px, w, h, &mut src.yuv);
                current = Some((Arc::new(src.yuv.y().to_vec()), v, captured));
            }
            let keyframe = std::mem::take(&mut keyframe_requested);
            pacing.on_encode(at(t), fps, new_picture, keyframe);
            if let Some((data, is_key)) = encoder.encode(&src, t / 1000, keyframe, new_picture, kbps, fps) {
                pacing.on_output(at(t), data.len() as u64, is_key, kbps);
                let (y, version, captured_us) = current.clone().expect("picture");
                let frame = EncodedFrame {
                    frame_id: next_id,
                    timestamp_ms: (t / 1000) as u32,
                    keyframe: is_key,
                    codec: encoder.codec(),
                    data,
                };
                next_id = next_id.wrapping_add(1);
                frames += 1;
                keyframes += usize::from(is_key);
                bytes_total += frame.data.len() as u64;
                sent_log.push((t, frame.data.len()));
                viewer.origins.insert(frame.frame_id, Origin { y, version, captured_us });
                // call-net: a keyframe resets everything in flight; a delta resets
                // late deltas, or old ones while the link is backlogged. A frame whose
                // bytes were all sent still arrives, but stays in flight until ACKed.
                queue.retain(|q| q.sent_us.is_none() || q.acked_us > t);
                let cwnd = if in_probe_rtt(t) { PROBE_RTT_CWND_BYTES } else { normal_cwnd };
                // call-net counts on 80% of BBR's estimate for video (`VIDEO_RATE_SHARE`).
                let bw_rate = cfg.rate_aware_resets.then(|| f64::from(cfg.path_kbps) * 125.0 * 0.8);
                let window_rate = cfg.probe_rtt_aware_resets.then(|| cwnd / rtt_secs * 0.8);
                let rate = match (bw_rate, window_rate) {
                    (Some(bw), Some(win)) => Some(bw.min(win)),
                    (Some(bw), None) => Some(bw),
                    (None, _) => None,
                };
                let dt_us = last_send_check_us.map_or(0.0, |prev| t.saturating_sub(prev) as f64);
                last_send_check_us = Some(t);
                if cfg.probe_rtt_aware_resets {
                    extend_queue_while_throttled(&mut queue, dt_us, window_rate);
                }
                let losing = losses_noticed.front().is_some_and(|&l| l <= t);
                losses_noticed.retain(|&l| l > t);
                // Voice keeps ACKs coming unless the link stalls.
                let stall_start = stall_at(cfg, t).map(|(start, _)| start);
                for q in queue.iter_mut().filter(|_| cfg.patient) {
                    q.losing |= losing;
                    let pause = stall_start.map_or(0, |s| t - s.max(q.enqueued_us));
                    if pause > MIN_STALL_US {
                        q.stalled_us = q.stalled_us.max(pause.min(MAX_STALL_US));
                    }
                }
                cap_queue_done_us(&mut queue, t, rate);
                let resets = inflight_resets(&queue, is_key, t, rtt_us, rate, cfg.probe_rtt_aware_resets);
                let congestion_resets = resets
                    .iter()
                    .filter(|&&(_, reason)| !cfg.probe_rtt_aware_resets || reason != SimResetReason::Keyframe)
                    .count();
                let before = queue.len();
                let mut i = 0;
                queue.retain(|q| {
                    let reset = resets.iter().any(|&(idx, _)| idx == i);
                    i += 1;
                    if reset && q.sent_us.is_none_or(|s| s + q.resend_us > t) {
                        // Not all of it went out (a reset stream resends nothing).
                        lost_on_link += 1;
                        arriving.retain(|(_, f)| f.frame_id != q.frame.frame_id);
                        if q.opened {
                            // The receiver is done with it when it hears of the reset.
                            streams.ends.retain(|&(_, id)| id != q.frame.frame_id);
                            streams.ends.push((past_stall(cfg, t + rtt_us / 2), q.frame.frame_id));
                        }
                    }
                    !reset
                });
                cap_queue_done_us(&mut queue, t, rate);
                let dropped = before - queue.len();
                if trace {
                    println!(
                        "{:>6.1} enc  id={} {:>6} B key={} kbps={} fps={} new={} reset={} inflight={}",
                        t as f64 / 1000.0,
                        frame.frame_id,
                        frame.data.len(),
                        is_key,
                        kbps,
                        fps,
                        new_picture,
                        dropped,
                        queue.len()
                    );
                }
                link_drops += dropped;
                drops_since_sample += congestion_resets as u64;
                let bytes = frame.data.len() as f64;
                let done_us = match rate {
                    Some(r) => queue.back().map_or(t as f64, |q| q.done_us.max(t as f64)) + bytes / r * 1e6,
                    None => t as f64,
                };
                queue.push_back(Queued {
                    frame,
                    enqueued_us: t,
                    done_us,
                    scheduled_rate: rate,
                    extended_us: 0.0,
                    bytes,
                    remaining: bytes,
                    sent_us: None,
                    resend_us: 0,
                    acked_us: 0,
                    opened: false,
                    losing: false,
                    stalled_us: 0,
                });
            }
        }

        // Link: in order, or shared equally by the frames being sent (noq round-robins
        // streams of the same priority, packet by packet). During ProbeRTT, throughput
        // is capped by `cwnd / rtt` (sharing the window with voice/audio). Delivered
        // frames arrive half an RTT later.
        let active_bytes_per_us = if in_probe_rtt(t) {
            link_bytes_per_us.min((PROBE_RTT_CWND_BYTES * 0.8) / rtt_us.max(1000) as f64)
        } else {
            link_bytes_per_us
        };
        let mut budget = active_bytes_per_us * STEP_US as f64;
        let resent = budget.min(resend_bytes);
        resend_bytes -= resent;
        budget -= resent;
        streams.step(cfg, t, rtt_us / 2);
        for q in queue.iter_mut().filter(|q| !q.opened) {
            q.opened = streams.open();
            if !q.opened {
                break;
            }
        }
        loop {
            let sending = queue.iter().filter(|q| q.opened && q.sent_us.is_none()).count();
            if sending == 0 || budget <= 1e-9 {
                break;
            }
            let share = if cfg.fifo_frames { budget } else { budget / sending as f64 };
            for q in queue.iter_mut().filter(|q| q.opened && q.sent_us.is_none()) {
                let used = q.remaining.min(share).min(budget);
                q.remaining -= used;
                budget -= used;
                if q.remaining <= 1e-9 {
                    q.sent_us = Some(t);
                    let (rounds, lost) = loss.send(q.bytes);
                    losses_noticed.extend((1..=rounds).map(|n| t + n * rtt_us * 9 / 8));
                    resend_bytes += lost as f64 * PACKET_BYTES;
                    packets_lost += lost;
                    packets_sent += (q.bytes / PACKET_BYTES).ceil() as u64 + lost;
                    q.resend_us = rounds * rtt_us * 9 / 8;
                    let arrives = past_stall(cfg, t + q.resend_us + rtt_us / 2);
                    q.acked_us = past_stall(cfg, arrives + rtt_us / 2 + ack_delay_us);
                    streams.ends.push((arrives, q.frame.frame_id));
                    let i = arriving.partition_point(|(a, _)| *a <= arrives);
                    arriving.insert(i, (arrives, q.frame.clone()));
                }
                if cfg.fifo_frames && budget <= 1e-9 {
                    break;
                }
            }
        }

        // Receive and decode.
        while arriving.front().is_some_and(|(a, _)| *a <= t) {
            let (_, frame) = arriving.pop_front().expect("front");
            let outcomes = decode.handle(&frame, at(t));
            if trace {
                println!(
                    "{:>6.1} recv id={} key={} -> {:?} next={:?}",
                    t as f64 / 1000.0,
                    frame.frame_id,
                    frame.keyframe,
                    outcomes.iter().map(|o| matches!(o, Outcome::Decoded(_))).collect::<Vec<_>>(),
                    decode.next_expected()
                );
            }
            viewer.take(outcomes, decode.next_expected(), t);
        }
        if decode.has_pending() {
            let outcomes = decode.tick(at(t));
            viewer.take(outcomes, decode.next_expected(), t);
        }

        // The bitrate controller samples the link once a second, as the app does.
        if t >= next_sample {
            next_sample += 1_000_000;
            // A stall raises QUIC's smoothed RTT for a moment.
            let stalled = stall_at(cfg, t).or(stall_at(cfg, t.saturating_sub(100_000))).is_some();
            let (sent, lost) = if packets_sent >= MIN_LOSS_PACKETS {
                (std::mem::take(&mut packets_sent), std::mem::take(&mut packets_lost))
            } else {
                (0, 0)
            };
            let sample = LinkSample {
                rtt_ms: cfg.rtt_ms + if stalled { cfg.stall_ms } else { 0 },
                lost_delta: lost,
                sent_delta: sent,
                dropped_frames_delta: std::mem::take(&mut drops_since_sample),
            };
            let changed = controller.update(sample);
            if trace {
                println!("{:>6.1} ctrl {:?} -> {:?}", t as f64 / 1000.0, sample, changed);
            }
        }
        t += STEP_US;
    }

    let mut report = summarize(
        cfg,
        &scene,
        encoder.label(),
        duration_us,
        &viewer.shown,
        viewer.latencies,
        frames,
        keyframes,
        bytes_total,
        &sent_log,
        link_drops,
        viewer.keyframe_requests,
        viewer.versions_shown.len(),
        versions_captured,
    );
    report.lost = lost_on_link;
    report
}

/// Mirrors `extend_inflight_while_throttled` in `crates/net/src/tasks.rs`.
fn extend_queue_while_throttled(
    queue: &mut VecDeque<Queued>,
    dt_us: f64,
    window_rate: Option<f64>,
) {
    let Some(win) = window_rate else { return };
    if dt_us <= 0.0 {
        return;
    }
    let step = dt_us.min(MAX_THROTTLE_DT_US);
    for q in queue {
        let Some(sched) = q.scheduled_rate else { continue };
        if win >= sched || sched <= 0.0 {
            continue;
        }
        let extra = step * (1.0 - win / sched);
        let remaining = (MAX_THROTTLE_EXTENSION_US - q.extended_us).max(0.0);
        let add = extra.min(remaining);
        q.done_us += add;
        q.extended_us += add;
    }
}

/// Mirrors `cap_inflight_done_at` in `crates/net/src/tasks.rs`.
fn cap_queue_done_us(queue: &mut VecDeque<Queued>, t: u64, rate: Option<f64>) {
    let Some(r) = rate else { return };
    let mut prefix = 0.0;
    for q in queue {
        prefix += q.bytes;
        let cap = t as f64 + prefix / r * 1e6;
        if q.done_us > cap {
            q.done_us = cap;
            q.scheduled_rate = Some(r);
        }
    }
}

/// Mirrors `select_inflight_resets` in `crates/net/src/tasks.rs`: which in-flight
/// frames (oldest first) a new frame resets, and why. `rate`: the path's send rate
/// estimate in bytes/s, from which each frame's unsent bytes follow (`None`: all of them).
fn inflight_resets(
    queue: &VecDeque<Queued>,
    new_keyframe: bool,
    t: u64,
    rtt_us: u64,
    rate: Option<f64>,
    probe_rtt_aware: bool,
) -> Vec<(usize, SimResetReason)> {
    let unsent = |q: &Queued| match rate {
        Some(r) => ((q.done_us - t as f64).max(0.0) / 1e6 * r).min(q.bytes),
        None => q.bytes,
    };
    let mut delta_unsent: f64 = queue.iter().filter(|q| !q.frame.keyframe).map(unsent).sum();
    let stale_after_us = if probe_rtt_aware {
        let jitter = (rtt_us as f64 * 0.5).clamp(SUPERSEDE_SLACK_MIN_US, SUPERSEDE_SLACK_MAX_US);
        rtt_us as f64 + jitter + ACK_DELAY_ALLOWANCE_US
    } else {
        rtt_us as f64 + SUPERSEDE_SLACK_MIN_US
    };
    let backlog_age_us = rtt_us.clamp(30_000, 150_000);
    let mut out = Vec::new();
    for (i, q) in queue.iter().enumerate() {
        let backlogged = delta_unsent > MIN_BACKLOG_BYTES;
        let age = t - q.enqueued_us;
        let overdue = t as f64 - q.done_us;
        let recovery_us = if q.losing { (rtt_us as f64 * 9.0 / 8.0 * RECOVERY_ROUNDS).min(MAX_RECOVERY_US) } else { 0.0 };
        let reason = if !q.frame.keyframe && overdue > stale_after_us + recovery_us + q.stalled_us as f64 {
            Some(SimResetReason::Late)
        } else if !q.frame.keyframe && backlogged && age >= backlog_age_us {
            Some(SimResetReason::Backlog)
        } else if new_keyframe {
            Some(SimResetReason::Keyframe)
        } else {
            None
        };
        if let Some(reason) = reason {
            if !q.frame.keyframe {
                delta_unsent -= unsent(q);
            }
            out.push((i, reason));
        }
    }
    out
}

/// Receiver-side bookkeeping for the quality score.
struct Viewer {
    w: u32,
    h: u32,
    rtt_us: u64,
    origins: HashMap<u32, Origin>,
    shown: Vec<Shown>,
    latencies: Vec<f64>,
    versions_shown: std::collections::HashSet<u64>,
    keyframe_request_at: Option<u64>,
    keyframe_requests: usize,
}

impl Viewer {
    /// `next_expected` is the decoder's state after producing `outcomes`: decoded
    /// frames are consecutive ids ending just before it.
    fn take(&mut self, outcomes: Vec<Outcome>, next_expected: Option<u32>, t: u64) {
        let n = outcomes.iter().filter(|o| matches!(o, Outcome::Decoded(_))).count() as u32;
        let mut id = next_expected.map_or(0, |e| e.wrapping_sub(n));
        for o in outcomes {
            match o {
                Outcome::Decoded(d) => {
                    let origin = self.origins.remove(&id).expect("origin for a decoded frame");
                    id = id.wrapping_add(1);
                    assert_eq!(d.y.len(), (self.w * self.h) as usize);
                    let s = metrics::ssim(&origin.y, &d.y, self.w as usize, self.h as usize);
                    self.shown.push(Shown {
                        at_us: t,
                        psnr: metrics::psnr(&origin.y, &d.y),
                        ssim: s.mean,
                        ssim_p1: s.p1,
                        version: origin.version,
                    });
                    if self.versions_shown.insert(origin.version) {
                        self.latencies.push((t - origin.captured_us) as f64 / 1000.0);
                    }
                }
                Outcome::NeedKeyframe => {
                    self.keyframe_requests += 1;
                    self.keyframe_request_at.get_or_insert(t + self.rtt_us / 2);
                }
            }
        }
        // Frames before the decoder's position will never be shown (reset on the link
        // or skipped for a keyframe): forget them.
        if let Some(e) = next_expected {
            self.origins.retain(|k, _| (k.wrapping_sub(e) as i32) >= 0);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn summarize(
    cfg: &SimConfig,
    scene: &Scene,
    label: String,
    duration_us: u64,
    shown: &[Shown],
    mut latencies: Vec<f64>,
    frames: usize,
    keyframes: usize,
    bytes_total: u64,
    sent_log: &[(u64, usize)],
    link_drops: usize,
    keyframe_requests: usize,
    versions_shown: usize,
    versions_captured: usize,
) -> Report {
    // Time-weighted quality of what was on screen, from the first picture on.
    let (mut wp, mut ws, mut wp1, mut wt) = (0.0, 0.0, 0.0, 0.0);
    for (i, s) in shown.iter().enumerate() {
        let end = shown.get(i + 1).map_or(duration_us, |n| n.at_us);
        let dt = (end - s.at_us) as f64;
        wp += s.psnr * dt;
        ws += s.ssim * dt;
        wp1 += s.ssim_p1 * dt;
        wt += dt;
    }
    let wt = wt.max(1.0);

    // Settling after each settle point.
    let points = scene.settle_points();
    let mut t95 = Vec::new();
    let mut t98 = Vec::new();
    let mut p500 = Vec::new();
    let mut p2s = Vec::new();
    let (mut never95, mut never98) = (false, false);
    for &p in &points {
        // The window lasts until the content changes again.
        let start_us = p * 1000;
        let target = scene.version_at(p + 20);
        let end_ms = (p + 20..duration_us / 1000).find(|&t| scene.version_at(t) != target);
        let end_us = end_ms.map_or(duration_us, |t| t * 1000);
        let in_window: Vec<&Shown> =
            shown.iter().filter(|s| s.at_us >= start_us && s.at_us < end_us && s.version == target).collect();
        let reach = |thr: f64| in_window.iter().find(|s| s.ssim >= thr).map(|s| (s.at_us - start_us) as f64 / 1000.0);
        match reach(0.95) {
            Some(v) => t95.push(v),
            None => never95 = true,
        }
        match reach(0.98) {
            Some(v) => t98.push(v),
            None => never98 = true,
        }
        // What was on screen at p + 0.5 s and p + 2 s (or at the window's end).
        let psnr_at = |dt_us: u64| {
            let when = (start_us + dt_us).min(end_us - 1);
            shown.iter().rev().find(|s| s.at_us <= when).map_or(0.0, |s| if s.version == target { s.psnr } else { 0.0 })
        };
        p500.push(psnr_at(500_000));
        p2s.push(psnr_at(2_000_000));
    }
    let mean = |v: &[f64]| if v.is_empty() { f64::NAN } else { v.iter().sum::<f64>() / v.len() as f64 };

    latencies.sort_by(f64::total_cmp);
    let pct = |p: f64| {
        if latencies.is_empty() {
            f64::NAN
        } else {
            latencies[((latencies.len() - 1) as f64 * p).round() as usize]
        }
    };
    // Peak bitrate in any 1 s window.
    let mut peak = 0usize;
    let mut j = 0;
    let mut window = 0usize;
    for i in 0..sent_log.len() {
        window += sent_log[i].1;
        while sent_log[i].0 - sent_log[j].0 >= 1_000_000 {
            window -= sent_log[j].1;
            j += 1;
        }
        peak = peak.max(window);
    }
    let secs = duration_us as f64 / 1e6;
    Report {
        label,
        scene: cfg.scene,
        width: cfg.width,
        height: cfg.height,
        fps: cfg.fps,
        kbps: bytes_total as f64 * 8.0 / 1000.0 / secs,
        peak_kbps: peak as f64 * 8.0 / 1000.0,
        frames,
        keyframes,
        link_drops,
        lost: 0,
        keyframe_requests,
        psnr: wp / wt,
        ssim: ws / wt,
        ssim_p1: wp1 / wt,
        settle_95_ms: (!never95 && !t95.is_empty()).then(|| mean(&t95)),
        settle_98_ms: (!never98 && !t98.is_empty()).then(|| mean(&t98)),
        psnr_at_500ms: mean(&p500),
        psnr_at_2s: mean(&p2s),
        latency_p50: pct(0.5),
        latency_p95: pct(0.95),
        shown_fps: versions_shown as f64 / secs,
        shown_ratio: versions_shown as f64 / versions_captured.max(1) as f64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_delays_the_expected_share_of_frames() {
        let delayed = |permille, packets: u32| {
            let mut loss = Loss::new(permille, 1);
            let bytes = f64::from(packets) * PACKET_BYTES;
            let delays: Vec<u64> = (0..20_000).map(|_| loss.send(bytes).0 * 90_000).collect();
            assert!(delays.iter().all(|d| d % 90_000 == 0), "9/8 of a round trip each time");
            delays.iter().filter(|d| **d > 0).count() as f64 / delays.len() as f64
        };
        assert_eq!(delayed(0, 10), 0.0);
        assert!((delayed(10, 1) - 0.01).abs() < 0.003);
        // Any of its packets holds the whole frame up: 1 - 0.99^10.
        assert!((delayed(10, 10) - 0.096).abs() < 0.01);
    }
}
