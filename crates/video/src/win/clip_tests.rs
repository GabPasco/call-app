//! Clip decoding on files made here: MP4s written with Media Foundation's Sink Writer
//! (skipped with a message where Windows has no H.264/AAC encoder) and plain AVIs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::core::HSTRING;

use super::*;
use crate::clip::{ClipReader, poster, probe};

#[path = "../avi_fixture.rs"]
mod avi_fixture;
use avi_fixture::avi;

const RED: [u8; 3] = [200, 30, 30];
const GREEN: [u8; 3] = [30, 180, 30];
const BLUE: [u8; 3] = [40, 40, 200];
const WHITE: [u8; 3] = [230, 230, 230];

/// These tests open dozens of GPU decoders. One at a time, so they don't starve the tests
/// next to them that measure time.
fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A file in the temp directory, gone when dropped.
struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        Self(std::env::temp_dir().join(format!("call-video-clip-{}-{name}", std::process::id())))
    }

    fn with(name: &str, bytes: &[u8]) -> Self {
        let t = Self::new(name);
        std::fs::write(&t.0, bytes).unwrap();
        t
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Top-left red, top-right green, bottom-left blue, bottom-right white. BGRA, top-down.
fn quadrants(w: u32, h: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let [r, g, b] = match (x * 2 < w, y * 2 < h) {
                (true, true) => RED,
                (false, true) => GREEN,
                (true, false) => BLUE,
                (false, false) => WHITE,
            };
            v.extend([b, g, r, 255]);
        }
    }
    v
}

fn gray(w: u32, h: u32, level: u8) -> Vec<u8> {
    [level, level, level, 255].repeat((w * h) as usize)
}

fn sample(bytes: &[u8], at: Duration, lasts: Duration) -> Result<IMFSample> {
    // SAFETY: COM calls with valid arguments; the buffer is locked only while copying.
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
        let mut ptr = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(bytes.len() as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buffer)?;
        s.SetSampleTime(to_mf(at))?;
        s.SetSampleDuration(to_mf(lasts))?;
        Ok(s)
    }
}

/// BGRA to NV12 in the given colors. Done here rather than by the Sink Writer, whose
/// converter would also force a fixed frame rate.
fn nv12(bgra: &[u8], w: u32, h: u32, color: YuvColor) -> Vec<u8> {
    let (ys, cs, y0) = if color.full_range { (1.0, 1.0, 0.0) } else { (219.0 / 255.0, 224.0 / 255.0, 16.0) };
    let yuv = |x: u32, y: u32| {
        let [b, g, r] = [0, 1, 2].map(|c| f32::from(bgra[((y * w + x) * 4 + c) as usize]));
        let l = color.kr * r + (1.0 - color.kr - color.kb) * g + color.kb * b;
        let (cb, cr) = ((b - l) / (2.0 * (1.0 - color.kb)), (r - l) / (2.0 * (1.0 - color.kr)));
        [l * ys + y0, cb * cs + 128.0, cr * cs + 128.0].map(|v| v.round() as u8)
    };
    let mut out: Vec<u8> = (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).map(|(x, y)| yuv(x, y)[0]).collect();
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            out.extend_from_slice(&yuv(x, y)[1..]);
        }
    }
    out
}

