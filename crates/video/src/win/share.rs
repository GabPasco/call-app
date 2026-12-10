//! The GPU screen share: WGC capture → video processor → hardware encoder, paced by
//! the shared [`Pipeline`] worker.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use call_proto::VideoCodec;
use windows::Graphics::Capture::GraphicsCaptureItem;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use super::Agile;
use super::d3d::Device;
use super::encoder::HwEncoder;
use super::vp::Converter;
use super::wgc::WgcCapture;
use crate::capture::TimerResolution;
use crate::sharer::{Backend, Captured, Pipeline, PipelineConfig, Shared};
use crate::{EncodedFrame, ShareSettings, ShareStats};

/// Highest rate the GPU path runs at (see [`crate::HARDWARE_MAX_FPS`]).
pub(crate) const GPU_MAX_FPS: u32 = crate::HARDWARE_MAX_FPS;

/// Hardware encoders that actually open on the GPU shares run on, best codec
/// first, with their names. Opening (not just enumerating) weeds out MFTs that are
/// registered but refuse the device, e.g. AV1 on GPUs without an AV1 engine.
pub(crate) fn probe_encoders() -> Vec<(VideoCodec, String)> {
    let device = match Device::new() {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("no D3D11 device for hardware encoding: {e:#}");
            return Vec::new();
        }
    };
    let mut found = Vec::new();
    for codec in VideoCodec::PREFERENCE {
        match HwEncoder::open(&device, codec, 1280, 720, 60, 8000) {
            Ok(e) if e.codec == codec => found.push((codec, e.name.clone())),
            Ok(_) => {}
            Err(e) => tracing::debug!("no hardware {} encoder: {e:#}", codec.name()),
        }
    }
    found
}

/// A converted picture is waiting in the converter's output texture.
pub(crate) struct GpuFrame {
    captured_at: Instant,
}

impl Captured for GpuFrame {
    fn captured_at(&self) -> Instant {
        self.captured_at
    }
}

struct GpuBackend {
    encoder: HwEncoder,
    /// The converter's output: the latest captured picture, NV12 at encoder size.
    latest: Agile<ID3D11Texture2D>,
}

impl Backend for GpuBackend {
    type Frame = GpuFrame;

    fn load(&mut self, _frame: GpuFrame, _shared: &Shared<GpuFrame>) -> bool {
        self.encoder.load(&self.latest.0);
        true
    }

    fn ready(&self) -> bool {
        self.encoder.ready()
    }

    fn failed(&self) -> bool {
        self.encoder.failed()
    }

    fn encode(&mut self, timestamp_ms: u64, keyframe: bool, bitrate_kbps: u32, fps: u32) {
        if !self.encoder.has_picture() {
            return;
        }
        if let Err(e) = self.encoder.encode(timestamp_ms, keyframe, bitrate_kbps, fps) {
            tracing::warn!(encoder = %self.encoder.name, "hardware encode failed: {e:#}");
        }
    }
}

/// Everything set up except the threads, so a failure can fall back to the CPU
/// path before `on_frame` is consumed.
pub(crate) struct PreparedGpuShare {
    device: Device,
    item: GraphicsCaptureItem,
    encoder: HwEncoder,
    converter: Converter,
    width: u32,
    height: u32,
    settings: ShareSettings,
}

impl PreparedGpuShare {
    /// Open the device and a hardware encoder for `settings.codec` (or H.264 if that
    /// one is unavailable) at `width × height`.
    pub(crate) fn new(item: GraphicsCaptureItem, width: u32, height: u32, settings: ShareSettings) -> Result<Self> {
        let device = Device::new()?;
        let fps = settings.fps.clamp(1, GPU_MAX_FPS);
        let mut codecs = vec![settings.codec];
        if settings.codec != VideoCodec::H264 {
            codecs.push(VideoCodec::H264);
        }
        let mut last_err = None;
        let mut encoder = None;
        for codec in codecs {
            match HwEncoder::open(&device, codec, width, height, fps, settings.bitrate_kbps) {
                Ok(e) => {
                    encoder = Some(e);
                    break;
                }
                Err(e) => {
                    tracing::info!("no hardware {} encoder: {e:#}", codec.name());
                    last_err = Some(e);
                }
            }
        }
        let encoder = encoder.ok_or_else(|| last_err.unwrap())?;
        let converter = Converter::new(&device, width, height)?;
        tracing::info!(
            encoder = %encoder.name,
            codec = encoder.codec.name(),
            gpu = %device.adapter_name,
            width,
            height,
            fps,
            "hardware screen share"
        );
        Ok(Self { device, item, encoder, converter, width, height, settings })
    }

