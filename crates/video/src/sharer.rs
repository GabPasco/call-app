//! The encoder thread and the "latest frame" slot shared with the capture callback.
//!
//! Platform-independent. The worker paces frames to the target fps and hands them
//! to a [`Backend`], which owns the encoder:
//! * [`CpuBackend`]: BGRA frames on the CPU → scale → I420 → openh264. Capture (or
//!   a test) feeds it through [`FrameSink::push_bgra`].
//! * the Windows GPU backend (`win::share`): frames stay in GPU textures and go to a
//!   hardware encoder.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use call_proto::VideoCodec;
use openh264::formats::YUVBuffer;

use crate::convert::{Scaler, bgra_to_i420};
use crate::encoder::H264Encoder;
use crate::{EncodedFrame, ShareStats};

/// Re-encode the last picture this often when the screen is static.
pub(crate) const IDLE_REPEAT: Duration = Duration::from_secs(1);
/// After a new picture, keep re-encoding it at the share's frame rate for this long
/// (counted in frames, so time the link holds frames back doesn't count) so the
/// encoder sharpens it: see [`Pacing`]. Zero turns refinement off.
pub(crate) const REFINE: Duration = Duration::from_secs(1);
/// The software encoder can't keep up with more than this.
pub(crate) const CPU_MAX_FPS: u32 = 60;

/// Something captured, waiting in the slot for the encoder.
pub(crate) trait Captured: Send + 'static {
    #[allow(dead_code)]
    fn captured_at(&self) -> Instant;
}

/// A captured BGRA frame, tightly packed.
pub(crate) struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub captured_at: Instant,
}

impl Captured for RawFrame {
    fn captured_at(&self) -> Instant {
        self.captured_at
    }
}

pub(crate) struct Slot<F> {
    latest: Option<F>,
    /// Buffers handed back by the encoder for reuse, so CPU capture doesn't allocate.
    pub(crate) spare: Vec<Vec<u8>>,
}

/// Cumulative counters, shared with wherever encoded frames are delivered from.
#[derive(Default)]
pub(crate) struct Counters {
    captured: AtomicU64,
    dropped: AtomicU64,
    encoded: AtomicU64,
    keyframes: AtomicU64,
    bytes: AtomicU64,
}

pub(crate) struct Shared<F> {
    slot: Mutex<Slot<F>>,
    wake: Condvar,
    stop: AtomicBool,
    /// When true (e.g. 0 active viewers), the encoder worker sleeps and resets pacing
    /// while capture keeps updating the latest frame slot.
    paused: AtomicBool,
    keyframe_requested: AtomicBool,
    /// Like `keyframe_requested`, but served even while the last keyframe is in flight.
    keyframe_forced: AtomicBool,
    bitrate_kbps: AtomicU32,
    fps: AtomicU32,
    max_fps: u32,
    /// Capture ended on its own (window closed, capture error).
    capture_ended: AtomicBool,
    counters: Arc<Counters>,
}

impl<F> Shared<F> {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Slot<F>> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    pub(crate) fn paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Wake the worker (e.g. the encoder became ready for input).
    pub(crate) fn notify(&self) {
        // Take the lock so the wakeup can't slip between the worker's check and its wait.
        drop(self.lock());
        self.wake.notify_all();
    }

    fn stats(&self) -> ShareStats {
        let c = &self.counters;
        ShareStats {
            captured_frames: c.captured.load(Ordering::Relaxed),
            dropped_frames: c.dropped.load(Ordering::Relaxed),
            encoded_frames: c.encoded.load(Ordering::Relaxed),
            keyframes: c.keyframes.load(Ordering::Relaxed),
            encoded_bytes: c.bytes.load(Ordering::Relaxed),
            capturing: !self.capture_ended.load(Ordering::Relaxed) && !self.stopping(),
        }
    }
}

/// Handle used by the capture side to deliver frames: the frame replaces whatever
/// is waiting in the slot.
pub(crate) struct FrameSink<F = RawFrame>(pub(crate) Arc<Shared<F>>);