/// Encode BGRA pictures shown from the given times in ms (the last one for 100 ms) as an
/// H.264 MP4, with a 44.1 kHz AAC tone when `sound`. Its colors are BT.709 in HD and
/// BT.601 otherwise, without saying so.
fn write_mp4(path: &Path, w: u32, h: u32, pictures: &[(u64, Vec<u8>)], sound: bool) -> Result<()> {
    mf::startup()?;
    // SAFETY: COM calls with valid arguments on objects made here.
    unsafe {
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, None)?;
        let video = |subtype: &GUID| -> Result<IMFMediaType> {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            mf::set_size(&t, &MF_MT_FRAME_SIZE, w, h)?;
            mf::set_size(&t, &MF_MT_FRAME_RATE, 30, 1)?;
            mf::set_size(&t, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            Ok(t)
        };
        let out = video(&MFVideoFormat_H264)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, 6_000_000)?;
        let vs = writer.AddStream(&out)?;
        writer.SetInputMediaType(vs, &video(&MFVideoFormat_NV12)?, None)?;

        let audio = |subtype: &GUID| -> Result<IMFMediaType> {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 44_100)?;
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)?;
            Ok(t)
        };
        let aus = if sound {
            let out = audio(&MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 12_000)?;
            let s = writer.AddStream(&out)?;
            writer.SetInputMediaType(s, &audio(&MFAudioFormat_PCM)?, None)?;
            Some(s)
        } else {
            None
        };
        writer.BeginWriting()?;
        let end = pictures.last().map_or(0, |p| p.0 + 100);
        for (i, (at, bgra)) in pictures.iter().enumerate() {
            let until = pictures.get(i + 1).map_or(end, |n| n.0);
            let picture = nv12(bgra, w, h, if h > 576 { YuvColor::BT709 } else { YuvColor::BT601 });
            let s = sample(&picture, Duration::from_millis(*at), Duration::from_millis(until - at))?;
            writer.WriteSample(vs, &s)?;
        }
        if let Some(aus) = aus {
            for block in 0..end / 20 {
                let pcm: Vec<u8> = (0..882)
                    .flat_map(|i| {
                        let t = (block * 882 + i) as f32 / 44_100.0;
                        (((t * 440.0 * std::f32::consts::TAU).sin() * 12_000.0) as i16).to_le_bytes()
                    })
                    .collect();
                writer.WriteSample(aus, &sample(&pcm, Duration::from_millis(block * 20), Duration::from_millis(20))?)?;
            }
        }
        writer.Finalize()?;
    }
    Ok(())
}

/// The file, or `None` (saying so) where Windows can't encode it.
fn mp4(name: &str, w: u32, h: u32, pictures: &[(u64, Vec<u8>)], sound: bool) -> Option<Temp> {
    let t = Temp::new(name);
    match write_mp4(&t.0, w, h, pictures, sound) {
        Ok(()) => Some(t),
        Err(e) => {
            eprintln!("skipped: this Windows can't encode the test video: {e:#}");
            None
        }
    }
}

fn steady(n: u64, picture: impl Fn(u64) -> Vec<u8>) -> Vec<(u64, Vec<u8>)> {
    (0..n).map(|i| (i * 100 / 3, picture(i))).collect()
}

fn pixel(f: &DecodedFrame, rgba: &[u8], x: f32, y: f32) -> [u8; 3] {
    let (px, py) = ((f.width as f32 * x) as usize, (f.height as f32 * y) as usize);
    let i = (py * f.width as usize + px) * 4;
    [rgba[i], rgba[i + 1], rgba[i + 2]]
}

fn close(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 14)
}

/// Corner colors, clockwise from the top left.
fn corners(f: &DecodedFrame) -> [[u8; 3]; 4] {
    let rgba = f.to_rgba();
    [(0.25, 0.25), (0.75, 0.25), (0.75, 0.75), (0.25, 0.75)].map(|(x, y)| pixel(f, &rgba, x, y))
}

fn first_picture(r: &mut ClipReader) -> (Duration, DecodedFrame) {
    loop {
        match r.read_video().unwrap() {
            ClipRead::Sample(ClipSample::Video { at, frame }) => return (at, frame),
            ClipRead::End => panic!("no picture"),
            _ => {}
        }
    }
}

fn ms(d: Duration) -> i64 {
    d.as_millis() as i64
}

/// On the GPU (where there is one) and on the CPU.
fn both(path: &Path, max_side: u32) -> Vec<ClipReader> {
    let gpu = ClipReader::open(path, max_side).unwrap();
    if !gpu.inner.on_gpu() {
        eprintln!("no usable GPU here: testing CPU decoding only");
    }
    vec![gpu, ClipReader::open_with(path, max_side, false).unwrap()]
}

