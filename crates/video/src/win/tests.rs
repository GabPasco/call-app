//! GPU pipeline tests on the real hardware: BGRA texture → video processor → hardware
//! encoder → Media Foundation decoder. They skip (pass) when a required hardware
//! encoder or Media Foundation decoder isn't available, e.g. CI VMs or machines
//! without the optional HEVC/AV1 Video Extensions.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use call_proto::VideoCodec;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use super::d3d::Device;
use super::decoder::MfDecoder;
use super::encoder::{Encoded, HwEncoder};
use super::vp::Converter;
use crate::EncodedFrame;
use crate::decoder::{DecodeState, DecoderChoice, Outcome, ReceiverInner, new_decoder};
use crate::quality::scene::{Canvas, SceneKind};
use crate::quality::sim::{self, SimConfig, SimEncoder, Source};
use crate::watchdog::{Step, StepCell};

const W: u32 = 640;
const H: u32 = 360;

/// Smooth moving gradient, BGRA.
fn gradient(w: u32, h: u32, t: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let b = (x * 255 / w) as u8;
            let g = (y * 255 / h) as u8;
            let r = (((x * 255 / w + y * 255 / h) / 2 + t * 3) % 256) as u8;
            v.extend_from_slice(&[b, g, r, 255]);
        }
    }
    v
}

fn bgra_texture(dev: &Device, w: u32, h: u32, pixels: &[u8]) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        ..Default::default()
    };
    let data = D3D11_SUBRESOURCE_DATA { pSysMem: pixels.as_ptr().cast(), SysMemPitch: w * 4, SysMemSlicePitch: 0 };
    let mut tex = None;
    // SAFETY: `desc`/`data` describe `pixels`, which outlives the call.
    unsafe { dev.device.CreateTexture2D(&desc, Some(&data), Some(&mut tex)) }.unwrap();
    tex.unwrap()
}

fn mean_abs_diff(rgba: &[u8], bgra: &[u8]) -> f64 {
    let mut sum = 0u64;
    for (d, s) in rgba.as_chunks::<4>().0.iter().zip(bgra.as_chunks::<4>().0) {
        sum += u64::from(d[0].abs_diff(s[2])) + u64::from(d[1].abs_diff(s[1])) + u64::from(d[2].abs_diff(s[0]));
    }
    sum as f64 / (rgba.len() / 4 * 3) as f64
}

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    f()
}

