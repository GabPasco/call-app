//! The app icon, drawn in code: a "voice sun", a coral dot with rays in the
//! avatar colors. One drawing covers every use (window, taskbar, tray, `.exe`),
//! rendered at the exact pixel size asked for instead of scaled from one bitmap.
//!
//! Standard library only: `build.rs` compiles this same file to make the
//! `.exe` icon, so the two can't drift apart.

/// Up to this many pixels the twelve thin rays run together, so a simpler
/// drawing with eight thick ones is used.
pub const SIMPLE_MAX: u32 = 32;

type Rgb = [f32; 3];

const fn rgb(hex: u32) -> Rgb {
    [(hex >> 16 & 0xff) as f32, (hex >> 8 & 0xff) as f32, (hex & 0xff) as f32]
}

// The avatar colors of `widgets::avatar_color`.
const BLUE: Rgb = rgb(0x3b6ee6);
const VIOLET: Rgb = rgb(0x7a58dc);
const GREEN: Rgb = rgb(0x1a854f);
const TEAL: Rgb = rgb(0x1b8395);
const PINK: Rgb = rgb(0xbd3f7a);
const ORANGE: Rgb = rgb(0xb85e1c);

/// The drawing's own units: everything below is laid out on a 256 x 256 board.
const BOARD: f32 = 256.0;

/// Ray lengths and colors, clockwise from the top.
const FULL: [(f32, Rgb); 12] = [
    (34.0, BLUE),
    (22.0, VIOLET),
    (40.0, GREEN),
    (28.0, TEAL),
    (18.0, PINK),
    (36.0, ORANGE),
    (26.0, BLUE),
    (42.0, VIOLET),
    (20.0, GREEN),
    (32.0, TEAL),
    (24.0, PINK),
    (38.0, ORANGE),
];
const SIMPLE: [(f32, Rgb); 8] = [
    (27.0, BLUE),
    (19.0, VIOLET),
    (27.0, GREEN),
    (19.0, TEAL),
    (27.0, PINK),
    (19.0, ORANGE),
    (27.0, VIOLET),
    (19.0, GREEN),
];

/// RGBA pixels (straight alpha) of the icon, `size * size * 4` bytes. `light`
/// picks the version for the light theme: warm paper instead of charcoal.
pub fn rgba(size: u32, light: bool) -> Vec<u8> {
    let simple = size <= SIMPLE_MAX;
    let (tile, edge, sun) = if light {
        (rgb(0xf5f0e8), rgb(0xdfd4c4), rgb(0xd94f38))
    } else {
        (rgb(0x1c1916), rgb(0x1c1916), rgb(0xe05a43))
    };
    let (margin, corner) = if simple { (0.0, 60.0) } else { (8.0, 56.0) };
    let (sun_r, ray_from, ray_w): (f32, f32, f32) = match (simple, light) {
        // Two whole pixels wide at 16 px, with one pixel of air around the dot.
        (true, _) if size <= 24 => (36.0, 67.0, 31.0),
        (true, _) => (36.0, 66.0, 25.0),
        // Dark strokes look thinner on a light ground than light ones on dark.
        (false, true) => (31.0, 51.0, 15.0),
        (false, false) => (30.0, 50.0, 13.0),
    };
    let rays: &[(f32, Rgb)] = if simple { &SIMPLE } else { &FULL };
    let rays: Vec<([f32; 2], [f32; 2], Rgb)> = rays
        .iter()
        .enumerate()
        .map(|(i, &(len, color))| {
            let a = std::f32::consts::TAU * i as f32 / rays.len() as f32;
            let at = |r: f32| [r * a.sin(), -r * a.cos()];
            (at(ray_from), at(ray_from + len), color)
        })
        .collect();

    let px = BOARD / size as f32; // board units per pixel
    // Coverage of a pixel whose center is `d` units outside a shape's edge.
    let cover = |d: f32| (0.5 - d / px).clamp(0.0, 1.0);
    // A hairline that stays about a pixel wide at any size.
    let edge_w = px.max(4.0);

    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            // Relative to the center of the board.
            let p = [(x as f32 + 0.5) * px - BOARD / 2.0, (y as f32 + 0.5) * px - BOARD / 2.0];
            let d = rounded_square(p, BOARD / 2.0 - margin, corner);
            let mut c = mix(edge, tile, cover(d + edge_w));
            c = mix(c, sun, cover(p[0].hypot(p[1]) - sun_r));
            for &(a, b, color) in &rays {
                c = mix(c, color, cover(segment(p, a, b) - ray_w / 2.0));
            }
            out.extend(c.map(|v| v.round() as u8));
            out.push((cover(d) * 255.0).round() as u8);
        }
    }
    out
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

/// Signed distance from `p` to a centered rounded square (negative inside).
fn rounded_square(p: [f32; 2], half: f32, r: f32) -> f32 {
    let q = p.map(|v| v.abs() - (half - r));
    q[0].max(0.0).hypot(q[1].max(0.0)) + q[0].max(q[1]).min(0.0) - r
}

/// Distance from `p` to the segment `a`-`b`.
fn segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let (ab, ap) = ([b[0] - a[0], b[1] - a[1]], [p[0] - a[0], p[1] - a[1]]);
    let t = ((ap[0] * ab[0] + ap[1] * ab[1]) / (ab[0] * ab[0] + ab[1] * ab[1])).clamp(0.0, 1.0);
    (ap[0] - ab[0] * t).hypot(ap[1] - ab[1] * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(px: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        px[((y * size + x) * 4) as usize..][..4].try_into().unwrap()
    }

    /// Sizes Windows asks for at 100 % to 300 % scaling, plus the `.exe`'s largest.
    const SIZES: [u32; 10] = [16, 20, 24, 28, 32, 40, 48, 64, 96, 256];

    #[test]
    fn tile_is_opaque_with_clear_corners_at_every_size() {
        for size in SIZES {
            for light in [false, true] {
                let px = rgba(size, light);
                assert_eq!(px.len(), (size * size * 4) as usize);
                assert_eq!(at(&px, size, 0, 0)[3], 0, "corner at {size}");
                let c = at(&px, size, size / 2, size / 2);
                assert_eq!(c[3], 255, "center at {size}");
                assert!(c[0] > 200 && c[1] < 100 && c[2] < 80, "coral dot at {size}: {c:?}");
            }
        }
    }

    #[test]
    fn light_and_dark_differ_in_the_tile() {
        for size in SIZES {
            // Inside the tile, left of the top ray: plain background.
            let (x, y) = (size * 3 / 10, size / 8);
            let (dark, light) = (rgba(size, false), rgba(size, true));
            assert!(at(&dark, size, x, y)[0] < 0x40, "dark tile at {size}");
            assert!(at(&light, size, x, y)[0] > 0xd0, "light tile at {size}");
        }
    }

    /// The reason for the simple drawing: at 16 px a ray still has its own
    /// color and a gap of background keeps it apart from the dot.
    #[test]
    fn rays_stay_distinct_at_tray_size() {
        let px = rgba(16, false);
        let ray = at(&px, 16, 8, 2);
        assert!(ray[2] > 200 && ray[0] < 80, "blue top ray: {ray:?}");
        let gap = at(&px, 16, 8, 5);
        assert!(gap.iter().take(3).all(|&v| v < 0x80), "gap under the ray: {gap:?}");
    }
}
