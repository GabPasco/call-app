//! Encoder/decoder pipeline tests with synthetic frames (no screen capture).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use openh264::formats::YUVBuffer;

use crate::convert::bgra_to_i420;
use crate::decoder::{
    DXVA_FALLBACK_FAILURES, DecodeState, DecoderChoice, FrameDecoder, KEYFRAME_REQUEST_INTERVAL,
    MAX_EMPTY_DECODES, MAX_PENDING, MAX_REORDER_WAIT, MAX_STUCK_THREADS, MOCK_STEP_LIMIT, Outcome, PENDING_EXPIRY,
    QUEUE_LEN, REORDER_WAIT, ReceiverInner, STALE_RESYNC_THRESHOLD, TRIAL_PICTURES, TRIAL_QUEUE_LEN, reorder_wait,
};
use crate::encoder::H264Encoder;
use crate::sharer::{IDLE_REPEAT, KEYFRAME_REQUEST_SLACK, Pipeline, REFINE};
use crate::watchdog::Step;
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
    // Frame 4 doesn't help. Requests are rate limited to one per 500 ms.
    assert!(st.handle(&frames[4], ms(200)).is_empty());
    assert!(st.tick(ms(400)).is_empty());
    assert!(asks_keyframe(&st.tick(t0 + REORDER_WAIT + KEYFRAME_REQUEST_INTERVAL)));
    // The keyframe recovers, and replaces what was held.
    let out = st.handle(&frames[5], ms(1000));
    assert_eq!(n_decoded(&out), 1);
    let d = out.into_iter().find_map(decoded).expect("keyframe should decode");
    assert!(mean_abs_diff(&d.to_rgba(), &gradient(W, H, 5)) < 8.0);
    assert!(!st.has_pending());
    assert!(st.handle(&frames[2], ms(1010)).is_empty(), "too late now");
}

#[test]
fn a_distant_sender_gets_longer_to_resend() {
    let ms = Duration::from_millis;
    // Unknown and short round trips wait as ever; beyond, for a packet lost twice.
    assert_eq!(reorder_wait(ms(0)), REORDER_WAIT);
    assert_eq!(reorder_wait(ms(40)), REORDER_WAIT);
    assert_eq!(reorder_wait(ms(300)), ms(725));
    assert_eq!(reorder_wait(ms(5000)), MAX_REORDER_WAIT);

    let frames = encode_with_keyframes(4, &[]);
    let t0 = Instant::now();
    let gap = |rtt| {
        let mut st = DecodeState::new().unwrap();
        st.set_rtt(rtt);
        assert_eq!(n_decoded(&st.handle(&frames[0], t0)), 1);
        assert!(st.handle(&frames[2], t0).is_empty());
        st
    };
    let mut near = gap(40);
    assert!(asks_keyframe(&near.tick(t0 + REORDER_WAIT)));
    let mut far = gap(300);
    assert!(far.tick(t0 + ms(670)).is_empty());
    // Resent twice, it arrives 9/4 of a round trip late, before we ask for a keyframe.
    let out = far.handle(&frames[1], t0 + ms(675));
    assert_eq!(n_decoded(&out), 2);
    assert!(!asks_keyframe(&out));
    assert!(asks_keyframe(&gap(300).tick(t0 + ms(725))));
}

#[test]
fn late_frame_releases_everything_held_behind_it() {
    // A lost packet delays its frame by more than a round trip, and the rest of the
    // stream keeps arriving meanwhile: at 60 fps, many frames.
    let frames = encode_with_keyframes(20, &[]);
    let mut st = DecodeState::new().unwrap();
    let t0 = Instant::now();
    let ms = |n| t0 + Duration::from_millis(n);
    assert_eq!(n_decoded(&st.handle(&frames[0], t0)), 1);
    let mut outs = vec![];
    for (i, f) in frames.iter().enumerate().skip(2) {
        outs.extend(st.handle(f, ms(16 * i as u64)));
    }
    assert_eq!(n_decoded(&outs), 0);
    assert_eq!(outs.iter().filter(|o| matches!(o, Outcome::NeedKeyframe)).count(), 1);
    // Even after a keyframe was requested, the missing frame is as good.
    let out = st.handle(&frames[1], ms(330));
    let got: Vec<DecodedFrame> = out.into_iter().filter_map(decoded).collect();
    assert_eq!(got.len(), 19);
    for (t, d) in got.iter().enumerate() {
        let err = mean_abs_diff(&d.to_rgba(), &gradient(W, H, t as u32 + 1));
        assert!(err < 8.0, "frame {} out of order or corrupt: error {err}", t + 1);
    }
    assert!(!st.has_pending());
}