impl<F> Clone for FrameSink<F> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<F: Captured> FrameSink<F> {
    /// Put `frame` in the slot. Returns the frame it replaced, which the encoder
    /// never saw (so its resources can be reused).
    pub(crate) fn push(&self, frame: F) -> Option<F> {
        let mut slot = self.0.lock();
        let old = slot.latest.replace(frame);
        drop(slot);
        if old.is_some() {
            self.0.counters.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.0.counters.captured.fetch_add(1, Ordering::Relaxed);
        self.0.wake.notify_one();
        old
    }

    pub(crate) fn capture_ended(&self) {
        self.0.capture_ended.store(true, Ordering::Release);
        self.0.notify();
    }
}

impl FrameSink<RawFrame> {
    /// Copy a BGRA frame with the given row pitch into the slot (one copy into a
    /// reused buffer).
    pub(crate) fn push_bgra(&self, src: &[u8], width: u32, height: u32, row_pitch: usize) {
        if self.0.stopping() || width == 0 || height == 0 {
            return;
        }
        let row = width as usize * 4;
        let n = row * height as usize;
        if row_pitch < row || src.len() < row_pitch * (height as usize - 1) + row {
            return;
        }
        let mut buf = self.0.lock().spare.pop().unwrap_or_default();
        buf.resize(n, 0);
        if row_pitch == row {
            buf.copy_from_slice(&src[..n]);
        } else {
            for (y, dst) in buf.chunks_exact_mut(row).enumerate() {
                dst.copy_from_slice(&src[y * row_pitch..y * row_pitch + row]);
            }
        }
        let frame = RawFrame { width, height, data: buf, captured_at: Instant::now() };
        if let Some(old) = self.push(frame) {
            self.0.lock().spare.push(old.data);
        }
    }
}

/// Numbers encoded frames and hands them to the share's `on_frame`, keeping stats.
pub(crate) struct Delivery {
    on_frame: Box<dyn FnMut(EncodedFrame) + Send>,
    frame_id: u32,
    codec: VideoCodec,
    counters: Arc<Counters>,
}

impl Delivery {
    pub(crate) fn deliver(&mut self, timestamp_ms: u64, keyframe: bool, data: Vec<u8>) {
        let frame = EncodedFrame { frame_id: self.frame_id, timestamp_ms: timestamp_ms as u32, keyframe, codec: self.codec, data };
        self.frame_id = self.frame_id.wrapping_add(1);
        let c = &self.counters;
        c.encoded.fetch_add(1, Ordering::Relaxed);
        c.bytes.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
        if frame.keyframe {
            // Release pairs with Acquire in `Worker::fold_output` so observing a new
            // keyframe guarantees its bytes are already counted in `c.bytes`.
            c.keyframes.fetch_add(1, Ordering::Release);
        }
        (self.on_frame)(frame);
    }
}

/// Where the worker sends paced pictures.
pub(crate) trait Backend: Send + 'static {
    type Frame: Captured;
    /// Make a newly captured frame the current picture. False if it can't be used.
    fn load(&mut self, frame: Self::Frame, shared: &Shared<Self::Frame>) -> bool;
    /// Whether a picture can be submitted now (hardware encoders pull input).
    fn ready(&self) -> bool {
        true
    }
    /// The encoder died; the share can't continue.
    fn failed(&self) -> bool {
        false
    }
    /// Encode the current picture.
    fn encode(&mut self, timestamp_ms: u64, keyframe: bool, bitrate_kbps: u32, fps: u32);
}

/// Per-share settings for [`Pipeline::with_backend`].
pub(crate) struct PipelineConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub max_fps: u32,
    pub bitrate_kbps: u32,
    pub codec: VideoCodec,
}

/// The encoder side of a running share. Platform capture plugs into `sink()`.
pub(crate) struct Pipeline<F = RawFrame> {
    shared: Arc<Shared<F>>,
    thread: Option<JoinHandle<()>>,
    width: u32,
    height: u32,
}

impl Pipeline<RawFrame> {
    /// Start the software (openh264) encoder thread for a fixed `width × height` output.
    pub(crate) fn start(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        on_frame: Box<dyn FnMut(EncodedFrame) + Send>,
    ) -> Result<Self> {
        // Created here so configuration errors surface from `start`.
        let encoder = H264Encoder::new(width, height, fps, bitrate_kbps)?;
        let cfg = PipelineConfig {
            width,
            height,
            fps,
            max_fps: CPU_MAX_FPS,
            bitrate_kbps,
            codec: VideoCodec::H264,
        };
        Self::with_backend(cfg, on_frame, move |_, delivery| {
            Ok(CpuBackend {
                encoder,
                scaler: Scaler::new(width, height),
                yuv: YUVBuffer::new(width as usize, height as usize),
                width,
                height,
                delivery,
            })
        })
    }
}

