//! Screen-share quality harness.
//!
//! Synthetic desktop content (code editor, documents, typing, scrolling, a video
//! playing in a window; see [`scene`]) is shared end to end on a simulated clock
//! through the real encoder, pacing policy, bitrate controller and decoder, over a
//! link with the call's 1.5 Mbps budget (see [`sim`]). Every decoded picture is
//! scored against the picture that was captured (PSNR and SSIM on luma, see
//! [`metrics`]), so the report says what a viewer actually saw: how sharp, how soon
//! after a change, and with how much delay.
//!
//! Fast regression tests run with the normal suite at 960×540. The full matrix is
//! ignored by default:
//!
//! ```text
//! cargo test -p call-video --release quality_matrix -- --ignored --nocapture
//! QUALITY_SCENES=typing,scroll QUALITY_SIZES=1920x1080 QUALITY_FPS=30 \
//!   QUALITY_VARIANTS=legacy,default,refine300 cargo test …   # see `variant`
//! ```
//!
//! The same scenes run through the Windows hardware encoders and decoder in
//! `win/tests.rs` (`hardware_share_quality`).

pub(crate) mod metrics;
pub(crate) mod scene;
pub(crate) mod sim;

use std::time::Duration;

use scene::SceneKind;
use sim::{Report, SimConfig, SimEncoder, Source};

use crate::decoder::DecoderChoice;
use crate::encoder::{EncoderTuning, H264Encoder};
use crate::VideoCodec;
use openh264::encoder::Complexity;

/// The software sending path: the production openh264 wrapper, created on the first
/// frame at the share's settings and retuned per frame as the worker does.
pub(crate) struct OpenH264 {
    enc: Option<H264Encoder>,
    width: u32,
    height: u32,
    tuning: EncoderTuning,
    cut_divisor: u32,
    repeat_divisor: u32,
    last_was_new: bool,
}

impl OpenH264 {
    pub(crate) fn new(width: u32, height: u32, tuning: EncoderTuning, cut_divisor: u32, repeat_divisor: u32) -> Self {
        Self {
            enc: None,
            width,
            height,
            tuning,
            cut_divisor: cut_divisor.max(1),
            repeat_divisor: repeat_divisor.max(1),
            last_was_new: true,
        }
    }
}

impl SimEncoder for OpenH264 {
    fn label(&self) -> String {
        "openh264".into()
    }

    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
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
        let (w, h, tuning) = (self.width, self.height, self.tuning);
        let enc = match &mut self.enc {
            Some(e) => e,
            None => self.enc.insert(H264Encoder::with_tuning(w, h, fps, kbps, tuning).expect("encoder")),
        };
        let cut = new_picture && !self.last_was_new;
        self.last_was_new = new_picture;
        let kbps = if cut {
            kbps / self.cut_divisor
        } else if !new_picture {
            kbps / self.repeat_divisor
        } else {
            kbps
        };
        enc.set_bitrate_kbps(kbps.max(1));
        enc.set_fps(fps);
        if keyframe {
            enc.request_keyframe();
        }
        enc.encode(&src.yuv, ts_ms).expect("encode").map(|e| (e.data, e.keyframe))
    }
}

/// Run one software share and print its row.
pub(crate) fn run_software(cfg: &SimConfig, label: &str) -> Report {
    let mut enc = OpenH264::new(cfg.width, cfg.height, cfg.tuning, cfg.cut_divisor, cfg.repeat_divisor);
    let mut r = sim::run(cfg, &mut enc, DecoderChoice::Software);
    r.label = label.to_string();
    println!("{}", r.row());
    r
}

pub(crate) fn env_list(name: &str) -> Option<Vec<String>> {
    std::env::var(name).ok().map(|v| v.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect())
}

