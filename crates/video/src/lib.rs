//! Video pipeline: capture a monitor or window, encode, and decode for display.
//! Also the adaptive bitrate controller.
//!
//! Two sending paths:
//! * **GPU** (Windows, the default): Windows.Graphics.Capture into GPU textures → D3D11
//!   video processor (scale + BGRA→NV12) → hardware encoder (NVENC/AMF/Quick Sync)
//!   in AV1, HEVC or H.264. The CPU never touches pixels, so a game running
//!   alongside keeps its CPU, and 4K at 60 fps is cheap.
//! * **CPU** fallback (no hardware encoder, e.g. in a VM): capture with readback →
//!   scale → BGRA→I420 → openh264 (H.264), up to 60 fps.
//!
//! Decoding prefers the platform decoder (Media Foundation with DXVA on Windows) and
//! falls back to openh264 for H.264. Decoded frames are NV12 (see [`DecodedFrame`]).
//!
//! CONTRACT: the public API below is used by `call-app`. Keep signatures stable;
//! adding new items is fine.
//!
//! Capture is Windows-only for now; on other platforms `list_sources` returns an
//! empty list and `ScreenSharer::start` errors. Encoding and decoding run on their
//! own threads, never on the caller's.

use anyhow::Result;
pub use bitrate::RttTracker;
pub use call_proto::{EncodedFrame, VideoCodec};

mod bitrate;
pub mod clip;
#[cfg(windows)]
mod capture;
mod convert;
mod decoder;
mod encoder;
mod geometry;
#[cfg(test)]
mod quality;
mod sharer;
mod watchdog;
#[cfg(windows)]
mod win;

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
    /// Preferred codec (the receiver must be able to decode it). If no hardware
    /// encoder for it exists, the share falls back to H.264.
    pub codec: VideoCodec,
}

impl Default for ShareSettings {
    fn default() -> Self {
        Self { max_width: 1920, max_height: 1080, fps: 30, bitrate_kbps: 1000, codec: VideoCodec::H264 }
    }
}

/// Highest frame rate a share can run at with a hardware encoder (the software
/// fallback is capped at [`SOFTWARE_MAX_FPS`]). Shares are budgeted at about 1.3 Mbps
/// (the call is capped at 1.5 Mbps for the relays), where more than 60 frames a second
/// would only starve each frame of bits.
pub const HARDWARE_MAX_FPS: u32 = 60;

/// Highest frame rate of the software (openh264) fallback.
pub const SOFTWARE_MAX_FPS: u32 = sharer::CPU_MAX_FPS;

/// Codecs this machine can encode a share in, best first. Always includes H.264
/// (software encoding is the fallback). Probed once, then cached.
pub fn encodable_codecs() -> Vec<VideoCodec> {
    let mut v: Vec<VideoCodec> = hardware_encoders().into_iter().map(|(c, _)| c).collect();
    if !v.contains(&VideoCodec::H264) {
        v.push(VideoCodec::H264);
    }
    v
}

/// Whether a hardware encoder is available (shares then use the GPU path).
pub fn has_hardware_encoder() -> bool {
    !hardware_encoders().is_empty()
}

/// Hardware encoders on the GPU shares run on, by codec, best codec first.
fn hardware_encoders() -> Vec<(VideoCodec, String)> {
    static CACHE: std::sync::OnceLock<Vec<(VideoCodec, String)>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            #[cfg(windows)]
            {
                if std::env::var_os("CALL_VIDEO_SOFTWARE").is_some() {
                    return Vec::new();
                }
                let found = win::share::probe_encoders();
                tracing::info!(encoders = ?found, "hardware video encoders");
                found
            }
            #[cfg(not(windows))]
            {
                Vec::new()
            }
        })
        .clone()
}

/// Codecs this machine can decode, best first. Always includes H.264. Probed once,
/// then cached.
pub fn decodable_codecs() -> Vec<VideoCodec> {
    static CACHE: std::sync::OnceLock<Vec<VideoCodec>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut v = Vec::new();
            for codec in VideoCodec::PREFERENCE {
                #[cfg(windows)]
                let ok = codec == VideoCodec::H264 || win::decoder::available(codec);
                #[cfg(not(windows))]
                let ok = codec == VideoCodec::H264;
                if ok {
                    v.push(codec);
                }
            }
            tracing::info!(decoders = ?v, "video decoders");
            v
        })
        .clone()
}

