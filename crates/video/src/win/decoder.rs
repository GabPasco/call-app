//! Video decoding through Media Foundation decoder transforms (the Microsoft H.264
//! decoder, the HEVC/AV1 Video Extensions, vendor decoders), on the GPU via DXVA
//! when the transform supports a D3D11 device. Output: tightly packed NV12.

use anyhow::{Context as _, Result, bail};
use call_proto::VideoCodec;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer2, MF2DBuffer_LockFlags_Read, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType,
    IMFSample, IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MFCreateDXGIDeviceManager,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE, MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFVideoArea, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use std::time::{Duration, Instant};

use super::d3d::Device;
use super::mf;
use crate::DecodedFrame;
use crate::watchdog::{Step, StepCell};

/// Whether a Media Foundation decoder for `codec` is installed.
pub(crate) fn available(codec: VideoCodec) -> bool {
    mf::startup().is_ok() && decoders(codec).is_ok_and(|d| !d.is_empty())
}

fn decoders(codec: VideoCodec) -> Result<Vec<windows::Win32::Media::MediaFoundation::IMFActivate>> {
    mf::enumerate(
        MFT_CATEGORY_VIDEO_DECODER,
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        Some(mf::subtype(codec)),
        None,
        None,
    )
}

pub(crate) struct MfDecoder {
    transform: IMFTransform,
    /// Set when decoding with DXVA: output pictures are GPU textures.
    gpu: Option<Gpu>,
    provides_samples: bool,
    out_size_hint: u32,
    layout: Layout,
    pub(crate) name: String,
    sample_time: i64,
    /// Consecutive inputs for which polling for the output found nothing.
    poll_misses: u32,
    /// Where a call is up to, for the watchdog's report if it never returns.
    pub(crate) step: StepCell,
}

/// How long [`MfDecoder::decode`] waits for a picture that is still being decoded.
const POLL_FOR: Duration = Duration::from_millis(2);
/// After this many fruitless waits in a row, stop waiting (the decoder buffers).
const MAX_POLL_MISSES: u32 = 3;
/// Cap on consecutive stream-change / empty-incomplete `ProcessOutput` calls in one
/// [`MfDecoder::drain`] so a wedged MFT cannot spin the decode thread forever.
const MAX_DRAIN_CHANGES: u32 = 4;
/// Safety cap on output pictures returned by a single [`MfDecoder::drain`].
const MAX_DRAIN_FRAMES: u32 = 64;

impl MfDecoder {
    pub(crate) fn new(codec: VideoCodec) -> Result<Self> {
        Self::new_with_dxva(codec, true)
    }

    pub(crate) fn new_cpu(codec: VideoCodec) -> Result<Self> {
        Self::new_with_dxva(codec, false)
    }

    pub(crate) fn is_hardware(&self) -> bool {
        self.gpu.is_some()
    }

