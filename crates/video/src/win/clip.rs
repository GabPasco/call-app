//! Video file decoding with the Media Foundation Source Reader, which parses the file and
//! decodes it (with DXVA when it can). Decoded pictures are scaled on the GPU's video
//! engine, so only small ones are read back, or on the CPU when that's where they are.
//!
//! The reader could scale and convert too, but its video processor repeats or drops
//! pictures to reach a fixed frame rate and picks color conversions that differ between
//! GPUs, so it is only used for the rare formats (RGB, Motion JPEG…) that need it.

use std::os::windows::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, Interface, PCWSTR};

use super::decoder::{Gpu, Layout, read_sample, texture_of};
use super::mf;
use super::vp::Converter;
use crate::DecodedFrame;
use crate::clip::{ClipInfo, ClipRead, ClipSample, Container, MAX_VIDEO_SIDE};
use crate::convert::{YuvColor, bgra_to_i420, recolor, scale_nv12};
use crate::geometry::fit_size;

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const ALL: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;

/// Sound format handed out: 48 kHz stereo.
const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Track {
    Video,
    Audio,
}

/// A decoded picture still in the decoder's buffer (often a GPU texture).
struct Picture {
    at: Duration,
    sample: IMFSample,
    /// The next picture's may already be another.
    format: Format,
}

pub(crate) struct Reader {
    path: PathBuf,
    container: Container,
    max_side: u32,
    reader: IMFSourceReader,
    gpu: Option<Gpu>,
    /// Scales pictures on the GPU, for sources of the given range (full or limited).
    scaler: Option<(bool, Converter)>,
    info: ClipInfo,
    format: Format,
    /// Size of the pictures handed out, before rotation.
    out: (u32, u32),
    /// Clockwise degrees still to turn each picture by.
    rotation: u32,
    /// Where each track is up to, and whether it ended.
    video_at: Duration,
    audio_at: Duration,
    video_end: bool,
    audio_end: bool,
    /// After a seek: pictures up to here are decoded but not shown, except the last.
    video_from: Option<Duration>,
    audio_from: Option<Duration>,
    /// The newest picture at or before `video_from`.
    held: Option<Picture>,
    /// The first picture after `video_from`, to hand out once `held` was.
    after_held: Option<Picture>,
    any_picture: bool,
}

impl Reader {
    pub(crate) fn open(path: &Path, container: Container, max_side: u32, gpu: bool) -> Result<Self> {
        mf::startup()?;
        if gpu {
            match Gpu::new().and_then(|gpu| Self::open_on(path, container, max_side, Some(gpu))) {
                Ok(r) => return Ok(r),
                Err(e) => tracing::debug!("playing the video on the CPU: {e:#}"),
            }
        }
        Self::open_on(path, container, max_side, None)
    }