#[test]
fn plays_an_mp4_with_sound() {
    let _one = one_at_a_time();
    let Some(t) = mp4("plain.mp4", 640, 360, &steady(30, |_| quadrants(640, 360)), true) else { return };
    let info = probe(&t.0).unwrap();
    assert_eq!((info.width, info.height, info.has_audio), (640, 360, true));
    assert!((ms(info.duration) - 1067).abs() < 60, "{:?}", info.duration);

    for mut r in both(&t.0, 320) {
        let (mut pictures, mut sound_frames, mut peak) = (0, 0, 0f32);
        let (mut last_v, mut last_a) = (None, None);
        while let Some(s) = r.next().unwrap() {
            match s {
                ClipSample::Video { at, frame } => {
                    assert_eq!((frame.width, frame.height), (320, 180));
                    assert_eq!((frame.y.len(), frame.uv.len()), (320 * 180, 320 * 90));
                    assert!(last_v.is_none_or(|l| at > l));
                    last_v = Some(at);
                    pictures += 1;
                    let got = corners(&frame);
                    for (got, want) in got.into_iter().zip([RED, GREEN, WHITE, BLUE]) {
                        assert!(close(got, want), "{got:?} instead of {want:?}");
                    }
                }
                ClipSample::Audio { at, pcm } => {
                    assert!(last_a.is_none_or(|l| at > l));
                    last_a = Some(at);
                    assert_eq!(pcm.len() % 2, 0);
                    sound_frames += pcm.len() / 2;
                    peak = pcm.iter().fold(peak, |m, s| m.max(s.abs()));
                }
            }
        }
        assert_eq!(pictures, 30);
        // 44.1 kHz mono came out as 48 kHz stereo of the same length and level.
        let secs = sound_frames as f64 / 48_000.0;
        assert!((0.95..1.2).contains(&secs), "{secs} s of sound");
        assert!((0.3..0.45).contains(&peak), "peak {peak}");
    }
}

#[test]
fn seeks_to_the_picture_on_screen_in_uneven_video() {
    let _one = one_at_a_time();
    // Shown for 50, 450, 20, 480 and 100 ms.
    let pictures: Vec<_> = [(0, 40), (50, 80), (500, 120), (520, 160), (1000, 200)]
        .map(|(at, level)| (at, gray(320, 240, level)))
        .to_vec();
    let Some(t) = mp4("uneven.mp4", 320, 240, &pictures, false) else { return };
    let info = probe(&t.0).unwrap();
    assert!(!info.has_audio);
    assert!((ms(info.duration) - 1100).abs() < 60, "{:?}", info.duration);
    for mut r in both(&t.0, 320) {
        for (to, at, level) in [(300, 50, 80), (510, 500, 120), (999, 520, 160), (0, 0, 40), (5000, 1000, 200)] {
            r.seek(Duration::from_millis(to)).unwrap();
            let (got, frame) = first_picture(&mut r);
            assert!((ms(got) - at).abs() <= 2, "seeking to {to} showed the picture at {got:?}");
            let c = corners(&frame)[0];
            assert!(close(c, [level; 3]), "{c:?} instead of {level} at {to}");
        }
        // And it goes on from there.
        r.seek(Duration::from_millis(60)).unwrap();
        let times: Vec<i64> = std::iter::from_fn(|| match r.next().unwrap() {
            Some(ClipSample::Video { at, .. }) => Some(ms(at)),
            _ => None,
        })
        .collect();
        assert_eq!(times.len(), 4, "{times:?}");
        assert!(r.next().unwrap().is_none());
    }
}

#[test]
fn sound_starts_where_it_was_seeked_to() {
    let _one = one_at_a_time();
    let Some(t) = mp4("seek-sound.mp4", 320, 240, &steady(45, |_| gray(320, 240, 90)), true) else { return };
    let mut r = ClipReader::open(&t.0, 320).unwrap();
    for to in [700, 200] {
        r.seek(Duration::from_millis(to as u64)).unwrap();
        let at = loop {
            match r.read_audio().unwrap() {
                ClipRead::Sample(ClipSample::Audio { at, .. }) => break at,
                ClipRead::End => panic!("no sound"),
                _ => {}
            }
        };
        assert!((ms(at) - to).abs() <= 2, "sound from {at:?} after seeking to {to} ms");
    }
}

