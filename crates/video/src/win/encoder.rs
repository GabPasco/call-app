//! Hardware video encoder (NVENC / AMF / Quick Sync) through its Media Foundation
//! transform, fed NV12 D3D11 textures.
//!
//! Hardware MFTs are asynchronous: the MFT raises `METransformNeedInput` when it can
//! take a picture and `METransformHaveOutput` when a frame is encoded. An event
//! thread waits for those events, collects output and hands it to the sink; the
//! share's worker thread only submits input while it holds "credit" from
//! `NeedInput` events.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context as _, Result, bail};
use call_proto::VideoCodec;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFSample,
    IMFShutdown, IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformDrainComplete,
    METransformHaveOutput, METransformNeedInput, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High, eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use super::Agile;
use super::d3d::Device;
use super::mf::{self, set_size};
use super::vp::nv12_texture;

/// Input textures cycled through, so a picture still being read by the encoder is
/// not overwritten by the next one.
const POOL: usize = 6;
/// Inputs submitted but not yet encoded, at most. Below `POOL`.
const MAX_IN_FLIGHT: u32 = POOL as u32 - 2;
/// Minimum VBV/CPB buffer size in bytes so low-bitrate keyframes still have room.
const MIN_VBV_BYTES: u32 = 16 * 1024;
/// Upper bound for the fps-scaled CBR target sent to a hardware MFT (100 Mbps).
/// Keeps extreme `nominal_fps / fps` ratios within hardware MFT limits and `u32`.
const MAX_ENCODER_BITRATE_BPS: u32 = 100_000_000;

/// VBV/CPB buffer size in bytes for `bitrate_bps`: ~250 ms of the target link rate.
/// `CODECAPI_AVEncCommonBufferSize` is in bytes for H.264/HEVC/AV1 Media Foundation MFTs.
fn vbv_buffer_bytes(bitrate_bps: u32) -> u32 {
    (bitrate_bps / 32).max(MIN_VBV_BYTES)
}

/// CBR target in bits/s to pass to an MFT whose media type advertises `nominal_fps`
/// when frames are actually submitted at `fps`. Supports full ladder ratios (e.g.
/// `240 fps → 30 fps` = `8×` or `→ 10 fps` = `24×`) without overflowing `u32`.
fn scaled_mean_bitrate_bps(bitrate_kbps: u32, nominal_fps: u32, fps: u32) -> u32 {
    let link_bits = u64::from(bitrate_kbps.max(100)) * 1000;
    let nominal = u64::from(nominal_fps.max(1));
    let actual = u64::from(fps.clamp(1, nominal_fps.max(1)));
    let scaled = (link_bits.saturating_mul(nominal) + actual / 2) / actual;
    scaled.min(u64::from(MAX_ENCODER_BITRATE_BPS)) as u32
}

