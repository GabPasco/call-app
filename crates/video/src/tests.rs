//! Encoder/decoder pipeline tests with synthetic frames (no screen capture).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use openh264::formats::YUVBuffer;

use crate::convert::bgra_to_i420;
use crate::decoder::{
    DXVA_FALLBACK_FAILURES, DecodeState, DecoderChoice, FrameDecoder, KEYFRAME_REQUEST_INTERVAL,
    MAX_EMPTY_DECODES, Outcome, REORDER_WAIT, ReceiverInner, STALE_RESYNC_THRESHOLD,
};
use crate::encoder::H264Encoder;
use crate::sharer::{IDLE_REPEAT, KEYFRAME_REQUEST_SLACK, Pipeline, REFINE};
use crate::{DecodedFrame, EncodedFrame, VideoCodec, VideoReceiver};

const W: u32 = 320;
const H: u32 = 180;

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

/// Encode `n` gradient frames directly (no threads).
fn encode_frames(n: u32) -> Vec<EncodedFrame> {
    let mut enc = H264Encoder::new(W, H, 30, 2000).unwrap();
    let mut yuv = YUVBuffer::new(W as usize, H as usize);
    let mut out = vec![];
    for t in 0..n {
        bgra_to_i420(&gradient(W, H, t), W, H, &mut yuv);
        if let Some(e) = enc.encode(&yuv, t as u64 * 33).unwrap() {
            out.push(EncodedFrame {
                frame_id: out.len() as u32,
                timestamp_ms: t * 33,
                keyframe: e.keyframe,
                data: e.data,
                codec: VideoCodec::H264,
            });
        }
    }
    out
}

/// Mean absolute difference between decoded RGBA and source BGRA (RGB channels).
fn mean_abs_diff(rgba: &[u8], bgra: &[u8]) -> f64 {
    let mut sum = 0u64;
    for (d, s) in rgba.as_chunks::<4>().0.iter().zip(bgra.as_chunks::<4>().0) {
        sum += d[0].abs_diff(s[2]) as u64 + d[1].abs_diff(s[1]) as u64 + d[2].abs_diff(s[0]) as u64;
    }
    sum as f64 / (rgba.len() / 4 * 3) as f64
}

fn decode_all(state: &mut DecodeState, frames: &[EncodedFrame]) -> Vec<DecodedFrame> {
    let now = Instant::now();
    frames.iter().flat_map(|f| state.handle(f, now)).filter_map(decoded).collect()
}

fn decoded(o: Outcome) -> Option<DecodedFrame> {
    match o {
        Outcome::Decoded(d) => Some(d),
        Outcome::NeedKeyframe => None,
    }
}

fn n_decoded(o: &[Outcome]) -> usize {
    o.iter().filter(|o| matches!(o, Outcome::Decoded(_))).count()
}

fn asks_keyframe(o: &[Outcome]) -> bool {
    o.iter().any(|o| matches!(o, Outcome::NeedKeyframe))
}

/// Encode `n` gradient frames (ids 0..n) with IDRs forced at the given indices (plus 0).
fn encode_with_keyframes(n: u32, keyframes: &[u32]) -> Vec<EncodedFrame> {
    let mut enc = H264Encoder::new(W, H, 30, 2000).unwrap();
    let mut yuv = YUVBuffer::new(W as usize, H as usize);
    (0..n)
        .map(|t| {
            if keyframes.contains(&t) {
                enc.request_keyframe();
            }
            bgra_to_i420(&gradient(W, H, t), W, H, &mut yuv);
            let e = enc.encode(&yuv, t as u64 * 33).unwrap().unwrap();
            EncodedFrame { frame_id: t, timestamp_ms: t * 33, keyframe: e.keyframe, data: e.data, codec: VideoCodec::H264 }
        })
        .collect()
}

#[test]
fn encode_decode_roundtrip() {
    roundtrip(DecoderChoice::Auto);
}

#[test]
fn encode_decode_roundtrip_software() {
    roundtrip(DecoderChoice::Software);
}