    fn open_on(path: &Path, container: Container, max_side: u32, gpu: Option<Gpu>) -> Result<Self> {
        let mut gpu = gpu;
        let mut reader = source_reader(path, container, gpu.as_ref(), false)?;
        // SAFETY: COM calls on the reader we own, with valid arguments.
        unsafe {
            reader.SetStreamSelection(ALL, false).context("This video file is damaged")?;
            let native = reader
                .GetNativeMediaType(VIDEO, 0)
                .ok()
                .context("This file has no video in it")?;
            let shape = Shape::of(&native)?;
            // What decoders put out: NV12, or P010 for 10-bit video.
            let direct = [MFVideoFormat_NV12, MFVideoFormat_P010].into_iter().any(|subtype| {
                video_type(&subtype).is_ok_and(|t| reader.SetCurrentMediaType(VIDEO, None, &t).is_ok())
            });
            if !direct {
                gpu = None;
                reader = source_reader(path, container, None, true)?;
                reader.SetStreamSelection(ALL, false)?;
                let rgb = video_type(&MFVideoFormat_RGB32)?;
                // Without these the processor changes the size and the frame rate.
                let (w, h) = mf::frame_size(&native)?;
                mf::set_size(&rgb, &MF_MT_FRAME_SIZE, w, h)?;
                if let Ok(rate) = native.GetUINT64(&MF_MT_FRAME_RATE) {
                    rgb.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
                }
                reader.SetCurrentMediaType(VIDEO, None, &rgb).map_err(|e| undecodable(&native, &e))?;
            }
            reader.SetStreamSelection(VIDEO, true)?;
            let format = Format::of(&reader.GetCurrentMediaType(VIDEO)?);

            let has_audio = reader.GetNativeMediaType(AUDIO, 0).is_ok()
                && match reader.SetCurrentMediaType(AUDIO, None, &audio_type()?) {
                    Ok(()) => reader.SetStreamSelection(AUDIO, true).is_ok(),
                    Err(e) => {
                        tracing::info!("playing a video without its sound, which Windows can't decode: {e}");
                        false
                    }
                };
            let duration = reader
                .GetPresentationAttribute(SOURCE, &MF_PD_DURATION)
                .ok()
                .and_then(|v| u64::try_from(&v).ok())
                .map_or(Duration::ZERO, from_mf);
            let (width, height) = turned(shape.width, shape.height, shape.rotation);
            Ok(Self {
                path: path.to_path_buf(),
                container,
                max_side,
                reader,
                gpu,
                scaler: None,
                info: ClipInfo { width, height, duration, has_audio },
                format,
                out: fit_size(shape.width, shape.height, max_side, max_side),
                rotation: shape.rotation,
                video_at: Duration::ZERO,
                audio_at: Duration::ZERO,
                video_end: false,
                audio_end: !has_audio,
                video_from: None,
                audio_from: None,
                held: None,
                after_held: None,
                any_picture: false,
            })
        }
    }

    pub(crate) fn info(&self) -> ClipInfo {
        self.info
    }

    /// Whether pictures are decoded and scaled on the GPU.
    #[cfg(test)]
    pub(crate) fn on_gpu(&self) -> bool {
        self.gpu.is_some()
    }

    /// The track to read next to keep the two together; `None` when both ended.
    pub(crate) fn behind(&self) -> Option<Track> {
        match (self.video_end, self.audio_end) {
            (true, true) => None,
            (true, false) => Some(Track::Audio),
            (false, true) => Some(Track::Video),
            (false, false) if self.video_at <= self.audio_at => Some(Track::Video),
            (false, false) => Some(Track::Audio),
        }
    }

