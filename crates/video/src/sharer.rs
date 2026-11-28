//! Encoder thread and the "latest frame" slot shared with the capture callback.
//! Platform-independent: capture (or a test) feeds raw BGRA frames through
//! [`FrameSink`].

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use openh264::formats::YUVBuffer;

use crate::convert::{Scaler, bgra_to_i420};
use crate::encoder::H264Encoder;
use crate::{EncodedFrame, ShareStats};

/// Re-encode the last picture this often when the screen is static.
pub(crate) const IDLE_REPEAT: Duration = Duration::from_secs(1);

/// A captured BGRA frame, tightly packed.
pub(crate) struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub captured_at: Instant,
}

#[derive(Default)]
struct Slot {
    latest: Option<RawFrame>,
    /// Buffers handed back by the encoder for reuse, so capture doesn't allocate.
    spare: Vec<Vec<u8>>,
}

pub(crate) struct Shared {
    slot: Mutex<Slot>,
    wake: Condvar,
    stop: AtomicBool,
    keyframe_requested: AtomicBool,
    bitrate_kbps: AtomicU32,
    fps: AtomicU32,
    /// Capture ended on its own (window closed, capture error).
    capture_ended: AtomicBool,
    captured: AtomicU64,
    dropped: AtomicU64,
    encoded: AtomicU64,
    keyframes: AtomicU64,
    bytes: AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn stats(&self) -> ShareStats {
        ShareStats {
            captured_frames: self.captured.load(Ordering::Relaxed),
            dropped_frames: self.dropped.load(Ordering::Relaxed),
            encoded_frames: self.encoded.load(Ordering::Relaxed),
            keyframes: self.keyframes.load(Ordering::Relaxed),
            encoded_bytes: self.bytes.load(Ordering::Relaxed),
            capturing: !self.capture_ended.load(Ordering::Relaxed) && !self.stopping(),
        }
    }
}

/// Handle used by the capture side to deliver frames. Cheap: one copy into a
/// reused buffer, then the frame replaces whatever is waiting in the slot.
#[derive(Clone)]
pub(crate) struct FrameSink(pub(crate) Arc<Shared>);

impl FrameSink {
    /// Copy a BGRA frame with the given row pitch into the slot.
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
        let mut slot = self.0.lock();
        if let Some(old) = slot.latest.replace(frame) {
            self.0.dropped.fetch_add(1, Ordering::Relaxed);
            slot.spare.push(old.data);
        }
        drop(slot);
        self.0.captured.fetch_add(1, Ordering::Relaxed);
        self.0.wake.notify_one();
    }

    pub(crate) fn capture_ended(&self) {
        self.0.capture_ended.store(true, Ordering::Release);
    }
}

/// The encoder side of a running share. Platform capture plugs into `sink()`.
pub(crate) struct Pipeline {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    width: u32,
    height: u32,
}