fn roundtrip(choice: DecoderChoice) {
    let frames = encode_frames(10);
    assert_eq!(frames.len(), 10);
    assert!(frames[0].keyframe, "first frame must be a keyframe");
    assert!(frames[1..].iter().all(|f| !f.keyframe), "no periodic keyframes");

    let mut st = DecodeState::with_choice(choice).unwrap();
    let decoded = decode_all(&mut st, &frames);
    assert_eq!(decoded.len(), 10);
    for (t, d) in decoded.iter().enumerate() {
        assert_eq!((d.width, d.height), (W, H));
        assert_eq!(d.to_rgba().len(), (W * H * 4) as usize);
        let err = mean_abs_diff(&d.to_rgba(), &gradient(W, H, t as u32));
        assert!(err < 8.0, "frame {t}: mean abs error {err}");
        assert!(d.to_rgba().as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    }
    // Spot check orientation/channels: top-left is dark blue/green, bottom-right bright.
    let last = &decoded[9].to_rgba();
    let px = |x: u32, y: u32| &last[((y * W + x) * 4) as usize..][..4];
    assert!(px(2, 2)[1] < 30 && px(2, 2)[2] < 30, "{:?}", px(2, 2));
    assert!(px(W - 3, H - 3)[1] > 220 && px(W - 3, H - 3)[2] > 220, "{:?}", px(W - 3, H - 3));
}

#[test]
fn encoder_request_keyframe() {
    let mut enc = H264Encoder::new(W, H, 30, 1000).unwrap();
    let mut yuv = YUVBuffer::new(W as usize, H as usize);
    let mut kinds = vec![];
    for t in 0..8 {
        if t == 5 {
            enc.request_keyframe();
        }
        bgra_to_i420(&gradient(W, H, t), W, H, &mut yuv);
        kinds.push(enc.encode(&yuv, t as u64 * 33).unwrap().unwrap().keyframe);
    }
    assert_eq!(kinds, [true, false, false, false, false, true, false, false]);
}

#[test]
fn encoder_live_bitrate_change() {
    // Moving gradient plus mild noise, so the size is bitrate-bound.
    let noisy = |t: u32| -> Vec<u8> {
        let mut s = 0x1234_5678u32 ^ t.wrapping_mul(0x9E37_79B9);
        let mut v = gradient(W, H, t * 5);
        for (i, b) in v.iter_mut().enumerate() {
            if i % 4 != 3 {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                *b = b.saturating_add((s % 64) as u8);
            }
        }
        v
    };
    let mut enc = H264Encoder::new(W, H, 30, 3000).unwrap();
    let mut yuv = YUVBuffer::new(W as usize, H as usize);
    let mut bytes = |enc: &mut H264Encoder, range: std::ops::Range<u32>| -> usize {
        range
            .filter_map(|t| {
                bgra_to_i420(&noisy(t), W, H, &mut yuv);
                enc.encode(&yuv, t as u64 * 33).unwrap()
            })
            .filter(|e| e.data.len() < 1_000_000)
            .map(|e| e.data.len())
            .sum()
    };
    bytes(&mut enc, 0..5); // skip the initial keyframe
    let high = bytes(&mut enc, 5..35);
    enc.set_bitrate_kbps(300);
    enc.set_fps(25);
    bytes(&mut enc, 30..45); // let rate control settle
    let low = bytes(&mut enc, 45..75);
    eprintln!("high {high} B, low {low} B");
    assert!(low * 2 < high, "high {high} B, low {low} B");
    enc.set_bitrate_kbps(4000);
    let back = bytes(&mut enc, 75..105);
    eprintln!("back {back} B");
    assert!(back * 2 > high && back > low * 2, "low {low} B, back up {back} B");
}

#[test]
fn lasting_gap_requests_keyframe() {
    let frames = encode_with_keyframes(6, &[5]);
    assert!(frames[0].keyframe && frames[5].keyframe && !frames[2].keyframe);

    let mut st = DecodeState::new().unwrap();
    let t0 = Instant::now();
    let ms = |n| t0 + Duration::from_millis(n);
    assert_eq!(n_decoded(&st.handle(&frames[0], t0)), 1);
    assert_eq!(n_decoded(&st.handle(&frames[1], t0)), 1);
    // Frame 2 missing: frame 3 is held and nothing is requested (2 may still be in flight).
    assert!(st.handle(&frames[3], t0).is_empty());
    assert!(st.has_pending());
    assert!(st.tick(ms(100)).is_empty());
    // The gap lasted REORDER_WAIT: now we're stuck.
    assert!(asks_keyframe(&st.tick(t0 + REORDER_WAIT)));
    assert!(!st.has_pending());
    // Waiting for the keyframe: deltas (even the late lost one) aren't decoded.
    assert!(st.handle(&frames[4], ms(200)).is_empty());
    assert!(st.handle(&frames[2], ms(250)).is_empty());
    // Stuck again, but requests are rate limited to one per 500 ms.
    assert!(st.tick(ms(400)).is_empty());
    assert!(st.handle(&frames[4], ms(450)).is_empty());
    assert!(asks_keyframe(&st.tick(t0 + REORDER_WAIT + KEYFRAME_REQUEST_INTERVAL)));
    // The keyframe recovers.
    let out = st.handle(&frames[5], ms(1000));
    let d = out.into_iter().find_map(decoded).expect("keyframe should decode");
    assert!(mean_abs_diff(&d.to_rgba(), &gradient(W, H, 5)) < 8.0);
    assert!(!st.has_pending());
}

#[test]
fn too_far_ahead_requests_keyframe_immediately() {
    let frames = encode_with_keyframes(5, &[]);
    let mut st = DecodeState::new().unwrap();
    let t0 = Instant::now();
    assert_eq!(n_decoded(&st.handle(&frames[0], t0)), 1);
    // Frame 1 missing; 2 and 3 are within MAX_AHEAD and get buffered.
    assert!(st.handle(&frames[2], t0).is_empty());
    assert!(st.handle(&frames[3], t0).is_empty());
    // Frame 4 is three ahead of the next expected (1): give up without waiting.
    assert!(asks_keyframe(&st.handle(&frames[4], t0)));
    assert!(!st.has_pending());
}

#[test]
fn reordered_frames_decode_in_order_without_requests() {
    let frames = encode_with_keyframes(9, &[5]);
    assert!(frames[5].keyframe);
    let mut st = DecodeState::new().unwrap();
    let t0 = Instant::now();
    // Delta 1 overtakes keyframe 0 at stream start, 3 overtakes 2, delta 6 overtakes
    // keyframe 5, plus duplicates/stale frames (2, 5) and 8 before 7.
    let order = [1, 0, 3, 2, 4, 6, 5, 2, 5, 8, 7];
    let mut outs = vec![];
    for (i, id) in order.into_iter().enumerate() {
        outs.extend(st.handle(&frames[id], t0 + Duration::from_millis(10 * i as u64)));
    }
    assert!(!asks_keyframe(&outs), "plain reordering must not request a keyframe");
    let got: Vec<DecodedFrame> = outs.into_iter().filter_map(decoded).collect();
    assert_eq!(got.len(), 9);
    for (t, d) in got.iter().enumerate() {
        let err = mean_abs_diff(&d.to_rgba(), &gradient(W, H, t as u32));
        assert!(err < 8.0, "frame {t} out of order or corrupt: error {err}");
    }
    assert!(!st.has_pending());
}

#[test]
fn newer_keyframe_resets_and_older_frames_are_stale() {
    let frames = encode_with_keyframes(7, &[5]);
    let mut st = DecodeState::new().unwrap();
    let t0 = Instant::now();
    assert_eq!(n_decoded(&st.handle(&frames[0], t0)), 1);
    assert_eq!(n_decoded(&st.handle(&frames[1], t0)), 1);
    // Frames 2..=4 lost; keyframe 5 decodes at once, no request.
    let out = st.handle(&frames[5], t0);
    assert!(!asks_keyframe(&out));
    let d = out.into_iter().find_map(decoded).unwrap();
    assert!(mean_abs_diff(&d.to_rgba(), &gradient(W, H, 5)) < 8.0);
    // Late older frames are discarded silently.
    assert!(st.handle(&frames[3], t0).is_empty());
    assert!(st.handle(&frames[0], t0).is_empty());
    assert!(!st.has_pending());
    assert_eq!(n_decoded(&st.handle(&frames[6], t0)), 1);
}

#[test]
fn frame_ids_wrap() {
    let mut frames = encode_with_keyframes(4, &[]);
    for (i, f) in frames.iter_mut().enumerate() {
        f.frame_id = (u32::MAX - 1).wrapping_add(i as u32); // MAX-1, MAX, 0, 1
    }
    let mut st = DecodeState::new().unwrap();
    let t0 = Instant::now();
    let mut outs = vec![];
    for i in [0, 2, 1, 3, 0] {
        outs.extend(st.handle(&frames[i], t0));
    }
    assert!(!asks_keyframe(&outs));
    assert_eq!(n_decoded(&outs), 4);
}

#[test]
fn starts_waiting_for_keyframe_and_reset() {
    let frames = encode_frames(3);
    let mut st = DecodeState::new().unwrap();
    let t0 = Instant::now();
    // Joined mid-stream: deltas only. No request until the wait has lasted.
    assert!(st.handle(&frames[1], t0).is_empty());
    assert!(asks_keyframe(&st.tick(t0 + REORDER_WAIT)));
    assert_eq!(n_decoded(&st.handle(&frames[0], t0)), 1);
    assert_eq!(n_decoded(&st.handle(&frames[1], t0)), 1);
    st.reset().unwrap();
    // After a reset, more than MAX_AHEAD undecodable deltas also means stuck.
    assert!(st.handle(&frames[1], t0).is_empty());
    assert!(st.handle(&frames[2], t0).is_empty());
    let mut f3 = frames[2].clone();
    f3.frame_id = 3;
    assert!(asks_keyframe(&st.handle(&f3, t0)));
    assert_eq!(n_decoded(&st.handle(&frames[0], t0)), 1);
}

#[test]
fn decode_error_requests_keyframe() {
    let mut st = DecodeState::new().unwrap();
    let garbage =
        EncodedFrame { frame_id: 0, timestamp_ms: 0, keyframe: true, data: vec![0, 0, 0, 1, 0x65, 0xff, 0x00, 0x13, 0x37], codec: VideoCodec::H264 };
    assert_eq!(n_decoded(&st.handle(&garbage, Instant::now())), 0, "garbage decoded");
    // Still recovers from a real keyframe.
    let mut kf = encode_frames(1).remove(0);
    kf.frame_id = 1;
    assert_eq!(n_decoded(&st.handle(&kf, Instant::now())), 1);
}

#[test]
fn video_receiver_thread() {
    let frames = encode_frames(6);
    let (dtx, drx) = mpsc::channel();
    let (ktx, krx) = mpsc::channel();
    let rx = VideoReceiver::start(
        Box::new(move |f: DecodedFrame| dtx.send((f.width, f.height)).unwrap()),
        Box::new(move || ktx.send(()).unwrap()),
    );
    for f in &frames[..3] {
        rx.push(f.clone());
    }
    for _ in 0..3 {
        assert_eq!(drx.recv_timeout(Duration::from_secs(5)).unwrap(), (W, H));
    }
    // Gap: frame 4 without 3.
    rx.push(frames[4].clone());
    krx.recv_timeout(Duration::from_secs(5)).expect("keyframe request on gap");
    rx.push(frames[5].clone());
    assert!(drx.recv_timeout(Duration::from_millis(300)).is_err(), "non-keyframes skipped");

    // Reset: stream restarts from its keyframe.
    rx.reset();
    rx.push(frames[0].clone());
    assert_eq!(drx.recv_timeout(Duration::from_secs(5)).unwrap(), (W, H));

    let st = rx.stats();
    assert_eq!(st.received_frames, 6);
    assert_eq!(st.decoded_frames, 4);
    assert_eq!(st.keyframes_decoded, 2);
    assert!(st.keyframe_requests >= 1);
    assert_eq!((st.width, st.height), (W, H));
    assert_eq!(st.codec, Some(VideoCodec::H264));
    assert!(st.decoder_name.is_some());
    drop(rx); // joins the thread without hanging
}

fn dummy_frame(id: u32, keyframe: bool) -> EncodedFrame {
    EncodedFrame {
        frame_id: id,
        timestamp_ms: id * 16,
        keyframe,
        data: vec![1, 2, 3, 4],
        codec: VideoCodec::Hevc,
    }
}

fn dummy_decoded() -> DecodedFrame {
    DecodedFrame { width: 4, height: 4, y: vec![128; 16], uv: vec![128; 8] }
}

struct MockDecoder {
    name: &'static str,
    hw: bool,
    flushed: bool,
    fail_after_flush: bool,
    fail_always: bool,
    empty_always: bool,
    panic_on_second: bool,
    calls: usize,
}

impl FrameDecoder for MockDecoder {
    fn decode(&mut self, _data: &[u8]) -> anyhow::Result<Option<DecodedFrame>> {
        self.calls += 1;
        if self.panic_on_second && self.calls == 2 {
            panic!("simulated DXVA decoder panic");
        }
        if self.fail_always || (self.fail_after_flush && self.flushed) {
            anyhow::bail!("simulated decoder error");
        }
        if self.empty_always {
            return Ok(None);
        }
        Ok(Some(dummy_decoded()))
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.flushed = true;
        Ok(())
    }

    fn name(&self) -> &str {
        self.name
    }

    fn is_hardware(&self) -> bool {
        self.hw
    }
}

#[test]
fn decode_recreates_on_reset_and_retries_reused_keyframe_error() {
    let created = Arc::new(AtomicUsize::new(0));
    let c2 = created.clone();
    let mut st = DecodeState::with_factory(Box::new(move |_codec, _prefer_cpu| {
        let n = c2.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Box::new(MockDecoder {
            name: "mock-hw",
            hw: true,
            flushed: false,
            fail_after_flush: n == 1,
            fail_always: false,
            empty_always: false,
            panic_on_second: false,
            calls: 0,
        }))
    }));
    let t0 = Instant::now();
    // Initial keyframe creates instance #1.
    assert_eq!(n_decoded(&st.handle(&dummy_frame(0, true), t0)), 1);
    assert_eq!(created.load(Ordering::Relaxed), 1);

    // Out-of-order recovery keyframe flushes instance #1; it errors after flush, so
    // DecodeState recreates instance #2 and decodes the same keyframe right away
    // without counting a frame error or requesting another keyframe.
    let out = st.handle(&dummy_frame(5, true), t0);
    assert_eq!(n_decoded(&out), 1);
    assert!(!asks_keyframe(&out));
    assert_eq!(created.load(Ordering::Relaxed), 2);
    assert_eq!(st.decode_errors, 0);

    // Share reset drops instance #2 instead of reusing it.
    st.reset().unwrap();
    assert!(st.decoder_info().is_none());
    assert_eq!(n_decoded(&st.handle(&dummy_frame(0, true), t0)), 1);
    assert_eq!(created.load(Ordering::Relaxed), 3);
}