/// Encode `n` frames (the source scaled from `src_w × src_h` to W×H) with the
/// hardware encoder for `codec`, then decode them.
fn roundtrip(codec: VideoCodec, src_w: u32, src_h: u32, n: u32) {
    let Ok(dev) = Device::new() else {
        eprintln!("no D3D11 device: skipping");
        return;
    };
    let mut enc = match HwEncoder::open(&dev, codec, W, H, 60, 6000) {
        Ok(e) if e.codec == codec => e,
        Ok(_) | Err(_) => {
            eprintln!("no hardware {} encoder: skipping", codec.name());
            return;
        }
    };
    eprintln!("{} encoder: {} on {}", codec.name(), enc.name, dev.adapter_name);
    let out: Arc<Mutex<Vec<Encoded>>> = Arc::default();
    let sink = out.clone();
    enc.start(Box::new(move |e| sink.lock().unwrap().push(e)), Box::new(|| {})).unwrap();
    let mut conv = Converter::new(&dev, W, H).unwrap();

    let sources: Vec<Vec<u8>> = (0..n).map(|t| gradient(src_w, src_h, t)).collect();
    for (t, px) in sources.iter().enumerate() {
        let tex = bgra_texture(&dev, src_w, src_h, px);
        conv.convert(&tex, src_w, src_h).unwrap();
        assert!(wait_until(Duration::from_secs(2), || enc.ready()), "encoder never asked for input (frame {t})");
        enc.load(conv.output());
        enc.encode(t as u64 * 16, t == 0, 6000, 60).unwrap();
    }
    assert!(
        wait_until(Duration::from_secs(3), || out.lock().unwrap().len() >= n as usize),
        "only {} of {n} frames came out",
        out.lock().unwrap().len()
    );
    assert!(!enc.failed());
    drop(enc);

    let frames = std::mem::take(&mut *out.lock().unwrap());
    assert!(frames[0].keyframe, "first frame must be a keyframe");
    assert!(frames[1..].iter().all(|f| !f.keyframe), "unexpected keyframes");
    assert!(frames.windows(2).all(|p| p[0].timestamp_ms < p[1].timestamp_ms), "timestamps out of order");
    let bytes: usize = frames.iter().map(|f| f.data.len()).sum();
    eprintln!("{} frames, {bytes} bytes", frames.len());

    if !super::decoder::available(codec) {
        eprintln!("no Media Foundation {} decoder: skipping decode", codec.name());
        return;
    }
    let mut dec = MfDecoder::new(codec).unwrap();
    eprintln!("{} decoder: {}", codec.name(), dec.name);
    let mut decoded = vec![];
    for f in &frames {
        if let Some(d) = dec.decode(&f.data).unwrap() {
            decoded.push(d);
        }
    }
    // Low-latency decoders emit each frame as soon as it's decoded; allow one in flight.
    assert!(decoded.len() + 1 >= frames.len(), "decoded {} of {}", decoded.len(), frames.len());
    let expected_scaled = src_w == W && src_h == H;
    for (t, d) in decoded.iter().enumerate() {
        assert_eq!((d.width, d.height), (W, H), "frame {t}");
        assert_eq!(d.y.len(), (W * H) as usize);
        assert_eq!(d.uv.len(), (W * H / 2) as usize);
        if expected_scaled {
            let err = mean_abs_diff(&d.to_rgba(), &sources[t]);
            assert!(err < 10.0, "frame {t}: mean abs error {err}");
        }
    }
    // Orientation and channels on the last frame: top-left dark blue/green, bottom-right bright.
    let last = decoded.last().unwrap().to_rgba();
    let px = |x: u32, y: u32| &last[((y * W + x) * 4) as usize..][..4];
    assert!(px(4, 4)[1] < 40 && px(4, 4)[2] < 40, "{:?}", px(4, 4));
    assert!(px(W - 5, H - 5)[1] > 210 && px(W - 5, H - 5)[2] > 210, "{:?}", px(W - 5, H - 5));
}

#[test]
fn gpu_h264_roundtrip() {
    roundtrip(VideoCodec::H264, W, H, 30);
}

#[test]
fn gpu_hevc_roundtrip() {
    roundtrip(VideoCodec::Hevc, W, H, 30);
}

#[test]
fn gpu_av1_roundtrip() {
    roundtrip(VideoCodec::Av1, W, H, 30);
}

#[test]
fn gpu_downscale() {
    roundtrip(VideoCodec::H264, 1280, 720, 10);
}