#[test]
fn deltas_overtaking_a_late_keyframe_are_kept() {
    let frames = encode_with_keyframes(12, &[5]);
    let mut st = DecodeState::new().unwrap();
    let t0 = Instant::now();
    let ms = |n| t0 + Duration::from_millis(n);
    for f in &frames[..3] {
        assert_eq!(n_decoded(&st.handle(f, t0)), 1);
    }
    // 3 and 4 are lost for good. Keyframe 5 is on its way, but the deltas after it
    // arrive first, for longer than REORDER_WAIT.
    for (i, f) in frames.iter().enumerate().skip(6) {
        assert_eq!(n_decoded(&st.handle(f, ms(40 * i as u64))), 0);
    }
    let out = st.handle(&frames[5], ms(500));
    assert_eq!(n_decoded(&out), 7, "the keyframe and the six deltas after it");
    assert!(!asks_keyframe(&out) && !st.has_pending());

    // The same when the decoder has to start over: after a reset, and an error.
    st.reset().unwrap();
    assert!(st.handle(&frames[6], ms(600)).is_empty());
    assert_eq!(n_decoded(&st.handle(&frames[5], ms(800))), 2);
    let mut bad = frames[7].clone();
    bad.data = vec![];
    bad.codec = VideoCodec::H264;
    let mut st = DecodeState::with_factory(Box::new(|_, _| Ok(Box::new(RejectEmpty))));
    assert_eq!(n_decoded(&st.handle(&frames[5], t0)), 1);
    assert_eq!(n_decoded(&st.handle(&frames[6], t0)), 1);
    assert!(asks_keyframe(&st.handle(&bad, t0)));
    assert_eq!(n_decoded(&st.handle(&frames[9], ms(10))), 0);
    let mut key = frames[5].clone();
    key.frame_id = 8;
    assert_eq!(n_decoded(&st.handle(&key, ms(200))), 2, "keyframe 8 and delta 9");

    // And when the error comes after the deltas.
    for id in [11, 12] {
        assert!(st.handle(&EncodedFrame { frame_id: id, ..frames[9].clone() }, ms(210)).is_empty());
    }
    bad.frame_id = 10;
    st.handle(&EncodedFrame { frame_id: 14, ..frames[9].clone() }, ms(220));
    st.handle(&bad, ms(230));
    key.frame_id = 13;
    assert_eq!(n_decoded(&st.handle(&key, ms(300))), 2, "keyframe 13 and delta 14");
}

#[test]
fn late_frames_of_the_last_share_dont_disturb_the_next() {
    const OLD: u8 = 9;
    let old = |id, codec| EncodedFrame { data: vec![OLD], codec, ..dummy_frame(id, false) };
    // Frames travel on their own streams: a delta of the share that just ended can
    // arrive after the reset for the new one, before or after its first keyframe.
    // A still screen sends a frame a second.
    for (late, before_keyframe, interval_ms, most_requests) in [
        (old(500, VideoCodec::Hevc), true, 1000, 0),
        (old(10, VideoCodec::H264), true, 1000, 0),
        (old(500, VideoCodec::Hevc), false, 1000, 4),
        (old(10, VideoCodec::H264), false, 1000, 4),
        (old(10, VideoCodec::Hevc), false, 1000, 4),
        (old(500, VideoCodec::Hevc), true, 16, 0),
        (old(500, VideoCodec::Hevc), false, 16, 0),
    ] {
        let what = format!(
            "{} {:?}, before the keyframe: {before_keyframe}, every {interval_ms} ms",
            late.frame_id, late.codec
        );
        let mut st = DecodeState::with_factory(Box::new(|_, _| Ok(Box::new(RejectEmpty))));
        let t0 = Instant::now();
        let mut outs = vec![];
        if before_keyframe {
            outs.extend(st.handle(&late, t0));
        }
        for id in 0..600u32 {
            let at = t0 + Duration::from_millis(50 + interval_ms * u64::from(id));
            outs.extend(st.handle(&dummy_frame(id, id == 0), at));
            if id == 0 && !before_keyframe {
                outs.extend(st.handle(&late, at));
            }
            // As the decode thread does, while it waits for the next one.
            for ms in (25..interval_ms).step_by(25) {
                if st.has_pending() {
                    outs.extend(st.tick(at + Duration::from_millis(ms)));
                }
            }
        }
        let requests = outs.iter().filter(|o| matches!(o, Outcome::NeedKeyframe)).count();
        assert!(requests <= most_requests, "{what}: {requests} requests");
        let shown: Vec<DecodedFrame> = outs.into_iter().filter_map(decoded).collect();
        assert_eq!(shown.len(), 600, "{what}");
        assert!(shown.iter().all(|d| d.y[0] != OLD), "{what}: decoded a frame of the old share");
    }
}

#[test]
fn a_held_frame_gives_way_to_a_newer_one_with_its_id() {
    let mut st = DecodeState::with_factory(Box::new(|_, _| Ok(Box::new(RejectEmpty))));
    let t0 = Instant::now();
    assert_eq!(n_decoded(&st.handle(&dummy_frame(0, true), t0)), 1);
    for (id, data, codec) in [
        (2, 7, VideoCodec::Hevc), // the last share's
        (2, 8, VideoCodec::Hevc),
        (3, 7, VideoCodec::H264), // the last share's
    ] {
        let f = EncodedFrame { data: vec![data], codec, ..dummy_frame(id, false) };
        assert!(st.handle(&f, t0).is_empty());
    }
    let shown: Vec<u8> = st.handle(&dummy_frame(1, false), t0).into_iter().filter_map(decoded).map(|d| d.y[0]).collect();
    assert_eq!(shown, [1, 8]);
    assert_eq!(st.next_expected(), Some(3), "a delta of another codec isn't next");
}

#[test]
fn held_frames_are_bounded() {
    let mut st = DecodeState::with_factory(Box::new(|_, _| Ok(Box::new(RejectEmpty))));
    let t0 = Instant::now();
    let total = MAX_PENDING as u32 + 10;
    // Wrapping ids: "oldest" is about the stream's order, not the number.
    let id = |i: u32| (u32::MAX - 20).wrapping_add(i);
    assert_eq!(n_decoded(&st.handle(&dummy_frame(id(0), true), t0)), 1);
    for i in 2..2 + total {
        assert_eq!(n_decoded(&st.handle(&dummy_frame(id(i), false), t0)), 0);
    }
    // The oldest ten went, so the late frame 1 leads nowhere...
    assert_eq!(n_decoded(&st.handle(&dummy_frame(id(1), false), t0)), 1);
    assert_eq!(st.next_expected(), Some(id(2)));
    // ...but a keyframe before the rest releases it.
    assert_eq!(n_decoded(&st.handle(&dummy_frame(id(11), true), t0)), 1 + MAX_PENDING);
    assert!(!st.has_pending());
}