#[test]
fn single_bad_keyframe_on_reused_hw_decoder_counts_once_and_stays_hw() {
    struct RejectBad {
        hw: bool,
    }
    impl FrameDecoder for RejectBad {
        fn decode(&mut self, data: &[u8]) -> anyhow::Result<Option<DecodedFrame>> {
            if data == [0xde, 0xad] {
                anyhow::bail!("corrupt bitstream");
            }
            Ok(Some(dummy_decoded()))
        }
        fn reset(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        fn name(&self) -> &str {
            if self.hw { "mock-hw" } else { "mock-cpu" }
        }
        fn is_hardware(&self) -> bool {
            self.hw
        }
    }
    let saw_cpu = Arc::new(AtomicBool::new(false));
    let saw_cpu2 = saw_cpu.clone();
    let mut st = DecodeState::with_factory(Box::new(move |_codec, prefer_cpu| {
        if prefer_cpu {
            saw_cpu2.store(true, Ordering::Relaxed);
        }
        Ok(Box::new(RejectBad { hw: !prefer_cpu }))
    }));

    let t0 = Instant::now();
    assert_eq!(n_decoded(&st.handle(&dummy_frame(0, true), t0)), 1);
    // One corrupt recovery keyframe fails on the reused decoder and on the fresh retry,
    // but must count as only 1 decode error and must NOT switch to CPU (threshold is 2).
    let mut bad = dummy_frame(5, true);
    bad.data = vec![0xde, 0xad];
    let out = st.handle(&bad, t0);
    assert_eq!(n_decoded(&out), 0);
    assert!(asks_keyframe(&out));
    assert_eq!(st.decode_errors, 1);

    // Next valid keyframe still uses hardware.
    assert_eq!(n_decoded(&st.handle(&dummy_frame(6, true), t0 + Duration::from_secs(1))), 1);
    assert!(!saw_cpu.load(Ordering::Relaxed));
    assert_eq!(st.decoder_name(), Some("mock-hw"));
}

#[test]
fn decode_falls_back_to_cpu_after_repeated_hw_failures() {
    let saw_hevc_cpu = Arc::new(AtomicBool::new(false));
    let saw_hevc_hw_after_reset = Arc::new(AtomicBool::new(false));
    let saw_h264_hw = Arc::new(AtomicBool::new(false));
    let saw_hevc_cpu2 = saw_hevc_cpu.clone();
    let saw_hevc_hw2 = saw_hevc_hw_after_reset.clone();
    let saw_h264_hw2 = saw_h264_hw.clone();
    let mut st = DecodeState::with_factory(Box::new(move |codec, prefer_cpu| {
        if codec == VideoCodec::H264 {
            if !prefer_cpu {
                saw_h264_hw2.store(true, Ordering::Relaxed);
            }
            return Ok(Box::new(MockDecoder {
                name: "mock-h264-hw",
                hw: !prefer_cpu,
                flushed: false,
                fail_after_flush: false,
                fail_always: false,
                empty_always: false,
                panic_on_second: false,
                calls: 0,
            }));
        }
        if prefer_cpu {
            saw_hevc_cpu2.store(true, Ordering::Relaxed);
            Ok(Box::new(MockDecoder {
                name: "mock-cpu",
                hw: false,
                flushed: false,
                fail_after_flush: false,
                fail_always: false,
                empty_always: false,
                panic_on_second: false,
                calls: 0,
            }))
        } else {
            if saw_hevc_cpu2.load(Ordering::Relaxed) {
                saw_hevc_hw2.store(true, Ordering::Relaxed);
            }
            Ok(Box::new(MockDecoder {
                name: "mock-hw",
                hw: true,
                flushed: false,
                fail_after_flush: false,
                fail_always: true,
                empty_always: false,
                panic_on_second: false,
                calls: 0,
            }))
        }
    }));

    let t0 = Instant::now();
    for i in 0..DXVA_FALLBACK_FAILURES {
        let out = st.handle(
            &dummy_frame(i, true),
            t0 + Duration::from_secs(u64::from(i)),
        );
        assert_eq!(n_decoded(&out), 0);
        assert!(asks_keyframe(&out));
    }
    assert!(!saw_hevc_cpu.load(Ordering::Relaxed));

    // Next HEVC keyframe opens the CPU fallback and decodes.
    let out = st.handle(
        &dummy_frame(DXVA_FALLBACK_FAILURES, true),
        t0 + Duration::from_secs(10),
    );
    assert_eq!(n_decoded(&out), 1);
    assert!(saw_hevc_cpu.load(Ordering::Relaxed));
    assert_eq!(st.decoder_name(), Some("mock-cpu"));

    // Across a share reset, HEVC stays on CPU (no repeated stall), while a different
    // codec (H.264) still gets hardware decoding.
    st.reset().unwrap();
    assert_eq!(n_decoded(&st.handle(&dummy_frame(0, true), t0 + Duration::from_secs(20))), 1);
    assert!(!saw_hevc_hw_after_reset.load(Ordering::Relaxed));
    assert_eq!(st.decoder_name(), Some("mock-cpu"));

    st.reset().unwrap();
    let mut h264_kf = dummy_frame(0, true);
    h264_kf.codec = VideoCodec::H264;
    assert_eq!(n_decoded(&st.handle(&h264_kf, t0 + Duration::from_secs(30))), 1);
    assert!(saw_h264_hw.load(Ordering::Relaxed));
}

#[test]
fn decode_falls_back_to_cpu_after_repeated_hw_delta_failures() {
    struct FailDeltas {
        hw: bool,
        seen: usize,
    }
    impl FrameDecoder for FailDeltas {
        fn decode(&mut self, _data: &[u8]) -> anyhow::Result<Option<DecodedFrame>> {
            self.seen += 1;
            if self.hw && self.seen > 1 {
                anyhow::bail!("simulated delta error");
            }
            Ok(Some(dummy_decoded()))
        }
        fn reset(&mut self) -> anyhow::Result<()> {
            self.seen = 0;
            Ok(())
        }
        fn name(&self) -> &str {
            if self.hw { "mock-hw" } else { "mock-cpu" }
        }
        fn is_hardware(&self) -> bool {
            self.hw
        }
    }

    let mut st = DecodeState::with_factory(Box::new(|_codec, prefer_cpu| {
        Ok(Box::new(FailDeltas { hw: !prefer_cpu, seen: 0 }))
    }));
    let t0 = Instant::now();
    // Keyframe decodes, delta fails — repeat DXVA_FALLBACK_FAILURES times.
    for cycle in 0..DXVA_FALLBACK_FAILURES {
        let base = cycle * 2;
        let ts = t0 + Duration::from_secs(u64::from(cycle));
        assert_eq!(n_decoded(&st.handle(&dummy_frame(base, true), ts)), 1);
        assert!(asks_keyframe(&st.handle(&dummy_frame(base + 1, false), ts)));
    }
    // Now switched to CPU: both keyframe and delta decode cleanly.
    let base = DXVA_FALLBACK_FAILURES * 2;
    let ts = t0 + Duration::from_secs(10);
    assert_eq!(n_decoded(&st.handle(&dummy_frame(base, true), ts)), 1);
    assert_eq!(n_decoded(&st.handle(&dummy_frame(base + 1, false), ts)), 1);
    assert_eq!(st.decoder_name(), Some("mock-cpu"));
}

#[test]
fn decode_recovers_from_wedged_empty_output() {
    let created = Arc::new(AtomicUsize::new(0));
    let c2 = created.clone();
    let mut st = DecodeState::with_factory(Box::new(move |_codec, _prefer_cpu| {
        let n = c2.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Box::new(MockDecoder {
            name: "mock-hw",
            hw: true,
            flushed: false,
            fail_after_flush: false,
            fail_always: false,
            empty_always: n == 1,
            panic_on_second: false,
            calls: 0,
        }))
    }));
    let t0 = Instant::now();
    for id in 0..(MAX_EMPTY_DECODES - 1) {
        let out = st.handle(&dummy_frame(id, id == 0), t0);
        assert!(out.is_empty(), "frame {id}: {out:?}");
    }
    // The MAX_EMPTY_DECODES-th silent frame triggers error + decoder drop + keyframe request.
    let out = st.handle(&dummy_frame(MAX_EMPTY_DECODES - 1, false), t0);
    assert!(asks_keyframe(&out));
    assert_eq!(st.decode_errors, 1);
    assert!(st.decoder_info().is_none());

    // Recovery keyframe creates instance #2 and resumes decoding.
    let out = st.handle(&dummy_frame(MAX_EMPTY_DECODES, true), t0 + Duration::from_secs(1));
    assert_eq!(n_decoded(&out), 1);
    assert_eq!(created.load(Ordering::Relaxed), 2);
}

