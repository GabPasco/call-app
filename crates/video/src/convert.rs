//! Scaling (BGRA, letterboxed into a fixed output size) and color conversion.
//!
//! Color: BGRA→I420 and I420→RGBA both use openh264's BT.601 limited-range
//! converters (AVX2 when available), so the two sides agree.

use anyhow::{Context, Result, anyhow};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use openh264::formats::{BgraSliceU8, YUVBuffer};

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

/// BGRA (`width * height * 4`, even dimensions) → I420.
pub(crate) fn bgra_to_i420(bgra: &[u8], width: u32, height: u32, yuv: &mut YUVBuffer) {
    yuv.read_bgra8(BgraSliceU8::new(bgra, (width as usize, height as usize)));
}

#[cfg(test)]
mod tests {
    use super::*;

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