/// A starting bitrate for a hardware share of `width × height` at `fps`: enough for
/// a busy game scene (~0.08 bits per pixel for H.264, less for the newer codecs).
pub fn suggested_bitrate_kbps(width: u32, height: u32, fps: u32, codec: VideoCodec) -> u32 {
    let bpp = match codec {
        VideoCodec::H264 => 0.08,
        VideoCodec::Hevc => 0.06,
        VideoCodec::Av1 => 0.05,
    };
    (f64::from(width) * f64::from(height) * f64::from(fps.max(1)) * bpp / 1000.0) as u32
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
    inner: Sharing,
    codec: VideoCodec,
    encoder: String,
}

enum Sharing {
    #[cfg(windows)]
    Gpu(win::share::GpuShare),
    Cpu {
        #[cfg(windows)]
        capture: Option<capture::Capture>,
        pipeline: sharer::Pipeline,
    },
}

impl ScreenSharer {
    /// Start capturing `source`. `on_frame` is called from an encoder thread for
    /// every encoded frame. The first frame is a keyframe. Frame ids start at 0
    /// and increase by one per encoded frame.
    ///
    /// Uses a hardware encoder when there is one (in `settings.codec`, else H.264),
    /// otherwise software H.264 at up to [`SOFTWARE_MAX_FPS`]. See [`codec`](Self::codec).
    /// Setting the `CALL_VIDEO_SOFTWARE` environment variable forces software.
    pub fn start(
        source: &CaptureSource,
        settings: ShareSettings,
        on_frame: Box<dyn FnMut(EncodedFrame) + Send>,
    ) -> Result<Self> {
        #[cfg(windows)]
        {
            if has_hardware_encoder() {
                let (item, src_w, src_h) = capture::capture_item(source)?;
                let (w, h) = fit_size(src_w, src_h, settings.max_width, settings.max_height);
                tracing::info!(source = %source.name, src_w, src_h, w, h, fps = settings.fps, "starting screen share");
                match win::share::PreparedGpuShare::new(item, w, h, settings) {
                    Ok(prepared) => {
                        let share = prepared.start(on_frame)?;
                        return Ok(Self {
                            codec: share.codec,
                            encoder: share.encoder_name.clone(),
                            inner: Sharing::Gpu(share),
                        });
                    }
                    Err(e) => tracing::warn!("hardware screen share unavailable, using software H.264: {e:#}"),
                }
            }
            let (src_w, src_h, prepared) = capture::Capture::prepare(source)?;
            let (w, h) = fit_size(src_w, src_h, settings.max_width, settings.max_height);
            let fps = settings.fps.clamp(1, SOFTWARE_MAX_FPS);
            tracing::info!(source = %source.name, src_w, src_h, w, h, fps, "starting software screen share");
            let pipeline = sharer::Pipeline::start(w, h, fps, settings.bitrate_kbps, on_frame)?;
            // If capture fails to start, dropping `pipeline` stops the encoder thread.
            let capture = prepared.start(pipeline.sink(), fps)?;
            Ok(Self {
                inner: Sharing::Cpu { capture: Some(capture), pipeline },
                codec: VideoCodec::H264,
                encoder: "openh264 (software)".into(),
            })
        }
        #[cfg(not(windows))]
        {
            let _ = (source, settings, on_frame);
            anyhow::bail!("screen capture is only supported on Windows")
        }
    }

    /// The codec frames are encoded in.
    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    /// Human-readable encoder name ("NVIDIA HEVC Encoder MFT", "openh264 (software)").
    pub fn encoder_name(&self) -> &str {
        &self.encoder
    }

    /// Whether frames are encoded on the GPU.
    pub fn is_hardware(&self) -> bool {
        match &self.inner {
            #[cfg(windows)]
            Sharing::Gpu(_) => true,
            Sharing::Cpu { .. } => false,
        }
    }

    /// Highest fps [`set_fps`](Self::set_fps) accepts for this share.
    pub fn max_fps(&self) -> u32 {
        if self.is_hardware() { HARDWARE_MAX_FPS } else { SOFTWARE_MAX_FPS }
    }

    /// Encoded output resolution (after scaling).
    pub fn resolution(&self) -> (u32, u32) {
        match &self.inner {
            #[cfg(windows)]
            Sharing::Gpu(g) => g.resolution(),
            Sharing::Cpu { pipeline, .. } => pipeline.resolution(),
        }
    }