#[test]
fn stale_frame_id_poisoning_resyncs_on_keyframe_zero_and_consecutive_stale() {
    let mut st = DecodeState::with_factory(Box::new(|_codec, _prefer_cpu| {
        Ok(Box::new(MockDecoder {
            name: "mock",
            hw: false,
            flushed: false,
            fail_after_flush: false,
            fail_always: false,
            empty_always: false,
            panic_on_second: false,
            calls: 0,
        }))
    }));
    let t0 = Instant::now();
    // Late old-share keyframe poisons expected to 5001.
    assert_eq!(n_decoded(&st.handle(&dummy_frame(5000, true), t0)), 1);
    assert_eq!(st.next_expected(), Some(5001));

    // Case A: new share's keyframe 0 is accepted immediately instead of dropped as stale.
    assert_eq!(n_decoded(&st.handle(&dummy_frame(0, true), t0)), 1);
    assert_eq!(st.next_expected(), Some(1));
    assert_eq!(n_decoded(&st.handle(&dummy_frame(1, false), t0)), 1);

    // Case B: poisoned again at 5000, and new share's keyframe 0 is lost; deltas 1..=N arrive.
    assert_eq!(n_decoded(&st.handle(&dummy_frame(5000, true), t0)), 1);
    assert_eq!(st.next_expected(), Some(5001));
    for id in 1..STALE_RESYNC_THRESHOLD {
        assert!(st.handle(&dummy_frame(id, false), t0).is_empty());
    }
    let out = st.handle(&dummy_frame(STALE_RESYNC_THRESHOLD, false), t0);
    assert!(asks_keyframe(&out), "must request keyframe after sustained stale frames");
    assert_eq!(st.next_expected(), None);
    // Recovery keyframe at 35 now decodes cleanly.
    assert_eq!(n_decoded(&st.handle(&dummy_frame(35, true), t0 + Duration::from_secs(1))), 1);
    assert_eq!(st.next_expected(), Some(36));
}