/// One encoded access unit.
pub(crate) struct Encoded {
    pub timestamp_ms: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// State shared between the worker (input) and the event thread (output).
struct Flow {
    /// `NeedInput` events not yet answered with a picture.
    credit: AtomicU32,
    in_flight: AtomicU32,
    /// The event thread exited (shutdown, or the encoder failed).
    dead: AtomicBool,
}

pub(crate) struct HwEncoder {
    transform: Agile<IMFTransform>,
    codec_api: Option<Agile<ICodecAPI>>,
    _manager: Agile<IMFDXGIDeviceManager>,
    device: Device,
    pool: Vec<Agile<ID3D11Texture2D>>,
    /// Pool slot holding the current picture.
    current: Option<usize>,
    flow: Arc<Flow>,
    events: Option<JoinHandle<()>>,
    pub(crate) codec: VideoCodec,
    pub(crate) name: String,
    nominal_fps: u32,
    /// What was last accepted by the encoder's rate control, in bits/s.
    applied_bitrate: u32,
    /// What was last accepted by `CODECAPI_AVEncCommonBufferSize`, in bytes.
    applied_vbv_bytes: u32,
    /// False if the MFT rejects dynamic `CODECAPI_AVEncCommonBufferSize` updates while streaming.
    vbv_dynamic: bool,
}

impl HwEncoder {
    /// Open the best hardware encoder for `codec` on `device`'s GPU.
    pub(crate) fn open(
        device: &Device,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self> {
        mf::startup()?;
        let candidates = mf::enumerate(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(MFVideoFormat_NV12),
            Some(mf::subtype(codec)),
            Some(device.adapter_luid),
        )?;
        if candidates.is_empty() {
            bail!("no hardware {} encoder on {}", codec.name(), device.adapter_name);
        }
        let mut last_err = None;
        for activate in candidates {
            let name = mf::friendly_name(&activate);
            match Self::open_one(device, &activate, codec, width, height, fps, bitrate_kbps, name.clone()) {
                Ok(e) => return Ok(e),
                Err(e) => {
                    tracing::debug!(encoder = %name, "hardware encoder failed to open: {e:#}");
                    // SAFETY: releases the object created by ActivateObject, if any.
                    let _ = unsafe { activate.ShutdownObject() };
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap().context(format!("open hardware {} encoder", codec.name())))
    }

    #[allow(clippy::too_many_arguments)]
    fn open_one(
        device: &Device,
        activate: &windows::Win32::Media::MediaFoundation::IMFActivate,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        name: String,
    ) -> Result<Self> {
        let fps = fps.max(1);
        let bitrate = bitrate_kbps.max(100).saturating_mul(1000);
        let vbv_bytes = vbv_buffer_bytes(bitrate);
        // SAFETY: COM calls on objects we own, with valid arguments throughout.
        unsafe {
            let transform: IMFTransform = activate.ActivateObject().context("activate MFT")?;
            let attrs = transform.GetAttributes().context("MFT attributes")?;
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 0 {
                bail!("not an asynchronous MFT");
            }
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).context("unlock async MFT")?;

            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("MFCreateDXGIDeviceManager")?;
            manager.ResetDevice(&device.device, token)?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("give the encoder our D3D11 device")?;

            let codec_api = transform.cast::<ICodecAPI>().ok();
            if let Some(api) = &codec_api {
                // Rate control has to be configured before the output type is set.
                let set = |key, v: VARIANT, what: &str| {
                    if let Err(e) = api.SetValue(key, &v) {
                        tracing::debug!(encoder = %name, "{what} not supported: {e}");
                    }
                };
                set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true), "low-latency mode");
                set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32), "CBR");
                set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate), "mean bitrate");
                // ~250 ms VBV in bytes: keeps keyframes from bursting far above the link rate.
                set(&CODECAPI_AVEncCommonBufferSize, VARIANT::from(vbv_bytes), "buffer size");
                set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32), "B-frame count");
                // Keyframes only when the receiver asks (loss recovery).
                set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps * 3600), "GOP size");
            }

            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out.SetGUID(&MF_MT_SUBTYPE, &mf::subtype(codec))?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            set_size(&out, &MF_MT_FRAME_SIZE, width, height)?;
            set_size(&out, &MF_MT_FRAME_RATE, fps, 1)?;
            set_size(&out, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            match codec {
                VideoCodec::H264 => out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?,
                VideoCodec::Hevc => out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32)?,
                VideoCodec::Av1 => {}
            }
            transform.SetOutputType(0, &out, 0).context("set encoder output type")?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            set_size(&input, &MF_MT_FRAME_SIZE, width, height)?;
            set_size(&input, &MF_MT_FRAME_RATE, fps, 1)?;
            set_size(&input, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &input, 0).context("set encoder input type")?;

            let pool = (0..POOL).map(|_| nv12_texture(device, width, height).map(Agile)).collect::<Result<_>>()?;
            Ok(Self {
                transform: Agile(transform),
                codec_api: codec_api.map(Agile),
                _manager: Agile(manager),
                device: device.clone(),
                pool,
                current: None,
                flow: Arc::new(Flow {
                    credit: AtomicU32::new(0),
                    in_flight: AtomicU32::new(0),
                    dead: AtomicBool::new(false),
                }),
                events: None,
                codec,
                name,
                nominal_fps: fps,
                applied_bitrate: bitrate,
                applied_vbv_bytes: vbv_bytes,
                vbv_dynamic: true,
            })
        }
    }

    /// Start streaming. `sink` gets every encoded frame (on the event thread);
    /// `wake` is called whenever the encoder becomes ready for input.
    pub(crate) fn start(
        &mut self,
        mut sink: Box<dyn FnMut(Encoded) + Send>,
        wake: Box<dyn Fn() + Send + Sync>,
    ) -> Result<()> {
        let transform = Agile(self.transform.0.clone());
        let flow = self.flow.clone();
        let codec = self.codec;
        let generator: IMFMediaEventGenerator = self.transform.0.cast().context("MFT has no event generator")?;
        let generator = Agile(generator);
        self.events = Some(
            std::thread::Builder::new()
                .name("video-encode-events".into())
                .spawn(move || {
                    let _ = mf::startup();
                    let generator = generator;
                    let transform = transform;
                    loop {
                        // Blocks until the next event; fails with MF_E_SHUTDOWN once the
                        // encoder is shut down.
                        // SAFETY: plain COM call on a live object.
                        let event = match unsafe { generator.0.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
                            Ok(e) => e,
                            Err(e) => {
                                tracing::debug!("encoder events ended: {e}");
                                break;
                            }
                        };
                        // SAFETY: plain COM call.
                        let kind = unsafe { event.GetType() }.unwrap_or(0) as i32;
                        if kind == METransformNeedInput.0 {
                            flow.credit.fetch_add(1, Ordering::AcqRel);
                            wake();
                        } else if kind == METransformHaveOutput.0 {
                            let _ = flow.in_flight.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
                            match collect_output(&transform.0, codec) {
                                Ok(Some(out)) => sink(out),
                                Ok(None) => {}
                                Err(e) => tracing::warn!("encoder output failed: {e:#}"),
                            }
                            wake();
                        } else if kind == METransformDrainComplete.0 {
                            break;
                        }
                    }
                    flow.dead.store(true, Ordering::Release);
                    wake();
                })?,
        );
        // SAFETY: plain COM calls.
        unsafe {
            self.transform.0.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            self.transform.0.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(())
    }

    /// The encoder can take a picture now.
    pub(crate) fn ready(&self) -> bool {
        self.flow.credit.load(Ordering::Acquire) > 0 && self.flow.in_flight.load(Ordering::Acquire) < MAX_IN_FLIGHT
    }

    pub(crate) fn failed(&self) -> bool {
        self.flow.dead.load(Ordering::Acquire)
    }

    /// Copy `picture` (NV12, encoder size) into the next pool slot as the current picture.
    pub(crate) fn load(&mut self, picture: &ID3D11Texture2D) {
        let slot = self.current.map_or(0, |c| (c + 1) % POOL);
        // SAFETY: same device, same size and format.
        unsafe { self.device.context.CopyResource(&self.pool[slot].0, picture) };
        self.current = Some(slot);
    }

    pub(crate) fn has_picture(&self) -> bool {
        self.current.is_some()
    }

    /// Encode the current picture. `fps` is the rate pictures are being submitted at,
    /// `bitrate_kbps` the target.
    pub(crate) fn encode(&mut self, timestamp_ms: u64, keyframe: bool, bitrate_kbps: u32, fps: u32) -> Result<()> {
        let Some(slot) = self.current else { return Ok(()) };
        self.apply_bitrate(bitrate_kbps, fps);
        // SAFETY: COM calls with valid arguments; the sample keeps the texture alive.
        unsafe {
            if keyframe && let Some(api) = &self.codec_api {
                api.0.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)).context("force keyframe")?;
            }
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &self.pool[slot].0, 0, false)?;
            if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
                buffer.SetCurrentLength(b2.GetContiguousLength()?)?;
            }
            let sample: IMFSample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(timestamp_ms as i64 * 10_000)?;
            sample.SetSampleDuration(10_000_000 / i64::from(fps.max(1)))?;
            self.transform.0.ProcessInput(0, &sample, 0).context("encoder input")?;
        }
        let _ = self.flow.credit.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
        self.flow.in_flight.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// The encoder's rate control assumes `nominal_fps` pictures per second; at fewer
    /// it would undershoot, so scale the target up to keep the bits per second. The VBV
    /// buffer tracks the unscaled link bitrate so lowering fps doesn't inflate burst size.
    fn apply_bitrate(&mut self, bitrate_kbps: u32, fps: u32) {
        let link_bits = bitrate_kbps.max(100).saturating_mul(1000);
        let bits = scaled_mean_bitrate_bps(bitrate_kbps, self.nominal_fps, fps);
        let vbv_bytes = vbv_buffer_bytes(link_bits);
        // Ignore tiny changes (they don't matter and each one costs a COM call).
        let update_bitrate =
            u64::from(bits.abs_diff(self.applied_bitrate)) * 33 >= u64::from(self.applied_bitrate);
        let update_vbv = self.vbv_dynamic
            && u64::from(vbv_bytes.abs_diff(self.applied_vbv_bytes)) * 10
                >= u64::from(self.applied_vbv_bytes);
        if !update_bitrate && !update_vbv {
            return;
        }
        let Some(api) = &self.codec_api else {
            return;
        };
        if update_bitrate {
            // SAFETY: plain COM call on the live MFT's ICodecAPI.
            match unsafe { api.0.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bits)) } {
                Ok(()) => self.applied_bitrate = bits,
                Err(e) => tracing::debug!("encoder bitrate change failed: {e}"),
            }
        }
        if update_vbv {
            // SAFETY: plain COM call on the live MFT's ICodecAPI.
            match unsafe { api.0.SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(vbv_bytes)) } {
                Ok(()) => self.applied_vbv_bytes = vbv_bytes,
                Err(e) => {
                    tracing::debug!("encoder dynamic VBV update unsupported/failed, disabling: {e}");
                    // Avoid repeating a rejected COM call every frame; leave `applied_vbv_bytes`
                    // at the last value actually accepted by the encoder.
                    self.vbv_dynamic = false;
                }
            }
        }
    }
}