#[test]
fn gpu_repeated_flush_recovery() {
    let Ok(dev) = Device::new() else {
        eprintln!("no D3D11 device: skipping");
        return;
    };
    for codec in [VideoCodec::Hevc, VideoCodec::H264] {
        if !super::decoder::available(codec) {
            eprintln!("no Media Foundation {} decoder: skipping", codec.name());
            continue;
        }
        let mut enc = match HwEncoder::open(&dev, codec, W, H, 60, 4000) {
            Ok(e) if e.codec == codec => e,
            Ok(_) | Err(_) => {
                eprintln!("no hardware {} encoder: skipping", codec.name());
                continue;
            }
        };
        let out: Arc<Mutex<Vec<Encoded>>> = Arc::default();
        let sink = out.clone();
        enc.start(Box::new(move |e| sink.lock().unwrap().push(e)), Box::new(|| {})).unwrap();
        let mut conv = Converter::new(&dev, W, H).unwrap();

        // 60 frames with a forced keyframe every 3 frames (20 flush/recovery cycles).
        const N: usize = 60;
        for t in 0..N {
            let tex = bgra_texture(&dev, W, H, &gradient(W, H, t as u32 * 4));
            conv.convert(&tex, W, H).unwrap();
            assert!(wait_until(Duration::from_secs(2), || enc.ready()), "encoder stalled at frame {t}");
            enc.load(conv.output());
            enc.encode(t as u64 * 16, t % 3 == 0, 4000, 60).unwrap();
        }
        assert!(wait_until(Duration::from_secs(3), || out.lock().unwrap().len() >= N));
        assert!(!enc.failed());
        drop(enc);

        let frames = std::mem::take(&mut *out.lock().unwrap());
        let mut dec = MfDecoder::new(codec).unwrap();
        let mut decoded = 0usize;
        let mut flushes = 0usize;
        for (i, f) in frames.iter().enumerate() {
            // Simulate a dropped delta right before each recovery keyframe by skipping
            // frame `i` (every third frame) and flushing before the next keyframe.
            if i % 3 == 2 {
                continue;
            }
            if i > 0 && f.keyframe {
                dec.flush().unwrap();
                flushes += 1;
            }
            if let Some(d) = dec.decode(&f.data).unwrap() {
                assert_eq!((d.width, d.height), (W, H));
                decoded += 1;
            }
        }
        assert!(flushes >= 10, "{} expected >= 10 flushes, got {flushes}", codec.name());
        assert!(decoded >= flushes, "{} decoded only {decoded} frames across {flushes} flushes", codec.name());
    }
}

#[test]
fn gpu_dynamic_bitrate_and_fps_drop() {
    let Ok(dev) = Device::new() else {
        eprintln!("no D3D11 device: skipping");
        return;
    };
    let mut enc = match HwEncoder::open(&dev, VideoCodec::H264, W, H, 60, 6000) {
        Ok(e) if e.codec == VideoCodec::H264 => e,
        Ok(_) | Err(_) => {
            eprintln!("no hardware H.264 encoder: skipping");
            return;
        }
    };
    let out: Arc<Mutex<Vec<Encoded>>> = Arc::default();
    let sink = out.clone();
    enc.start(Box::new(move |e| sink.lock().unwrap().push(e)), Box::new(|| {})).unwrap();
    let mut conv = Converter::new(&dev, W, H).unwrap();

    // 15 frames at 6000 kbps / 60 fps, then 30 frames dropped to 800 kbps / 30 fps
    // with a forced mid-stream keyframe to exercise dynamic bitrate + VBV tightening.
    let total = 45usize;
    let mut ts_ms = 0u64;
    for t in 0..total {
        let tex = bgra_texture(&dev, W, H, &gradient(W, H, t as u32 * 5));
        conv.convert(&tex, W, H).unwrap();
        assert!(wait_until(Duration::from_secs(2), || enc.ready()), "encoder stalled at frame {t}");
        enc.load(conv.output());
        let (kbps, fps, kf) = if t < 15 { (6000, 60, t == 0) } else { (800, 30, t == 15) };
        enc.encode(ts_ms, kf, kbps, fps).unwrap();
        ts_ms += if t < 15 { 16 } else { 33 };
    }
    assert!(wait_until(Duration::from_secs(3), || out.lock().unwrap().len() >= total));
    assert!(!enc.failed());
    drop(enc);

    let frames = std::mem::take(&mut *out.lock().unwrap());
    assert!(frames[0].keyframe);
    assert!(frames[15].keyframe, "forced mid-stream keyframe must be emitted");
    // Bitrate after the drop (last 20 frames @ 30 fps) should stay well below the initial 6 Mbps.
    let low_bytes: usize = frames[25..].iter().map(|f| f.data.len()).sum();
    let low_kbps = low_bytes as f64 * 8.0 / (20.0 / 30.0) / 1000.0;
    eprintln!("dynamic drop measured bitrate: {low_kbps:.0} kbps (target 800 kbps)");
    assert!(low_kbps < 2500.0, "expected bitrate to drop well below 6000 kbps, got {low_kbps:.0} kbps");
}