    pub(crate) fn seek(&mut self, to: Duration) -> Result<()> {
        let to = if self.info.duration.is_zero() { to } else { to.min(self.info.duration) };
        self.held = None;
        self.after_held = None;
        // SAFETY: plain COM call with a VT_I8 position, as the null time format wants.
        let moved = unsafe { self.reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(to_mf(to))) };
        if let Err(e) = moved {
            // Recordings that browsers make, or that were cut short, have no index, and
            // Windows then refuses any position, even the start. Read up to it instead.
            tracing::debug!("no seeking in this video, reading it from the start: {e}");
            self.reopen().context("This video can't be skipped through")?;
        }
        self.video_from = Some(to);
        self.audio_from = Some(to);
        self.video_at = to;
        self.audio_at = to;
        self.video_end = false;
        self.audio_end = !self.info.has_audio;
        Ok(())
    }

    /// Back to the start with a new reader, on the same GPU.
    fn reopen(&mut self) -> Result<()> {
        let open = |gpu| Self::open_on(&self.path, self.container, self.max_side, gpu);
        let new = match self.gpu.take() {
            Some(gpu) => open(Some(gpu)).or_else(|_| open(None))?,
            None => open(None)?,
        };
        *self = new;
        Ok(())
    }

    pub(crate) fn read_video(&mut self) -> Result<ClipRead> {
        match self.read_video_once() {
            Err(e) if self.gpu.is_some() => {
                // A driver that can't do this file after all: start over on the CPU.
                tracing::warn!("decoding a video on the GPU failed, switching to the CPU: {e:#}");
                self.restart_on_cpu()?;
                Ok(ClipRead::Skipped)
            }
            r => r,
        }
    }

    fn restart_on_cpu(&mut self) -> Result<()> {
        let to = self.video_from.unwrap_or(self.video_at);
        // Only the pictures go back: sound up to `audio_at` was already handed out.
        let (audio_at, audio_end) = (self.audio_at, self.audio_end);
        *self = Self::open_on(&self.path, self.container, self.max_side, None)?;
        if !to.is_zero() || !audio_at.is_zero() {
            self.seek(to)?;
            self.audio_from = Some(audio_at);
            self.audio_at = audio_at;
            self.audio_end = audio_end;
        }
        Ok(())
    }

    fn read_video_once(&mut self) -> Result<ClipRead> {
        if let Some(p) = self.after_held.take() {
            return self.show(p);
        }
        if self.video_end {
            return Ok(ClipRead::End);
        }
        let read = self.read(VIDEO)?;
        if read.retyped {
            // SAFETY: plain COM call.
            self.format = Format::of(&unsafe { self.reader.GetCurrentMediaType(VIDEO) }?);
        }
        if let Some(sample) = read.sample {
            self.any_picture = true;
            self.video_at = read.at;
            let picture = Picture { at: read.at, sample, format: self.format };
            let Some(from) = self.video_from else { return self.show(picture) };
            if picture.at <= from {
                // Maybe the one on screen at `from`; the next one tells.
                self.held = Some(picture);
                return Ok(ClipRead::Skipped);
            }
            self.video_from = None;
            return match self.held.take() {
                Some(held) => {
                    self.after_held = Some(picture);
                    self.show(held)
                }
                None => self.show(picture),
            };
        }
        if read.end {
            self.video_end = true;
            self.video_from = None;
            if let Some(held) = self.held.take() {
                return self.show(held);
            }
            // Windows' decoders can also give up without saying so.
            ensure!(self.any_picture, "This video has no pictures Windows can decode");
            return Ok(ClipRead::End);
        }
        Ok(ClipRead::Skipped)
    }

    pub(crate) fn read_audio(&mut self) -> Result<ClipRead> {
        if self.audio_end {
            return Ok(ClipRead::End);
        }
        let read = match self.read(AUDIO) {
            Ok(r) => r,
            Err(e) => {
                // Damaged sound shouldn't stop the pictures.
                tracing::warn!("a video's sound ended early: {e:#}");
                self.audio_end = true;
                return Ok(ClipRead::End);
            }
        };
        if let Some(sample) = read.sample {
            let bytes = mf::sample_bytes(&sample)?;
            let mut pcm: Vec<f32> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .map(|s| if s.is_finite() { s } else { 0.0 })
                .collect();
            pcm.truncate(pcm.len() / 2 * 2);
            let mut at = read.at;
            if let Some(from) = self.audio_from {
                let early = (from.saturating_sub(at).as_secs_f64() * f64::from(RATE)).round() as usize;
                let skip = early.saturating_mul(2).min(pcm.len());
                pcm.drain(..skip);
                at += frames_to_duration(skip / 2);
                if pcm.is_empty() {
                    return Ok(ClipRead::Skipped);
                }
                self.audio_from = None;
            }
            self.audio_at = at + frames_to_duration(pcm.len() / 2);
            return Ok(ClipRead::Sample(ClipSample::Audio { at, pcm }));
        }
        if read.end {
            self.audio_end = true;
            return Ok(ClipRead::End);
        }
        Ok(ClipRead::Skipped)
    }

    fn show(&mut self, p: Picture) -> Result<ClipRead> {
        // SAFETY: plain COM call.
        let buffer = unsafe { p.sample.GetBufferByIndex(0) }?;
        let mut frame = match buffer.cast::<IMFDXGIBuffer>() {
            Ok(dxgi) => {
                let (texture, index) = texture_of(&dxgi)?;
                self.scale_on_gpu(&texture, index, &p.format)?
            }
            Err(_) => p.format.read(&p.sample)?,
        };
        if (frame.width, frame.height) != self.out {
            frame = scale_nv12(&frame, self.out.0, self.out.1)?;
        }
        recolor(&mut frame, p.format.color);
        Ok(ClipRead::Sample(ClipSample::Video { at: p.at, frame: rotate(frame, self.rotation) }))
    }

    /// Scale a decoded texture on the GPU and read the result back.
    fn scale_on_gpu(&mut self, texture: &ID3D11Texture2D, index: u32, format: &Format) -> Result<DecodedFrame> {
        let gpu = self.gpu.as_mut().context("a GPU picture from a CPU decoder")?;
        let (w, h) = self.out;
        let visible = format.layout.visible;
        ensure!(visible.2 > 0 && visible.3 > 0, "This video file is damaged");
        if format.kind == Kind::Nv12 && (visible.2, visible.3) == (w, h) {
            return gpu.read_texture(texture, index, visible);
        }
        let full_range = format.color.full_range;
        if self.scaler.as_ref().is_none_or(|(range, _)| *range != full_range) {
            self.scaler = Some((full_range, Converter::for_decoded(&gpu.device, w, h, full_range)?));
        }
        let (_, scaler) = self.scaler.as_mut().unwrap();
        scaler.scale(texture, index, visible)?;
        gpu.read_texture(scaler.output(), 0, (0, 0, w, h))
    }

    fn read(&self, stream: u32) -> Result<Read> {
        let (mut flags, mut at, mut sample) = (0u32, 0i64, None);
        // SAFETY: synchronous read with valid out-parameters.
        unsafe { self.reader.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut at), Some(&mut sample)) }
            .context("This video file is damaged")?;
        let has = |f: MF_SOURCE_READER_FLAG| flags & f.0 as u32 != 0;
        if has(MF_SOURCE_READERF_ERROR) {
            bail!("This video file is damaged");
        }
        Ok(Read {
            at: from_mf(at.max(0) as u64),
            sample,
            end: has(MF_SOURCE_READERF_ENDOFSTREAM),
            retyped: has(MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED),
        })
    }
}