    /// Make the next encoded frame an IDR keyframe, unless the last keyframe is still
    /// on its way over the link (or finished less than 200 ms ago): a request then was
    /// sent before the viewer could have it, and a new keyframe would replace it in
    /// flight (call-net resets everything older), so under the call's bandwidth cap no
    /// keyframe would ever get through. Such requests are dropped; the viewer asks again
    /// if it still needs one.
    pub fn request_keyframe(&self) {
        match &self.inner {
            #[cfg(windows)]
            Sharing::Gpu(g) => g.request_keyframe(),
            Sharing::Cpu { pipeline, .. } => pipeline.request_keyframe(),
        }
    }

    /// Make the next encoded frame an IDR keyframe even if the last one is still on its
    /// way. For a viewer that just started watching: it was never sent that keyframe, so
    /// the reasoning behind [`request_keyframe`](Self::request_keyframe) doesn't apply.
    pub fn force_keyframe(&self) {
        match &self.inner {
            #[cfg(windows)]
            Sharing::Gpu(g) => g.force_keyframe(),
            Sharing::Cpu { pipeline, .. } => pipeline.force_keyframe(),
        }
    }

    /// Pause or resume encoding while keeping capture alive (e.g. when no peers are
    /// watching our share). Resuming clears any prior pacing backlog.
    pub fn set_paused(&self, paused: bool) {
        match &self.inner {
            #[cfg(windows)]
            Sharing::Gpu(g) => g.set_paused(paused),
            Sharing::Cpu { pipeline, .. } => pipeline.set_paused(paused),
        }
    }

    pub fn set_bitrate_kbps(&self, kbps: u32) {
        match &self.inner {
            #[cfg(windows)]
            Sharing::Gpu(g) => g.set_bitrate_kbps(kbps),
            Sharing::Cpu { pipeline, .. } => pipeline.set_bitrate_kbps(kbps),
        }
    }

    pub fn set_fps(&self, fps: u32) {
        match &self.inner {
            #[cfg(windows)]
            Sharing::Gpu(g) => g.set_fps(fps),
            Sharing::Cpu { pipeline, .. } => pipeline.set_fps(fps),
        }
    }

    /// Cumulative capture/encode counters.
    pub fn stats(&self) -> ShareStats {
        match &self.inner {
            #[cfg(windows)]
            Sharing::Gpu(g) => g.stats(),
            Sharing::Cpu { pipeline, .. } => pipeline.stats(),
        }
    }

    /// Stop capture and encoding. Also happens on drop.
    pub fn stop(&mut self) {
        match &mut self.inner {
            #[cfg(windows)]
            Sharing::Gpu(g) => g.stop(),
            Sharing::Cpu {
                #[cfg(windows)]
                capture,
                pipeline,
            } => {
                #[cfg(windows)]
                if let Some(mut c) = capture.take() {
                    pipeline.signal_stop();
                    c.stop();
                }
                pipeline.stop();
            }
        }
    }
}

impl Drop for ScreenSharer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A decoded frame ready for display: NV12, limited-range BT.601, tightly packed.
/// Convert it on the GPU (see the app's renderer) or with [`to_rgba`](Self::to_rgba).
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    /// Luma, `width * height` bytes.
    pub y: Vec<u8>,
    /// Interleaved Cb/Cr at half resolution: `chroma_width() * 2 * chroma_height()` bytes.
    pub uv: Vec<u8>,
}

impl DecodedFrame {
    /// Width in pixels of the chroma plane (each pixel is a Cb, Cr byte pair).
    pub fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }

    pub fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }

    /// RGBA8 (`width * height * 4` bytes, alpha 255). Costly at high resolutions:
    /// for display, convert on the GPU instead.
    pub fn to_rgba(&self) -> Vec<u8> {
        convert::nv12_to_rgba(self)
    }
}

/// Cumulative receive/decode counters of a running [`VideoReceiver`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    pub received_frames: u64,
    pub decoded_frames: u64,
    pub keyframes_decoded: u64,
    pub stale_frames: u64,
    pub queue_dropped_frames: u64,
    pub decode_errors: u64,
    pub keyframe_requests: u64,
    /// Times the decoder stopped responding and was replaced.
    pub decoder_stalls: u64,
    pub width: u32,
    pub height: u32,
    pub codec: Option<VideoCodec>,
    pub decoder_name: Option<String>,
}