impl<F: Captured> Pipeline<F> {
    /// Start the encoder thread around the backend `make` builds (given the shared
    /// state, to wake the worker, and the delivery for encoded frames).
    pub(crate) fn with_backend<B: Backend<Frame = F>>(
        cfg: PipelineConfig,
        on_frame: Box<dyn FnMut(EncodedFrame) + Send>,
        make: impl FnOnce(&Arc<Shared<F>>, Delivery) -> Result<B>,
    ) -> Result<Self> {
        let max_fps = cfg.max_fps.max(1);
        let counters = Arc::new(Counters::default());
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot { latest: None, spare: Vec::new() }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            keyframe_requested: AtomicBool::new(false),
            keyframe_forced: AtomicBool::new(false),
            bitrate_kbps: AtomicU32::new(cfg.bitrate_kbps.max(1)),
            fps: AtomicU32::new(cfg.fps.clamp(1, max_fps)),
            max_fps,
            capture_ended: AtomicBool::new(false),
            counters: counters.clone(),
        });
        let delivery = Delivery { on_frame, frame_id: 0, codec: cfg.codec, counters };
        let backend = make(&shared, delivery)?;
        let s2 = shared.clone();
        let thread = std::thread::Builder::new().name("video-encode".into()).spawn(move || {
            raise_thread_priority();
            Worker::new(s2, backend).run();
        })?;
        Ok(Self { shared, thread: Some(thread), width: cfg.width, height: cfg.height })
    }

    pub(crate) fn sink(&self) -> FrameSink<F> {
        FrameSink(self.shared.clone())
    }
}

impl<F> Pipeline<F> {
    pub(crate) fn resolution(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(crate) fn request_keyframe(&self) {
        self.shared.keyframe_requested.store(true, Ordering::Release);
        self.shared.notify();
    }

    pub(crate) fn force_keyframe(&self) {
        self.shared.keyframe_forced.store(true, Ordering::Release);
        self.shared.notify();
    }

    /// Pause or resume encoding without tearing down capture. While paused, the
    /// worker resets its pacing backlog and waits for resume; the latest captured
    /// frame stays ready in the slot.
    pub(crate) fn set_paused(&self, paused: bool) {
        let prev = self.shared.paused.swap(paused, Ordering::AcqRel);
        if prev != paused {
            self.shared.notify();
        }
    }

    pub(crate) fn set_bitrate_kbps(&self, kbps: u32) {
        self.shared.bitrate_kbps.store(kbps.max(1), Ordering::Release);
    }

    pub(crate) fn set_fps(&self, fps: u32) {
        self.shared.fps.store(fps.clamp(1, self.shared.max_fps), Ordering::Release);
        self.shared.notify();
    }

    pub(crate) fn stats(&self) -> ShareStats {
        self.shared.stats()
    }

    /// Tell capture and encoder to stop, without waiting.
    pub(crate) fn signal_stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.notify();
    }

    /// Stop and join the encoder thread. Idempotent. Safe to call from `on_frame`
    /// (it then doesn't join itself).
    pub(crate) fn stop(&mut self) {
        self.signal_stop();
        if let Some(t) = self.thread.take()
            && t.thread().id() != std::thread::current().id()
        {
            let _ = t.join();
        }
    }
}

impl<F> Drop for Pipeline<F> {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The encoder thread competes with a game for the CPU; it must not wait behind it.
fn raise_thread_priority() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            AvSetMmThreadCharacteristicsW, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
        };
        // SAFETY: plain calls on the current thread. MMCSS "Capture" gives the thread
        // a scheduling boost; the plain priority is the fallback.
        unsafe {
            let mut index = 0;
            if AvSetMmThreadCharacteristicsW(windows::core::w!("Capture"), &mut index).is_err() {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
        }
    }
}

enum Job<F> {
    New(F),
    Repeat,
}

/// Encoded bytes allowed to wait for the link before the worker holds off new frames
/// (see [`Pacing`]), as time at the target bitrate.
pub(crate) const MAX_BACKLOG: Duration = Duration::from_millis(150);
/// A keyframe request that arrives before the last keyframe is through, or within
/// this long after, was sent before that keyframe reached the viewer: it is dropped.
pub(crate) const KEYFRAME_REQUEST_SLACK: Duration = Duration::from_millis(200);