/// Overwrite the display matrix in the video track's `tkhd`, as a phone held another way
/// would: the content must be turned clockwise by `degrees`.
fn set_rotation(mp4: &mut [u8], degrees: u32) {
    let one = 0x1_0000i32;
    let (a, b, c, d) = match degrees {
        90 => (0, one, -one, 0),
        180 => (-one, 0, 0, -one),
        270 => (0, -one, one, 0),
        _ => unreachable!(),
    };
    let tkhd = mp4.windows(4).position(|w| w == b"tkhd").unwrap();
    assert_eq!(mp4[tkhd + 4], 0, "version 0 track header");
    // Version/flags, 5 words, 8 reserved bytes, 4 halves, then the 3×3 matrix.
    let matrix = tkhd + 4 + 4 + 20 + 8 + 8;
    for (i, v) in [a, b, 0, c, d, 0, 0, 0, 0x4000_0000].into_iter().enumerate() {
        mp4[matrix + i * 4..][..4].copy_from_slice(&v.to_be_bytes());
    }
}

#[test]
fn rotated_phone_video_is_upright() {
    let _one = one_at_a_time();
    let Some(t) = mp4("upright.mp4", 320, 192, &steady(6, |_| quadrants(320, 192)), false) else { return };
    let plain = std::fs::read(&t.0).unwrap();
    for (degrees, size, want) in [
        (90, (192, 320), [BLUE, RED, GREEN, WHITE]),
        (180, (320, 192), [WHITE, BLUE, RED, GREEN]),
        (270, (192, 320), [GREEN, WHITE, BLUE, RED]),
    ] {
        let mut bytes = plain.clone();
        set_rotation(&mut bytes, degrees);
        let t = Temp::with(&format!("turned-{degrees}.mp4"), &bytes);
        let info = probe(&t.0).unwrap();
        assert_eq!((info.width, info.height), size, "{degrees}°");
        for mut r in both(&t.0, 320) {
            let (_, f) = first_picture(&mut r);
            assert_eq!((f.width, f.height), size, "{degrees}°");
            let got = corners(&f);
            for (got, want) in got.iter().zip(want) {
                assert!(close(*got, want), "{degrees}°: {got:?} instead of {want:?} in {:?}", corners(&f));
            }
        }
    }
}

#[test]
fn full_hd_has_right_colors_to_the_last_row() {
    let _one = one_at_a_time();
    // 1080 rows are coded as 1088, and HD video usually isn't BT.601.
    let Some(t) = mp4("hd.mp4", 1920, 1080, &steady(2, |_| quadrants(1920, 1080)), false) else { return };
    for side in [1920, 1000] {
        for mut r in both(&t.0, side) {
            let (_, f) = first_picture(&mut r);
            assert_eq!(f.width, side);
            let rgba = f.to_rgba();
            for (x, want) in [(0.25, BLUE), (0.75, WHITE)] {
                for y in [0.75, 1.0 - 1.0 / f.height as f32] {
                    let got = pixel(&f, &rgba, x, y);
                    assert!(close(got, want), "{got:?} instead of {want:?} at {x}, {y} of {}×{}", f.width, f.height);
                }
            }
        }
    }
}