/// A configuration variant by name: `+`-joined modifiers applied to the shipped
/// settings, e.g. `default`, `legacy`, `refine1000` (ms), `gate50+refine500`, `legacy+net`.
pub(crate) fn variant(base: SimConfig, spec: &str) -> SimConfig {
    let mut c = base;
    for m in spec.split('+') {
        let num = |prefix: &str| m.strip_prefix(prefix).and_then(|v| v.parse::<u64>().ok());
        if m == "default" {
        } else if m == "legacy" {
            c = c.legacy();
        } else if m == "net" {
            c.rate_aware_resets = true;
        } else if m == "oldnet" {
            c.probe_rtt_aware_resets = false;
        } else if m == "probertt" {
            c.probe_rtt = true;
        } else if let Some(ms) = num("ack") {
            c.ack_delay_ms = ms as u32;
        } else if let Some(permille) = num("loss") {
            c.loss_permille = permille as u32;
        } else if let Some(n) = num("burst") {
            c.loss_burst = n as u32;
        } else if let Some(ms) = num("stall") {
            c.stall_ms = ms as u32;
        } else if let Some(n) = num("streams") {
            c.stream_limit = n as u32;
        } else if m == "v04" {
            c = c.v0_4();
        } else if m == "fifo" {
            c.fifo_frames = true;
        } else if m == "rr" {
            c.fifo_frames = false;
        } else if let Some(ms) = num("refine") {
            c.refine = Duration::from_millis(ms);
        } else if let Some(ms) = num("gate") {
            c.max_backlog = Duration::from_millis(ms);
        } else if m == "nogate" {
            c.max_backlog = Duration::MAX;
        } else if let Some(ms) = num("rtt") {
            c.rtt_ms = ms as u32;
        } else if let Some(k) = num("link") {
            c.link_kbps = k as u32;
            c.path_kbps = (k as u32 * 5 / 4).max(k as u32);
        } else if let Some(d) = num("rdiv") {
            c.repeat_divisor = d as u32;
        } else if let Some(d) = num("cut") {
            c.cut_divisor = d as u32;
        } else if m == "skip" {
            c.tuning.skip_frames = true;
        } else if m == "cxmed" {
            c.tuning.complexity = Complexity::Medium;
        } else if m == "cxhigh" {
            c.tuning.complexity = Complexity::High;
        } else if m == "noaq" {
            c.tuning.adaptive_quant = false;
        } else if m == "nobgd" {
            c.tuning.background_detection = false;
        } else if m == "rcts" {
            c.tuning.rate_control = openh264::encoder::RateControlMode::Timestamp;
        } else if m == "rcbr" {
            c.tuning.rate_control = openh264::encoder::RateControlMode::Bitrate;
        } else if m == "rcbuf" {
            c.tuning.rate_control = openh264::encoder::RateControlMode::Bufferbased;
        } else if m == "rcq" {
            c.tuning.rate_control = openh264::encoder::RateControlMode::Quality;
        } else if m == "noscd" {
            c.tuning.scene_change_detect = false;
        } else if let Some(q) = num("qpmin") {
            c.tuning.min_qp = q as u8;
        } else if let Some(q) = num("qpmax") {
            c.tuning.max_qp = q as u8;
        } else if let Some(f) = num("maxbr") {
            // maxbr10 = 1.0×, maxbr15 = 1.5×, maxbr30 = 3×
            c.tuning.max_bitrate = (f as u32, 10);
        } else if let Some(k) = num("max") {
            c.max_kbps = k as u32;
            c.start_kbps = c.start_kbps.min(c.max_kbps);
        } else {
            panic!("unknown variant modifier {m:?}");
        }
    }
    c
}