/// When the worker encodes: new pictures paced to the target fps, and the current
/// picture again when nothing new arrives (a keyframe request, refinement, or the
/// idle repeat on a static screen). Pure: the caller passes the time, so the
/// quality harness drives exactly this logic with a simulated clock.
///
/// It also keeps a leaky bucket of encoded bytes drained at the target bitrate (the
/// rate the link was budgeted for) and holds off encoding while more than
/// [`MAX_BACKLOG`] is waiting. A 1080p keyframe at 1.2 Mbps takes about half a second
/// to send; frames encoded behind it would only wait, go stale and be reset in flight
/// by call-net, breaking the decode chain and costing another keyframe. Not encoding
/// them keeps every sent frame decodable and lets the frame rate follow what the link
/// can carry (WebRTC's frame dropper does the same).
#[derive(Debug, Clone)]
pub(crate) struct Pacing {
    /// Pacing grid: earliest time the next frame may be encoded. Advanced by exactly
    /// one interval per frame, so timer overshoot (Windows waits round up to the
    /// timer tick) doesn't accumulate into a lower frame rate.
    next_due: Option<Instant>,
    last_encode: Option<Instant>,
    /// Re-encodes of the current picture still to do at the full frame rate.
    refine_left: u32,
    refine: Duration,
    /// Encoded bytes not yet drained, as of `backlog_at`.
    backlog_bytes: f64,
    backlog_at: Option<Instant>,
    /// When the bucket will have drained the last keyframe.
    keyframe_through: Option<Instant>,
    max_backlog: Duration,
    /// `None`: honor every keyframe request.
    keyframe_slack: Option<Duration>,
}

fn bytes_per_sec(kbps: u32) -> f64 {
    f64::from(kbps.max(1)) * 125.0
}

impl Pacing {
    pub(crate) fn new() -> Self {
        Self::tuned(REFINE, MAX_BACKLOG, Some(KEYFRAME_REQUEST_SLACK))
    }

    /// With other limits than the shipped ones (`Duration::MAX` turns the backlog
    /// gate off), for the quality harness to compare.
    pub(crate) fn tuned(refine: Duration, max_backlog: Duration, keyframe_slack: Option<Duration>) -> Self {
        Self {
            next_due: None,
            last_encode: None,
            refine_left: 0,
            refine,
            backlog_bytes: 0.0,
            backlog_at: None,
            keyframe_through: None,
            max_backlog,
            keyframe_slack,
        }
    }

    /// Clear pacing backlog and grid after a pause (no bytes are in flight).
    pub(crate) fn reset(&mut self) {
        self.next_due = None;
        self.refine_left = 0;
        self.backlog_bytes = 0.0;
        self.backlog_at = None;
        self.keyframe_through = None;
    }

