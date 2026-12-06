//! Full-reference picture quality on the luma plane: PSNR and SSIM.
//!
//! Both sides are 8-bit limited-range BT.601 luma of the same size: the I420 the
//! encoder was fed and the NV12 the decoder produced, so no color conversion error
//! leaks into the score.

/// PSNR in dB between two luma planes (`width * height` bytes, tightly packed),
/// capped at 99 dB for identical pictures.
pub(crate) fn psnr(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len(), "planes differ in size");
    let sse: u64 = a.iter().zip(b).map(|(&x, &y)| u64::from(x.abs_diff(y)).pow(2)).sum();
    if sse == 0 {
        return 99.0;
    }
    let mse = sse as f64 / a.len() as f64;
    (10.0 * (255.0f64 * 255.0 / mse).log10()).min(99.0)
}

/// SSIM over 8×8 windows on a 4-pixel grid. Returns the mean and the 1st percentile
/// window, which catches a blurred region (a paragraph of text) that the mean hides.
pub(crate) fn ssim(a: &[u8], b: &[u8], width: usize, height: usize) -> Ssim {
    assert_eq!(a.len(), width * height);
    assert_eq!(b.len(), width * height);
    const WIN: usize = 8;
    const STEP: usize = 4;
    const C1: f64 = (0.01 * 255.0) * (0.01 * 255.0);
    const C2: f64 = (0.03 * 255.0) * (0.03 * 255.0);
    let mut scores = Vec::with_capacity((width / STEP) * (height / STEP));
    let n = (WIN * WIN) as f64;
    let mut y = 0;
    while y + WIN <= height {
        let mut x = 0;
        while x + WIN <= width {
            let (mut sa, mut sb, mut saa, mut sbb, mut sab) = (0u32, 0u32, 0u64, 0u64, 0u64);
            for row in 0..WIN {
                let off = (y + row) * width + x;
                for (&p, &q) in a[off..off + WIN].iter().zip(&b[off..off + WIN]) {
                    let (p, q) = (u32::from(p), u32::from(q));
                    sa += p;
                    sb += q;
                    saa += u64::from(p * p);
                    sbb += u64::from(q * q);
                    sab += u64::from(p * q);
                }
            }
            let ma = f64::from(sa) / n;
            let mb = f64::from(sb) / n;
            let va = saa as f64 / n - ma * ma;
            let vb = sbb as f64 / n - mb * mb;
            let cov = sab as f64 / n - ma * mb;
            let s = ((2.0 * ma * mb + C1) * (2.0 * cov + C2)) / ((ma * ma + mb * mb + C1) * (va + vb + C2));
            scores.push(s);
            x += STEP;
        }
        y += STEP;
    }
    if scores.is_empty() {
        return Ssim { mean: 1.0, p1: 1.0 };
    }
    let mean = scores.iter().sum::<f64>() / scores.len() as f64;
    let k = scores.len() / 100;
    let p1 = *scores.select_nth_unstable_by(k, |x, y| x.total_cmp(y)).1;
    Ssim { mean, p1 }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Ssim {
    pub mean: f64,
    /// 1st percentile window score.
    pub p1: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_pictures_score_perfectly() {
        let a: Vec<u8> = (0..64 * 32).map(|i| (i * 7 % 251) as u8).collect();
        assert_eq!(psnr(&a, &a), 99.0);
        let s = ssim(&a, &a, 64, 32);
        assert!((s.mean - 1.0).abs() < 1e-9 && (s.p1 - 1.0).abs() < 1e-9);
    }

    #[test]
    fn known_psnr_and_blur_lowers_ssim() {
        let a = vec![100u8; 64 * 64];
        let b = vec![110u8; 64 * 64];
        // MSE 100 → 10·log10(65025 / 100) ≈ 28.13 dB.
        assert!((psnr(&a, &b) - 28.13).abs() < 0.01);

        // A sharp checkerboard against its blurred (flat gray) version.
        let sharp: Vec<u8> = (0..64 * 64).map(|i| if (i % 64 + i / 64) % 2 == 0 { 16 } else { 235 }).collect();
        let flat = vec![126u8; 64 * 64];
        let s = ssim(&sharp, &flat, 64, 64);
        assert!(s.mean < 0.1, "{s:?}");
        // Damage only one corner: the mean barely moves, the 1st percentile does.
        let mut part = sharp.clone();
        for y in 0..16 {
            for x in 0..16 {
                part[y * 64 + x] = 126;
            }
        }
        let s = ssim(&sharp, &part, 64, 64);
        assert!(s.mean > 0.9 && s.p1 < 0.2, "{s:?}");
    }
}