#[test]
fn held_frames_are_forgotten_when_the_stream_ends() {
    let mut st = DecodeState::with_factory(Box::new(|_, _| Ok(Box::new(RejectEmpty))));
    let t0 = Instant::now();
    // The last deltas of a share that was just stopped.
    assert!(st.handle(&dummy_frame(70, false), t0).is_empty());
    assert!(st.handle(&dummy_frame(71, false), t0).is_empty());
    let mut requests = 0;
    for tick in 0..400u64 {
        requests += st.tick(t0 + Duration::from_millis(25 * tick)).len() as u64;
    }
    assert!(!st.has_pending());
    let most = PENDING_EXPIRY.as_millis().div_ceil(KEYFRAME_REQUEST_INTERVAL.as_millis()) as u64;
    assert!((1..=most).contains(&requests), "{requests} requests");
    // A stream that goes on after such a pause is waited for as usual.
    let later = t0 + Duration::from_secs(20);
    assert!(st.handle(&dummy_frame(72, false), later).is_empty());
    assert!(asks_keyframe(&st.tick(later + REORDER_WAIT)));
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
    assert_eq!(n_decoded(&st.handle(&frames[0], t0)), 2);
    assert_eq!(n_decoded(&st.handle(&frames[2], t0)), 1);
    st.reset().unwrap();
    // After a reset too, what is held waits for the keyframe.
    assert!(st.handle(&frames[1], t0).is_empty());
    assert!(st.handle(&frames[2], t0).is_empty());
    assert!(asks_keyframe(&st.tick(t0 + REORDER_WAIT)));
    assert_eq!(n_decoded(&st.handle(&frames[0], t0)), 3);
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
        timestamp_ms: id.wrapping_mul(16),
        keyframe,
        data: vec![1, 2, 3, 4],
        codec: VideoCodec::Hevc,
    }
}

fn dummy_decoded() -> DecodedFrame {
    DecodedFrame { width: 4, height: 4, y: vec![128; 16], uv: vec![128; 8] }
}

/// Decodes anything but an empty frame, to a picture filled with its first byte.
struct RejectEmpty;