#[test]
fn mf_cpu_h264_roundtrip() {
    if !super::decoder::available(VideoCodec::H264) {
        eprintln!("no Media Foundation H.264 decoder: skipping");
        return;
    }
    // Non-16-aligned height (180 -> coded 192) also exercises visible aperture cropping
    // on the linear system-memory fallback path.
    const CW: u32 = 320;
    const CH: u32 = 180;
    const N: u32 = 10;

    let mut enc = crate::encoder::H264Encoder::new(CW, CH, 30, 2000).unwrap();
    let mut yuv = openh264::formats::YUVBuffer::new(CW as usize, CH as usize);
    let sources: Vec<Vec<u8>> = (0..N).map(|t| gradient(CW, CH, t)).collect();
    let encoded: Vec<Vec<u8>> = sources
        .iter()
        .enumerate()
        .map(|(t, px)| {
            crate::convert::bgra_to_i420(px, CW, CH, &mut yuv);
            enc.encode(&yuv, t as u64 * 33).unwrap().unwrap().data
        })
        .collect();

    let mut dec = MfDecoder::new_cpu(VideoCodec::H264).unwrap();
    assert!(!dec.name.contains("(DXVA"), "expected CPU decoder, got {}", dec.name);
    let mut decoded = Vec::new();
    for data in &encoded {
        if let Some(d) = dec.decode(data).unwrap() {
            decoded.push(d);
        }
    }
    assert!(decoded.len() + 1 >= encoded.len(), "decoded {} of {}", decoded.len(), encoded.len());
    for (t, d) in decoded.iter().enumerate() {
        assert_eq!((d.width, d.height), (CW, CH), "frame {t}");
        let err = mean_abs_diff(&d.to_rgba(), &sources[t]);
        assert!(err < 8.0, "frame {t}: mean abs error {err}");
    }
}

#[test]
fn probe() {
    let found = super::share::probe_encoders();
    eprintln!("hardware encoders: {found:?}");
    eprintln!("decoders: {:?}", crate::decodable_codecs());
}

/// Throughput at a game-streaming size: how fast the hardware encoder takes frames,
/// and how long each decode (including the copy back to system memory) takes.
/// `cargo test -p call-video --release bench_1440p -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_1440p() {
    const BW: u32 = 2560;
    const BH: u32 = 1440;
    const N: u32 = 240;
    let dev = Device::new().unwrap();
    // Two alternating sources: the encoder sees full-frame motion every frame.
    let textures: Vec<_> = (0..2).map(|t| bgra_texture(&dev, BW, BH, &gradient(BW, BH, t * 40))).collect();
    for codec in VideoCodec::PREFERENCE {
        let Ok(mut enc) = HwEncoder::open(&dev, codec, BW, BH, 240, 40_000) else { continue };
        if enc.codec != codec {
            continue;
        }
        let out: Arc<Mutex<Vec<(Instant, Encoded)>>> = Arc::default();
        let sink = out.clone();
        enc.start(Box::new(move |e| sink.lock().unwrap().push((Instant::now(), e))), Box::new(|| {})).unwrap();
        let mut conv = Converter::new(&dev, BW, BH).unwrap();
        let mut submitted = Vec::new();
        let start = Instant::now();
        for t in 0..N {
            conv.convert(&textures[t as usize % 2], BW, BH).unwrap();
            assert!(wait_until(Duration::from_secs(2), || enc.ready()));
            enc.load(conv.output());
            submitted.push(Instant::now());
            enc.encode(u64::from(t) * 4, t == 0, 40_000, 240).unwrap();
        }
        assert!(wait_until(Duration::from_secs(5), || out.lock().unwrap().len() >= N as usize));
        let elapsed = start.elapsed().as_secs_f64();
        drop(enc);
        let frames = std::mem::take(&mut *out.lock().unwrap());
        let mut latency: Vec<f64> =
            frames.iter().zip(&submitted).map(|((done, _), sub)| (*done - *sub).as_secs_f64() * 1000.0).collect();
        latency.sort_by(f64::total_cmp);
        let bytes: usize = frames.iter().map(|(_, f)| f.data.len()).sum();

        if !super::decoder::available(codec) {
            eprintln!(
                "{:>5} {BW}x{BH}: encode {:.0} fps max, submit→output p50 {:.2} ms p99 {:.2} ms, {:.1} Mbit/s at 240 fps | \
                 no Media Foundation decoder",
                codec.name(),
                f64::from(N) / elapsed,
                latency[latency.len() / 2],
                latency[latency.len() * 99 / 100],
                bytes as f64 * 8.0 / (f64::from(N) / 240.0) / 1e6,
            );
            continue;
        }
        let mut dec = MfDecoder::new(codec).unwrap();
        let mut times = Vec::new();
        let mut decoded = 0;
        for (_, f) in &frames {
            let t0 = Instant::now();
            if dec.decode(&f.data).unwrap().is_some() {
                decoded += 1;
            }
            times.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(f64::total_cmp);
        eprintln!(
            "{:>5} {BW}x{BH}: encode {:.0} fps max, submit→output p50 {:.2} ms p99 {:.2} ms, {:.1} Mbit/s at 240 fps | \
             decode ({}) p50 {:.2} ms p99 {:.2} ms, {decoded}/{} out",
            codec.name(),
            f64::from(N) / elapsed,
            latency[latency.len() / 2],
            latency[latency.len() * 99 / 100],
            bytes as f64 * 8.0 / (f64::from(N) / 240.0) / 1e6,
            dec.name,
            times[times.len() / 2],
            times[times.len() * 99 / 100],
            frames.len(),
        );
    }
}

