//! The app icon, drawn in code: a blue rounded square with a white phone handset.

use eframe::egui::IconData;

pub const SIZE: u32 = 64;

/// RGBA pixels of the icon, `SIZE * SIZE * 4` bytes.
pub fn rgba(size: u32) -> Vec<u8> {
    const SS: u32 = 4; // supersampling per axis
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut bg, mut fg) = (0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let u = (px as f32 + (sx as f32 + 0.5) / SS as f32) / size as f32;
                    let v = (py as f32 + (sy as f32 + 0.5) / SS as f32) / size as f32;
                    if in_rounded_square(u, v) {
                        bg += 1;
                        if in_handset(u, v) {
                            fg += 1;
                        }
                    }
                }
            }
            let n = (SS * SS) as f32;
            let (bg, fg) = (bg as f32 / n, fg as f32 / n);
            // Diagonal gradient, blue to violet.
            let t = ((px + py) as f32 / (2 * size) as f32).clamp(0.0, 1.0);
            let base = [
                lerp(0x4f, 0x7b, t),
                lerp(0x86, 0x5c, t),
                lerp(0xff, 0xf0, t),
            ];
            // Handset coverage blends to white within the background.
            let f = if bg > 0.0 {
                (fg / bg).clamp(0.0, 1.0)
            } else {
                0.0
            };
            for c in base {
                out.push((c * (1.0 - f) + 255.0 * f).round() as u8);
            }
            out.push((bg * 255.0).round() as u8);
        }
    }
    out
}

pub fn icon_data() -> IconData {
    IconData {
        rgba: rgba(SIZE),
        width: SIZE,
        height: SIZE,
    }
}

fn lerp(a: u8, b: u8, t: f32) -> f32 {
    a as f32 + (b as f32 - a as f32) * t
}

fn in_rounded_square(u: f32, v: f32) -> bool {
    let (m, r) = (0.04, 0.22);
    let (lo, hi) = (m + r, 1.0 - m - r);
    let cx = u.clamp(lo, hi);
    let cy = v.clamp(lo, hi);
    let (dx, dy) = (u - cx, v - cy);
    u >= m && u <= 1.0 - m && v >= m && v <= 1.0 - m && dx * dx + dy * dy <= r * r
}

/// A classic receiver: an arched handle with an earpiece and mouthpiece at its ends.
fn in_handset(u: f32, v: f32) -> bool {
    let (cx, cy) = (0.5, 0.66);
    let (dx, dy) = (u - cx, cy - v); // y up
    let dist = (dx * dx + dy * dy).sqrt();
    let angle = dy.atan2(dx).to_degrees();
    let handle = (0.17..=0.27).contains(&dist) && (30.0..=150.0).contains(&angle);
    // End pieces: rounded blobs slightly below the arc ends.
    let blob = |deg: f32| {
        let a = deg.to_radians();
        let (bx, by) = (cx + 0.22 * a.cos(), cy - 0.22 * a.sin() + 0.035);
        let (ex, ey) = ((u - bx) / 0.12, (v - by) / 0.075);
        ex * ex + ey * ey <= 1.0
    };
    handle || blob(28.0) || blob(152.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_has_expected_shape() {
        let px = rgba(SIZE);
        assert_eq!(px.len(), (SIZE * SIZE * 4) as usize);
        let at = |x: u32, y: u32| &px[((y * SIZE + x) * 4) as usize..][..4];
        assert_eq!(at(0, 0)[3], 0, "corners are transparent");
        assert_eq!(at(SIZE / 2, SIZE - 8)[3], 255, "inside is opaque");
        // The handset's arch passes above the center.
        let top = at(SIZE / 2, (SIZE as f32 * 0.44) as u32);
        assert!(
            top[0] > 230 && top[1] > 230 && top[2] > 230,
            "handset is white: {top:?}"
        );
    }
}
