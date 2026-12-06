//! openh264 encoder wrapper: fixed resolution, real-time camera mode, slice-based
//! multi-threading, live bitrate/fps changes through the raw API, reliable IDR
//! detection.

use anyhow::{Context, Result, anyhow};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, QpRange, RateControlMode,
    SpsPpsStrategy, UsageType, VuiConfig,
};
use openh264::formats::YUVBuffer;
use openh264_sys2::{
    ENCODER_OPTION_BITRATE, ENCODER_OPTION_FRAME_RATE, ENCODER_OPTION_MAX_BITRATE, ENCODER_OPTION_SVC_ENCODE_PARAM_EXT,
    SBitrateInfo, SEncParamExt, SM_FIXEDSLCNUM_SLICE, SPATIAL_LAYER_0, SPATIAL_LAYER_ALL,
};

/// openh264 settings that the quality harness compares (`crate::quality`). The
/// default is what ships.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EncoderTuning {
    pub complexity: Complexity,
    /// Let the rate controller skip frames.
    pub skip_frames: bool,
    pub adaptive_quant: bool,
    pub background_detection: bool,
    pub scene_change_detect: bool,
    pub min_qp: u8,
    pub max_qp: u8,
    /// Headroom given to the rate controller above the target: max = target × num / den.
    pub max_bitrate: (u32, u32),
    pub rate_control: RateControlMode,
}

impl Default for EncoderTuning {
    fn default() -> Self {
        Self {
            complexity: Complexity::Low,
            skip_frames: false,
            adaptive_quant: true,
            background_detection: true,
            scene_change_detect: true,
            min_qp: 0,
            max_qp: 51,
            max_bitrate: (3, 2),
            rate_control: RateControlMode::Timestamp,
        }
    }
}

/// One encoded access unit.
pub(crate) struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

pub(crate) struct H264Encoder {
    enc: Encoder,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    fps: u32,
    tuning: EncoderTuning,
    /// A keyframe was requested and none has been produced yet.
    keyframe_pending: bool,
}

impl H264Encoder {
    pub(crate) fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Result<Self> {
        Self::with_tuning(width, height, fps, bitrate_kbps, EncoderTuning::default())
    }

    pub(crate) fn with_tuning(width: u32, height: u32, fps: u32, bitrate_kbps: u32, tuning: EncoderTuning) -> Result<Self> {
        anyhow::ensure!(width.is_multiple_of(2) && height.is_multiple_of(2) && width > 0 && height > 0, "bad size {width}x{height}");
        let fps = fps.clamp(1, 60);
        let bitrate_kbps = bitrate_kbps.max(1);
        let mut this = Self::create(width, height, fps, bitrate_kbps, tuning)?;
        let threads = encode_threads(width, height);
        if threads > 1
            && let Err(e) = this.enable_slice_threads(threads)
        {
            tracing::warn!("multi-threaded H.264 encoding unavailable, using one thread: {e:#}");
            this = Self::create(width, height, fps, bitrate_kbps, tuning)?;
        }
        // The encoder starts with the target as both target and max; give it headroom.
        this.apply_bitrate(0, bitrate_kbps)?;
        Ok(this)
    }

    /// A single-threaded encoder, already initialized (openh264 initializes on the
    /// first encode, so a black picture is encoded and discarded) so runtime
    /// options can be applied right away.
    fn create(width: u32, height: u32, fps: u32, bitrate_kbps: u32, tuning: EncoderTuning) -> Result<Self> {
        let config = EncoderConfig::new()
            // Not `ScreenContentRealTime`: its adaptive feature-based motion search
            // switches itself on after a few frames of moving content, and from then on
            // each 1080p frame takes 300-700 ms instead of ~6 ms (measured on an
            // i7-13700K), collapsing a 30 or 60 fps share to 1-2 fps.
            .usage_type(UsageType::CameraVideoRealTime)
            // Budget by the pictures' timestamps, not one frame interval each: the
            // worker skips frames while the link is backlogged and repeats the picture
            // to refine it, so frames don't come at a fixed rate (measured with
            // `crate::quality`: sharper text, video and scrolling than bitrate mode).
            .rate_control_mode(tuning.rate_control)
            .bitrate(BitRate::from_bps(bitrate_kbps * 1000))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            // No rate-control frame skipping: every picture handed in produces a frame
            // (QP rises instead), so the stream never silently freezes on heavy content.
            .skip_frames(tuning.skip_frames)
            .complexity(tuning.complexity)
            .adaptive_quantization(tuning.adaptive_quant)
            .background_detection(tuning.background_detection)
            .scene_change_detect(tuning.scene_change_detect)
            .qp(QpRange::new(tuning.min_qp, tuning.max_qp))
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            // Keyframes only on request (start, receiver loss, explicit request).
            .intra_frame_period(IntraFramePeriod::from_num_frames(0))
            // Our BGRA→I420 and I420→RGBA conversions are both BT.601 limited range.
            .vui(VuiConfig::bt601())
            .num_threads(1);
        let mut enc = Encoder::with_api_config(OpenH264API::from_source(), config).context("create H.264 encoder")?;
        let black = YUVBuffer::new(width as usize, height as usize);
        enc.encode_at(&black, openh264::Timestamp::from_millis(0))
            .map_err(|e| anyhow!("initialize encoder: {e}"))?;
        Ok(Self { enc, width, height, bitrate_kbps, fps, tuning, keyframe_pending: true })
    }