#[test]
fn video_receiver_survives_decoder_panic_and_falls_back_to_cpu() {
    let (dtx, drx) = mpsc::channel();
    let (ktx, krx) = mpsc::channel();
    let rx = ReceiverInner::start_with_factory(
        Box::new(|_codec, prefer_cpu| {
            if prefer_cpu {
                Ok(Box::new(MockDecoder {
                    name: "mock-cpu",
                    hw: false,
                    flushed: false,
                    fail_after_flush: false,
                    fail_always: false,
                    empty_always: false,
                    panic_on_second: false,
                    calls: 0,
                }))
            } else {
                Ok(Box::new(MockDecoder {
                    name: "mock-hw",
                    hw: true,
                    flushed: false,
                    fail_after_flush: false,
                    fail_always: false,
                    empty_always: false,
                    panic_on_second: true,
                    calls: 0,
                }))
            }
        }),
        Box::new(move |f: DecodedFrame| {
            let _ = dtx.send((f.width, f.height));
        }),
        Box::new(move || {
            let _ = ktx.send(());
        }),
    );

    rx.push(dummy_frame(0, true));
    assert_eq!(drx.recv_timeout(Duration::from_secs(5)).unwrap(), (4, 4));
    // Frame 1 triggers a panic inside the hardware decoder.
    rx.push(dummy_frame(1, false));
    krx.recv_timeout(Duration::from_secs(5))
        .expect("panic recovery must request a keyframe");

    // Thread must still be alive and recover on the CPU fallback for the next keyframe.
    rx.push(dummy_frame(2, true));
    assert_eq!(drx.recv_timeout(Duration::from_secs(5)).unwrap(), (4, 4));
    let st = rx.stats();
    assert_eq!(st.decode_errors, 1);
    assert_eq!(st.decoder_name.as_deref(), Some("mock-cpu"));
    drop(rx);
}

