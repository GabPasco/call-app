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
/// The software encoder can't keep up with more than this.
pub(crate) const CPU_MAX_FPS: u32 = 60;

/// Something captured, waiting in the slot for the encoder.
pub(crate) trait Captured: Send + 'static {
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
    keyframe_requested: AtomicBool,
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
            c.keyframes.fetch_add(1, Ordering::Relaxed);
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
            keyframe_requested: AtomicBool::new(false),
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

struct Worker<B: Backend> {
    shared: Arc<Shared<B::Frame>>,
    backend: B,
    start: Instant,
    have_picture: bool,
    last_encode: Option<Instant>,
    /// Pacing grid: earliest time the next frame may be encoded. Advanced by exactly
    /// one interval per frame, so timer overshoot (Windows waits round up to the
    /// timer tick) doesn't accumulate into a lower frame rate.
    next_due: Option<Instant>,
}

impl<B: Backend> Worker<B> {
    fn new(shared: Arc<Shared<B::Frame>>, backend: B) -> Self {
        Self { shared, backend, start: Instant::now(), have_picture: false, last_encode: None, next_due: None }
    }

    fn run(&mut self) {
        while let Some(job) = self.next_job() {
            let captured_at = match &job {
                Job::New(f) => f.captured_at(),
                Job::Repeat => Instant::now(),
            };
            if let Job::New(frame) = job {
                if !self.backend.load(frame, &self.shared) {
                    continue;
                }
                self.have_picture = true;
            }
            self.encode(captured_at);
        }
    }

    /// Block until there is something to encode and the backend can take it: a new
    /// frame once the fps pacing allows it, a repeat of the last picture (static
    /// screen or keyframe request), or `None` on stop.
    fn next_job(&mut self) -> Option<Job<B::Frame>> {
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
            let now = Instant::now();
            let fps = shared.fps.load(Ordering::Acquire).max(1);
            let interval = Duration::from_secs(1) / fps;
            // Accept a frame slightly early: capture runs at the same rate, and its
            // frames land just before or after the grid points.
            let due = self.next_due.map_or(now, |t| t.checked_sub(interval / 8).unwrap_or(t));

            let wait_until = if slot.latest.is_some() {
                due
            } else if self.have_picture {
                let keyframe = shared.keyframe_requested.load(Ordering::Acquire);
                if keyframe { due } else { self.last_encode.map_or(now, |t| t + IDLE_REPEAT) }
            } else {
                // Nothing captured yet: wait for the first frame.
                slot = shared.wake.wait(slot).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            if now >= wait_until {
                if self.backend.ready() {
                    return Some(slot.latest.take().map_or(Job::Repeat, Job::New));
                }
                // The encoder is busy; it wakes us when it wants input. The timeout
                // is only a safety net.
                slot = shared.wake.wait_timeout(slot, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
                continue;
            }
            slot = shared.wake.wait_timeout(slot, wait_until - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn encode(&mut self, captured_at: Instant) {
        let now = Instant::now();
        self.last_encode = Some(now);
        let fps = self.shared.fps.load(Ordering::Acquire).max(1);
        let interval = Duration::from_secs(1) / fps;
        // Stay on the grid; when running late, allow at most half an interval of catch-up.
        let floor = now.checked_sub(interval / 2).unwrap_or(now);
        self.next_due = Some(self.next_due.map_or(now, |t| t.max(floor)) + interval);
        let keyframe = self.shared.keyframe_requested.swap(false, Ordering::AcqRel);
        let ts = captured_at.saturating_duration_since(self.start).as_millis() as u64;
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