/// Two still pictures as an MP4 that says which colors it has. Encoded with openh264,
/// since Windows' encoder leaves the matrix out.
fn write_tagged_mp4(path: &Path, w: u32, h: u32, color: YuvColor) -> Result<()> {
    use openh264::encoder::{Encoder, EncoderConfig, VuiConfig};
    use openh264::formats::YUVSlices;
    let vui = if color.kr == YuvColor::BT709.kr { VuiConfig::bt709() } else { VuiConfig::bt601() };
    let config = EncoderConfig::new().vui(vui.full_range(color.full_range));
    let mut encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)?;
    let picture = nv12(&quadrants(w, h), w, h, color);
    let (y, uv) = picture.split_at((w * h) as usize);
    let (u, v): (Vec<u8>, Vec<u8>) = uv.as_chunks::<2>().0.iter().map(|c| (c[0], c[1])).unzip();
    let (w, h) = (w as usize, h as usize);
    let slices = YUVSlices::new((y, &u, &v), (w, h), (w, w / 2, w / 2));
    let frames = [encoder.encode(&slices)?.to_vec(), encoder.encode(&slices)?.to_vec()];
    mf::startup()?;
    // SAFETY: COM calls with valid arguments on objects made here.
    unsafe {
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, None)?;
        let t = video_type(&MFVideoFormat_H264)?;
        mf::set_size(&t, &MF_MT_FRAME_SIZE, w as u32, h as u32)?;
        mf::set_size(&t, &MF_MT_FRAME_RATE, 30, 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        // The parameter sets, up to the first picture (NAL type 5).
        let first = frames[0].windows(4).position(|b| b[..3] == [0, 0, 1] && b[3] & 31 == 5).context("no IDR")?;
        t.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &frames[0][..first])?;
        let stream = writer.AddStream(&t)?;
        writer.SetInputMediaType(stream, &t, None)?;
        writer.BeginWriting()?;
        for (i, f) in frames.iter().enumerate() {
            let lasts = Duration::from_millis(40);
            let s = sample(f, lasts * i as u32, lasts)?;
            s.SetUINT32(&MFSampleExtension_CleanPoint, u32::from(i == 0))?;
            writer.WriteSample(stream, &s)?;
        }
        writer.Finalize()?;
    }
    Ok(())
}