fn start_pipeline(fps: u32) -> (Pipeline, mpsc::Receiver<EncodedFrame>) {
    let (tx, rx) = mpsc::channel();
    let p = Pipeline::start(W, H, fps, 2000, Box::new(move |f| drop(tx.send(f)))).unwrap();
    (p, rx)
}

#[test]
fn pipeline_ids_keyframes_scaling() {
    let (mut p, rx) = start_pipeline(30);
    let sink = p.sink();
    // Source at 2x the output size, with row padding.
    let (sw, sh) = (W * 2, H * 2);
    let pitch = sw as usize * 4 + 64;
    let mut got = vec![];
    for t in 0..5 {
        let src = gradient(sw, sh, t);
        let mut padded = vec![0u8; pitch * sh as usize];
        for y in 0..sh as usize {
            padded[y * pitch..y * pitch + sw as usize * 4].copy_from_slice(&src[y * sw as usize * 4..][..sw as usize * 4]);
        }
        sink.push_bgra(&padded, sw, sh, pitch);
        got.push(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        if t == 0 {
            // A keyframe request right after a keyframe went out is redundant (the
            // peer sent it before that keyframe arrived): ignored.
            p.request_keyframe();
        }
    }
    // One sent later is served.
    std::thread::sleep(KEYFRAME_REQUEST_SLACK + Duration::from_millis(100));
    p.request_keyframe();
    sink.push_bgra(&gradient(W, H, 9), W, H, W as usize * 4);
    // Refinement repeats of the last picture come first; take up to the keyframe.
    loop {
        let f = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let key = f.keyframe;
        got.push(f);
        if key {
            break;
        }
    }
    // Stop before opening the decoder so slow concurrent MF init can't trigger an
    // `IDLE_REPEAT` frame before we check the stats below.
    p.stop();
    p.stop(); // idempotent
    got.extend(rx.try_iter()); // a refinement repeat encoded before the stop

    // Refinement repeats can land between the pictures: they get ids too.
    let ids: Vec<u32> = got.iter().map(|f| f.frame_id).collect();
    assert_eq!(ids, (0..got.len() as u32).collect::<Vec<_>>());
    let kf: Vec<bool> = got.iter().map(|f| f.keyframe).collect();
    assert!(kf[0], "{kf:?}");
    assert_eq!(kf.iter().filter(|k| **k).count(), 2, "{kf:?}");
    assert!(got.windows(2).all(|w| w[0].timestamp_ms < w[1].timestamp_ms), "timestamps increase");

    // Decodes at the fixed output size.
    let mut st = DecodeState::new().unwrap();
    let decoded = decode_all(&mut st, &got);
    assert_eq!(decoded.len(), got.len());
    assert!(decoded.iter().all(|d| (d.width, d.height) == (W, H)));
    // Downscaled 2x gradient ≈ gradient at output size.
    assert!(decoded.iter().any(|d| mean_abs_diff(&d.to_rgba(), &gradient(W, H, 4)) < 10.0));

    let stats = p.stats();
    assert_eq!(stats.encoded_frames, got.len() as u64);
    assert_eq!(stats.keyframes, 2);
    assert_eq!(stats.captured_frames, 6);
}

/// A viewer who joins right after a keyframe went out never got it: unlike a plain
/// request, a forced one is served at once.
#[test]
fn forced_keyframe_is_served_while_the_last_one_is_in_flight() {
    let (mut p, rx) = start_pipeline(30);
    p.sink().push_bgra(&gradient(W, H, 0), W, H, W as usize * 4);
    assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap().keyframe);
    p.force_keyframe();
    // Refinement repeats already under way may come first, but only a few.
    let wait = KEYFRAME_REQUEST_SLACK / 2;
    let start = std::time::Instant::now();
    while !rx.recv_timeout(Duration::from_secs(5)).unwrap().keyframe {
        assert!(start.elapsed() < wait * 8, "no keyframe after {:?}", start.elapsed());
    }
    // Served once: what follows are deltas again.
    for _ in 0..5 {
        assert!(!rx.recv_timeout(Duration::from_secs(5)).unwrap().keyframe);
    }
    p.stop();
    assert_eq!(p.stats().keyframes, 2);
}