/// Decodes incoming frames on its own thread.
pub struct VideoReceiver {
    inner: decoder::ReceiverInner,
}

impl VideoReceiver {
    /// `on_decoded` gets each decoded picture, in frame-id order. Frames may be
    /// pushed out of order: stale frames at or before the last decoded id are
    /// dropped (unless a stream restart is detected via keyframe 0 or sustained
    /// stale frames), a newer keyframe always decodes (flushing or recreating the
    /// decoder), and deltas ahead of a gap are held until the missing frame or a newer
    /// keyframe arrives. `on_need_keyframe` is called (rate-limited, at most every
    /// ~500 ms) when the decoder is stuck: a decode error or silent output stall, a
    /// gap lasting 150 ms or more (see [`set_rtt`](Self::set_rtt)), or no keyframe yet
    /// after the same wait.
    ///
    /// A decoder call that never returns is noticed by [`push`](Self::push) after a few
    /// seconds: decoding then restarts on a new thread with a keyframe request. The
    /// second time the GPU does this, that codec moves to the CPU, and a second thread
    /// tries the GPU again now and then. The callbacks never run at the same time.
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

    /// Round-trip time to the peer whose share is being received, in ms (0 = unknown).
    /// A lost packet takes at least another round trip to arrive, so this sets how long
    /// a missing frame is waited for before asking for a keyframe. Call it about once a
    /// second; cheap and non-blocking, from any thread.
    pub fn set_rtt(&self, rtt_ms: u32) {
        self.inner.set_rtt(rtt_ms);
    }

    /// Forget the stream: the share ended, or the next frames are from another share or
    /// peer. What is queued or being decoded is dropped.
    pub fn reset(&self) {
        self.inner.reset();
    }

    /// Cumulative receive/decode counters.
    pub fn stats(&self) -> ReceiverStats {
        self.inner.stats()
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

/// Simple AIMD bitrate/fps controller (see `docs/PROTOCOL.md`):
/// start at 1000 kbps / 30 fps by default; on loss, rising RTT or frame dropping
/// multiply the bitrate by 0.8; after 5 clean seconds raise it 10%; clamp 300–1300 kbps
/// by default (the share's slice of the call's 1.5 Mbps cap).
/// Reduce fps (full → 30 → 15 → 10) when the bitrate is low, before resolution.
///
/// Congestion = smoothed loss ratio > 2%, RTT > 1.5× (and > 20 ms above) a smoothed
/// baseline twice in a row, or dropped frames > max(10% of current fps, 2) per sample
/// (feed one sample per second); any non-zero drop holds the bitrate steady.
/// Loss alone cuts once and then waits 5 samples: if it stays, it's the path's own, so
/// the bitrate comes back, up to the ceiling minus that loss (what is resent needs room),
/// and only loss above 1.5× that + 2% counts from then on.
/// fps drops to 30 below 800 kbps (returns at ≥ 1000), to 15 below 450 kbps
/// (returns at ≥ 550), and to 10 below 330 kbps (returns at ≥ 380).
pub struct BitrateController {
    inner: bitrate::Controller,
}

impl BitrateController {
    pub fn new(initial: ShareSettings) -> Self {
        Self { inner: bitrate::Controller::new(initial) }
    }

    /// Like [`new`](Self::new) with a different ceiling. Ceilings above 6 Mbps
    /// ramp up faster (+15% every 2 clean seconds) until congestion
    /// is observed, then probe cautiously (+10% every 5 clean seconds) to avoid
    /// sawtoothing on constrained links.
    pub fn with_max_kbps(initial: ShareSettings, max_kbps: u32) -> Self {
        Self { inner: bitrate::Controller::with_max(initial, max_kbps) }
    }

    /// Returns `Some((bitrate_kbps, fps))` when the target changed.
    pub fn update(&mut self, sample: LinkSample) -> Option<(u32, u32)> {
        self.inner.update(sample)
    }

    /// Like [`update`](Self::update), but takes an externally computed `rtt_rising`
    /// signal (from per-peer [`RttTracker`]s in a multi-viewer group share).
    pub fn update_with_rtt(&mut self, sample: LinkSample, rtt_rising: bool) -> Option<(u32, u32)> {
        self.inner.update_with_rtt(sample, rtt_rising)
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
