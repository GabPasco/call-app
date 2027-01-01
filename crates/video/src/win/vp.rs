//! BGRA → NV12 with scaling and letterboxing, and scaling of decoded NV12/P010, on the
//! GPU's video engine (D3D11 video processor), so the 3D/compute queues the game uses
//! stay free.

use anyhow::{Context as _, Result};
use windows::Win32::Foundation::{RECT, TRUE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_YCbCrA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use super::d3d::Device;
use crate::geometry::letterbox_rect;

/// Creates an NV12 texture usable as video processor output and encoder input.
pub(crate) fn nv12_texture(dev: &Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: `desc` is a valid NV12 description and `tex` a valid out-parameter.
    unsafe { dev.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.context("create NV12 texture")?;
    tex.context("CreateTexture2D returned nothing")
}

/// Converts captured BGRA textures (or scales decoded ones) into one NV12 `output`
/// texture of fixed size.
pub(crate) struct Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    /// Rebuilt when the source size changes.
    processor: Option<(u32, u32, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)>,
    width: u32,
    height: u32,
    output: ID3D11Texture2D,
    output_view: Option<ID3D11VideoProcessorOutputView>,
    /// Color spaces of the input and the output.
    colors: (DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_TYPE),
    /// Input views of the capture (or decoder) pool's textures, keyed by texture pointer
    /// and array slice. The views keep their textures alive, so a key can't be reused
    /// while cached.
    input_views: Vec<((usize, u32), ID3D11VideoProcessorInputView)>,
    /// Most views kept; any beyond are stale.
    max_views: usize,
}

// SAFETY: the video device/context are interfaces of a multithread-protected D3D11
// device (see `Device`), and a `Converter` is only ever used by one thread at a time
// (`&mut self`).
unsafe impl Send for Converter {}

impl Converter {
    /// For captured BGRA. Full-range sRGB in, limited-range BT.601 out: what every decoder
    /// path on the receiving side (and openh264's converter) assumes.
    pub(crate) fn new(dev: &Device, width: u32, height: u32) -> Result<Self> {
        let colors = (DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601);
        // The capture pool only has a couple of textures, large ones.
        Self::with_colors(dev, width, height, colors, 8)
    }

    /// For decoded NV12 or P010, whose colors stay as they are: the same color space on
    /// both sides keeps drivers from converting anything.
    pub(crate) fn for_decoded(dev: &Device, width: u32, height: u32, full_range: bool) -> Result<Self> {
        let space = if full_range {
            DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601
        } else {
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601
        };
        // Decoders have a couple dozen slices, all of one texture.
        Self::with_colors(dev, width, height, (space, space), 32)
    }

    fn with_colors(
        dev: &Device,
        width: u32,
        height: u32,
        colors: (DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_TYPE),
        max_views: usize,
    ) -> Result<Self> {
        Ok(Self {
            video_device: dev.device.cast().context("device has no video support")?,
            video_context: dev.context.cast().context("context has no video support")?,
            processor: None,
            width,
            height,
            output: nv12_texture(dev, width, height)?,
            output_view: None,
            colors,
            input_views: Vec::new(),
            max_views,
        })
    }

    /// The NV12 picture written by the last [`convert`](Self::convert).
    pub(crate) fn output(&self) -> &ID3D11Texture2D {
        &self.output
    }

    /// Scale `content_w × content_h` pixels from the top-left of `input` (BGRA) into
    /// the output, letterboxed. Only queues GPU work.
    pub(crate) fn convert(&mut self, input: &ID3D11Texture2D, content_w: u32, content_h: u32) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: plain out-parameter call.
        unsafe { input.GetDesc(&mut desc) };
        let (src_w, src_h) = (content_w.min(desc.Width).max(1), content_h.min(desc.Height).max(1));
        let r = letterbox_rect(src_w, src_h, self.width, self.height);
        // NV12 chroma is subsampled 2×2: keep the picture on even pixels.
        let (x, y) = (r.x & !1, r.y & !1);
        let dest = RECT { left: x as i32, top: y as i32, right: (x + r.w) as i32, bottom: (y + r.h) as i32 };
        let source = RECT { left: 0, top: 0, right: src_w as i32, bottom: src_h as i32 };
        self.blit(input, 0, source, dest)
    }

    /// Scale the `visible` area (x, y, width, height) of a decoded picture to the whole
    /// output. Only queues GPU work.
    pub(crate) fn scale(&mut self, input: &ID3D11Texture2D, slice: u32, visible: (u32, u32, u32, u32)) -> Result<()> {
        let (x, y, w, h) = visible;
        let source = RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 };
        let dest = RECT { left: 0, top: 0, right: self.width as i32, bottom: self.height as i32 };
        self.blit(input, slice, source, dest)
    }

    fn blit(&mut self, input: &ID3D11Texture2D, slice: u32, source: RECT, dest: RECT) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: plain out-parameter call.
        unsafe { input.GetDesc(&mut desc) };
        if self.processor.as_ref().is_none_or(|p| (p.0, p.1) != (desc.Width, desc.Height)) {
            self.rebuild(desc.Width, desc.Height)?;
        }
        let Some((_, _, enumerator, processor)) = self.processor.clone() else { unreachable!() };
        let (enumerator, processor) = (&enumerator, &processor);
        let input_view = self.input_view(input, slice, enumerator)?;
        let vc = &self.video_context;
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            pInputSurface: std::mem::ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        };
        // SAFETY: all objects belong to the same device; the stream struct lives for
        // the duration of the call.
        let result = unsafe {
            vc.VideoProcessorSetStreamSourceRect(processor, 0, true, Some(&source));
            vc.VideoProcessorSetStreamDestRect(processor, 0, true, Some(&dest));
            vc.VideoProcessorBlt(processor, self.output_view.as_ref().unwrap(), 0, std::slice::from_ref(&stream))
        };
        drop(std::mem::ManuallyDrop::into_inner(stream.pInputSurface));
        result.context("VideoProcessorBlt")
    }

    fn rebuild(&mut self, in_w: u32, in_h: u32) -> Result<()> {
        self.processor = None;
        self.output_view = None;
        self.input_views.clear();
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: self.width,
            OutputHeight: self.height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let vd = &self.video_device;
        let vc = &self.video_context;
        // SAFETY: valid descriptors and out-parameters; objects from the same device.
        unsafe {
            let enumerator = vd.CreateVideoProcessorEnumerator(&content).context("create video processor enumerator")?;
            let processor = vd.CreateVideoProcessor(&enumerator, 0).context("create video processor")?;

            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut view = None;
            vd.CreateVideoProcessorOutputView(&self.output, &enumerator, &out_desc, Some(&mut view))
                .context("create video processor output view")?;
            self.output_view = view;

            if let Ok(vc1) = vc.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(&processor, 0, self.colors.0);
                vc1.VideoProcessorSetOutputColorSpace1(&processor, self.colors.1);
            } else {
                // Usage 0, RGB_Range 0 (full), YCbCr_Matrix 0 (BT.601), Nominal_Range 1 (16-235).
                vc.VideoProcessorSetStreamColorSpace(&processor, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
                vc.VideoProcessorSetOutputColorSpace(&processor, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 4 });
            }
            vc.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // No driver "enhancements" (denoise, edge enhancement…): they cost time and
            // change the picture.
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let full = RECT { left: 0, top: 0, right: self.width as i32, bottom: self.height as i32 };
            vc.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full));
            // Letterbox bars: limited-range black.
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    YCbCr: D3D11_VIDEO_COLOR_YCbCrA { Y: 16.0 / 255.0, Cb: 0.5, Cr: 0.5, A: 1.0 },
                },
            };
            vc.VideoProcessorSetOutputBackgroundColor(&processor, true, &black);
            self.processor = Some((in_w, in_h, enumerator, processor));
        }
        Ok(())
    }

    fn input_view(
        &mut self,
        input: &ID3D11Texture2D,
        slice: u32,
        enumerator: &ID3D11VideoProcessorEnumerator,
    ) -> Result<ID3D11VideoProcessorInputView> {
        let key = (input.as_raw() as usize, slice);
        if let Some((_, v)) = self.input_views.iter().find(|(k, _)| *k == key) {
            return Ok(v.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: slice },
            },
        };
        let mut view = None;
        // SAFETY: valid descriptor and out-parameter; same device.
        unsafe { self.video_device.CreateVideoProcessorInputView(input, enumerator, &desc, Some(&mut view)) }
            .context("create video processor input view")?;
        let view = view.context("no input view")?;
        if self.input_views.len() >= self.max_views {
            self.input_views.remove(0);
        }
        self.input_views.push((key, view.clone()));
        Ok(view)
    }
}