    fn new_with_dxva(codec: VideoCodec, use_dxva: bool) -> Result<Self> {
        mf::startup()?;
        let candidates = decoders(codec)?;
        if candidates.is_empty() {
            bail!("no Media Foundation {} decoder installed", codec.name());
        }
        let mut last_err = None;
        for activate in candidates {
            let name = mf::friendly_name(&activate);
            match Self::open(&activate, codec, name.clone(), use_dxva) {
                Ok(d) => return Ok(d),
                Err(e) => {
                    tracing::debug!(decoder = %name, "decoder failed to open: {e:#}");
                    // SAFETY: releases the object created by ActivateObject, if any.
                    let _ = unsafe { activate.ShutdownObject() };
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap())
    }

    fn open(
        activate: &windows::Win32::Media::MediaFoundation::IMFActivate,
        codec: VideoCodec,
        name: String,
        use_dxva: bool,
    ) -> Result<Self> {
        // SAFETY: COM calls on objects we own, with valid arguments.
        unsafe {
            let transform: IMFTransform = activate.ActivateObject().context("activate decoder")?;
            let attrs = transform.GetAttributes().ok();
            if let Some(a) = &attrs {
                // Output every frame as soon as it is decoded (no reorder buffering).
                let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(api) = transform.cast::<ICodecAPI>() {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            }
            let d3d_aware = use_dxva && attrs.as_ref().is_some_and(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0);
            let manager = if d3d_aware {
                match attach_device(&transform) {
                    Ok(m) => Some(m),
                    Err(e) => {
                        tracing::debug!(decoder = %name, "no DXVA, decoding on the CPU: {e:#}");
                        None
                    }
                }
            } else {
                None
            };

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &mf::subtype(codec))?;
            // The HEVC/AV1 decoders derive their output types from the input's frame
            // size and refuse to work without one. Any size will do: the real one is
            // parsed from the stream and announced with a format change.
            mf::set_size(&input, &MF_MT_FRAME_SIZE, 1280, 720)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &input, 0).context("set decoder input type")?;
            let name = match &manager {
                Some(gpu) => format!("{name} (DXVA, {})", gpu.device.adapter_name),
                None => name,
            };
            let mut d = Self {
                transform,
                gpu: manager,
                provides_samples: false,
                out_size_hint: 0,
                layout: Layout::default(),
                name,
                sample_time: 0,
                poll_misses: 0,
                step: StepCell::default(),
            };
            d.select_output()?;
            d.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            d.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(d)
        }
    }

    /// Pick NV12 output and read the frame geometry from it.
    fn select_output(&mut self) -> Result<()> {
        // SAFETY: COM calls with valid arguments.
        unsafe {
            let mut i = 0;
            let t = loop {
                let t = self.transform.GetOutputAvailableType(0, i).context("decoder has no NV12 output")?;
                if t.GetGUID(&MF_MT_SUBTYPE).is_ok_and(|s| s == MFVideoFormat_NV12) {
                    break t;
                }
                i += 1;
            };
            self.transform.SetOutputType(0, &t, 0).context("set decoder output type")?;
            let current = self.transform.GetOutputCurrentType(0).unwrap_or(t);
            self.layout = Layout::of(&current);
            let info = self.transform.GetOutputStreamInfo(0)?;
            self.provides_samples = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32
                != 0;
            self.out_size_hint = info.cbSize;
        }
        Ok(())
    }

    /// Forget all reference frames (the next input is a keyframe).
    pub(crate) fn flush(&mut self) -> Result<()> {
        self.poll_misses = 0;
        // SAFETY: plain COM calls on a valid MFT. Sending START_OF_STREAM after
        // COMMAND_FLUSH informs MFTs (notably HEVC/AV1 DXVA decoders) that a new
        // stream segment follows.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                .context("flush decoder")?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("restart decoder stream after flush")
        }
    }