/// The hardware sending path for the quality harness (`crate::quality`): the video
/// processor and a hardware encoder, one picture at a time. Each encode waits for its
/// output, so the simulated clock stays in step with the encoder.
struct HardwareShare {
    dev: Device,
    enc: HwEncoder,
    conv: Converter,
    out: Arc<Mutex<VecDeque<Encoded>>>,
    width: u32,
    height: u32,
}

impl HardwareShare {
    fn open(codec: VideoCodec, width: u32, height: u32, fps: u32, kbps: u32) -> Option<Self> {
        let dev = Device::new().ok()?;
        let mut enc = HwEncoder::open(&dev, codec, width, height, fps, kbps).ok().filter(|e| e.codec == codec)?;
        let out: Arc<Mutex<VecDeque<Encoded>>> = Arc::default();
        let sink = out.clone();
        enc.start(Box::new(move |e| sink.lock().unwrap().push_back(e)), Box::new(|| {})).ok()?;
        let conv = Converter::new(&dev, width, height).ok()?;
        Some(Self { dev, enc, conv, out, width, height })
    }
}

impl SimEncoder for HardwareShare {
    fn label(&self) -> String {
        self.enc.name.clone()
    }

    fn codec(&self) -> VideoCodec {
        self.enc.codec
    }

    fn encode(
        &mut self,
        src: &Source,
        ts_ms: u64,
        keyframe: bool,
        new_picture: bool,
        kbps: u32,
        fps: u32,
    ) -> Option<(Vec<u8>, bool)> {
        assert!(wait_until(Duration::from_secs(2), || self.enc.ready()), "encoder never asked for input");
        // A repeat re-encodes the loaded picture, as the share worker does.
        if new_picture || !self.enc.has_picture() {
            let tex = bgra_texture(&self.dev, self.width, self.height, &src.bgra.px);
            self.conv.convert(&tex, self.width, self.height).expect("convert");
            self.enc.load(self.conv.output());
        }
        self.enc.encode(ts_ms, keyframe, kbps, fps).expect("encode");
        assert!(!self.enc.failed(), "encoder failed");
        if !wait_until(Duration::from_secs(2), || !self.out.lock().unwrap().is_empty()) {
            return None;
        }
        self.out.lock().unwrap().pop_front().map(|e| (e.data, e.keyframe))
    }
}