/// Gray pictures of 100 ms each as a WebM-style Matroska file the way browsers record it:
/// written in one go, with sizes unknown and no index. `duration` in ms, if it has one.
/// Only the first picture is a keyframe. With silent AAC sound when `sound`.
fn mkv_without_index(levels: &[u8], duration: Option<f64>, sound: bool) -> Vec<u8> {
    use openh264::encoder::Encoder;
    use openh264::formats::YUVSlices;
    fn element(id: &[u8], data: &[u8]) -> Vec<u8> {
        [id, &(0x0100_0000_0000_0000 | data.len() as u64).to_be_bytes(), data].concat()
    }
    let number = |id: &[u8], v: u32| element(id, &v.to_be_bytes());
    const UNKNOWN: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
    const SIDE: usize = 64;

    let mut encoder = Encoder::new().unwrap();
    let (mut parameters, mut pictures) = (Vec::new(), Vec::new());
    for &level in levels {
        let (y, c) = (vec![level; SIDE * SIDE], vec![128; SIDE * SIDE / 4]);
        let slices = YUVSlices::new((&y, &c, &c), (SIDE, SIDE), (SIDE, SIDE / 2, SIDE / 2));
        let stream = encoder.encode(&slices).unwrap().to_vec();
        // Start codes become lengths; the parameter sets (7, 8) go to the header.
        let mut picture = Vec::new();
        for nal in split_nals(&stream) {
            match nal[0] & 31 {
                7 | 8 => parameters.push(nal.to_vec()),
                _ => picture.extend([&(nal.len() as u32).to_be_bytes(), nal].concat()),
            }
        }
        pictures.push(picture);
    }
    let (sps, pps) = (&parameters[0], &parameters[1]);
    let avcc = [
        &[1, sps[1], sps[2], sps[3], 0xFF, 0xE1],
        (sps.len() as u16).to_be_bytes().as_slice(),
        sps,
        &[1],
        &(pps.len() as u16).to_be_bytes(),
        pps,
    ]
    .concat();
    let size = [number(&[0xB0], SIDE as u32), number(&[0xBA], SIDE as u32)].concat();
    let video = [
        number(&[0xD7], 1),
        number(&[0x73, 0xC5], 1),
        number(&[0x83], 1),
        element(&[0x86], b"V_MPEG4/ISO/AVC"),
        element(&[0x63, 0xA2], &avcc),
        element(&[0xE0], &size),
    ]
    .concat();
    let format = [element(&[0xB5], &48_000f32.to_be_bytes()), number(&[0x9F], 2)].concat();
    let audio = [
        number(&[0xD7], 2),
        number(&[0x73, 0xC5], 2),
        number(&[0x83], 2),
        element(&[0x86], b"A_AAC"),
        // AAC-LC, 48 kHz, stereo.
        element(&[0x63, 0xA2], &[0x11, 0x90]),
        element(&[0xE1], &format),
    ]
    .concat();
    let mut tracks = element(&[0xAE], &video);
    if sound {
        tracks.extend(element(&[0xAE], &audio));
    }
    let mut info = [
        number(&[0x2A, 0xD7, 0xB1], 1_000_000),
        element(&[0x4D, 0x80], b"test"),
        element(&[0x57, 0x41], b"test"),
    ]
    .concat();
    if let Some(ms) = duration {
        info.extend(element(&[0x44, 0x89], &ms.to_be_bytes()));
    }
    let ebml = [
        number(&[0x42, 0x86], 1),
        number(&[0x42, 0xF7], 1),
        number(&[0x42, 0xF2], 4),
        number(&[0x42, 0xF3], 8),
        element(&[0x42, 0x82], b"matroska"),
        number(&[0x42, 0x87], 4),
        number(&[0x42, 0x85], 2),
    ]
    .concat();
    let mut out = element(&[0x1A, 0x45, 0xDF, 0xA3], &ebml);
    out.extend([&[0x18, 0x53, 0x80, 0x67], UNKNOWN.as_slice()].concat());
    out.extend(element(&[0x15, 0x49, 0xA9, 0x66], &info));
    out.extend(element(&[0x16, 0x54, 0xAE, 0x6B], &tracks));
    for (i, picture) in pictures.iter().enumerate() {
        out.extend([&[0x1F, 0x43, 0xB6, 0x75], UNKNOWN.as_slice()].concat());
        out.extend(number(&[0xE7], i as u32 * 100));
        // Track number, time within the cluster, keyframe or not.
        out.extend(element(&[0xA3], &[&[0x81, 0, 0, if i == 0 { 0x80 } else { 0 }], picture.as_slice()].concat()));
        // A block of AAC is 1024 samples, and these six bytes are a silent one.
        for at in (0..).map(|n| n * 1024 / 48).skip_while(|at| *at < i * 100).take_while(|at| sound && *at < i * 100 + 100) {
            let block = [0x82, 0, (at - i * 100) as u8, 0x80, 0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];
            out.extend(element(&[0xA3], &block));
        }
    }
    out
}

/// The NAL units of an Annex B stream.
fn split_nals(stream: &[u8]) -> Vec<&[u8]> {
    let starts: Vec<usize> = (0..stream.len().saturating_sub(3)).filter(|&i| stream[i..i + 3] == [0, 0, 1]).collect();
    let ends = starts.iter().skip(1).copied().chain([stream.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(&s, e)| {
            let nal = &stream[s + 3..e];
            &nal[..nal.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1)]
        })
        .collect()
}