/// Scenes, sizes and frame rates for a matrix run, from `QUALITY_*` or the defaults.
pub(crate) fn matrix_axes() -> (Vec<SceneKind>, Vec<(u32, u32)>, Vec<u32>) {
    let scenes = match env_list("QUALITY_SCENES") {
        Some(names) => SceneKind::ALL.into_iter().filter(|k| names.iter().any(|n| n == k.name())).collect(),
        None => SceneKind::ALL.to_vec(),
    };
    let sizes = env_list("QUALITY_SIZES")
        .map(|v| {
            v.iter()
                .filter_map(|s| {
                    let (w, h) = s.split_once('x')?;
                    Some((w.parse().ok()?, h.parse().ok()?))
                })
                .collect()
        })
        .unwrap_or_else(|| vec![(1280, 720), (1920, 1080)]);
    let fps = env_list("QUALITY_FPS")
        .map(|v| v.iter().filter_map(|s| s.parse().ok()).collect())
        .unwrap_or_else(|| vec![30, 60]);
    (scenes, sizes, fps)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small enough to run with the normal test suite in a few seconds.
    const W: u32 = 960;
    const H: u32 = 540;

    fn quick(kind: SceneKind, fps: u32) -> Report {
        run_software(&SimConfig::capped(kind, W, H, fps), "default")
    }

    #[test]
    fn harness_sees_a_near_lossless_share() {
        // With bandwidth to spare the harness must report near-perfect pictures,
        // else it's measuring itself.
        let mut cfg = SimConfig::capped(SceneKind::EditorPages, W, H, 30);
        cfg.max_kbps = 20_000;
        cfg.start_kbps = 20_000;
        cfg.link_kbps = 100_000;
        cfg.path_kbps = 100_000;
        let r = run_software(&cfg, "lossless");
        assert!(r.ssim > 0.97 && r.psnr > 38.0, "{r:?}");
        assert_eq!(r.link_drops, 0, "{r:?}");
        assert!(r.latency_p95 < 60.0, "{r:?}");
    }

    #[test]
    fn harness_ranks_a_starved_share_lower() {
        // And it must see the damage when a share is squeezed: the same motion at a
        // quarter of the bitrate scores clearly worse.
        let fed = run_software(&SimConfig::capped(SceneKind::Video, W, H, 30), "fed");
        let mut cfg = SimConfig::capped(SceneKind::Video, W, H, 30);
        cfg.max_kbps = 300;
        cfg.start_kbps = 300;
        cfg.share_audio_kbps = 0;
        let starved = run_software(&cfg, "starved");
        assert!(starved.psnr < fed.psnr - 3.0 && starved.ssim < fed.ssim, "{starved:?} vs {fed:?}");
        assert!(starved.kbps < 400.0, "{starved:?}");
    }

    #[test]
    #[ignore = "prints the quality matrix; slow"]
    fn quality_matrix() {
        let (scenes, sizes, fpss) = matrix_axes();
        let variants = env_list("QUALITY_VARIANTS").unwrap_or_else(|| vec!["legacy".into(), "default".into()]);
        println!("{}", Report::header());
        for &(w, h) in &sizes {
            for &fps in &fpss {
                for &kind in &scenes {
                    for v in &variants {
                        run_software(&variant(SimConfig::capped(kind, w, h, fps), v), v);
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "one traced run: QUALITY_TRACE=1 QUALITY_SCENES=video QUALITY_SIZES=960x540 QUALITY_FPS=30"]
    fn quality_trace() {
        let (scenes, sizes, fpss) = matrix_axes();
        let spec = env_list("QUALITY_VARIANTS").and_then(|v| v.into_iter().next()).unwrap_or_else(|| "default".into());
        let cfg = variant(SimConfig::capped(scenes[0], sizes[0].0, sizes[0].1, fpss[0]), &spec);
        run_software(&cfg, &spec);
    }

    // Regression tests: what the harness found broken under the call cap, each checked
    // against the shipped settings and, where it was broken, against `legacy` too, so a
    // change that brings the problem back (or a harness that stops seeing it) fails.

    #[test]
    fn video_keeps_moving_under_the_cap() {
        // Before: keyframes took ~0.5 s, deltas overtook them, the viewer asked for a new
        // keyframe that reset the one on its way: ~5% of frames shown, ~0.3 s behind.
        // (The receiver now keeps those deltas, so the old sender does better today, but
        // still pays in keyframes and picture quality.)
        let r = quick(SceneKind::Video, 30);
        assert!(r.shown_ratio > 0.75, "{r:?}");
        assert_eq!(r.keyframe_requests, 0, "{r:?}");
        assert!(r.link_drops <= 2, "{r:?}");
        assert!(r.psnr > 38.0, "{r:?}");
        assert!(r.latency_p95 < 250.0, "{r:?}");
        let legacy = run_software(&SimConfig::capped(SceneKind::Video, W, H, 30).legacy(), "legacy");
        assert!(legacy.keyframe_requests >= 3 && legacy.link_drops > 10, "{legacy:?}");
        assert!(legacy.shown_ratio < r.shown_ratio - 0.05 && legacy.psnr < r.psnr - 3.0, "{legacy:?} vs {r:?}");
    }

    #[test]
    fn video_keeps_moving_at_60_fps() {
        let r = quick(SceneKind::Video, 60);
        assert!(r.shown_ratio > 0.75, "{r:?}");
        assert_eq!(r.keyframe_requests, 0, "{r:?}");
        assert!(r.psnr > 37.0, "{r:?}");
    }

    #[test]
    fn packet_loss_costs_neither_frames_nor_keyframes() {
        // A lost packet holds its frame up for a round trip while the link keeps
        // delivering the ones behind it: 5 or more at 60 fps. Before, the receiver gave
        // up at 3 and threw them away, then did the same to the deltas overtaking the
        // keyframe it had asked for: 67% of frames shown, 4 requests.
        let clean = SimConfig { rtt_ms: 90, ..SimConfig::capped(SceneKind::Video, W, H, 60) };
        let lossy = SimConfig { loss_permille: 10, ..clean.clone() };
        let (clean, lossy) = (run_software(&clean, "rtt90"), run_software(&lossy, "rtt90+loss10"));
        assert_eq!((lossy.keyframes, lossy.keyframe_requests), (1, 0), "{lossy:?}");
        assert!(lossy.shown_ratio > clean.shown_ratio - 0.03, "{lossy:?} vs {clean:?}");
        assert!(lossy.psnr > clean.psnr - 0.5, "{lossy:?} vs {clean:?}");
    }

    /// A video shared at 60 fps over a bad link, with today's rules and those of 0.4.
    fn bad_link(link: &str) -> (Report, Report) {
        let base = SimConfig::capped(SceneKind::Video, W, H, 60);
        let run = |spec: &str| run_software(&variant(base.clone(), spec), spec);
        (run(link), run(&format!("v04+{link}")))
    }

    #[test]
    fn a_distant_viewer_is_not_held_up_by_the_stream_limit() {
        // At 300 ms over 20 frames are on their way at any time. With 16 streams the rest
        // waited at the sender until they were late.
        let (now, before) = bad_link("rtt300");
        assert_eq!((now.keyframes, now.link_drops), (1, 0), "{now:?}");
        assert!(now.shown_ratio > 0.85, "{now:?}");
        assert!(before.shown_ratio < 0.75 && before.link_drops > 50, "{before:?}");
    }

    #[test]
    fn a_lossy_distant_viewer_keeps_watching() {
        // Frames that had lost a packet were reset before the resent one could arrive, and
        // the viewer asked for a keyframe before it could either: a cycle of keyframes.
        for (link, shown) in [("rtt300+loss30", 0.75), ("rtt300+loss100", 0.65), ("rtt300+loss50+burst3", 0.7)] {
            let (now, before) = bad_link(link);
            assert!(now.keyframe_requests <= 1 && now.keyframes <= 2, "{now:?}");
            assert!(now.shown_ratio > shown, "{now:?}");
            assert!(before.keyframe_requests >= 5 && before.shown_ratio < 0.5, "{before:?}");
        }
    }

    #[test]
    fn relay_stalls_reset_nothing() {
        // Nothing arrives for a while, then everything: no frame was late for the link.
        for link in ["rtt200+stall250", "rtt200+stall600"] {
            let (now, before) = bad_link(link);
            assert_eq!((now.link_drops, now.keyframe_requests), (0, 0), "{now:?}");
            assert!(now.shown_ratio > 0.85, "{now:?}");
            assert!(before.link_drops > 50, "{before:?}");
            assert!(now.kbps > before.kbps, "{now:?} vs {before:?}");
        }
    }

    #[test]
    fn scrolling_needs_no_keyframes() {
        let r = quick(SceneKind::Scroll, 30);
        assert_eq!((r.keyframes, r.keyframe_requests), (1, 0), "{r:?}");
        assert!(r.shown_ratio > 0.15, "{r:?}");
        assert!(r.psnr > 37.0, "{r:?}");
    }

    #[test]
    fn typing_shows_every_keystroke_promptly() {
        let r = quick(SceneKind::Typing, 30);
        assert!(r.shown_ratio > 0.9, "{r:?}");
        assert!(r.latency_p95 < 80.0, "{r:?}");
        assert!(r.psnr > 45.0 && r.ssim_p1 > 0.96, "{r:?}");
    }

    #[test]
    fn still_text_sharpens_at_1080p() {
        // A page of code at 1080p: the first encode after a flip is starved; refinement
        // makes it near-lossless within a second. Before, it stayed blurred (~35 dB,
        // worst SSIM windows ~0.7: unreadable small text).
        let cfg = SimConfig::capped(SceneKind::EditorPages, 1920, 1080, 30);
        let r = run_software(&cfg, "default");
        assert!(r.psnr_at_2s > 50.0 && r.ssim_p1 > 0.975, "{r:?}");
        assert!(r.settle_98_ms.is_some_and(|ms| ms < 1200.0), "{r:?}");
        assert_eq!(r.link_drops, 0, "{r:?}");
        let legacy = run_software(&cfg.legacy(), "legacy");
        assert!(legacy.psnr_at_2s < 40.0 && legacy.ssim_p1 < 0.8, "{legacy:?}");
    }

    #[test]
    fn probe_rtt_does_not_cause_keyframe_churn() {
        // Real relay call profile: 85 ms RTT, 25 ms QUIC ACK delay, periodic BBRv3 ProbeRTT
        // window dips to 5808 B. Old reset rules tripped over ProbeRTT and triggered resets
        // + keyframe churn; the cwnd-aware/stretched rules keep the share smooth.
        let mut cfg = SimConfig::capped(SceneKind::Video, W, H, 60);
        cfg.rtt_ms = 85;
        cfg.ack_delay_ms = 25;
        cfg.probe_rtt = true;
        let fixed = run_software(&cfg, "probertt+default");
        assert_eq!(fixed.keyframe_requests, 0, "{fixed:?}");
        assert!(fixed.link_drops <= 2, "{fixed:?}");
        assert!(fixed.shown_ratio > 0.70, "{fixed:?}");
        assert!(fixed.psnr > 36.0, "{fixed:?}");

        let mut old = cfg;
        old.probe_rtt_aware_resets = false;
        let before = run_software(&old, "probertt+oldnet");
        assert!(
            before.link_drops > fixed.link_drops && before.keyframe_requests >= 1,
            "expected old reset rules to churn under ProbeRTT: {before:?} vs {fixed:?}"
        );
    }
}