/// On the CPU, Windows' HEVC decoder accepts 4K and then never returns a picture.
#[test]
fn hevc_4k_survives_the_cpu_fallback() {
    let (codec, w, h) = (VideoCodec::Hevc, 3840, 2160);
    let Some(mut share) = HardwareShare::open(codec, w, h, 30, 4000) else {
        eprintln!("no hardware 4K HEVC encoder: skipping");
        return;
    };
    if !MfDecoder::new(codec).is_ok_and(|d| d.name.contains("(DXVA")) {
        eprintln!("no hardware HEVC decoder: skipping");
        return;
    }
    let yuv = openh264::formats::YUVBuffer::new(w as usize, h as usize);
    let mut src = Source { bgra: Canvas::new(w, h, [0, 0, 0]), yuv };
    let mut st = DecodeState::new().unwrap();
    st.avoid_hardware(codec);
    let (t0, mut keyframe, mut shown) = (Instant::now(), true, 0);
    for id in 0..40 {
        src.bgra.px.fill(id as u8 * 6);
        let ts = u64::from(id) * 33;
        let (data, keyframe_sent) = share.encode(&src, ts, keyframe, true, 4000, 30).expect("encoded");
        let f = EncodedFrame { frame_id: id, timestamp_ms: ts as u32, keyframe: keyframe_sent, codec, data };
        let out = st.handle(&f, t0 + Duration::from_millis(ts));
        shown += out.iter().filter(|o| matches!(o, Outcome::Decoded(_))).count();
        keyframe = out.iter().any(|o| matches!(o, Outcome::NeedKeyframe));
    }
    eprintln!("{shown} of 40 pictures, at the end from {:?}", st.decoder_name());
    assert!(shown >= 20, "only {shown} pictures");
}

/// Or the log would name the wrong step when a driver call hangs.
#[test]
fn decoders_tell_how_far_they_are() {
    if !super::decoder::available(VideoCodec::H264) {
        eprintln!("no Media Foundation H.264 decoder: skipping");
        return;
    }
    let yuv = openh264::formats::YUVBuffer::new(W as usize, H as usize);
    for prefer_cpu in [false, true] {
        let mut enc = crate::encoder::H264Encoder::new(W, H, 30, 2000).unwrap();
        let step = StepCell::default();
        let mut d = new_decoder(VideoCodec::H264, DecoderChoice::Auto, prefer_cpu, &step).unwrap();
        for t in 0..3 {
            step.set(Step::Open);
            d.decode(&enc.encode(&yuv, t * 33).unwrap().unwrap().data).unwrap();
            assert_ne!(step.get(), Step::Open, "{}", d.name());
        }
    }
}

/// The viewer's decoder moves from the CPU back to the GPU without a hitch.
#[test]
fn the_gpu_takes_over_from_the_cpu_unnoticed() {
    const FRAME: Duration = Duration::from_millis(16);
    let (w, h) = (1280, 720);
    let open = |codec| HardwareShare::open(codec, w, h, 60, 1200);
    let Some(mut share) = [VideoCodec::Hevc, VideoCodec::H264].into_iter().find_map(open) else {
        eprintln!("no hardware encoder: skipping");
        return;
    };
    let codec = share.codec();
    if !MfDecoder::new(codec).is_ok_and(|d| d.name.contains("(DXVA")) {
        eprintln!("no hardware decoder: skipping");
        return;
    }
    let shown: Arc<Mutex<Vec<Instant>>> = Arc::default();
    let shown2 = shown.clone();
    let (ktx, need_keyframe) = std::sync::mpsc::channel();
    let rx = ReceiverInner::start(
        Box::new(move |_| shown2.lock().unwrap().push(Instant::now())),
        Box::new(move || {
            let _ = ktx.send(());
        }),
    );
    rx.avoid_hardware(codec);
    rx.retry_gpu_after(Duration::from_millis(500));

    let yuv = openh264::formats::YUVBuffer::new(w as usize, h as usize);
    let mut src = Source { bgra: Canvas::new(w, h, [0, 0, 0]), yuv };
    let (start, mut id, mut moved_at) = (Instant::now(), 0u32, None);
    let mut first = None;
    while moved_at.is_none_or(|at| id < at + 60) {
        assert!(start.elapsed() < Duration::from_secs(20), "still on {first:?}");
        let keyframe = id == 0 || need_keyframe.try_iter().count() > 0;
        src.bgra.px.fill(id as u8);
        let ts = u64::from(id) * 16;
        let (data, keyframe) = share.encode(&src, ts, keyframe, true, 1200, 60).expect("encoded");
        rx.push(EncodedFrame { frame_id: id, timestamp_ms: ts as u32, keyframe, codec, data });
        id += 1;
        std::thread::sleep((start + FRAME * id).saturating_duration_since(Instant::now()));
        let name = rx.stats().decoder_name;
        if moved_at.is_none() && name.as_ref().is_some_and(|n| n.contains("(DXVA")) {
            assert!(first.is_some(), "never was on the CPU");
            moved_at = Some(id);
        }
        first = first.or(name);
    }
    let st = rx.stats();
    let shown = shown.lock().unwrap();
    let gap = shown.windows(2).map(|p| p[1] - p[0]).max().unwrap_or_default();
    eprintln!(
        "{first:?} -> {:?} at frame {moved_at:?}; {} of {id} shown, longest gap {gap:?}, {st:?}",
        st.decoder_name,
        shown.len()
    );
    assert!(shown.len() as u32 + 4 >= id, "only {} of {id} pictures", shown.len());
    assert_eq!((st.decode_errors, st.decoder_stalls), (0, 0));
}