    /// Decode one access unit. Returns the newest picture it produced, if any.
    pub(crate) fn decode(&mut self, data: &[u8]) -> Result<Option<DecodedFrame>> {
        anyhow::ensure!(!data.is_empty(), "empty video frame");
        let len = u32::try_from(data.len()).context("video frame too large")?;
        // SAFETY: COM calls with valid arguments; the buffer is locked only while copying.
        let sample = unsafe {
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.sample_time)?;
            sample.SetSampleDuration(166_667)?;
            self.sample_time += 166_667;
            sample
        };
        let mut newest = None;
        self.step.set(Step::Input);
        // SAFETY: plain COM call.
        match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                // Output is pending: collect it, then the input is accepted.
                newest = self.drain()?.or(newest);
                self.step.set(Step::Input);
                // SAFETY: plain COM call.
                unsafe { self.transform.ProcessInput(0, &sample, 0) }.context("decoder input")?;
            }
            Err(e) => return Err(e).context("decoder input"),
        }
        let mut out = self.drain()?.or(newest);
        if out.is_some() {
            self.poll_misses = 0;
        } else if self.poll_misses < MAX_POLL_MISSES {
            // GPU decoders finish asynchronously: under load the picture can lag the
            // input by a fraction of a millisecond. Wait for it briefly, or it would
            // only come out with the next input, which on a static screen is up to a
            // second later. Decoders that really hold frames back stop being polled.
            let end = Instant::now() + POLL_FOR;
            while out.is_none() && Instant::now() < end {
                std::thread::sleep(Duration::from_micros(250));
                out = self.drain()?;
            }
            self.poll_misses = if out.is_some() { 0 } else { self.poll_misses + 1 };
        }
        Ok(out)
    }

    /// Pull every available output picture; return the last one.
    fn drain(&mut self) -> Result<Option<DecodedFrame>> {
        let mut newest = None;
        let mut changes = 0u32;
        let mut frames = 0u32;
        loop {
            match self.output()? {
                Output::Frame(f) => {
                    newest = Some(f);
                    changes = 0;
                    frames += 1;
                    if frames >= MAX_DRAIN_FRAMES {
                        bail!("decoder drain exceeded {MAX_DRAIN_FRAMES} frames without requesting input");
                    }
                }
                Output::Changed => {
                    changes += 1;
                    if changes >= MAX_DRAIN_CHANGES {
                        bail!("decoder stuck in stream change / empty output loop ({changes} iterations)");
                    }
                }
                Output::NeedInput => return Ok(newest),
            }
        }
    }

    fn output(&mut self) -> Result<Output> {
        self.step.set(Step::Output);
        // SAFETY: COM calls with valid arguments; the output buffer's owned fields are
        // taken back out of their ManuallyDrop wrappers after the call.
        unsafe {
            let our_sample = if self.provides_samples {
                None
            } else {
                let stride = self.layout.stride.unsigned_abs().max(self.layout.frame.0);
                let rows = self.layout.frame.1.saturating_add(self.layout.frame.1.div_ceil(2));
                let size = self.out_size_hint.max(stride.saturating_mul(rows)).max(1);
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
                Some(s)
            };
            let mut buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(our_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status = 0;
            let result = self.transform.ProcessOutput(0, std::slice::from_mut(&mut buf), &mut status);
            let sample = std::mem::ManuallyDrop::take(&mut buf.pSample);
            drop(std::mem::ManuallyDrop::take(&mut buf.pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(Output::NeedInput),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.select_output()?;
                    return Ok(Output::Changed);
                }
                Err(e) => return Err(e).context("decoder output"),
            }
            let flags = buf.dwStatus;
            let no_sample = flags & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32 != 0;
            if flags & MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE.0 as u32 != 0 {
                self.select_output()?;
                return match sample {
                    Some(s) if !no_sample => Ok(Output::Frame(self.read_frame(&s)?)),
                    _ => Ok(Output::Changed),
                };
            }
            if no_sample {
                // No picture ready right now (even if INCOMPLETE is set while the GPU
                // finishes async work); let `decode()`'s `POLL_FOR` loop wait briefly
                // instead of spinning or failing inside `drain()`.
                return Ok(Output::NeedInput);
            }
            match sample {
                Some(s) => Ok(Output::Frame(self.read_frame(&s)?)),
                None => Ok(Output::NeedInput),
            }
        }
    }

    fn read_frame(&mut self, sample: &IMFSample) -> Result<DecodedFrame> {
        self.step.set(Step::ReadBack);
        read_sample(sample, self.gpu.as_mut(), &self.layout)
    }
}

/// How an NV12 picture lies in its buffer, read from its media type.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Layout {
    /// Coded frame size (e.g. 1920×1088) and the visible area inside it.
    pub(super) frame: (u32, u32),
    pub(super) visible: (u32, u32, u32, u32),
    /// Row pitch in bytes for linear system-memory NV12 buffers (`MF_MT_DEFAULT_STRIDE`,
    /// or the coded width when unset). Negative means bottom-up.
    pub(super) stride: i32,
}

