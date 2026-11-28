//! Video pipeline: capture a monitor or window → scale → BGRA→I420 → H.264
//! (openh264), and H.264 → decode → RGBA for display. Also the adaptive
//! bitrate controller.
//!
//! CONTRACT: the public API below is used by `call-app`. Keep every signature;
//! adding new items is fine.
//!
//! Capture is Windows-only for now (Windows.Graphics.Capture via `windows-capture`);
//! on other platforms `list_sources` returns an empty list and `ScreenSharer::start`
//! errors. Decoding works everywhere. Encoding and decoding run on their own
//! threads, never on the caller's.

use anyhow::Result;
pub use call_proto::EncodedFrame;

mod bitrate;
#[cfg(windows)]
mod capture;
mod convert;
mod decoder;
mod encoder;
mod geometry;
mod sharer;

pub use geometry::fit_size;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Monitor,
    Window,
}

/// Something that can be shared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSource {
    /// Opaque id understood by this crate (e.g. monitor index or window handle).
    pub id: u64,
    /// Human-readable label for the picker ("Monitor 1 (2560×1440)", window title…).
    pub name: String,
    pub kind: SourceKind,
}

impl CaptureSource {
    /// The OS process that owns a window source (for capturing that window's sound),
    /// or `None` for monitors and windows that are gone. For UWP apps this is the app
    /// hosted in the frame, not `ApplicationFrameHost`.
    pub fn process_id(&self) -> Option<u32> {
        match self.kind {
            SourceKind::Monitor => None,
            #[cfg(windows)]
            SourceKind::Window => capture::window_process_id(self.id),
            #[cfg(not(windows))]
            SourceKind::Window => None,
        }
    }
}