/// The quality harness through every hardware encoder present (AV1, HEVC, H.264) and
/// the platform decoders. Same axes and variants as `quality_matrix`, e.g.
/// `$env:QUALITY_SCENES = "video,editor-pages"; $env:QUALITY_SIZES = "1920x1080"`.
#[test]
#[ignore = "prints the hardware share quality matrix; needs a GPU"]
fn hardware_share_quality() {
    let (scenes, sizes, fpss) = crate::quality::matrix_axes();
    let variants =
        crate::quality::env_list("QUALITY_VARIANTS").unwrap_or_else(|| vec!["legacy".into(), "default".into()]);
    println!("{}", sim::Report::header());
    'codec: for codec in [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264] {
        if !super::decoder::available(codec) {
            eprintln!("no Media Foundation {} decoder: skipping", codec.name());
            continue;
        }
        for &(w, h) in &sizes {
            for &fps in &fpss {
                for &kind in &scenes {
                    for v in &variants {
                        let cfg = crate::quality::variant(SimConfig::capped(kind, w, h, fps), v);
                        let Some(mut hw) = HardwareShare::open(codec, w, h, fps, cfg.start_kbps) else {
                            eprintln!("no hardware {} encoder: skipping", codec.name());
                            continue 'codec;
                        };
                        let mut r = sim::run(&cfg, &mut hw, DecoderChoice::Auto);
                        r.label = format!("{v} {}", codec.name());
                        println!("{}", r.row());
                    }
                }
            }
        }
    }
}

/// Fast check that the hardware path gets through the harness's hardest case (a video
/// playing, under the call cap) without stalling: most pictures shown, none of the
/// keyframe churn the harness found before its fixes.
#[test]
fn hardware_share_keeps_video_moving_under_the_cap() {
    let Some(mut hw) = HardwareShare::open(VideoCodec::H264, 960, 540, 30, 1300) else {
        eprintln!("no hardware H.264 encoder: skipping");
        return;
    };
    if !super::decoder::available(VideoCodec::H264) {
        eprintln!("no Media Foundation H.264 decoder: skipping");
        return;
    }
    let r = sim::run(&SimConfig::capped(SceneKind::Video, 960, 540, 30), &mut hw, DecoderChoice::Auto);
    println!("{}\n{}", sim::Report::header(), r.row());
    // Loose bounds: encoders and decoders that hold a frame shift the scoring by one
    // picture.
    assert!(r.shown_ratio > 0.5, "{r:?}");
    assert!(r.keyframe_requests <= 2, "{r:?}");
    assert!(r.psnr > 25.0, "{r:?}");
}