    /// Split each picture into `n` slices encoded on `n` threads. openh264 only
    /// parallelizes across slices, and the safe wrapper always configures one.
    fn enable_slice_threads(&mut self, n: u32) -> Result<()> {
        // SAFETY: Get/SetOption(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT) copy an
        // SEncParamExt; the encoder is initialized. Changing the thread count makes
        // openh264 rebuild its internal state with the new slice layout.
        unsafe {
            let mut params: SEncParamExt = std::mem::zeroed();
            let rc = self.enc.raw_api().get_option(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut params).cast());
            anyhow::ensure!(rc == 0, "get encoder params returned {rc}");
            params.iMultipleThreadIdc = n as u16;
            params.sSpatialLayers[0].sSliceArgument.uiSliceMode = SM_FIXEDSLCNUM_SLICE;
            params.sSpatialLayers[0].sSliceArgument.uiSliceNum = n;
            let rc = self.enc.raw_api().set_option(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut params).cast());
            anyhow::ensure!(rc == 0, "set encoder params returned {rc}");
        }
        Ok(())
    }

    pub(crate) fn request_keyframe(&mut self) {
        self.keyframe_pending = true;
        self.enc.force_intra_frame();
    }

    pub(crate) fn set_bitrate_kbps(&mut self, kbps: u32) {
        if kbps == 0 || kbps == self.bitrate_kbps {
            return;
        }
        let old = self.bitrate_kbps;
        self.bitrate_kbps = kbps;
        if let Err(e) = self.apply_bitrate(old, kbps) {
            tracing::warn!("set bitrate failed: {e:#}");
        }
    }

    pub(crate) fn set_fps(&mut self, fps: u32) {
        let fps = fps.clamp(1, 60);
        if fps == self.fps {
            return;
        }
        self.fps = fps;
        if let Err(e) = self.apply_fps() {
            tracing::warn!("set fps failed: {e:#}");
        }
    }

    /// Encode one picture. Returns `None` if the encoder produced no output.
    pub(crate) fn encode(&mut self, yuv: &YUVBuffer, timestamp_ms: u64) -> Result<Option<Encoded>> {
        use openh264::formats::YUVSource;
        let (w, h) = yuv.dimensions();
        anyhow::ensure!(
            (w as u32, h as u32) == (self.width, self.height),
            "frame is {w}x{h}, encoder is {}x{}",
            self.width,
            self.height
        );
        if self.keyframe_pending {
            self.enc.force_intra_frame();
        }
        let bs = self
            .enc
            .encode_at(yuv, openh264::Timestamp::from_millis(timestamp_ms))
            .map_err(|e| anyhow!("encode: {e}"))?;
        let frame_type = bs.frame_type();
        let data = bs.to_vec();
        if matches!(frame_type, FrameType::Skip | FrameType::Invalid) || data.is_empty() {
            return Ok(None);
        }
        let keyframe = frame_type == FrameType::IDR;
        if keyframe {
            self.keyframe_pending = false;
        }
        Ok(Some(Encoded { data, keyframe }))
    }

    fn apply_fps(&mut self) -> Result<()> {
        let mut fps = self.fps as f32;
        // SAFETY: ENCODER_OPTION_FRAME_RATE takes a pointer to a float; the encoder is initialized.
        let rc = unsafe { self.enc.raw_api().set_option(ENCODER_OPTION_FRAME_RATE, (&raw mut fps).cast()) };
        anyhow::ensure!(rc == 0, "ENCODER_OPTION_FRAME_RATE returned {rc}");
        Ok(())
    }

    /// openh264 requires max >= target at every step, so the order depends on the
    /// direction. `old_kbps == 0` means "the max currently equals the target".
    fn apply_bitrate(&mut self, old_kbps: u32, new_kbps: u32) -> Result<()> {
        let target = (new_kbps * 1000) as i32;
        let (num, den) = self.tuning.max_bitrate;
        let max = (new_kbps * 1000 / den * num) as i32;
        if new_kbps > old_kbps {
            self.set_bitrate_option(ENCODER_OPTION_MAX_BITRATE, SPATIAL_LAYER_0, max)?;
            self.set_bitrate_option(ENCODER_OPTION_BITRATE, SPATIAL_LAYER_ALL, target)?;
        } else {
            self.set_bitrate_option(ENCODER_OPTION_BITRATE, SPATIAL_LAYER_ALL, target)?;
            self.set_bitrate_option(ENCODER_OPTION_MAX_BITRATE, SPATIAL_LAYER_0, max)?;
        }
        Ok(())
    }

    fn set_bitrate_option(&mut self, option: i32, layer: i32, bps: i32) -> Result<()> {
        let mut info = SBitrateInfo { iLayer: layer, iBitrate: bps };
        // SAFETY: both bitrate options take a pointer to SBitrateInfo; the encoder is initialized.
        let rc = unsafe { self.enc.raw_api().set_option(option, (&raw mut info).cast()) };
        anyhow::ensure!(rc == 0, "bitrate option {option} returned {rc}");
        Ok(())
    }
}

/// Encoder threads (one slice each) for a picture size: about one per 2000
/// macroblocks (720p → 1, 1080p → 4), at most 4, leaving a core for capture.
fn encode_threads(width: u32, height: u32) -> u32 {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    let mbs = width.div_ceil(16) * height.div_ceil(16);
    (mbs / 2000).clamp(1, 4).min(cores.saturating_sub(1).max(1))
}