impl Layout {
    pub(super) fn of(t: &IMFMediaType) -> Self {
        let (w, h) = mf::frame_size(t).unwrap_or((0, 0));
        let mut visible = (0, 0, w, h);
        // SAFETY: plain attribute getter; MF_MT_DEFAULT_STRIDE stores a signed i32 as UINT32.
        let stride = unsafe { t.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .ok()
            .map(|v| v as i32)
            .filter(|&s| s != 0)
            .unwrap_or(w as i32);
        let mut area = MFVideoArea::default();
        // SAFETY: MFVideoArea is plain data of exactly the blob's size.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut((&raw mut area).cast::<u8>(), size_of::<MFVideoArea>())
        };
        // SAFETY: plain attribute getter into a correctly sized buffer.
        if unsafe { t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) }.is_ok()
            && area.Area.cx > 0
            && area.Area.cy > 0
        {
            let x = area.OffsetX.value.max(0) as u32;
            let y = area.OffsetY.value.max(0) as u32;
            visible = (x, y, (area.Area.cx as u32).min(w - x.min(w)), (area.Area.cy as u32).min(h - y.min(h)));
        }
        Self { frame: (w, h), visible, stride }
    }

    /// Copy an NV12 frame out of a locked linear `IMFMediaBuffer`.
    ///
    /// # Safety
    /// `ptr` must point to `len` readable bytes.
    unsafe fn read_linear_nv12(&self, ptr: *const u8, len: usize) -> Result<DecodedFrame> {
        anyhow::ensure!(self.stride > 0, "bottom-up NV12 is not supported");
        let pitch = self.stride as usize;
        let plane_rows = self.frame.1 as usize;
        let needed = pitch
            .checked_mul(plane_rows.saturating_add(plane_rows.div_ceil(2)))
            .context("decoded frame size overflow")?;
        anyhow::ensure!(len >= needed, "decoded buffer too small ({len} < {needed})");
        // SAFETY: `ptr` has `len` readable bytes (our caller's promise).
        unsafe { copy_planes(ptr, len, pitch, plane_rows, self.visible) }
    }
}

/// Copy a decoded NV12 picture into system memory, from the GPU when it is there.
pub(super) fn read_sample(sample: &IMFSample, gpu: Option<&mut Gpu>, layout: &Layout) -> Result<DecodedFrame> {
    let visible = layout.visible;
    anyhow::ensure!(visible.2 > 0 && visible.3 > 0, "decoder output has no size");
    // SAFETY: COM calls on the decoder's output sample.
    let buffer = unsafe { sample.GetBufferByIndex(0)? };
    if let Some(gpu) = gpu
        && let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>()
    {
        return gpu.read_back(&dxgi, visible);
    }
    if let Ok(b2) = buffer.cast::<IMF2DBuffer2>() {
        // SAFETY: the 2D buffer is locked only while copying out of it. `scan0` lies in the
        // `len` bytes from `start`, so what follows it there is readable.
        unsafe {
            let (mut scan0, mut start) = (std::ptr::null_mut(), std::ptr::null_mut());
            let (mut pitch, mut len) = (0i32, 0u32);
            b2.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut scan0, &mut pitch, &mut start, &mut len)
                .context("lock decoded frame")?;
            let before = (scan0 as usize).checked_sub(start as usize);
            let result = match before.and_then(|b| (len as usize).checked_sub(b)) {
                _ if pitch <= 0 => Err(anyhow::anyhow!("bottom-up NV12 is not supported")),
                // System memory NV12: the chroma plane follows the coded height of luma.
                Some(len) => copy_planes(scan0, len, pitch as usize, layout.frame.1 as usize, visible),
                None => Err(anyhow::anyhow!("decoded picture outside its buffer")),
            };
            let _ = b2.Unlock2D();
            return result;
        }
    }
    // Plain linear memory buffer (e.g. our `MFCreateMemoryBuffer` output when
    // decoding without DXVA, or a software MFT that does not expose `IMF2DBuffer2`).
    // SAFETY: the buffer is locked only while copying out of it, and we check that
    // its valid length covers both NV12 planes before reading.
    unsafe {
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buffer.Lock(&mut ptr, None, Some(&mut len)).context("lock decoded frame")?;
        let result = layout.read_linear_nv12(ptr, len as usize);
        let _ = buffer.Unlock();
        result
    }
}

