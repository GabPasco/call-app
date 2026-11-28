//! Output-size and letterbox math. Pure functions, unit tested.

/// Fit `src_w × src_h` into `max_w × max_h`, keeping the aspect ratio and rounding
/// both dimensions down to even numbers (I420 needs even sizes). Never upscales.
/// The result is at least 2×2.
pub fn fit_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let src_w = src_w.max(1) as u64;
    let src_h = src_h.max(1) as u64;
    let max_w = (max_w.max(2) as u64).min(src_w.max(2));
    let max_h = (max_h.max(2) as u64).min(src_h.max(2));
    // Scale = min(max_w / src_w, max_h / src_h), computed in integers.
    let (w, h) = if max_w * src_h <= max_h * src_w {
        (max_w, (src_h * max_w + src_w / 2) / src_w)
    } else {
        ((src_w * max_h + src_h / 2) / src_h, max_h)
    };
    (even(w as u32), even(h as u32))
}

fn even(v: u32) -> u32 {
    (v & !1).max(2)
}

/// A destination rectangle inside the output frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Where a `src_w × src_h` picture goes inside a `dst_w × dst_h` frame: scaled to
/// fit with its aspect ratio kept, centered, with black bars on the remaining sides.
/// Up- and downscaling are both allowed here (the output size is fixed).
pub fn letterbox_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Rect {
    let (sw, sh) = (src_w.max(1) as u64, src_h.max(1) as u64);
    let (dw, dh) = (dst_w.max(1) as u64, dst_h.max(1) as u64);
    let (w, h) = if dw * sh <= dh * sw {
        (dw, ((sh * dw + sw / 2) / sw).clamp(1, dh))
    } else {
        (((sw * dh + sh / 2) / sh).clamp(1, dw), dh)
    };
    let (w, h) = (w as u32, h as u32);
    Rect { x: (dst_w - w) / 2, y: (dst_h - h) / 2, w, h }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_downscales_keeping_aspect() {
        assert_eq!(fit_size(2560, 1440, 1920, 1080), (1920, 1080));
        assert_eq!(fit_size(3840, 2160, 1920, 1080), (1920, 1080));
        // Ultrawide: width-limited.
        assert_eq!(fit_size(3440, 1440, 1920, 1080), (1920, 804));
        // Portrait: height-limited.
        assert_eq!(fit_size(1080, 1920, 1920, 1080), (608, 1080));
    }

    #[test]
    fn fit_never_upscales_and_is_even() {
        assert_eq!(fit_size(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(fit_size(801, 601, 1920, 1080), (800, 600));
        for (w, h) in [(1001, 777), (333, 1999), (1, 1), (3, 5), (5000, 7)] {
            let (ow, oh) = fit_size(w, h, 1920, 1080);
            assert!(ow % 2 == 0 && oh % 2 == 0, "{ow}x{oh}");
            assert!(ow <= 1920 && oh <= 1080);
            assert!(ow >= 2 && oh >= 2);
        }
    }

    #[test]
    fn fit_aspect_error_is_small() {
        let (w, h) = fit_size(1717, 1001, 1280, 720);
        let src = 1717.0 / 1001.0;
        let dst = w as f64 / h as f64;
        assert!((src - dst).abs() / src < 0.01, "{w}x{h}");
    }

    #[test]
    fn letterbox_centers() {
        // Same aspect: fills the frame.
        assert_eq!(letterbox_rect(2560, 1440, 1920, 1080), Rect { x: 0, y: 0, w: 1920, h: 1080 });
        // Narrower source: pillarbox.
        assert_eq!(letterbox_rect(1000, 1000, 1920, 1080), Rect { x: 420, y: 0, w: 1080, h: 1080 });
        // Wider source: letterbox top/bottom.
        assert_eq!(letterbox_rect(2000, 500, 1920, 1080), Rect { x: 0, y: 300, w: 1920, h: 480 });
        // Small source gets upscaled to fit.
        assert_eq!(letterbox_rect(192, 108, 1920, 1080), Rect { x: 0, y: 0, w: 1920, h: 1080 });
    }

    #[test]
    fn letterbox_stays_inside() {
        for (sw, sh) in [(1, 1000), (1000, 1), (7, 3), (1919, 1081)] {
            let r = letterbox_rect(sw, sh, 640, 360);
            assert!(r.w >= 1 && r.h >= 1);
            assert!(r.x + r.w <= 640 && r.y + r.h <= 360, "{r:?}");
        }
    }
}