    pub(crate) fn start(self, on_frame: Box<dyn FnMut(EncodedFrame) + Send>) -> Result<GpuShare> {
        let Self { device, item, mut encoder, mut converter, width, height, settings } = self;
        let codec = encoder.codec;
        let encoder_name = encoder.name.clone();
        let fps = settings.fps.clamp(1, GPU_MAX_FPS);
        let latest = Agile(converter.output().clone());
        let cfg = PipelineConfig { width, height, fps, max_fps: GPU_MAX_FPS, bitrate_kbps: settings.bitrate_kbps, codec };
        let pipeline = Pipeline::with_backend(cfg, on_frame, move |shared: &Arc<Shared<GpuFrame>>, mut delivery| {
            let out_shared = shared.clone();
            let wake_shared = shared.clone();
            encoder.start(
                Box::new(move |enc| {
                    if !out_shared.stopping() {
                        delivery.deliver(enc.timestamp_ms, enc.keyframe, enc.data);
                    }
                }),
                Box::new(move || wake_shared.notify()),
            )?;
            Ok(GpuBackend { encoder, latest })
        })?;

        let sink = pipeline.sink();
        let closed_sink = pipeline.sink();
        // Take every compositor frame up to twice the target rate: conversion is cheap
        // on the GPU, and the worker then always has a fresh frame at each pacing tick
        // (rather than one up to a whole capture interval old).
        let min_interval = (Duration::from_secs(1) / fps / 2).max(Duration::from_millis(1));
        let capture = WgcCapture::start(
            &device,
            item,
            min_interval,
            move |frame| {
                if sink.0.stopping() {
                    return;
                }
                match converter.convert(frame.texture, frame.width, frame.height) {
                    Ok(()) => {
                        sink.push(GpuFrame { captured_at: frame.captured_at });
                    }
                    Err(e) => tracing::warn!("converting captured frame failed: {e:#}"),
                }
            },
            move || {
                tracing::info!("capture source closed");
                closed_sink.capture_ended();
            },
        )
        .context("start GPU capture")?;
        Ok(GpuShare { pipeline, capture: Some(capture), codec, encoder_name, _timer: TimerResolution::raise() })
    }
}

pub(crate) struct GpuShare {
    pipeline: Pipeline<GpuFrame>,
    capture: Option<WgcCapture>,
    pub(crate) codec: VideoCodec,
    pub(crate) encoder_name: String,
    /// 1 ms timer resolution for the worker's pacing waits.
    _timer: Option<TimerResolution>,
}

impl GpuShare {
    pub(crate) fn resolution(&self) -> (u32, u32) {
        self.pipeline.resolution()
    }
    pub(crate) fn request_keyframe(&self) {
        self.pipeline.request_keyframe();
    }
    pub(crate) fn force_keyframe(&self) {
        self.pipeline.force_keyframe();
    }
    pub(crate) fn set_paused(&self, paused: bool) {
        self.pipeline.set_paused(paused);
    }
    pub(crate) fn set_bitrate_kbps(&self, kbps: u32) {
        self.pipeline.set_bitrate_kbps(kbps);
    }
    pub(crate) fn set_fps(&self, fps: u32) {
        self.pipeline.set_fps(fps);
    }
    pub(crate) fn stats(&self) -> ShareStats {
        self.pipeline.stats()
    }
    pub(crate) fn stop(&mut self) {
        self.pipeline.signal_stop();
        // Stop capture first so no new work is queued, then the encoder.
        self.capture = None;
        self.pipeline.stop();
    }
}