/// The decoder's D3D11 device, and a staging texture for reading pictures back.
pub(super) struct Gpu {
    pub(super) manager: IMFDXGIDeviceManager,
    pub(super) device: Device,
    staging: Option<(D3D11_TEXTURE2D_DESC, ID3D11Texture2D)>,
}

impl Gpu {
    pub(super) fn new() -> Result<Self> {
        let device = Device::new()?;
        // SAFETY: COM calls with valid arguments.
        unsafe {
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("MFCreateDXGIDeviceManager")?;
            manager.ResetDevice(&device.device, token)?;
            Ok(Self { manager, device, staging: None })
        }
    }

    /// Copy a decoded GPU picture into system memory. Done by hand rather than with
    /// `IMF2DBuffer::Lock2D`: Media Foundation's readback of DXVA surfaces stalls
    /// for ~60 ms per frame while the GPU is also encoding and compositing.
    fn read_back(&mut self, buffer: &IMFDXGIBuffer, visible: (u32, u32, u32, u32)) -> Result<DecodedFrame> {
        let (tex, index) = texture_of(buffer)?;
        self.read_texture(&tex, index, visible)
    }

    /// Copy the `visible` part of an NV12 texture into system memory.
    pub(super) fn read_texture(
        &mut self,
        tex: &ID3D11Texture2D,
        index: u32,
        visible: (u32, u32, u32, u32),
    ) -> Result<DecodedFrame> {
        // SAFETY: COM calls with valid arguments. The device is multithread-protected
        // (shared with the decoder); the mapped staging texture is read only within
        // its row pitch and height, checked in `copy_planes`.
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            let matches = self.staging.as_ref().is_some_and(|(d, _)| {
                (d.Width, d.Height, d.Format) == (desc.Width, desc.Height, desc.Format)
            });
            if !matches {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    MipLevels: 1,
                    ArraySize: 1,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    ..desc
                };
                let mut staging = None;
                self.device.device.CreateTexture2D(&staging_desc, None, Some(&mut staging)).context("create staging texture")?;
                self.staging = Some((staging_desc, staging.context("create staging texture")?));
            }
            let (staging_desc, staging) = self.staging.as_ref().unwrap();
            let ctx = &self.device.context;
            ctx.CopySubresourceRegion(staging, 0, 0, 0, 0, tex, index, None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).context("map decoded frame")?;
            let result = if mapped.pData.is_null() {
                Err(anyhow::anyhow!("mapped staging texture returned null pointer"))
            } else {
                // Mapped NV12: the chroma plane follows `Height` rows of luma.
                let (pitch, rows) = (mapped.RowPitch as usize, staging_desc.Height as usize);
                copy_planes(mapped.pData.cast(), pitch * (rows + rows / 2), pitch, rows, visible)
            };
            ctx.Unmap(staging, 0);
            result
        }
    }
}

/// The GPU texture behind a decoder's buffer, and the picture's index in it.
pub(super) fn texture_of(buffer: &IMFDXGIBuffer) -> Result<(ID3D11Texture2D, u32)> {
    // SAFETY: COM calls with a valid out-parameter of the type asked for.
    unsafe {
        let mut tex: Option<ID3D11Texture2D> = None;
        buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut tex).cast()).context("decoded texture")?;
        Ok((tex.context("decoded texture")?, buffer.GetSubresourceIndex()?))
    }
}

