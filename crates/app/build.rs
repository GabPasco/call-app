//! Puts the app icon (and the name Windows shows for the app) in the `.exe`.
//!
//! The icon is drawn by the same code the running app uses. An `.exe` holds one
//! icon whatever the theme, so it gets the dark version, which reads well on
//! light and dark backgrounds alike.

use std::path::PathBuf;

#[path = "src/ui/icon.rs"]
mod icon;

/// Sizes Explorer asks for at common scalings; it scales 256 for the rest.
const SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src/ui/icon.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let path = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("call-app.ico");
    std::fs::write(&path, ico()).unwrap();
    winresource::WindowsResource::new()
        .set_icon(path.to_str().expect("OUT_DIR is UTF-8"))
        // Task Manager, the firewall prompt and the tray settings show this.
        .set("FileDescription", "call-app")
        .set("ProductName", "call-app")
        .compile()
        .expect("embed the icon in the exe");
}

/// The icon file: a directory of entries, then each image.
fn ico() -> Vec<u8> {
    let images = SIZES.map(|size| {
        let rgba = icon::rgba(size, false);
        // PNG entries are the convention for 256 px only: some readers of the
        // smaller sizes expect bitmaps.
        if size >= 256 { png(size, &rgba) } else { bmp(size, &rgba) }
    });
    let mut out = Vec::new();
    for v in [0u16, 1, SIZES.len() as u16] {
        out.extend(v.to_le_bytes());
    }
    let mut offset = 6 + 16 * SIZES.len();
    for (size, image) in SIZES.iter().zip(&images) {
        let side = *size as u8; // 256 wraps to 0, which is how the format writes it
        out.extend([side, side, 0, 0]);
        for v in [1u16, 32] {
            out.extend(v.to_le_bytes()); // planes, bits per pixel
        }
        for v in [image.len() as u32, offset as u32] {
            out.extend(v.to_le_bytes());
        }
        offset += image.len();
    }
    out.extend(images.concat());
    out
}

/// A `BITMAPINFOHEADER`, BGRA rows bottom up, then a 1-bit mask (all zero: the
/// alpha channel decides).
fn bmp(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(40u32.to_le_bytes());
    out.extend(size.to_le_bytes());
    out.extend((size * 2).to_le_bytes()); // image and mask
    out.extend(1u16.to_le_bytes());
    out.extend(32u16.to_le_bytes());
    out.extend([0; 24]);
    for row in rgba.chunks_exact(size as usize * 4).rev() {
        out.extend(row.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]));
    }
    let mask_row = size.div_ceil(32) * 4;
    out.resize(out.len() + (mask_row * size) as usize, 0);
    out
}

fn png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, size, size);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::High);
    enc.write_header().unwrap().write_image_data(rgba).unwrap();
    out
}