    fn backlog_at(&self, now: Instant, kbps: u32) -> f64 {
        let elapsed = self.backlog_at.map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f64());
        (self.backlog_bytes - elapsed * bytes_per_sec(kbps)).max(0.0)
    }

    /// Earliest time to encode next, or `None` to wait for the first capture.
    /// `new_frame`: a captured picture is waiting; `keyframe`: one was requested.
    pub(crate) fn due(
        &self,
        now: Instant,
        fps: u32,
        kbps: u32,
        new_frame: bool,
        have_picture: bool,
        keyframe: bool,
    ) -> Option<Instant> {
        let interval = Duration::from_secs(1) / fps.max(1);
        // Accept a frame slightly early: capture runs at the same rate, and its
        // frames land just before or after the grid points.
        let due = self.next_due.map_or(now, |t| t.checked_sub(interval / 8).unwrap_or(t));
        let wanted = if new_frame {
            due
        } else if !have_picture {
            return None;
        } else if keyframe || self.refine_left > 0 {
            due
        } else {
            self.last_encode.map_or(now, |t| t + IDLE_REPEAT)
        };
        // Hold off while the link is backlogged.
        let excess = self.backlog_at(now, kbps) - self.max_backlog.as_secs_f64() * bytes_per_sec(kbps);
        let clear = if excess > 0.0 { now + Duration::from_secs_f64(excess / bytes_per_sec(kbps)) } else { now };
        Some(wanted.max(clear))
    }

    /// Record an encode at `now`; `new_picture` if it carried a newly captured picture,
    /// `keyframe` if an IDR was requested.
    pub(crate) fn on_encode(&mut self, now: Instant, fps: u32, new_picture: bool, keyframe: bool) {
        let is_first = self.last_encode.is_none();
        self.last_encode = Some(now);
        let interval = Duration::from_secs(1) / fps.max(1);
        // Stay on the grid; when running late, allow at most half an interval of catch-up.
        let floor = now.checked_sub(interval / 2).unwrap_or(now);
        self.next_due = Some(self.next_due.map_or(now, |t| t.max(floor)) + interval);
        self.refine_left = if new_picture || keyframe {
            (self.refine.as_secs_f64() * f64::from(fps.max(1))).round() as u32
        } else {
            self.refine_left.saturating_sub(1)
        };
        // Suppress redundant keyframe requests while an async hardware encoder is still
        // encoding the first frame or a requested IDR; `on_output` replaces this with
        // the exact drain time once the bitstream arrives.
        if is_first || keyframe {
            self.keyframe_through = Some(self.keyframe_through.map_or(now, |t| t.max(now)));
        }
    }

    /// Record encoder output (hardware encoders deliver it asynchronously).
    pub(crate) fn on_output(&mut self, now: Instant, bytes: u64, keyframe: bool, kbps: u32) {
        self.backlog_bytes = self.backlog_at(now, kbps) + bytes as f64;
        self.backlog_at = Some(now);
        if keyframe {
            self.keyframe_through = Some(now + Duration::from_secs_f64(self.backlog_bytes / bytes_per_sec(kbps)));
        }
    }

    /// Whether a keyframe request arriving now can still be news to the viewer: not
    /// if the last keyframe is still on its way (or only just arrived). Resetting it
    /// for a new one would mean no keyframe ever gets through a slow link.
    pub(crate) fn keyframe_request_useful(&self, now: Instant) -> bool {
        match (self.keyframe_slack, self.keyframe_through) {
            (Some(slack), Some(t)) => now >= t + slack,
            _ => true,
        }
    }
}

struct Worker<B: Backend> {
    shared: Arc<Shared<B::Frame>>,
    backend: B,
    start: Instant,
    have_picture: bool,
    pacing: Pacing,
    /// Encoder output already folded into `pacing` (bytes, keyframes).
    seen_output: (u64, u64),
    /// Timestamp of the last encoded picture, ms.
    last_ts: Option<u64>,
}

impl<B: Backend> Worker<B> {
    fn new(shared: Arc<Shared<B::Frame>>, backend: B) -> Self {
        Self {
            shared,
            backend,
            start: Instant::now(),
            have_picture: false,
            pacing: Pacing::new(),
            seen_output: (0, 0),
            last_ts: None,
        }
    }

    fn run(&mut self) {
        while let Some((job, keyframe, forced)) = self.next_job() {
            let new_picture = matches!(job, Job::New(_));
            if let Job::New(frame) = job {
                if !self.backend.load(frame, &self.shared) {
                    if forced {
                        self.shared.keyframe_forced.store(true, Ordering::Release);
                    } else if keyframe {
                        self.shared.keyframe_requested.store(true, Ordering::Release);
                    }
                    continue;
                }
                self.have_picture = true;
            }
            self.encode(new_picture, keyframe);
        }
    }