impl Drop for HwEncoder {
    fn drop(&mut self) {
        // Shutting the MFT down makes the event thread's GetEvent fail, ending it. An
        // MFT without IMFShutdown ends it with DrainComplete instead.
        // SAFETY: plain COM calls.
        unsafe {
            match self.transform.0.cast::<IMFShutdown>() {
                Ok(s) => {
                    let _ = s.Shutdown();
                }
                Err(_) => {
                    let _ = self.transform.0.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
                }
            }
        }
        // Not joined: the event thread runs the share's `on_frame`, which may itself be
        // what is stopping the share (joining would deadlock). It exits on its own
        // right after the shutdown, and delivers nothing once the share is stopping.
        drop(self.events.take());
    }
}

/// Pull one encoded frame out of the MFT after `METransformHaveOutput`.
fn collect_output(transform: &IMFTransform, codec: VideoCodec) -> Result<Option<Encoded>> {
    // SAFETY: COM calls with valid arguments; the output buffer's owned fields are
    // taken back out of their ManuallyDrop wrappers after the call.
    unsafe {
        let info = transform.GetOutputStreamInfo(0)?;
        let provides =
            info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0;
        let our_sample = if provides {
            None
        } else {
            let s = MFCreateSample()?;
            s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?)?;
            Some(s)
        };
        let mut buf = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(our_sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        };
        let mut status = 0;
        let result = transform.ProcessOutput(0, std::slice::from_mut(&mut buf), &mut status);
        let sample = std::mem::ManuallyDrop::take(&mut buf.pSample);
        drop(std::mem::ManuallyDrop::take(&mut buf.pEvents));
        match result {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let t = transform.GetOutputAvailableType(0, 0)?;
                transform.SetOutputType(0, &t, 0)?;
                return Ok(None);
            }
            Err(e) => return Err(e).context("ProcessOutput"),
        }
        let Some(sample) = sample else { return Ok(None) };
        let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let timestamp_ms = (sample.GetSampleTime().unwrap_or(0) / 10_000).max(0) as u64;
        let mut data = mf::sample_bytes(&sample)?;
        if keyframe && !has_sequence_header(codec, &data) {
            // Some encoders only put the parameter sets in the media type; a receiver
            // joining at this keyframe needs them in-band.
            if let Ok(t) = transform.GetOutputCurrentType(0)
                && let Ok(size) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)
            {
                let mut header = vec![0u8; size as usize];
                if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None).is_ok() {
                    header.extend_from_slice(&data);
                    data = header;
                }
            }
        }
        Ok(Some(Encoded { timestamp_ms, keyframe, data }))
    }
}

