//! Scaling (BGRA, letterboxed into a fixed output size) and color conversion.
//!
//! Color: BGRA→I420 and I420→RGBA both use openh264's BT.601 limited-range
//! converters (AVX2 when available), so the two sides agree.

use anyhow::{Context, Result, anyhow};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use openh264::formats::{BgraSliceU8, YUVBuffer};

use crate::DecodedFrame;
use crate::geometry::{Rect, letterbox_rect};

/// Scales arbitrary-size BGRA frames into a fixed `width × height` BGRA frame.
pub(crate) struct Scaler {
    width: u32,
    height: u32,
    resizer: Resizer,
    /// Output BGRA, `width * height * 4`.
    out: Vec<u8>,
    /// Scratch for the scaled picture when it is letterboxed.
    scratch: Vec<u8>,
    /// Letterbox rect of the previous frame, to know when bars must be repainted.
    last_rect: Option<Rect>,
}

impl Scaler {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            resizer: Resizer::new(),
            out: vec![0; (width * height * 4) as usize],
            scratch: Vec::new(),
            last_rect: None,
        }
    }

    /// Scale/letterbox a tightly packed BGRA `src` of `src_w × src_h` and return the
    /// output frame (BGRA, `width × height`).
    pub(crate) fn scale(&mut self, src: &[u8], src_w: u32, src_h: u32) -> Result<&[u8]> {
        anyhow::ensure!(src.len() >= (src_w * src_h * 4) as usize, "short BGRA buffer");
        let (w, h) = (self.width, self.height);
        let rect = letterbox_rect(src_w, src_h, w, h);
        if self.last_rect != Some(rect) {
            // Opaque black everywhere; the picture area is overwritten below.
            for px in self.out.as_chunks_mut::<4>().0 {
                px.copy_from_slice(&[0, 0, 0, 255]);
            }
            self.last_rect = Some(rect);
        }

        let full = rect == Rect { x: 0, y: 0, w, h };
        if full && (src_w, src_h) == (w, h) {
            let n = self.out.len();
            self.out.copy_from_slice(&src[..n]);
            return Ok(&self.out);
        }

        let src_img =
            ImageRef::new(src_w, src_h, &src[..(src_w * src_h * 4) as usize], PixelType::U8x4).context("source image")?;
        let opts = ResizeOptions::new()
            .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
            .use_alpha(false);

        if full {
            let mut dst = Image::from_slice_u8(w, h, &mut self.out, PixelType::U8x4).context("dest image")?;
            self.resizer.resize(&src_img, &mut dst, &opts).map_err(|e| anyhow!("resize: {e}"))?;
        } else {
            let n = (rect.w * rect.h * 4) as usize;
            self.scratch.resize(n, 0);
            if (src_w, src_h) == (rect.w, rect.h) {
                self.scratch.copy_from_slice(&src[..n]);
            } else {
                let mut dst =
                    Image::from_slice_u8(rect.w, rect.h, &mut self.scratch, PixelType::U8x4).context("dest image")?;
                self.resizer.resize(&src_img, &mut dst, &opts).map_err(|e| anyhow!("resize: {e}"))?;
            }
            let row = (rect.w * 4) as usize;
            for y in 0..rect.h as usize {
                let d = ((rect.y as usize + y) * w as usize + rect.x as usize) * 4;
                self.out[d..d + row].copy_from_slice(&self.scratch[y * row..(y + 1) * row]);
            }
        }
        Ok(&self.out)
    }
}