    /// Block until there is something to encode and the backend can take it: a new
    /// frame once the fps pacing allows it, a repeat of the last picture (static
    /// screen or keyframe request), or `None` on stop. Also returns whether a
    /// validated keyframe request was consumed for this encode, and whether it was
    /// forced (bypasses `KEYFRAME_REQUEST_SLACK` on retry).
    fn next_job(&mut self) -> Option<(Job<B::Frame>, bool, bool)> {
        let shared = self.shared.clone();
        let mut slot = shared.lock();
        loop {
            if shared.stopping() {
                return None;
            }
            if self.backend.failed() {
                tracing::warn!("video encoder stopped working; ending the share");
                shared.capture_ended.store(true, Ordering::Release);
                return None;
            }
            if shared.paused() {
                let kbps = shared.bitrate_kbps.load(Ordering::Acquire);
                self.fold_output(Instant::now(), kbps);
                self.pacing.reset();
                slot = shared.wake.wait(slot).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let now = Instant::now();
            let fps = shared.fps.load(Ordering::Acquire).max(1);
            let kbps = shared.bitrate_kbps.load(Ordering::Acquire);
            self.fold_output(now, kbps);
            let useful = self.pacing.keyframe_request_useful(now);
            let mut keyframe = shared.keyframe_requested.load(Ordering::Acquire);
            if keyframe && !useful {
                tracing::debug!("keyframe request while the last keyframe is still in flight; ignored");
                shared.keyframe_requested.store(false, Ordering::Release);
                keyframe = false;
            }
            keyframe |= shared.keyframe_forced.load(Ordering::Acquire);
            let Some(wait_until) =
                self.pacing.due(now, fps, kbps, slot.latest.is_some(), self.have_picture, keyframe)
            else {
                // Nothing captured yet: wait for the first frame.
                slot = shared.wake.wait(slot).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            if now >= wait_until {
                if self.backend.ready() {
                    let forced = shared.keyframe_forced.swap(false, Ordering::AcqRel);
                    let consume_keyframe =
                        (useful && shared.keyframe_requested.swap(false, Ordering::AcqRel)) || forced;
                    return Some((
                        slot.latest.take().map_or(Job::Repeat, Job::New),
                        consume_keyframe,
                        forced,
                    ));
                }
                // The encoder is busy; it wakes us when it wants input. The timeout
                // is only a safety net.
                slot = shared.wake.wait_timeout(slot, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
                continue;
            }
            slot = shared.wake.wait_timeout(slot, wait_until - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Fold encoder output since the last call into the pacing backlog.
    fn fold_output(&mut self, now: Instant, kbps: u32) {
        let c = &self.shared.counters;
        // Load keyframes (Acquire) before bytes so a keyframe is never observed
        // ahead of its byte count (pairs with Release in `Delivery::deliver`).
        let keyframes = c.keyframes.load(Ordering::Acquire);
        let bytes = c.bytes.load(Ordering::Relaxed);
        let seen = (bytes, keyframes);
        if seen != self.seen_output {
            let (bytes, keyframes) = (seen.0 - self.seen_output.0, seen.1 - self.seen_output.1);
            self.pacing.on_output(now, bytes, keyframes > 0, kbps);
            self.seen_output = seen;
        }
    }

    fn encode(&mut self, new_picture: bool, keyframe: bool) {
        let now = Instant::now();
        let fps = self.shared.fps.load(Ordering::Acquire).max(1);
        self.pacing.on_encode(now, fps, new_picture, keyframe);
        // Stamp with the encode time (strictly increasing) so timestamp-based rate
        // control (openh264 `RateControlMode::Timestamp`) and Media Foundation sample
        // times see actual inter-encode intervals rather than a stale capture time from
        // before a backlog hold-off.
        let ts = now.saturating_duration_since(self.start).as_millis() as u64;
        let ts = self.last_ts.map_or(ts, |last| ts.max(last + 1));
        self.last_ts = Some(ts);
        self.backend.encode(ts, keyframe, self.shared.bitrate_kbps.load(Ordering::Acquire), fps);
    }
}

/// Software path: scale + convert on the CPU, encode with openh264.
pub(crate) struct CpuBackend {
    encoder: H264Encoder,
    scaler: Scaler,
    yuv: YUVBuffer,
    width: u32,
    height: u32,
    delivery: Delivery,
}

impl Backend for CpuBackend {
    type Frame = RawFrame;

    fn load(&mut self, frame: RawFrame, shared: &Shared<RawFrame>) -> bool {
        let ok = match self.scaler.scale(&frame.data, frame.width, frame.height) {
            Ok(bgra) => {
                bgra_to_i420(bgra, self.width, self.height, &mut self.yuv);
                true
            }
            Err(e) => {
                tracing::warn!("scaling captured frame failed: {e:#}");
                false
            }
        };
        shared.lock().spare.push(frame.data);
        ok
    }

    fn encode(&mut self, timestamp_ms: u64, keyframe: bool, bitrate_kbps: u32, fps: u32) {
        self.encoder.set_bitrate_kbps(bitrate_kbps);
        self.encoder.set_fps(fps);
        if keyframe {
            self.encoder.request_keyframe();
        }
        match self.encoder.encode(&self.yuv, timestamp_ms) {
            Ok(Some(enc)) => self.delivery.deliver(timestamp_ms, enc.keyframe, enc.data),
            Ok(None) => {} // skipped by rate control
            Err(e) => {
                tracing::warn!("H.264 encode failed: {e:#}");
                self.encoder.request_keyframe();
            }
        }
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn close(a: Instant, b: Instant) -> bool {
        a.max(b) - a.min(b) <= MS
    }

    #[test]
    fn a_new_picture_is_refined_at_the_frame_rate_then_repeated_once_a_second() {
        let mut p = Pacing::new();
        let t0 = Instant::now();
        assert_eq!(p.due(t0, 30, 1000, false, false, false), None, "nothing captured yet");
        assert_eq!(p.due(t0, 30, 1000, true, false, false), Some(t0));
        p.on_encode(t0, 30, true, false);
        let interval = Duration::from_secs(1) / 30;
        let refine = (REFINE.as_secs_f64() * 30.0).round() as u32;
        let mut now = t0;
        for i in 1..=refine {
            let due = p.due(now, 30, 1000, false, true, false).unwrap();
            // On the grid (a little early is accepted).
            assert!(due > now && due <= t0 + interval * i, "{i}: {:?}", due - t0);
            now = due;
            p.on_encode(now, 30, false, false);
        }
        // Refined: a static screen is repeated after IDLE_REPEAT.
        assert_eq!(p.due(now, 30, 1000, false, true, false), Some(now + IDLE_REPEAT));
        // A keyframe request or a new picture doesn't wait for that.
        assert!(p.due(now, 30, 1000, false, true, true).unwrap() <= now + interval);
        assert!(p.due(now, 30, 1000, true, true, false).unwrap() <= now + interval);
        // A recovery keyframe on a static screen re-triggers refinement at the frame rate.
        p.on_encode(now + interval, 30, false, true);
        assert!(p.due(now + interval, 30, 1000, false, true, false).unwrap() <= now + interval * 2);
    }

    #[test]
    fn encoding_waits_while_the_link_is_backlogged() {
        let mut p = Pacing::new();
        let t0 = Instant::now();
        // 1000 kbps drains 125 000 B/s; up to MAX_BACKLOG of that may be waiting.
        p.on_encode(t0, 30, true, false);
        p.on_output(t0, 60_000, false, 1000);
        let allowed = MAX_BACKLOG.as_secs_f64() * 125_000.0;
        let clear = t0 + Duration::from_secs_f64((60_000.0 - allowed) / 125_000.0);
        let later = t0 + 10 * MS;
        assert!(close(p.due(later, 30, 1000, true, true, false).unwrap(), clear));
        // Drains at the current bitrate: twice as fast at 2000 kbps.
        let clear2 = t0 + Duration::from_secs_f64((60_000.0 - 2.0 * allowed) / 250_000.0);
        assert!(close(p.due(later, 30, 2000, true, true, false).unwrap(), clear2));
        // Off: only the frame grid applies.
        let mut off = Pacing::tuned(REFINE, Duration::MAX, None);
        off.on_encode(t0, 30, true, false);
        off.on_output(t0, 60_000, false, 1000);
        assert!(off.due(later, 30, 1000, true, true, false).unwrap() <= t0 + Duration::from_secs(1) / 30);
    }

    #[test]
    fn keyframe_requests_are_ignored_until_the_last_keyframe_had_time_to_arrive() {
        let mut p = Pacing::new();
        let t0 = Instant::now();
        assert!(p.keyframe_request_useful(t0));
        p.on_encode(t0, 30, true, false);
        // Even before async encoder output arrives, a duplicate request for frame 0 is suppressed.
        assert!(!p.keyframe_request_useful(t0 + 10 * MS));
        // 62 500 B at 1000 kbps: through at +0.5 s.
        p.on_output(t0, 62_500, true, 1000);
        let through = t0 + Duration::from_millis(500);
        assert!(!p.keyframe_request_useful(through));
        assert!(!p.keyframe_request_useful(through + KEYFRAME_REQUEST_SLACK - MS));
        assert!(p.keyframe_request_useful(through + KEYFRAME_REQUEST_SLACK + MS));
        // Deltas don't move it.
        p.on_output(t0 + 100 * MS, 10_000, false, 1000);
        assert!(p.keyframe_request_useful(through + KEYFRAME_REQUEST_SLACK + MS));
        // Without slack, every request is honored.
        let mut all = Pacing::tuned(REFINE, MAX_BACKLOG, None);
        all.on_output(t0, 62_500, true, 1000);
        assert!(all.keyframe_request_useful(t0));
    }
}