impl Pipeline {
    /// Start the encoder thread for a fixed `width × height` output.
    pub(crate) fn start(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        on_frame: Box<dyn FnMut(EncodedFrame) + Send>,
    ) -> Result<Self> {
        // Created here so configuration errors surface from `start`.
        let encoder = H264Encoder::new(width, height, fps, bitrate_kbps)?;
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot::default()),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            keyframe_requested: AtomicBool::new(false),
            bitrate_kbps: AtomicU32::new(bitrate_kbps),
            fps: AtomicU32::new(fps.max(1)),
            capture_ended: AtomicBool::new(false),
            captured: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            encoded: AtomicU64::new(0),
            keyframes: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        });
        let s2 = shared.clone();
        let thread = std::thread::Builder::new()
            .name("video-encode".into())
            .spawn(move || {
                let mut worker = Worker::new(s2, encoder, width, height, on_frame);
                worker.run();
            })?;
        Ok(Self { shared, thread: Some(thread), width, height })
    }

    pub(crate) fn sink(&self) -> FrameSink {
        FrameSink(self.shared.clone())
    }

    pub(crate) fn resolution(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(crate) fn request_keyframe(&self) {
        self.shared.keyframe_requested.store(true, Ordering::Release);
        self.notify();
    }

    pub(crate) fn set_bitrate_kbps(&self, kbps: u32) {
        self.shared.bitrate_kbps.store(kbps.max(1), Ordering::Release);
    }

    pub(crate) fn set_fps(&self, fps: u32) {
        self.shared.fps.store(fps.clamp(1, 60), Ordering::Release);
        self.notify();
    }

    pub(crate) fn stats(&self) -> ShareStats {
        self.shared.stats()
    }

    fn notify(&self) {
        // Take the lock so the wakeup can't slip between the worker's check and its wait.
        drop(self.shared.lock());
        self.shared.wake.notify_all();
    }

    /// Tell capture and encoder to stop, without waiting.
    pub(crate) fn signal_stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        self.notify();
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

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

enum Job {
    New(RawFrame),
    Repeat,
}

struct Worker {
    shared: Arc<Shared>,
    encoder: H264Encoder,
    scaler: Scaler,
    yuv: YUVBuffer,
    width: u32,
    height: u32,
    on_frame: Box<dyn FnMut(EncodedFrame) + Send>,
    start: Instant,
    frame_id: u32,
    have_picture: bool,
    last_encode: Option<Instant>,
    /// Pacing grid: earliest time the next frame may be encoded. Advanced by exactly
    /// one interval per frame, so timer overshoot (Windows waits round up to the
    /// ~15.6 ms tick) doesn't accumulate into a lower frame rate.
    next_due: Option<Instant>,
}

impl Worker {
    fn new(
        shared: Arc<Shared>,
        encoder: H264Encoder,
        width: u32,
        height: u32,
        on_frame: Box<dyn FnMut(EncodedFrame) + Send>,
    ) -> Self {
        Self {
            shared,
            encoder,
            scaler: Scaler::new(width, height),
            yuv: YUVBuffer::new(width as usize, height as usize),
            width,
            height,
            on_frame,
            start: Instant::now(),
            frame_id: 0,
            have_picture: false,
            last_encode: None,
            next_due: None,
        }
    }

    fn run(&mut self) {
        while let Some(job) = self.next_job() {
            let captured_at = match &job {
                Job::New(f) => f.captured_at,
                Job::Repeat => Instant::now(),
            };
            if let Job::New(frame) = job {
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
                self.shared.lock().spare.push(frame.data);
                if !ok {
                    continue;
                }
                self.have_picture = true;
            }
            self.encode(captured_at);
        }
    }

    /// Block until there is something to encode: a new frame once the fps pacing
    /// allows it, a repeat of the last picture (static screen or keyframe request),
    /// or `None` on stop.
    fn next_job(&mut self) -> Option<Job> {
        let mut slot = self.shared.lock();
        loop {
            if self.shared.stopping() {
                return None;
            }
            let now = Instant::now();
            let fps = self.shared.fps.load(Ordering::Acquire).max(1);
            let interval = Duration::from_secs(1) / fps;
            // Accept a frame slightly early: capture runs at the same rate, and its
            // frames land just before or after the grid points.
            let due = self.next_due.map_or(now, |t| t.checked_sub(interval / 8).unwrap_or(t));

            let wait_until = if slot.latest.is_some() {
                if now >= due {
                    return slot.latest.take().map(Job::New);
                }
                due
            } else if self.have_picture {
                let keyframe = self.shared.keyframe_requested.load(Ordering::Acquire);
                let idle_due = if keyframe { due } else { self.last_encode.map_or(now, |t| t + IDLE_REPEAT) };
                if now >= idle_due {
                    return Some(Job::Repeat);
                }
                idle_due
            } else {
                // Nothing captured yet: wait for the first frame.
                slot = self.shared.wake.wait(slot).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            slot = self
                .shared
                .wake
                .wait_timeout(slot, wait_until - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn encode(&mut self, captured_at: Instant) {
        let now = Instant::now();
        self.last_encode = Some(now);
        let interval = Duration::from_secs(1) / self.shared.fps.load(Ordering::Acquire).max(1);
        // Stay on the grid; when running late, allow at most half an interval of catch-up.
        let floor = now.checked_sub(interval / 2).unwrap_or(now);
        self.next_due = Some(self.next_due.map_or(now, |t| t.max(floor)) + interval);
        self.encoder.set_bitrate_kbps(self.shared.bitrate_kbps.load(Ordering::Acquire));
        self.encoder.set_fps(self.shared.fps.load(Ordering::Acquire));
        if self.shared.keyframe_requested.swap(false, Ordering::AcqRel) {
            self.encoder.request_keyframe();
        }
        let ts = captured_at.saturating_duration_since(self.start).as_millis() as u64;
        match self.encoder.encode(&self.yuv, ts) {
            Ok(Some(enc)) => {
                let frame = EncodedFrame {
                    frame_id: self.frame_id,
                    timestamp_ms: ts as u32,
                    keyframe: enc.keyframe,
                    data: enc.data,
                };
                self.frame_id = self.frame_id.wrapping_add(1);
                self.shared.encoded.fetch_add(1, Ordering::Relaxed);
                self.shared.bytes.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
                if frame.keyframe {
                    self.shared.keyframes.fetch_add(1, Ordering::Relaxed);
                }
                (self.on_frame)(frame);
            }
            Ok(None) => {} // skipped by rate control
            Err(e) => {
                tracing::warn!("H.264 encode failed: {e:#}");
                self.encoder.request_keyframe();
            }
        }
    }
}