/// Whether a keyframe carries its own decoder configuration (H.264 SPS, HEVC VPS/SPS,
/// AV1 sequence header OBU).
pub(crate) fn has_sequence_header(codec: VideoCodec, data: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => nal_types(data).any(|b| b & 0x1f == 7),
        VideoCodec::Hevc => nal_types(data).any(|b| matches!((b >> 1) & 0x3f, 32 | 33)),
        VideoCodec::Av1 => {
            // Walk OBUs: header byte (type in bits 3-6, has_size in bit 1), optional
            // extension byte, LEB128 size.
            let mut i = 0;
            while i < data.len() {
                let header = data[i];
                let kind = (header >> 3) & 0xf;
                if kind == 1 {
                    return true;
                }
                if header & 0b10 == 0 {
                    return false; // no size field: last OBU
                }
                i += 1 + usize::from(header & 0b100 != 0);
                let mut size = 0usize;
                let mut shift = 0;
                while i < data.len() {
                    let b = data[i];
                    i += 1;
                    size |= usize::from(b & 0x7f) << shift;
                    shift += 7;
                    if b & 0x80 == 0 || shift > 56 {
                        break;
                    }
                }
                i += size;
            }
            false
        }
    }
}

/// The first header byte of every Annex B NAL unit in `data`.
fn nal_types(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    data.windows(4).filter(|w| w[0] == 0 && w[1] == 0 && w[2] == 1).map(|w| w[3])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vbv_scales_with_link_bitrate_in_bytes() {
        assert_eq!(vbv_buffer_bytes(300_000), MIN_VBV_BYTES);
        assert_eq!(vbv_buffer_bytes(800_000), 25_000);
        assert_eq!(vbv_buffer_bytes(1_500_000), 46_875);
        assert_eq!(vbv_buffer_bytes(8_000_000), 250_000);
    }

    #[test]
    fn bitrate_compensation_handles_240fps_to_relay_30fps_and_caps_safely() {
        // 240 fps nominal paced at 30 fps on a 1500 kbps relay needs 8× nominal CBR (12 Mbps).
        assert_eq!(scaled_mean_bitrate_bps(1_500, 240, 30), 12_000_000);
        // 240 fps → 10 fps at 350 kbps = 24× → 8.4 Mbps.
        assert_eq!(scaled_mean_bitrate_bps(350, 240, 10), 8_400_000);
        // 60 fps → 30 fps at 1200 kbps = 2× → 2.4 Mbps.
        assert_eq!(scaled_mean_bitrate_bps(1_200, 60, 30), 2_400_000);
        // Extreme input saturates cleanly at MAX_ENCODER_BITRATE_BPS without overflow.
        assert_eq!(scaled_mean_bitrate_bps(50_000, 240, 1), MAX_ENCODER_BITRATE_BPS);
    }

    #[test]
    fn sequence_headers() {
        assert!(has_sequence_header(VideoCodec::H264, &[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65]));
        assert!(!has_sequence_header(VideoCodec::H264, &[0, 0, 0, 1, 0x65, 1, 2]));
        assert!(has_sequence_header(VideoCodec::Hevc, &[0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x26, 1]));
        assert!(!has_sequence_header(VideoCodec::Hevc, &[0, 0, 0, 1, 0x26, 1]));
        // Temporal delimiter (type 2, size 0), then sequence header (type 1).
        assert!(has_sequence_header(VideoCodec::Av1, &[0x12, 0x00, 0x0a, 0x01, 0xaa]));
        // Temporal delimiter, then a frame OBU (type 6).
        assert!(!has_sequence_header(VideoCodec::Av1, &[0x12, 0x00, 0x32, 0x01, 0xaa]));
    }
}