struct Read {
    at: Duration,
    sample: Option<IMFSample>,
    end: bool,
    retyped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Nv12,
    P010,
    /// BGRX, already converted from whatever it was.
    Rgb32,
}

/// What the reader puts out, from its current media type.
#[derive(Debug, Clone, Copy)]
struct Format {
    kind: Kind,
    layout: Layout,
    color: YuvColor,
}

impl Format {
    fn of(t: &IMFMediaType) -> Self {
        // SAFETY: plain attribute getters.
        let (subtype, matrix, range) = unsafe {
            (
                t.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default(),
                t.GetUINT32(&MF_MT_YUV_MATRIX).unwrap_or(0) as i32,
                t.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap_or(0) as i32,
            )
        };
        let layout = Layout::of(t);
        let kind = if subtype == MFVideoFormat_RGB32 {
            Kind::Rgb32
        } else if subtype == MFVideoFormat_P010 {
            Kind::P010
        } else {
            Kind::Nv12
        };
        let is = |m: MFVideoTransferMatrix| matrix == m.0;
        // Files often don't say: players assume BT.709 for HD and BT.601 for the rest.
        let hd = layout.visible.3 > 576 || layout.visible.2 > 1024;
        let mut color = if kind == Kind::Rgb32 || is(MFVideoTransferMatrix_BT601) {
            YuvColor::BT601
        } else if is(MFVideoTransferMatrix_BT2020_10) || is(MFVideoTransferMatrix_BT2020_12) {
            YuvColor::BT2020
        } else if matrix != MFVideoTransferMatrix_Unknown.0 || hd {
            YuvColor::BT709
        } else {
            YuvColor::BT601
        };
        color.full_range = kind != Kind::Rgb32 && range == MFNominalRange_0_255.0;
        Self { kind, layout, color }
    }