/// Scale an NV12 picture to even `width × height`, ignoring its aspect ratio.
pub(crate) fn scale_nv12(f: &DecodedFrame, width: u32, height: u32) -> Result<DecodedFrame> {
    let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
    let mut resizer = Resizer::new();
    let mut plane = |src: &[u8], sw: u32, sh: u32, w: u32, h: u32, ty: PixelType| -> Result<Vec<u8>> {
        let mut out = vec![0; w as usize * h as usize * ty.size()];
        let src = ImageRef::new(sw, sh, src, ty).context("source plane")?;
        let mut dst = Image::from_slice_u8(w, h, &mut out, ty).context("dest plane")?;
        resizer.resize(&src, &mut dst, &opts).map_err(|e| anyhow!("resize: {e}"))?;
        Ok(out)
    };
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    Ok(DecodedFrame {
        width,
        height,
        y: plane(&f.y, f.width, f.height, width, height, PixelType::U8)?,
        uv: plane(&f.uv, f.chroma_width(), f.chroma_height(), cw, ch, PixelType::U8x2)?,
    })
}

/// How a video file's YCbCr maps to RGB: the weights of red and blue in luma, and
/// whether values use the whole 0–255 range.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct YuvColor {
    pub kr: f32,
    pub kb: f32,
    pub full_range: bool,
}

impl YuvColor {
    /// What [`DecodedFrame`] holds.
    pub(crate) const BT601: Self = Self { kr: 0.299, kb: 0.114, full_range: false };
    pub(crate) const BT709: Self = Self { kr: 0.2126, kb: 0.0722, full_range: false };
    pub(crate) const BT2020: Self = Self { kr: 0.2627, kb: 0.0593, full_range: false };
}

/// Convert a picture in `from` colors to limited-range BT.601, in place.
pub(crate) fn recolor(f: &mut DecodedFrame, from: YuvColor) {
    if from == YuvColor::BT601 {
        return;
    }
    // Gray stays gray, so chroma only adds to luma and mixes with itself. Derived from
    // R = Y + 2(1-kr)Cr, B = Y + 2(1-kb)Cb, Y = kr R + (1-kr-kb) G + kb B on both sides.
    let (kr, kb, kg) = (from.kr, from.kb, 1.0 - from.kr - from.kb);
    let to = YuvColor::BT601;
    let to_kg = 1.0 - to.kr - to.kb;
    let (r_cr, b_cb) = (2.0 * (1.0 - kr), 2.0 * (1.0 - kb));
    let (g_cr, g_cb) = (-kr * r_cr / kg, -kb * b_cb / kg);
    let y_cb = to_kg * g_cb + to.kb * b_cb;
    let y_cr = to.kr * r_cr + to_kg * g_cr;
    let (cb_cb, cb_cr) = ((b_cb - y_cb) / (2.0 * (1.0 - to.kb)), -y_cr / (2.0 * (1.0 - to.kb)));
    let (cr_cb, cr_cr) = (-y_cb / (2.0 * (1.0 - to.kr)), (r_cr - y_cr) / (2.0 * (1.0 - to.kr)));
    // Fixed point, with the change of range folded in.
    const SHIFT: i32 = 14;
    let (ys, cs, y0) = if from.full_range { (219.0 / 255.0, 224.0 / 255.0, 0) } else { (1.0, 1.0, 16) };
    let fix = |v: f32| (v * (1 << SHIFT) as f32).round() as i32;
    // Chroma spans 224 steps where luma spans 219 (both 255 in full range).
    let (y_y, y_cb, y_cr) = (fix(ys), fix(y_cb * 219.0 / 224.0 * cs), fix(y_cr * 219.0 / 224.0 * cs));
    let (cb_cb, cb_cr, cr_cb, cr_cr) = (fix(cb_cb * cs), fix(cb_cr * cs), fix(cr_cb * cs), fix(cr_cr * cs));
    let half = 1 << (SHIFT - 1);

    let (w, cw) = (f.width as usize, f.chroma_width() as usize);
    // What chroma adds to the luma of each pixel in a row.
    let mut add = vec![0i32; cw * 2];
    for (uv, rows) in f.uv.chunks_exact_mut(cw * 2).zip(f.y.chunks_mut(w * 2)) {
        for (c, add) in uv.as_chunks_mut::<2>().0.iter_mut().zip(add.as_chunks_mut::<2>().0) {
            let (cb, cr) = (i32::from(c[0]) - 128, i32::from(c[1]) - 128);
            *add = [y_cb * cb + y_cr * cr; 2];
            c[0] = (((cb_cb * cb + cb_cr * cr + half) >> SHIFT) + 128).clamp(0, 255) as u8;
            c[1] = (((cr_cb * cb + cr_cr * cr + half) >> SHIFT) + 128).clamp(0, 255) as u8;
        }
        for row in rows.chunks_mut(w) {
            for (y, add) in row.iter_mut().zip(&add) {
                *y = ((((i32::from(*y) - y0) * y_y + add + half) >> SHIFT) + 16).clamp(0, 255) as u8;
            }
        }
    }
}