/// Monitors and visible top-level windows that can be shared.
pub fn list_sources() -> Result<Vec<CaptureSource>> {
    #[cfg(windows)]
    {
        capture::list_sources()
    }
    #[cfg(not(windows))]
    {
        Ok(Vec::new())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareSettings {
    /// The capture is scaled down (keeping aspect ratio, even dimensions) to fit.
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

impl Default for ShareSettings {
    fn default() -> Self {
        Self { max_width: 1920, max_height: 1080, fps: 30, bitrate_kbps: 2500 }
    }
}

/// Cumulative counters of a running share (see [`ScreenSharer::stats`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShareStats {
    /// Frames copied out of the capture callback.
    pub captured_frames: u64,
    /// Captured frames replaced by a newer one before the encoder got to them.
    pub dropped_frames: u64,
    /// Frames handed to `on_frame` (including static-screen repeats).
    pub encoded_frames: u64,
    pub keyframes: u64,
    pub encoded_bytes: u64,
    /// False once the source went away (window closed) or the share was stopped.
    pub capturing: bool,
}

/// A running screen share. Dropping it stops capture.
pub struct ScreenSharer {
    #[cfg(windows)]
    capture: Option<capture::Capture>,
    pipeline: sharer::Pipeline,
}

impl ScreenSharer {
    /// Start capturing `source`. `on_frame` is called from the encoder thread for
    /// every encoded frame. The first frame is a keyframe. Frame ids start at 0
    /// and increase by one per encoded frame.
    pub fn start(
        source: &CaptureSource,
        settings: ShareSettings,
        on_frame: Box<dyn FnMut(EncodedFrame) + Send>,
    ) -> Result<Self> {
        #[cfg(windows)]
        {
            let (src_w, src_h, prepared) = capture::Capture::prepare(source)?;
            let (w, h) = fit_size(src_w, src_h, settings.max_width, settings.max_height);
            tracing::info!(source = %source.name, src_w, src_h, w, h, "starting screen share");
            let pipeline = sharer::Pipeline::start(w, h, settings.fps, settings.bitrate_kbps, on_frame)?;
            // If capture fails to start, dropping `pipeline` stops the encoder thread.
            let capture = prepared.start(pipeline.sink(), settings.fps)?;
            Ok(Self { capture: Some(capture), pipeline })
        }
        #[cfg(not(windows))]
        {
            let _ = (source, settings, on_frame);
            anyhow::bail!("screen capture is only supported on Windows")
        }
    }

    /// Encoded output resolution (after scaling).
    pub fn resolution(&self) -> (u32, u32) {
        self.pipeline.resolution()
    }

    /// Make the next encoded frame an IDR keyframe.
    pub fn request_keyframe(&self) {
        self.pipeline.request_keyframe();
    }

    pub fn set_bitrate_kbps(&self, kbps: u32) {
        self.pipeline.set_bitrate_kbps(kbps);
    }

    pub fn set_fps(&self, fps: u32) {
        self.pipeline.set_fps(fps);
    }

    /// Cumulative capture/encode counters.
    pub fn stats(&self) -> ShareStats {
        self.pipeline.stats()
    }

    /// Stop capture and encoding. Also happens on drop.
    pub fn stop(&mut self) {
        #[cfg(windows)]
        if let Some(mut c) = self.capture.take() {
            self.pipeline.signal_stop();
            c.stop();
        }
        self.pipeline.stop();
    }
}

impl Drop for ScreenSharer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A decoded frame ready for display, RGBA8, `width * height * 4` bytes.
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decodes incoming frames on its own thread.
pub struct VideoReceiver {
    inner: decoder::ReceiverInner,
}

impl VideoReceiver {
    /// `on_decoded` gets each decoded picture, in frame-id order. Frames may be
    /// pushed out of order: frames at or before the last decoded id are dropped,
    /// a newer keyframe always decodes (resetting the decoder), and deltas ahead
    /// of a gap are held briefly in case the missing frame is still in flight.
    /// `on_need_keyframe` is called (rate-limited, at most every ~500 ms) only when
    /// the decoder is stuck: a decode error, a gap lasting ~150 ms or reaching more
    /// than 2 frames ahead, or no keyframe yet after the same wait. Non-keyframes
    /// are skipped until a keyframe arrives.
    pub fn start(
        on_decoded: Box<dyn FnMut(DecodedFrame) + Send>,
        on_need_keyframe: Box<dyn FnMut() + Send>,
    ) -> Self {
        Self { inner: decoder::ReceiverInner::start(on_decoded, on_need_keyframe) }
    }

    /// Queue a frame for decoding. Non-blocking; any thread.
    pub fn push(&self, frame: EncodedFrame) {
        self.inner.push(frame);
    }

    /// Forget decoder state (call when the peer starts a new share).
    pub fn reset(&self) {
        self.inner.reset();
    }
}

/// One periodic sample of link health, fed to [`BitrateController::update`] about once per second.
#[derive(Debug, Clone, Copy, Default)]
pub struct LinkSample {
    pub rtt_ms: u32,
    /// Packets lost since the previous sample.
    pub lost_delta: u64,
    /// Packets sent since the previous sample.
    pub sent_delta: u64,
    /// Video frames dropped by the sender since the previous sample.
    pub dropped_frames_delta: u64,
}

/// Simple AIMD bitrate/fps controller (see PLAN.md §4):
/// start at 2500 kbps / 30 fps; on loss, rising RTT or heavy frame dropping
/// multiply the bitrate by 0.8; after 5 clean seconds raise it 10%; clamp 300–6000 kbps.
/// Reduce fps (30 → 15 → 10) when the bitrate is low, before resolution.
///
/// Congestion = loss ratio > 2%, RTT > 1.5× (and > 20 ms above) a smoothed
/// baseline, or more dropped frames per sample than half the current fps
/// (feed one sample per second). fps drops to 15 below 800 kbps and to 10
/// below 400 kbps; it climbs back to 15 at ≥ 500 and to full fps at ≥ 1000.
pub struct BitrateController {
    inner: bitrate::Controller,
}

impl BitrateController {
    pub fn new(initial: ShareSettings) -> Self {
        Self { inner: bitrate::Controller::new(initial) }
    }

    /// Returns `Some((bitrate_kbps, fps))` when the target changed.
    pub fn update(&mut self, sample: LinkSample) -> Option<(u32, u32)> {
        self.inner.update(sample)
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.inner.bitrate_kbps()
    }

    pub fn fps(&self) -> u32 {
        self.inner.fps()
    }
}

#[cfg(test)]
mod tests;