#[test]
fn recordings_without_an_index_can_be_seeked_and_replayed() {
    let _one = one_at_a_time();
    let levels: Vec<u8> = (0..20).map(|i| 50 + i * 9).collect();
    for (i, (duration, sound)) in [(Some(2000.0), false), (None, false), (None, true)].into_iter().enumerate() {
        let t = Temp::with(&format!("recorded-{i}.mkv"), &mkv_without_index(&levels, duration, sound));
        let info = probe(&t.0).unwrap();
        assert_eq!((info.width, info.height, info.has_audio), (64, 64, sound));
        assert_eq!(info.duration.is_zero(), duration.is_none());
        let (w, h, _) = poster(&t.0, 64).unwrap();
        assert_eq!((w, h), (64, 64));

        for mut r in both(&t.0, 64) {
            // This file must be one that Windows won't seek in, or it tests nothing.
            // SAFETY: as in `seek`.
            let moved = unsafe { r.inner.reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(0i64)) };
            assert!(moved.is_err(), "the fixture has an index after all");
            for _ in 0..2 {
                // Forward, back, to the start, and again once everything was played.
                for (to, at) in [(1250, 1200), (430, 400), (0, 0)] {
                    r.seek(Duration::from_millis(to)).unwrap();
                    let (got, frame) = first_picture(&mut r);
                    assert!((ms(got) - at).abs() <= 2, "seeking to {to} showed the picture at {got:?}");
                    let (want, luma) = (levels[at as usize / 100], frame.y[64 * 32 + 32]);
                    assert!(luma.abs_diff(want) <= 4, "luma {luma} instead of {want} at {to}");
                }
                let mut left = 0;
                while let Some(s) = r.next().unwrap() {
                    left += matches!(s, ClipSample::Video { .. }) as usize;
                }
                assert_eq!(left, 19);
            }
            if sound {
                r.seek(Duration::from_millis(730)).unwrap();
                let at = loop {
                    match r.read_audio().unwrap() {
                        ClipRead::Sample(ClipSample::Audio { at, .. }) => break at,
                        ClipRead::End => panic!("no sound"),
                        _ => {}
                    }
                };
                assert!((ms(at) - 730).abs() <= 2, "sound from {at:?}");
            }
            // Moving to the CPU seeks too.
            r.seek(Duration::from_millis(900)).unwrap();
            r.inner.restart_on_cpu().unwrap();
            assert!((ms(first_picture(&mut r).0) - 900).abs() <= 2);
        }
    }
}

#[test]
fn colors_are_read_as_the_file_says() {
    let _one = one_at_a_time();
    let full = |c: YuvColor| YuvColor { full_range: true, ..c };
    for (i, color) in
        [YuvColor::BT709, YuvColor::BT601, full(YuvColor::BT709), full(YuvColor::BT601)].into_iter().enumerate()
    {
        let t = Temp::new(&format!("tagged-{i}.mp4"));
        write_tagged_mp4(&t.0, 640, 368, color).unwrap();
        for side in [640, 320] {
            for mut r in both(&t.0, side) {
                let got = corners(&first_picture(&mut r).1);
                for (got, want) in got.into_iter().zip([RED, GREEN, WHITE, BLUE]) {
                    assert!(close(got, want), "{got:?} instead of {want:?} from {color:?} at {side}");
                }
            }
        }
    }
}

#[test]
fn plays_odd_sizes_and_any_file_name() {
    let _one = one_at_a_time();
    let t = Temp::with("100% vídeo #1", &avi(33, 21, 10, &[RED; 5], true));
    let info = probe(&t.0).unwrap();
    assert_eq!((info.width, info.height, info.has_audio), (33, 21, true));
    assert_eq!(ms(info.duration), 500);
    for mut r in both(&t.0, 1920) {
        let (_, f) = first_picture(&mut r);
        assert_eq!((f.width, f.height), (32, 20));
        for c in corners(&f) {
            assert!(close(c, RED), "{c:?}");
        }
    }
}

#[test]
fn poster_skips_a_black_start() {
    let _one = one_at_a_time();
    let mut frames = vec![[0; 3]; 15];
    frames.extend([GREEN; 15]);
    let t = Temp::with("fade.avi", &avi(64, 48, 10, &frames, false));
    let (w, h, rgba) = poster(&t.0, 32).unwrap();
    assert_eq!((w, h, rgba.len()), (32, 24, 32 * 24 * 4));
    assert!(close([rgba[0], rgba[1], rgba[2]], GREEN), "{:?}", &rgba[..3]);
    // All black still gives a picture.
    let t = Temp::with("black.avi", &avi(64, 48, 10, &[[0; 3]; 3], false));
    assert!(poster(&t.0, 32).is_ok());
}