/// BGRA (`width * height * 4`, even dimensions) → I420.
pub(crate) fn bgra_to_i420(bgra: &[u8], width: u32, height: u32, yuv: &mut YUVBuffer) {
    yuv.read_bgra8(BgraSliceU8::new(bgra, (width as usize, height as usize)));
}

/// NV12 (limited-range BT.601, as every encoder here produces) → RGBA8. The same
/// coefficients as openh264's I420→RGB, in 16.16 fixed point.
pub(crate) fn nv12_to_rgba(f: &crate::DecodedFrame) -> Vec<u8> {
    const ONE: f64 = 65536.0;
    const Y_MUL: i32 = (255.0 / 219.0 * ONE) as i32;
    const RV: i32 = (255.0 / 224.0 * 1.402 * ONE) as i32;
    const GV: i32 = (-255.0 / 224.0 * 1.402 * 0.299 / 0.587 * ONE) as i32;
    const GU: i32 = (-255.0 / 224.0 * 1.772 * 0.114 / 0.587 * ONE) as i32;
    const BU: i32 = (255.0 / 224.0 * 1.772 * ONE) as i32;
    let (w, h) = (f.width as usize, f.height as usize);
    let cw = f.chroma_width() as usize;
    let mut out = vec![255u8; w * h * 4];
    if f.y.len() < w * h || f.uv.len() < cw * 2 * h.div_ceil(2) {
        return out;
    }
    let clamp = |v: i32| ((v + ONE as i32 / 2) >> 16).clamp(0, 255) as u8;
    for (row, out_row) in out.chunks_exact_mut(w * 4).enumerate() {
        let y_row = &f.y[row * w..][..w];
        let uv_row = &f.uv[(row / 2) * cw * 2..][..cw * 2];
        for (x, px) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let y = (i32::from(y_row[x]) - 16) * Y_MUL;
            let u = i32::from(uv_row[(x / 2) * 2]) - 128;
            let v = i32::from(uv_row[(x / 2) * 2 + 1]) - 128;
            px[0] = clamp(y + RV * v);
            px[1] = clamp(y + GV * v + GU * u);
            px[2] = clamp(y + BU * u);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_primaries() {
        // Limited-range BT.601 white, black and red.
        let f = crate::DecodedFrame { width: 2, height: 2, y: vec![235, 235, 235, 235], uv: vec![128, 128] };
        assert!(f.to_rgba().chunks(4).all(|p| p == [255, 255, 255, 255]));
        let f = crate::DecodedFrame { width: 2, height: 2, y: vec![16; 4], uv: vec![128, 128] };
        assert!(f.to_rgba().chunks(4).all(|p| p == [0, 0, 0, 255]));
        let f = crate::DecodedFrame { width: 1, height: 1, y: vec![81], uv: vec![90, 240] };
        let p = f.to_rgba();
        assert!(p[0] > 250 && p[1] < 5 && p[2] < 5, "{p:?}");
    }

    #[test]
    fn recolor_keeps_the_rgb_of_every_source() {
        for (kr, kb) in [(0.299, 0.114), (0.2126, 0.0722), (0.2627, 0.0593)] {
            for full_range in [false, true] {
                let from = YuvColor { kr, kb, full_range };
                for rgb in [[200, 30, 30], [30, 180, 30], [40, 40, 200], [235, 235, 235], [0, 0, 0], [90, 120, 60]] {
                    let [r, g, b] = rgb.map(|v: u8| f32::from(v));
                    let y = kr * r + (1.0 - kr - kb) * g + kb * b;
                    let (cb, cr) = ((b - y) / (2.0 * (1.0 - kb)), (r - y) / (2.0 * (1.0 - kr)));
                    let (ys, cs, y0) = if full_range { (1.0, 1.0, 0.0) } else { (219.0 / 255.0, 224.0 / 255.0, 16.0) };
                    // An odd size, so the last column and row have chroma of their own.
                    let mut f = DecodedFrame {
                        width: 3,
                        height: 3,
                        y: vec![(y * ys + y0).round() as u8; 9],
                        uv: [(cb * cs + 128.0).round() as u8, (cr * cs + 128.0).round() as u8].repeat(4),
                    };
                    recolor(&mut f, from);
                    for p in f.to_rgba().as_chunks::<4>().0 {
                        let off = p.iter().zip(rgb).map(|(a, b)| a.abs_diff(b)).max().unwrap();
                        assert!(off <= 4, "{p:?} instead of {rgb:?} from {from:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn nv12_scales_both_planes() {
        let f = DecodedFrame { width: 5, height: 3, y: vec![70; 15], uv: [90, 200].repeat(6) };
        let s = scale_nv12(&f, 4, 2).unwrap();
        assert_eq!((s.width, s.height, s.y, s.uv), (4, 2, vec![70; 8], [90, 200].repeat(2)));
    }

    fn solid(w: u32, h: u32, bgra: [u8; 4]) -> Vec<u8> {
        bgra.iter().copied().cycle().take((w * h * 4) as usize).collect()
    }

    fn px(buf: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        buf[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn same_size_is_a_copy() {
        let mut s = Scaler::new(64, 32);
        let src: Vec<u8> = (0..64 * 32 * 4).map(|i| i as u8).collect();
        assert_eq!(s.scale(&src, 64, 32).unwrap(), &src[..]);
    }

    #[test]
    fn downscale_fills_frame() {
        let mut s = Scaler::new(64, 36);
        let out = s.scale(&solid(128, 72, [10, 200, 30, 255]), 128, 72).unwrap();
        assert_eq!(out.len(), 64 * 36 * 4);
        for (x, y) in [(0, 0), (63, 35), (32, 18)] {
            let p = px(out, 64, x, y);
            assert!(p[0].abs_diff(10) <= 1 && p[1].abs_diff(200) <= 1 && p[2].abs_diff(30) <= 1, "{p:?}");
        }
    }

    #[test]
    fn letterbox_paints_black_bars() {
        let mut s = Scaler::new(64, 36);
        // Square white source into 16:9: pillarboxed, picture 36x36 at x=14.
        let out = s.scale(&solid(100, 100, [255, 255, 255, 255]), 100, 100).unwrap().to_vec();
        assert_eq!(px(&out, 64, 0, 18), [0, 0, 0, 255]);
        assert_eq!(px(&out, 64, 63, 18), [0, 0, 0, 255]);
        assert_eq!(px(&out, 64, 13, 18), [0, 0, 0, 255]);
        assert!(px(&out, 64, 14, 18)[0] > 250);
        assert!(px(&out, 64, 49, 18)[0] > 250);
        assert_eq!(px(&out, 64, 50, 18), [0, 0, 0, 255]);

        // Source changes to a wide shape: old picture area must be cleared.
        let out = s.scale(&solid(200, 50, [255, 255, 255, 255]), 200, 50).unwrap().to_vec();
        assert_eq!(px(&out, 64, 32, 0), [0, 0, 0, 255]);
        assert!(px(&out, 64, 32, 18)[0] > 250);
        assert!(px(&out, 64, 0, 18)[0] > 250);
    }
}