impl FrameDecoder for RejectEmpty {
    fn decode(&mut self, data: &[u8]) -> anyhow::Result<Option<DecodedFrame>> {
        anyhow::ensure!(!data.is_empty(), "empty frame");
        Ok(Some(DecodedFrame { y: vec![data[0]; 16], ..dummy_decoded() }))
    }
    fn reset(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn name(&self) -> &str {
        "mock"
    }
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
    assert_eq!(st.decode_errors(), 0);

    // Share reset drops instance #2 instead of reusing it.
    st.reset().unwrap();
    assert!(st.decoder_name().is_none());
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
    assert_eq!(st.decode_errors(), 1);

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

/// A GPU decoder that always fails, and a CPU one that stops after `pictures`.
struct Fallback {
    hw: bool,
    pictures: usize,
}

impl FrameDecoder for Fallback {
    fn decode(&mut self, _data: &[u8]) -> anyhow::Result<Option<DecodedFrame>> {
        anyhow::ensure!(!self.hw, "simulated decoder error");
        let more = self.pictures > 0;
        self.pictures = self.pictures.saturating_sub(1);
        Ok(more.then(dummy_decoded))
    }
    fn reset(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn name(&self) -> &str {
        "mock"
    }
    fn is_hardware(&self) -> bool {
        self.hw
    }
}

#[test]
fn a_cpu_decoder_without_pictures_gives_way_to_the_gpu() {
    for (pictures, then_cpu) in [(0, false), (1, true)] {
        let (tx, opened_on_cpu) = mpsc::channel();
        let mut st = DecodeState::with_factory(Box::new(move |_, prefer_cpu| {
            let _ = tx.send(prefer_cpu);
            Ok(Box::new(Fallback { hw: !prefer_cpu, pictures }))
        }));
        // A keyframe whenever one is asked for.
        let (mut now, mut keyframe) = (Instant::now(), true);
        for id in 0..100 {
            now += KEYFRAME_REQUEST_INTERVAL;
            keyframe = asks_keyframe(&st.handle(&dummy_frame(id, keyframe), now));
        }
        // Two failures on the GPU, then the CPU. Only one that never worked is given up,
        // and then for good, however often the GPU fails.
        let opened: Vec<bool> = opened_on_cpu.try_iter().collect();
        assert_eq!(opened[..3], [false, false, true]);
        assert!(opened.len() > 5 && opened[3..].iter().all(|cpu| *cpu == then_cpu), "{opened:?}");
    }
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
    assert_eq!(st.decode_errors(), 1);
    assert!(st.decoder_name().is_none());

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

#[test]
fn panic_in_a_callback_isnt_the_decoders_fault() {
    let (dtx, drx) = mpsc::channel();
    let mut first = true;
    let rx = ReceiverInner::start_with_factory(
        Box::new(|_codec, prefer_cpu| {
            Ok(Box::new(MockDecoder {
                name: if prefer_cpu { "mock-cpu" } else { "mock-hw" },
                hw: !prefer_cpu,
                flushed: false,
                fail_after_flush: false,
                fail_always: false,
                empty_always: false,
                panic_on_second: false,
                calls: 0,
            }))
        }),
        Box::new(move |_| {
            let _ = dtx.send(());
            if std::mem::take(&mut first) {
                panic!("simulated panic in a callback");
            }
        }),
        Box::new(|| {}),
    );
    for id in 0..2 {
        rx.push(dummy_frame(id, true));
        drx.recv_timeout(SECS_5).unwrap();
    }
    assert_eq!(rx.stats().decoder_name.as_deref(), Some("mock-hw"));
}

/// Where decoders get stuck, until released.
#[derive(Default)]
struct Trap {
    /// Only the first decoder gets stuck.
    once: AtomicBool,
    caught: AtomicUsize,
    release: AtomicBool,
}

impl Trap {
    fn enter(&self) {
        if self.once.load(Ordering::Relaxed) && self.caught.load(Ordering::Relaxed) > 0 {
            return;
        }
        self.caught.fetch_add(1, Ordering::Relaxed);
        while !self.release.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_caught(&self) {
        let start = Instant::now();
        while self.caught.load(Ordering::Relaxed) == 0 {
            assert!(start.elapsed() < SECS_5, "the decoder never got stuck");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn release(&self) {
        self.release.store(true, Ordering::Relaxed);
    }
}

/// A hardware decoder whose driver never returns from one kind of call (until the test
/// lets it). The CPU decoder works.
struct Stuck {
    at: Step,
    hw: bool,
    calls: usize,
    trap: Arc<Trap>,
}

impl Stuck {
    fn at(&self, step: Step) {
        if self.hw && self.at == step {
            self.trap.enter();
        }
    }
}

impl FrameDecoder for Stuck {
    fn decode(&mut self, _data: &[u8]) -> anyhow::Result<Option<DecodedFrame>> {
        self.calls += 1;
        if self.calls > 1 {
            self.at(Step::Input);
        }
        Ok(Some(dummy_decoded()))
    }
    fn reset(&mut self) -> anyhow::Result<()> {
        self.at(Step::Flush);
        Ok(())
    }
    fn name(&self) -> &str {
        if self.hw { "mock-hw" } else { "mock-cpu" }
    }
    fn is_hardware(&self) -> bool {
        self.hw
    }
}

impl Drop for Stuck {
    fn drop(&mut self) {
        self.at(Step::Close);
    }
}

struct StuckReceiver {
    rx: ReceiverInner,
    decoded: mpsc::Receiver<()>,
    need_keyframe: mpsc::Receiver<()>,
    trap: Arc<Trap>,
    /// Held by the callbacks, like the app's hold the call.
    held: std::sync::Weak<()>,
}

impl StuckReceiver {
    /// Push frames until one sets off a keyframe request: a stuck decoder was replaced.
    fn push_until_replaced(&self, id: &mut u32) {
        let start = Instant::now();
        while self.need_keyframe.try_recv().is_err() {
            assert!(start.elapsed() < SECS_5, "nobody noticed");
            self.rx.push(dummy_frame(*id, false));
            *id += 1;
            std::thread::sleep(Duration::from_millis(16));
        }
    }

    /// The GPU hangs twice, so the CPU takes over.
    fn move_to_cpu(&self) -> Stream<'_> {
        let mut id = 1;
        self.new_share();
        for next in ["mock-hw", "mock-cpu"] {
            self.push_until_replaced(&mut id);
            self.rx.push(dummy_frame(id, true));
            self.decoded.recv_timeout(SECS_5).unwrap();
            id += 1;
            assert_eq!(self.rx.stats().decoder_name.as_deref(), Some(next));
        }
        Stream { stuck: self, id }
    }

    /// Start a new share; the decoder it gets.
    fn new_share(&self) -> Option<String> {
        self.rx.reset();
        self.rx.push(dummy_frame(0, true));
        self.decoded.recv_timeout(SECS_5).expect("new share");
        self.rx.stats().decoder_name
    }
}

/// A share that must not be interrupted.
struct Stream<'a> {
    stuck: &'a StuckReceiver,
    id: u32,
}

impl Stream<'_> {
    /// Push frames, all of which must be shown, until `done`.
    fn run(&mut self, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < SECS_5, "still waiting");
            let keyframe = self.stuck.need_keyframe.try_iter().count() > 0;
            self.stuck.rx.push(dummy_frame(self.id, keyframe));
            self.id += 1;
            self.stuck.decoded.recv_timeout(MOCK_STEP_LIMIT / 2).expect("the video stopped");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(self.stuck.decoded.try_recv().is_err(), "a picture was shown twice");
    }

    fn run_for(&mut self, time: Duration) {
        let start = Instant::now();
        self.run(|| start.elapsed() >= time);
    }
}

/// A receiver whose decoders get stuck in `at`: the hardware one, or (`cpu_too`) all.
fn stuck_receiver(at: Step, cpu_too: bool) -> StuckReceiver {
    let trap = Arc::new(Trap::default());
    let trap2 = trap.clone();
    let (dtx, decoded) = mpsc::channel();
    let (ktx, need_keyframe) = mpsc::channel();
    let call = Arc::new(());
    let held = Arc::downgrade(&call);
    let rx = ReceiverInner::start_with_factory(
        Box::new(move |_, prefer_cpu| {
            let d = Stuck { at, hw: !prefer_cpu || cpu_too, calls: 0, trap: trap2.clone() };
            d.at(Step::Open);
            Ok(Box::new(d))
        }),
        Box::new(move |_| {
            let _ = (&call, dtx.send(()));
        }),
        Box::new(move || {
            let _ = ktx.send(());
        }),
    );
    StuckReceiver { rx, decoded, need_keyframe, trap, held }
}

const SECS_5: Duration = Duration::from_secs(5);

#[test]
fn receiver_replaces_a_decoder_that_never_returns() {
    for at in [Step::Open, Step::Flush, Step::Input, Step::Close] {
        let stuck = stuck_receiver(at, false);
        let StuckReceiver { rx, decoded, need_keyframe, trap, held } = &stuck;
        trap.once.store(true, Ordering::Relaxed);
        let mut shown = 0;
        rx.push(dummy_frame(0, true));
        if at != Step::Open {
            decoded.recv_timeout(SECS_5).unwrap();
            shown += 1;
        }
        if at == Step::Close {
            rx.reset(); // the share restarts: the old decoder goes
        }
        // A keyframe after a gap flushes the decoder.
        let mut id = if at == Step::Flush { 5 } else { 1 };
        let start = Instant::now();
        rx.push(dummy_frame(id, at != Step::Input));
        id += 1;
        // The stream goes on. The stall is noticed, and a new decoder asks for a keyframe.
        stuck.push_until_replaced(&mut id);
        assert!(start.elapsed() >= MOCK_STEP_LIMIT, "{at:?}: given up too early");
        assert!(decoded.try_recv().is_err(), "{at:?}");
        rx.push(dummy_frame(id, true));
        rx.push(dummy_frame(id + 1, false));
        // A decoder that can't even be opened isn't tried twice.
        let next = if at == Step::Open { "mock-cpu" } else { "mock-hw" };
        for _ in 0..2 {
            decoded.recv_timeout(SECS_5).unwrap_or_else(|_| panic!("{at:?}: didn't recover"));
            shown += 1;
        }
        let st = rx.stats();
        assert_eq!(st.decoder_stalls, 1, "{at:?}");
        assert_eq!(st.decoder_name.as_deref(), Some(next), "{at:?}");
        assert!(st.queue_dropped_frames < 32, "{at:?}");

        // The driver returns after all: the old thread must end without a trace.
        trap.release();
        std::thread::sleep(Duration::from_millis(50));
        assert!(decoded.try_recv().is_err() && need_keyframe.try_recv().is_err(), "{at:?}");
        assert_eq!(rx.stats().decoded_frames, shown, "{at:?}");
        let held = held.clone();
        drop(stuck);
        assert!(held.upgrade().is_none());
    }
}

#[test]
fn hung_hardware_gets_a_second_chance() {
    let stuck = stuck_receiver(Step::Input, false);
    assert_eq!(stuck.new_share().as_deref(), Some("mock-hw"));
    let mut id = 1;
    for next in ["mock-hw", "mock-cpu"] {
        stuck.push_until_replaced(&mut id);
        stuck.rx.push(dummy_frame(id, true));
        stuck.decoded.recv_timeout(SECS_5).unwrap();
        id += 1;
        assert_eq!(stuck.rx.stats().decoder_name.as_deref(), Some(next));
    }
    // The next share starts there too, even if the stuck calls return.
    stuck.trap.release();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(stuck.new_share().as_deref(), Some("mock-cpu"));
    assert_eq!(stuck.rx.stats().decoder_stalls, 2);
    // Other codecs aren't affected.
    stuck.rx.reset();
    stuck.rx.push(EncodedFrame { codec: VideoCodec::H264, ..dummy_frame(0, true) });
    stuck.decoded.recv_timeout(SECS_5).unwrap();
    assert_eq!(stuck.rx.stats().decoder_name.as_deref(), Some("mock-hw"));
}

#[test]
fn the_gpu_takes_over_again_once_it_works() {
    let stuck = stuck_receiver(Step::Input, false);
    let decoder = || stuck.rx.stats().decoder_name;
    let caught = || stuck.trap.caught.load(Ordering::Relaxed);
    let mut stream = stuck.move_to_cpu();
    stuck.rx.retry_gpu_after(Duration::from_millis(50));
    // It still hangs: nobody notices.
    stream.run(|| caught() == 3);
    stream.run_for(MOCK_STEP_LIMIT + Duration::from_millis(20));
    assert_eq!(decoder().as_deref(), Some("mock-cpu"));
    // It works again. No picture goes missing in the change.
    stuck.trap.release();
    let released = stream.id;
    stream.run(|| decoder().as_deref() == Some("mock-hw"));
    assert!(stream.id - released >= TRIAL_PICTURES);
    stream.run_for(Duration::from_millis(50));
    let st = stuck.rx.stats();
    assert_eq!(st.decoder_stalls, 2, "only what the viewer noticed");
    assert_eq!((st.decode_errors, st.queue_dropped_frames), (0, 0));
    // It isn't on trial any more: the next share starts on it.
    assert_eq!(stuck.new_share().as_deref(), Some("mock-hw"));
}

#[test]
fn trials_that_hang_leave_room_for_the_cpu() {
    let stuck = stuck_receiver(Step::Input, false);
    let mut stream = stuck.move_to_cpu();
    stuck.rx.retry_gpu_after(Duration::from_millis(10));
    // Two replaced decoders, and as many trials as may hang.
    stream.run(|| stuck.trap.caught.load(Ordering::Relaxed) == MAX_STUCK_THREADS - 1);
    stream.run_for(MOCK_STEP_LIMIT + Duration::from_millis(300));
    assert_eq!(stuck.trap.caught.load(Ordering::Relaxed), MAX_STUCK_THREADS - 1);
    assert_eq!(stuck.rx.stats().decoder_name.as_deref(), Some("mock-cpu"));
    // Trials go on when the stuck ones return.
    stuck.trap.release();
    stream.run(|| stuck.rx.stats().decoder_name.as_deref() == Some("mock-hw"));
}

#[test]
fn a_trial_ends_with_its_share() {
    let stuck = stuck_receiver(Step::Input, false);
    // Every decoder has a clone, and so does the factory.
    let decoders = || Arc::strong_count(&stuck.trap) - 2;
    let mut stream = stuck.move_to_cpu();
    stuck.trap.release();
    stream.run(|| decoders() == 1);
    stuck.rx.retry_gpu_after(Duration::from_millis(10));
    stream.run(|| decoders() == 2);
    // The share stops, and nothing is pushed any more: the GPU must be free at once.
    stuck.rx.reset();
    let start = Instant::now();
    while decoders() > 0 {
        assert!(start.elapsed() < SECS_5, "a decoder is still there");
        std::thread::sleep(Duration::from_millis(2));
    }
    // The next one has its own trial, which starts from zero, with the same keyframe.
    assert_eq!(stuck.new_share().as_deref(), Some("mock-cpu"));
    let requests = stuck.rx.stats().keyframe_requests;
    let mut stream = Stream { stuck: &stuck, id: 1 };
    stream.run(|| stuck.rx.stats().decoder_name.as_deref() == Some("mock-hw"));
    assert!(stream.id >= TRIAL_PICTURES);
    assert_eq!(stuck.rx.stats().keyframe_requests, requests);
}

#[test]
fn receiver_drops_promptly_during_a_trial() {
    let stuck = stuck_receiver(Step::Input, false);
    let mut stream = stuck.move_to_cpu();
    stuck.rx.retry_gpu_after(Duration::from_millis(10));
    stream.run(|| stuck.trap.caught.load(Ordering::Relaxed) == 3);
    let StuckReceiver { rx, trap, held, .. } = stuck;
    let start = Instant::now();
    drop(rx);
    assert!(start.elapsed() < Duration::from_secs(2), "hung for {:?}", start.elapsed());
    assert!(held.upgrade().is_none(), "the trial must not keep the call alive");
    trap.release();
}

#[test]
fn trials_that_fail_get_rarer() {
    const WAIT: Duration = Duration::from_millis(40);
    // It fails on every frame, or there isn't one any more.
    for gone in [false, true] {
        let (tx, opened_at) = mpsc::channel();
        let (dtx, decoded) = mpsc::channel();
        let rx = ReceiverInner::start_with_factory(
            Box::new(move |_, prefer_cpu| {
                let mut hw = !prefer_cpu;
                if hw {
                    let _ = tx.send(Instant::now());
                    hw = !gone;
                }
                Ok(Box::new(Fallback { hw, pictures: usize::MAX }))
            }),
            Box::new(move |_| {
                let _ = dtx.send(());
            }),
            Box::new(|| {}),
        );
        rx.retry_gpu_after(WAIT);
        rx.avoid_hardware(VideoCodec::Hevc);
        let mut opened = vec![Instant::now()];
        for id in 0.. {
            assert!(opened[0].elapsed() < SECS_5, "only {} tries, gone: {gone}", opened.len() - 1);
            rx.push(dummy_frame(id, true));
            decoded.recv_timeout(SECS_5).expect("the video goes on");
            opened.extend(opened_at.try_iter());
            if opened.len() > 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        for (i, pair) in opened.windows(2).enumerate() {
            assert!(pair[1] - pair[0] >= WAIT * (1 << i), "try {i}, gone: {gone}");
        }
        let st = rx.stats();
        assert_eq!(st.decode_errors, 0, "the viewer saw none");
        assert_eq!(st.decoded_frames, st.received_frames);
    }
}

#[test]
fn trials_cut_short_count_as_stuck() {
    let stuck = stuck_receiver(Step::Input, false);
    let caught = || stuck.trap.caught.load(Ordering::Relaxed);
    let mut stream = stuck.move_to_cpu();
    stuck.rx.retry_gpu_after(Duration::from_millis(10));
    // Every share ends while its trial hangs.
    for n in 3..MAX_STUCK_THREADS {
        stream.run(|| caught() == n);
        stuck.new_share();
        stream.id = 1;
    }
    stream.run_for(REORDER_WAIT + Duration::from_millis(100));
    assert_eq!(caught(), MAX_STUCK_THREADS - 1, "no room for the CPU decoder");
    stuck.trap.release();
}

/// How the decoders of a [`PacedReceiver`] behave.
#[derive(Default)]
struct Pace {
    /// GPU decoders opened so far.
    opened: AtomicUsize,
    /// ms per frame.
    gpu: AtomicU64,
    cpu: AtomicU64,
    /// The GPU doesn't return until this is over.
    gpu_paused: AtomicBool,
    /// Like Windows' HEVC decoder in 4K.
    cpu_without_pictures: AtomicBool,
}

struct Paced {
    hw: bool,
    pace: Arc<Pace>,
}

impl FrameDecoder for Paced {
    fn decode(&mut self, data: &[u8]) -> anyhow::Result<Option<DecodedFrame>> {
        let ms = if self.hw { &self.pace.gpu } else { &self.pace.cpu }.load(Ordering::Relaxed);
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms));
        }
        while self.hw && self.pace.gpu_paused.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let picture = self.hw || !self.pace.cpu_without_pictures.load(Ordering::Relaxed);
        Ok(picture.then(|| DecodedFrame { y: data.to_vec(), ..dummy_decoded() }))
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

/// A receiver whose decoders take their time, starting on the CPU.
struct PacedReceiver {
    rx: ReceiverInner,
    pace: Arc<Pace>,
    /// Ids of the frames shown.
    shown: mpsc::Receiver<u32>,
    need_keyframe: mpsc::Receiver<()>,
    id: u32,
}

impl PacedReceiver {
    fn new() -> Self {
        let pace = Arc::new(Pace::default());
        let pace2 = pace.clone();
        let (stx, shown) = mpsc::channel();
        let (ktx, need_keyframe) = mpsc::channel();
        let rx = ReceiverInner::start_with_factory(
            Box::new(move |_, prefer_cpu| {
                pace2.opened.fetch_add(usize::from(!prefer_cpu), Ordering::Relaxed);
                Ok(Box::new(Paced { hw: !prefer_cpu, pace: pace2.clone() }))
            }),
            Box::new(move |f| {
                let _ = stx.send(u32::from_le_bytes(f.y[..].try_into().unwrap()));
            }),
            Box::new(move || {
                let _ = ktx.send(());
            }),
        );
        rx.avoid_hardware(VideoCodec::Hevc);
        Self { rx, pace, shown, need_keyframe, id: 0 }
    }

    /// With a GPU decoder that was just opened to try it.
    fn on_trial() -> Self {
        let mut r = Self::new();
        r.rx.retry_gpu_after(Duration::from_millis(10));
        r.show_until(|r| r.pace.opened.load(Ordering::Relaxed) > 0);
        r
    }

    /// Push the next frame, a keyframe if one was asked for.
    fn push(&mut self) {
        let keyframe = self.need_keyframe.try_iter().count() > 0 || self.id == 0;
        self.push_as(keyframe);
    }

    fn push_as(&mut self, keyframe: bool) {
        self.rx.push(EncodedFrame { data: self.id.to_le_bytes().to_vec(), ..dummy_frame(self.id, keyframe) });
        self.id += 1;
    }

    /// Push a frame, which must be the next one shown.
    fn show(&mut self) {
        self.push();
        assert_eq!(self.shown.recv_timeout(MOCK_STEP_LIMIT), Ok(self.id - 1));
    }

    fn show_until(&mut self, mut done: impl FnMut(&Self) -> bool) {
        let start = Instant::now();
        while !done(self) {
            assert!(start.elapsed() < SECS_5, "still waiting");
            self.show();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn on_gpu(&self) -> bool {
        self.rx.stats().decoder_name.as_deref() == Some("mock-hw")
    }
}

#[test]
fn a_gpu_that_missed_frames_doesnt_take_over() {
    let mut r = PacedReceiver::on_trial();
    r.pace.gpu_paused.store(true, Ordering::Relaxed);
    for _ in 0..TRIAL_QUEUE_LEN + 50 {
        r.show();
    }
    // Now it decodes plenty of pictures, but the frames after those are gone.
    r.pace.gpu_paused.store(false, Ordering::Relaxed);
    r.show_until(PacedReceiver::on_gpu);
    assert!(r.pace.opened.load(Ordering::Relaxed) > 1, "that try failed");
}

#[test]
fn a_gpu_may_start_slowly() {
    let mut r = PacedReceiver::on_trial();
    r.pace.gpu_paused.store(true, Ordering::Relaxed);
    for _ in 0..2 * QUEUE_LEN {
        r.show();
    }
    r.pace.gpu_paused.store(false, Ordering::Relaxed);
    r.show_until(PacedReceiver::on_gpu);
    assert_eq!(r.pace.opened.load(Ordering::Relaxed), 1, "at the first try");
}

#[test]
fn a_gpu_thats_behind_doesnt_take_over() {
    let mut r = PacedReceiver::on_trial();
    r.pace.gpu.store(3, Ordering::Relaxed);
    for _ in 0..200 {
        r.show(); // the GPU would show an older one
        std::thread::sleep(Duration::from_millis(1));
    }
    r.pace.gpu.store(0, Ordering::Relaxed);
    r.show_until(PacedReceiver::on_gpu);
}

#[test]
fn a_gap_starts_a_trial_over() {
    let mut r = PacedReceiver::on_trial();
    for _ in 0..TRIAL_PICTURES - 5 {
        r.show();
    }
    r.id += 1; // lost
    let start = Instant::now();
    while start.elapsed() < KEYFRAME_REQUEST_INTERVAL + REORDER_WAIT + Duration::from_millis(50) {
        r.push_as(false);
        std::thread::sleep(Duration::from_millis(5));
    }
    let keyframe = r.id;
    r.show_until(PacedReceiver::on_gpu);
    assert!(r.id - keyframe >= TRIAL_PICTURES, "after {} pictures", r.id - keyframe);
}

#[test]
fn the_cpu_shows_nothing_after_the_gpu_took_over() {
    let mut r = PacedReceiver::on_trial();
    r.pace.cpu.store(10, Ordering::Relaxed); // it has a backlog when that happens
    let start = Instant::now();
    while !r.on_gpu() {
        assert!(start.elapsed() < SECS_5, "still on the CPU");
        r.push();
        std::thread::sleep(Duration::from_millis(1));
    }
    for _ in 0..20 {
        r.push();
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut shown = Vec::new();
    while shown.last() != Some(&(r.id - 1)) {
        shown.push(r.shown.recv_timeout(SECS_5).expect("the last frame"));
    }
    assert!(shown.is_sorted_by(|a, b| a < b), "{shown:?}");
}

#[test]
fn the_queue_stays_short_after_a_trial() {
    let mut r = PacedReceiver::on_trial();
    r.show_until(PacedReceiver::on_gpu);
    r.pace.gpu_paused.store(true, Ordering::Relaxed);
    for _ in 0..QUEUE_LEN + 10 {
        r.push();
    }
    let dropped = r.rx.stats().queue_dropped_frames;
    r.pace.gpu_paused.store(false, Ordering::Relaxed);
    assert!((9..=10).contains(&dropped), "dropped {dropped}"); // one may be in the decoder
}

#[test]
fn a_picture_decoded_during_a_reset_isnt_shown() {
    let mut r = PacedReceiver::on_trial();
    r.show_until(PacedReceiver::on_gpu);
    r.pace.gpu_paused.store(true, Ordering::Relaxed);
    r.push();
    std::thread::sleep(Duration::from_millis(50)); // it's in the decoder
    r.rx.reset(); // the viewer switches to another peer
    r.pace.gpu_paused.store(false, Ordering::Relaxed);
    r.push_as(true);
    assert_eq!(r.shown.recv_timeout(SECS_5), Ok(r.id - 1));
}

#[test]
fn the_cpu_gets_another_chance_in_the_next_share() {
    let mut r = PacedReceiver::new();
    r.pace.cpu_without_pictures.store(true, Ordering::Relaxed);
    let start = Instant::now();
    while !r.on_gpu() {
        assert!(start.elapsed() < SECS_5, "still on the CPU");
        r.push();
        std::thread::sleep(Duration::from_millis(1));
    }
    r.pace.cpu_without_pictures.store(false, Ordering::Relaxed); // a smaller picture
    // For this share that was it, but not for the next one.
    for on_gpu in [true, false] {
        r.rx.avoid_hardware(VideoCodec::Hevc);
        r.push_as(true);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(r.on_gpu(), on_gpu);
        r.rx.reset();
        r.id = 0;
    }
}

#[test]
fn hardware_that_hangs_on_every_close_is_avoided() {
    let stuck = stuck_receiver(Step::Close, false);
    assert_eq!(stuck.new_share().as_deref(), Some("mock-hw"));
    let mut id = 1;
    // The first one may just be slow, and the second one is the first that counts.
    for next in ["mock-hw", "mock-hw", "mock-cpu"] {
        stuck.rx.reset(); // closes the hardware decoder
        stuck.push_until_replaced(&mut id);
        stuck.rx.push(dummy_frame(id, true));
        stuck.decoded.recv_timeout(SECS_5).unwrap();
        assert_eq!(stuck.rx.stats().decoder_name.as_deref(), Some(next));
    }
    stuck.trap.release();
}

#[test]
fn new_share_recovers_a_receiver_stuck_in_the_old_one() {
    let StuckReceiver { rx, decoded, need_keyframe, trap, .. } = stuck_receiver(Step::Input, false);
    trap.once.store(true, Ordering::Relaxed);
    rx.push(dummy_frame(0, true));
    decoded.recv_timeout(SECS_5).unwrap();
    for id in 1..100 {
        rx.push(dummy_frame(id, false)); // the queue fills up
    }
    trap.wait_caught();
    rx.reset();
    std::thread::sleep(MOCK_STEP_LIMIT);
    // The new share's first frames already go to the new decoder.
    rx.push(dummy_frame(0, true));
    rx.push(dummy_frame(1, false));
    for _ in 0..2 {
        decoded.recv_timeout(SECS_5).expect("new share");
    }
    need_keyframe.recv_timeout(SECS_5).unwrap();
    assert_eq!(rx.stats().decoded_frames, 3);
    trap.release();
}

#[test]
fn receiver_drops_promptly_while_the_decoder_is_stuck() {
    let StuckReceiver { rx, decoded, trap, held, .. } = stuck_receiver(Step::Input, false);
    rx.push(dummy_frame(0, true));
    decoded.recv_timeout(SECS_5).unwrap();
    rx.push(dummy_frame(1, false));
    trap.wait_caught();
    let start = Instant::now();
    drop(rx);
    assert!(start.elapsed() < Duration::from_secs(2), "hung for {:?}", start.elapsed());
    assert!(held.upgrade().is_none(), "the stuck thread must not keep the call alive");
    trap.release();
}

#[test]
fn stopping_while_frames_are_queued_is_quick() {
    let (dtx, drx) = mpsc::channel();
    let rx = ReceiverInner::start_with_factory(
        Box::new(|_, _| Ok(Box::new(RejectEmpty))),
        Box::new(move |_| {
            let _ = dtx.send(());
            std::thread::sleep(Duration::from_millis(100)); // a slow viewer
        }),
        Box::new(|| {}),
    );
    for id in 0..20 {
        rx.push(dummy_frame(id, id == 0));
    }
    drx.recv_timeout(SECS_5).unwrap();
    drop(rx);
    assert!(drx.iter().count() <= 2, "the queue was decoded for nobody");
}

#[test]
fn receiver_gives_up_on_decoders_that_keep_getting_stuck() {
    let StuckReceiver { rx, decoded, trap, .. } = stuck_receiver(Step::Input, true);
    let start = Instant::now();
    let mut id = 0;
    // Every decoder manages one keyframe.
    while rx.stats().decoder_stalls < MAX_STUCK_THREADS as u64 {
        assert!(start.elapsed() < 4 * SECS_5);
        rx.push(dummy_frame(id, true));
        id += 1;
        std::thread::sleep(Duration::from_millis(16));
    }
    let before = rx.stats();
    for _ in 0..40 {
        rx.push(dummy_frame(id, true));
        id += 1;
        std::thread::sleep(Duration::from_millis(16));
    }
    let after = rx.stats();
    assert_eq!(after.decoder_stalls, MAX_STUCK_THREADS as u64);
    assert_eq!(after.queue_dropped_frames, before.queue_dropped_frames + 40);

    // Once the stuck ones return, so does the video.
    trap.release();
    while decoded.try_recv().is_ok() {}
    let start = Instant::now();
    while decoded.try_recv().is_err() {
        assert!(start.elapsed() < SECS_5, "no video");
        rx.push(dummy_frame(id, true));
        id += 1;
        std::thread::sleep(Duration::from_millis(16));
    }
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
