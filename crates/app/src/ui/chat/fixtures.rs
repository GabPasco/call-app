//! Real files for the chat tests: photos, an animation and a video, made on the spot.

use std::path::{Path, PathBuf};

use eframe::egui::ColorImage;
use image::codecs::gif::{GifEncoder, Repeat};
use image::{Delay, Frame, ImageFormat, Rgb, RgbImage, imageops};

use super::demo;

fn rgb(image: &ColorImage) -> RgbImage {
    let [w, h] = image.size;
    RgbImage::from_fn(w as u32, h as u32, |x, y| {
        let c = image.pixels[y as usize * w + x as usize];
        Rgb([c.r(), c.g(), c.b()])
    })
}

/// Landscape number `n`.
pub fn photo(n: u8, w: u32, h: u32) -> RgbImage {
    rgb(&demo::landscape(n, [w as usize, h as usize]))
}

fn encoded(image: &RgbImage, format: ImageFormat) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, format).unwrap();
    out.into_inner()
}

pub fn png(path: &Path, image: &RgbImage) {
    std::fs::write(path, encoded(image, ImageFormat::Png)).unwrap();
}

/// A JPEG as a phone held upright saves it: the picture lies on its side, and an EXIF tag
/// says to turn it. Shown right, it looks like `image`.
pub fn phone_jpeg(path: &Path, image: &RgbImage) {
    let jpeg = encoded(&imageops::rotate270(image), ImageFormat::Jpeg);
    // A little-endian TIFF with one tag: orientation (0x0112), a SHORT, 6.
    let tiff = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
    let body = [b"Exif\0\0".as_slice(), tiff].concat();
    let len = (body.len() as u16 + 2).to_be_bytes();
    std::fs::write(path, [&jpeg[..2], &[0xFF, 0xE1], &len, &body, &jpeg[2..]].concat()).unwrap();
}

/// A white ball crossing `image`, `t` in `0..1`.
fn with_ball(image: &RgbImage, t: f32) -> RgbImage {
    let mut out = image.clone();
    let (w, h) = (image.width() as f32, image.height() as f32);
    let r = h * 0.09;
    let (cx, cy) = (r + (w - 2.0 * r) * t, h * 0.75 - (t * std::f32::consts::PI * 3.0).sin().abs() * h * 0.5);
    for y in (cy - r).max(0.0) as u32..((cy + r) as u32).min(image.height()) {
        for x in (cx - r).max(0.0) as u32..((cx + r) as u32).min(image.width()) {
            if (x as f32 - cx).hypot(y as f32 - cy) < r {
                out.put_pixel(x, y, Rgb([250, 250, 245]));
            }
        }
    }
    out
}

/// A looping GIF of a bouncing ball.
pub fn gif(path: &Path, w: u32, h: u32) {
    let back = photo(2, w, h);
    let mut out = GifEncoder::new_with_speed(std::fs::File::create(path).unwrap(), 30);
    out.set_repeat(Repeat::Infinite).unwrap();
    for i in 0..8 {
        let picture = image::DynamicImage::from(with_ball(&back, i as f32 / 7.0)).into_rgba8();
        out.encode_frame(Frame::from_parts(picture, 0, 0, Delay::from_numer_denom_ms(100, 1))).unwrap();
    }
}

/// A silent video of a bouncing ball in `dir`: an MP4, or a plain AVI where Windows can't
/// encode one. Silent, so that playing it needs no sound device (and nobody hears it).
pub fn video(dir: &Path, w: u32, h: u32, seconds: u32) -> PathBuf {
    let path = dir.join("ball.mp4");
    match mp4::write(&path, &photo(3, w, h), seconds * mp4::FPS) {
        Ok(()) => path,
        Err(e) => {
            eprintln!("no MP4 encoder here ({e}), so the video is an AVI");
            let _ = std::fs::remove_file(&path);
            let path = dir.join("ball.avi");
            let frames: Vec<[u8; 3]> = (0..seconds * 10).map(|i| [(i * 8) as u8, 90, 160]).collect();
            std::fs::write(&path, avi_fixture::avi(w, h, 10, &frames, false)).unwrap();
            path
        }
    }
}

#[path = "../../../../video/src/avi_fixture.rs"]
mod avi_fixture;

#[cfg(not(windows))]
mod mp4 {
    use super::*;

    pub const FPS: u32 = 30;

    pub fn write(_: &Path, _: &RgbImage, _: u32) -> Result<(), &'static str> {
        Err("not on this system")
    }
}

/// H.264 in an MP4, with Media Foundation's Sink Writer.
#[cfg(windows)]
mod mp4 {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::core::{GUID, HSTRING, Result};

    use super::*;

    pub const FPS: u32 = 30;
    /// Media Foundation counts in units of 100 ns.
    const FRAME: i64 = 10_000_000 / FPS as i64;

    fn video_type(subtype: &GUID, w: u32, h: u32) -> Result<IMFMediaType> {
        let pair = |a: u32, b: u32| u64::from(a) << 32 | u64::from(b);
        // SAFETY: plain setters on a media type made here.
        unsafe {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pair(w, h))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, pair(FPS, 1))?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            Ok(t)
        }
    }

    /// BT.601, limited range.
    fn nv12(image: &RgbImage) -> Vec<u8> {
        let (w, h) = image.dimensions();
        let part = |x, y, k: [f32; 3], base: f32| {
            let p = image.get_pixel(x, y);
            (base + k[0] * f32::from(p[0]) + k[1] * f32::from(p[1]) + k[2] * f32::from(p[2])) as u8
        };
        let mut out = Vec::with_capacity((w * h * 3 / 2) as usize);
        for y in 0..h {
            out.extend((0..w).map(|x| part(x, y, [0.257, 0.504, 0.098], 16.5)));
        }
        for y in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                out.push(part(x, y, [-0.148, -0.291, 0.439], 128.5));
                out.push(part(x, y, [0.439, -0.368, -0.071], 128.5));
            }
        }
        out
    }

    pub fn write(path: &Path, back: &RgbImage, frames: u32) -> Result<()> {
        let (w, h) = back.dimensions();
        // SAFETY: COM calls with valid arguments on objects made here. The buffer is as
        // long as the frame written to it, and only touched while locked. Starting Media
        // Foundation more than once is fine; it is left running, like the app does.
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, None)?;
            let out = video_type(&MFVideoFormat_H264, w, h)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, 3_000_000)?;
            let stream = writer.AddStream(&out)?;
            writer.SetInputMediaType(stream, &video_type(&MFVideoFormat_NV12, w, h)?, None)?;
            writer.BeginWriting()?;
            for i in 0..frames {
                let frame = nv12(&with_ball(back, i as f32 / frames as f32));
                let buffer = MFCreateMemoryBuffer(frame.len() as u32)?;
                let mut to = std::ptr::null_mut();
                buffer.Lock(&mut to, None, None)?;
                std::ptr::copy_nonoverlapping(frame.as_ptr(), to, frame.len());
                buffer.Unlock()?;
                buffer.SetCurrentLength(frame.len() as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(i64::from(i) * FRAME)?;
                sample.SetSampleDuration(FRAME)?;
                writer.WriteSample(stream, &sample)?;
            }
            writer.Finalize()
        }
    }
}