#[test]
fn pipeline_repeats_static_frame_and_paces_fps() {
    let (mut p, rx) = start_pipeline(10);
    let sink = p.sink();
    let start = Instant::now();
    sink.push_bgra(&gradient(W, H, 0), W, H, W as usize * 4);
    let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(first.keyframe && first.frame_id == 0);
    // Refinement: the new picture is re-encoded at the frame rate for `REFINE`, as
    // normal (non-key) frames, so the encoder sharpens it.
    let refine = (REFINE.as_secs_f64() * 10.0).round() as u32;
    for id in 1..=refine {
        let f = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!f.keyframe && f.frame_id == id, "{id}: {f:?}");
    }
    assert!(start.elapsed() >= REFINE - Duration::from_millis(150), "paced: {:?}", start.elapsed());
    // Then a static screen: one repeat after ~1 s.
    let refined = Instant::now();
    let rep = rx.recv_timeout(IDLE_REPEAT * 3).unwrap();
    assert_eq!(rep.frame_id, refine + 1);
    assert!(refined.elapsed() >= IDLE_REPEAT - Duration::from_millis(150), "{:?}", refined.elapsed());

    // Keyframe request on a static screen is served without waiting for the idle repeat.
    let t = Instant::now();
    p.request_keyframe();
    let kf = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(kf.keyframe && kf.frame_id == refine + 2);
    assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());

    // Frames pushed faster than 10 fps are paced/dropped: 20 frames over ~200 ms → only a few encodes.
    let t = Instant::now();
    for i in 0..20 {
        sink.push_bgra(&gradient(W, H, i), W, H, W as usize * 4);
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(150));
    let n = rx.try_iter().count() as f64;
    let max = t.elapsed().as_secs_f64() * 10.0 + 1.5;
    assert!(n >= 1.0 && n <= max, "{n} frames in {:?}", t.elapsed());
    assert!(p.stats().dropped_frames > 0);
    p.stop();
}