    /// Copy a picture in system memory out of its buffer, as NV12 of the same size.
    fn read(&self, sample: &IMFSample) -> Result<DecodedFrame> {
        let l = &self.layout;
        let (x, y, w, h) = l.visible;
        match self.kind {
            Kind::Nv12 => read_sample(sample, None, l),
            Kind::P010 => {
                // NV12 with two bytes per value: read it as a picture twice as wide. The
                // high byte of each value is its 8-bit version.
                let wide = Layout {
                    frame: (l.frame.0 * 2, l.frame.1),
                    visible: ((x & !1) * 2, y, (w & !1) * 2, h),
                    stride: l.stride.max(l.frame.0 as i32 * 2),
                };
                let f = read_sample(sample, None, &wide)?;
                let high = |v: &[u8]| v.as_chunks::<2>().0.iter().map(|b| b[1]).collect();
                Ok(DecodedFrame { width: w & !1, height: h, y: high(&f.y), uv: high(&f.uv) })
            }
            Kind::Rgb32 => {
                let bgra = mf::sample_bytes(sample)?;
                let (w, h) = (w & !1, h & !1);
                let pitch = (l.stride.unsigned_abs() as usize).max(l.frame.0 as usize * 4);
                let rows = l.frame.1 as usize;
                ensure!(w > 0 && h > 0 && bgra.len() >= pitch * rows, "This video file is damaged");
                let mut tight = Vec::with_capacity((w * h * 4) as usize);
                for row in y as usize..(y + h) as usize {
                    let row = if l.stride < 0 { rows - 1 - row } else { row };
                    tight.extend_from_slice(&bgra[row * pitch + x as usize * 4..][..w as usize * 4]);
                }
                let mut yuv = openh264::formats::YUVBuffer::new(w as usize, h as usize);
                bgra_to_i420(&tight, w, h, &mut yuv);
                use openh264::formats::YUVSource as _;
                let uv = yuv.u().iter().zip(yuv.v()).flat_map(|(u, v)| [*u, *v]).collect();
                Ok(DecodedFrame { width: w, height: h, y: yuv.y().to_vec(), uv })
            }
        }
    }
}

/// Open `path`. With `processing` the reader converts what decoders put out to other
/// formats; see the module's comment.
fn source_reader(path: &Path, container: Container, gpu: Option<&Gpu>, processing: bool) -> Result<IMFSourceReader> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: COM calls with valid arguments; `wide` is NUL-terminated and outlives them.
    unsafe {
        let stream = MFCreateFile(
            MF_ACCESSMODE_READ,
            MF_OPENMODE_FAIL_IF_NOT_EXIST,
            MF_FILEFLAGS_NONE,
            PCWSTR(wide.as_ptr()),
        )
        .context("The video file can't be opened")?;
        // Say what it is: stored attachments may have any file name.
        let attrs: IMFAttributes = stream.cast()?;
        let (mime, name) = match container {
            Container::Mp4 => ("video/mp4", "clip.mp4"),
            Container::QuickTime => ("video/quicktime", "clip.mov"),
            Container::Matroska => ("video/x-matroska", "clip.mkv"),
            Container::WebM => ("video/webm", "clip.webm"),
            Container::Avi => ("video/avi", "clip.avi"),
            Container::Asf => ("video/x-ms-wmv", "clip.wmv"),
        };
        attrs.SetString(&MF_BYTESTREAM_CONTENT_TYPE, &windows::core::HSTRING::from(mime))?;
        attrs.SetString(&MF_BYTESTREAM_ORIGIN_NAME, &windows::core::HSTRING::from(name))?;

        let mut options = None;
        MFCreateAttributes(&mut options, 2)?;
        let options = options.context("MFCreateAttributes")?;
        options.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, u32::from(processing))?;
        if let Some(gpu) = gpu {
            // A clip can wait: voice, a share and the picture of a call go first.
            let _ = gpu.device.device.cast::<IDXGIDevice>()?.SetGPUThreadPriority(0);
            options.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &gpu.manager)?;
        }
        MFCreateSourceReaderFromByteStream(&stream, &options).context("Windows can't read this video file")
    }
}

fn video_type(subtype: &GUID) -> Result<IMFMediaType> {
    // SAFETY: plain COM setters on a type we own.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        Ok(t)
    }
}

fn audio_type() -> Result<IMFMediaType> {
    // SAFETY: plain COM setters on a type we own.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
        t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, CHANNELS * 4)?;
        t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, CHANNELS * 4 * RATE)?;
        Ok(t)
    }
}

/// What a file's own video type says about the picture's shape.
struct Shape {
    /// In square pixels, before rotation.
    width: u32,
    height: u32,
    /// Clockwise degrees to turn the picture for display: 0, 90, 180 or 270.
    rotation: u32,
}