/// Read a whole file, whatever it is. Errors are fine; panics and hangs are not.
fn read_all(path: &Path) -> Result<usize> {
    let mut r = ClipReader::open(path, 320)?;
    let mut n = 0;
    while r.next()?.is_some() {
        n += 1;
        if n == 5 {
            r.seek(Duration::from_millis(100))?;
        }
        assert!(n < 1000, "never ends");
    }
    Ok(n)
}

#[test]
fn damaged_files_fail_without_panicking() {
    let _one = one_at_a_time();
    assert!(probe(Path::new("Z:/no such file.mp4")).is_err());
    let junk = Temp::with("junk.mp4", &[&[0, 0, 0, 0x18], b"ftypisom".as_slice(), &[0xA5; 5000]].concat());
    assert!(probe(&junk.0).is_err() && poster(&junk.0, 320).is_err());
    let playlist = Temp::with("list.mp4", b"#EXTM3U\nhttp://example.com/a.ts\n");
    assert_eq!(probe(&playlist.0).unwrap_err().to_string(), "This isn't a video call-app can play");

    let mut files = vec![avi(64, 48, 10, &[RED; 10], true)];
    if let Some(t) = mp4("whole.mp4", 320, 240, &steady(20, |_| quadrants(320, 240)), true) {
        files.push(std::fs::read(&t.0).unwrap());
    }
    for (f, whole) in files.iter().enumerate() {
        for (i, tenths) in [1, 5, 9].into_iter().enumerate() {
            let t = Temp::with(&format!("cut-{f}-{i}"), &whole[..whole.len() * tenths / 10]);
            let _ = read_all(&t.0);
            let _ = poster(&t.0, 320);
        }
        // Flipped bytes all over, always the same ones.
        for seed in 1..6u32 {
            let mut bytes = whole.clone();
            let mut x = seed.wrapping_mul(0x9E37_79B9);
            for _ in 0..40 {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let i = 64 + x as usize % (bytes.len() - 64);
                bytes[i] ^= (x >> 24) as u8 | 1;
            }
            let t = Temp::with(&format!("flipped-{f}-{seed}"), &bytes);
            let _ = read_all(&t.0);
        }
    }
}

#[test]
fn undecodable_codec_is_named() {
    let t = mf::startup().and_then(|()| video_type(&MFVideoFormat_NV12)).unwrap();
    let e = windows::core::Error::from(MF_E_TOPO_CODEC_NOT_FOUND);
    // SAFETY: plain attribute setters.
    unsafe { t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_HEVC) }.unwrap();
    assert!(undecodable(&t, &e).to_string().contains("HEVC Video Extensions"));
    // SAFETY: as above.
    unsafe { t.SetGUID(&MF_MT_SUBTYPE, &GUID::from_u128(0x34504D46_0000_0010_8000_00aa00389b71)) }.unwrap();
    assert!(undecodable(&t, &e).to_string().contains("(FMP4)"));
}

#[test]
fn rotation_handles_odd_planes() {
    // 3×2, luma numbered row by row; 2×1 chroma pairs.
    let f = DecodedFrame { width: 3, height: 2, y: vec![1, 2, 3, 4, 5, 6], uv: vec![1, 2, 3, 4] };
    let r = rotate(f.clone(), 90);
    assert_eq!((r.width, r.height, r.y, r.uv), (2, 3, vec![4, 1, 5, 2, 6, 3], vec![1, 2, 3, 4]));
    let r = rotate(f.clone(), 180);
    assert_eq!((r.width, r.height, r.y, r.uv), (3, 2, vec![6, 5, 4, 3, 2, 1], vec![3, 4, 1, 2]));
    let r = rotate(f, 270);
    assert_eq!((r.width, r.height, r.y, r.uv), (2, 3, vec![3, 6, 2, 5, 1, 4], vec![3, 4, 1, 2]));
}