#[test]
fn pipeline_stop_from_callback_does_not_hang() {
    use std::sync::{Arc, Mutex};
    let slot: Arc<Mutex<Option<Pipeline>>> = Arc::new(Mutex::new(None));
    let slot2 = slot.clone();
    let (tx, rx) = mpsc::channel();
    let p = Pipeline::start(
        W,
        H,
        30,
        1000,
        Box::new(move |_f| {
            if let Some(mut p) = slot2.lock().unwrap().take() {
                p.stop();
                tx.send(()).unwrap();
            }
        }),
    )
    .unwrap();
    let sink = p.sink();
    *slot.lock().unwrap() = Some(p);
    sink.push_bgra(&gradient(W, H, 0), W, H, W as usize * 4);
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
}

#[test]
fn paused_pipeline_skips_encoding_and_resumes_immediately() {
    let (tx, rx) = mpsc::channel();
    let mut p = Pipeline::start(W, H, 30, 1000, Box::new(move |f| { let _ = tx.send(f); })).unwrap();
    p.set_paused(true);
    let sink = p.sink();
    sink.push_bgra(&gradient(W, H, 0), W, H, W as usize * 4);
    sink.push_bgra(&gradient(W, H, 1), W, H, W as usize * 4);
    assert!(
        rx.recv_timeout(Duration::from_millis(120)).is_err(),
        "paused pipeline must not encode frames"
    );
    assert_eq!(p.stats().encoded_frames, 0);

    // Unpause + force keyframe: encodes the latest captured picture immediately with no backlog.
    let t = Instant::now();
    p.set_paused(false);
    p.force_keyframe();
    let kf = rx.recv_timeout(Duration::from_secs(2)).expect("resumed keyframe");
    assert!(kf.keyframe);
    assert!(t.elapsed() < Duration::from_millis(400), "resume delayed: {:?}", t.elapsed());
    p.stop();
}