impl Shape {
    fn of(t: &IMFMediaType) -> Result<Self> {
        let (w, h) = mf::frame_size(t).context("This video file is damaged")?;
        ensure!(w > 0 && h > 0, "This video file is damaged");
        ensure!(w <= MAX_VIDEO_SIDE && h <= MAX_VIDEO_SIDE, "This video is too large to play ({w}×{h})");
        // SAFETY: plain attribute getters.
        let (par, rotation) = unsafe {
            (t.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO).unwrap_or(0), t.GetUINT32(&MF_MT_VIDEO_ROTATION).unwrap_or(0))
        };
        let (px, py) = (par >> 32, par & 0xffff_ffff);
        // Anamorphic video: stretch to square pixels, ignoring absurd ratios.
        let width = match px * 1000 / py.max(1) {
            250..=4000 if px != py => (u64::from(w) * px / py).clamp(1, u64::from(MAX_VIDEO_SIDE)) as u32,
            _ => w,
        };
        let rotation = if matches!(rotation, 90 | 180 | 270) { rotation } else { 0 };
        Ok(Self { width, height: h, rotation })
    }
}

fn undecodable(native: &IMFMediaType, e: &windows::core::Error) -> anyhow::Error {
    // SAFETY: plain attribute getter.
    let subtype = unsafe { native.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
    let hint = |codec: &str| {
        anyhow!("This video uses {codec}, which Windows can't play here. Installing \"{codec} Video Extensions\" from the Microsoft Store may fix it")
    };
    let friendly = if subtype == MFVideoFormat_HEVC || subtype == MFVideoFormat_HEVC_ES {
        hint("HEVC")
    } else if subtype == MFVideoFormat_AV1 {
        hint("AV1")
    } else if subtype == MFVideoFormat_VP90 {
        hint("VP9")
    } else {
        // Most subtypes carry the codec's four letters.
        let tag: String =
            subtype.data1.to_le_bytes().iter().map(|&b| b as char).filter(char::is_ascii_alphanumeric).collect();
        if tag.len() == 4 {
            anyhow!("Windows can't play this video's format ({tag})")
        } else {
            anyhow!("Windows can't play this video's format")
        }
    };
    tracing::info!("no decoder for a video ({subtype:?}): {e}");
    friendly
}

fn turned(w: u32, h: u32, rotation: u32) -> (u32, u32) {
    if rotation % 180 == 90 { (h, w) } else { (w, h) }
}

/// Turn a picture clockwise by 90, 180 or 270 degrees.
fn rotate(f: DecodedFrame, degrees: u32) -> DecodedFrame {
    if degrees == 0 {
        return f;
    }
    fn plane<const N: usize>(src: &[u8], w: usize, h: usize, degrees: u32) -> Vec<u8> {
        let src = src.as_chunks::<N>().0;
        let mut out = Vec::with_capacity(w * h * N);
        match degrees {
            90 => (0..w).for_each(|x| (0..h).rev().for_each(|y| out.extend_from_slice(&src[y * w + x]))),
            180 => src[..w * h].iter().rev().for_each(|p| out.extend_from_slice(p)),
            _ => (0..w).rev().for_each(|x| (0..h).for_each(|y| out.extend_from_slice(&src[y * w + x]))),
        }
        out
    }
    let (width, height) = turned(f.width, f.height, degrees);
    let (cw, ch) = (f.chroma_width() as usize, f.chroma_height() as usize);
    DecodedFrame {
        width,
        height,
        y: plane::<1>(&f.y, f.width as usize, f.height as usize, degrees),
        uv: plane::<2>(&f.uv, cw, ch, degrees),
    }
}

/// Media Foundation time: 100 ns units.
fn from_mf(t: u64) -> Duration {
    Duration::from_micros(t / 10)
}

fn to_mf(t: Duration) -> i64 {
    i64::try_from(t.as_micros().saturating_mul(10)).unwrap_or(i64::MAX)
}

fn frames_to_duration(frames: usize) -> Duration {
    Duration::from_micros(frames as u64 * 1_000_000 / u64::from(RATE))
}

#[cfg(test)]
#[path = "clip_tests.rs"]
mod tests;