/// Copy the `visible` area out of an NV12 picture at `scan0` (`plane_rows` luma rows
/// of `pitch` bytes, then the interleaved chroma plane) into a tight [`DecodedFrame`].
///
/// # Safety
/// `scan0` must point to `len` readable bytes. Everything else is checked.
unsafe fn copy_planes(
    scan0: *const u8,
    len: usize,
    pitch: usize,
    plane_rows: usize,
    visible: (u32, u32, u32, u32),
) -> Result<DecodedFrame> {
    let (x0, y0, w, h) = visible;
    let (x0, y0, w, h) = (x0 as usize & !1, y0 as usize & !1, w as usize, h as usize);
    anyhow::ensure!(w > 0 && h > 0, "decoded picture has no size");
    anyhow::ensure!(y0 + h <= plane_rows && x0 + w <= pitch, "visible area outside the frame");
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    anyhow::ensure!(x0 + cw * 2 <= pitch, "visible chroma outside the frame");
    // The last byte read is at the end of the last chroma row.
    let needed = plane_rows.checked_add(y0 / 2 + ch).and_then(|rows| rows.checked_mul(pitch)).map(|end| end - pitch + x0 + cw * 2);
    anyhow::ensure!(needed.is_some_and(|n| n <= len), "decoded buffer too small ({len} bytes)");
    let mut y = Vec::with_capacity(w * h);
    let mut uv = Vec::with_capacity(cw * 2 * ch);
    // SAFETY: every row read lies inside the planes, as checked above.
    unsafe {
        for row in 0..h {
            y.extend_from_slice(std::slice::from_raw_parts(scan0.add((y0 + row) * pitch + x0), w));
        }
        let uv_plane = scan0.add(plane_rows * pitch);
        for row in 0..ch {
            uv.extend_from_slice(std::slice::from_raw_parts(uv_plane.add((y0 / 2 + row) * pitch + x0), cw * 2));
        }
    }
    Ok(DecodedFrame { width: w as u32, height: h as u32, y, uv })
}

enum Output {
    Frame(DecodedFrame),
    Changed,
    NeedInput,
}

/// Give a D3D11-aware decoder its own device so it decodes with DXVA.
fn attach_device(transform: &IMFTransform) -> Result<Gpu> {
    let gpu = Gpu::new()?;
    // SAFETY: plain COM call; the manager outlives its use by the transform (see `Drop`).
    unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)? };
    Ok(gpu)
}

impl Drop for MfDecoder {
    fn drop(&mut self) {
        // SAFETY: plain COM call; detaches the device before the manager is released.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_are_never_read_past_their_buffer() {
        // 4×4 visible at (2, 2) in a 8×8 picture with a pitch of 10: 80 bytes of luma, then
        // chroma up to the sixth byte of its third row.
        let buf: Vec<u8> = (0..120).collect();
        let needed = 80 + 2 * 10 + 6;
        let copy = |len: usize, rows, visible| {
            assert!(len <= buf.len());
            // SAFETY: `len` bytes of `buf` are readable.
            unsafe { copy_planes(buf.as_ptr(), len, 10, rows, visible) }
        };
        let f = copy(needed, 8, (2, 2, 4, 4)).unwrap();
        assert_eq!((f.y[0], f.y[15], f.uv[0], f.uv[7]), (22, 55, 92, 105));
        assert!(copy(needed - 1, 8, (2, 2, 4, 4)).is_err());
        // A media type that claims more than there is.
        for (rows, visible) in [(1088, (2, 2, 4, 4)), (usize::MAX, (0, 0, 2, 2)), (8, (0, 0, 4, 10)), (8, (8, 0, 4, 4))] {
            assert!(copy(120, rows, visible).is_err(), "{rows} rows, {visible:?}");
        }
        assert!(copy(120, 8, (0, 0, 0, 0)).is_err());
    }
}
