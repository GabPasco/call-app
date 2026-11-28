//! AIMD bitrate / fps controller. Deterministic: time is the number of samples
//! (one per second), so it is fully unit-testable.

use crate::{LinkSample, ShareSettings};

pub(crate) const MIN_KBPS: u32 = 300;
pub(crate) const MAX_KBPS: u32 = 6000;
/// Multiplicative decrease on congestion.
const DECREASE: f64 = 0.8;
/// Additive-ish increase (+10%) after this many clean samples in a row.
const INCREASE: f64 = 1.1;
const CLEAN_SAMPLES_TO_INCREASE: u32 = 5;
/// Loss ratio above which a sample counts as congested.
const LOSS_THRESHOLD: f64 = 0.02;
/// RTT above `baseline * RTT_RISE` (and at least `RTT_MIN_RISE_MS` above it) is congestion.
const RTT_RISE: f64 = 1.5;
const RTT_MIN_RISE_MS: f64 = 20.0;

/// fps ladder thresholds (kbps), with hysteresis: drop below `*_DOWN`, climb back at `*_UP`.
const TO_15_DOWN: u32 = 800;
const TO_30_UP: u32 = 1000;
const TO_10_DOWN: u32 = 400;
const TO_15_UP: u32 = 500;

#[derive(Debug, Clone)]
pub(crate) struct Controller {
    bitrate_kbps: u32,
    max_kbps: u32,
    /// Clean samples needed before an increase, and the increase factor.
    ramp: (u32, f64),
    /// Index into the fps ladder: 0 = full fps, 1 = 15, 2 = 10.
    level: usize,
    ladder: [u32; 3],
    clean_samples: u32,
    /// Smoothed "uncongested" RTT in ms; `None` until the first valid sample.
    rtt_baseline: Option<f64>,
}

impl Controller {
    pub(crate) fn new(initial: ShareSettings) -> Self {
        Self::with_max(initial, MAX_KBPS)
    }

    /// Like `new`, but up to `max_kbps`. Above the default ceiling the controller also
    /// ramps faster (+15% every 2 clean seconds), or reaching tens of Mbps would take
    /// minutes.
    pub(crate) fn with_max(initial: ShareSettings, max_kbps: u32) -> Self {
        let full = initial.fps.max(1);
        let max_kbps = max_kbps.max(MIN_KBPS);
        let ramp = if max_kbps > MAX_KBPS { (2, 1.15) } else { (CLEAN_SAMPLES_TO_INCREASE, INCREASE) };
        let mut c = Self {
            bitrate_kbps: initial.bitrate_kbps.clamp(MIN_KBPS, max_kbps),
            max_kbps,
            ramp,
            level: 0,
            ladder: [full, full.min(15), full.min(10)],
            clean_samples: 0,
            rtt_baseline: None,
        };
        c.level = c.next_level();
        c
    }

    pub(crate) fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps
    }

    pub(crate) fn fps(&self) -> u32 {
        self.ladder[self.level]
    }

    pub(crate) fn update(&mut self, s: LinkSample) -> Option<(u32, u32)> {
        let before = (self.bitrate_kbps, self.fps());

        if self.is_congested(&s) {
            self.clean_samples = 0;
            self.bitrate_kbps = scale(self.bitrate_kbps, DECREASE, self.max_kbps);
        } else {
            self.clean_samples += 1;
            if self.clean_samples >= self.ramp.0 {
                self.clean_samples = 0;
                self.bitrate_kbps = scale(self.bitrate_kbps, self.ramp.1, self.max_kbps);
            }
        }
        self.level = self.next_level();

        let after = (self.bitrate_kbps, self.fps());
        (after != before).then_some(after)
    }

    /// Checks the sample for congestion and folds its RTT into the baseline.
    fn is_congested(&mut self, s: &LinkSample) -> bool {
        let loss = s.sent_delta > 0 && (s.lost_delta as f64 / s.sent_delta as f64) > LOSS_THRESHOLD;

        let mut rtt_rising = false;
        if s.rtt_ms > 0 {
            let rtt = s.rtt_ms as f64;
            match self.rtt_baseline {
                None => self.rtt_baseline = Some(rtt),
                Some(base) => {
                    rtt_rising = rtt > base * RTT_RISE && rtt - base > RTT_MIN_RISE_MS;
                    // Follow drops quickly and rises slowly, so a queue building up
                    // keeps reading as "rising" while a real path change is absorbed
                    // over ~20 s.
                    let alpha = if rtt < base { 0.5 } else { 0.05 };
                    self.rtt_baseline = Some(base + alpha * (rtt - base));
                }
            }
        }

        // The transport drops a frame when a newer one replaced it while it was late or
        // the link was backlogged. A few of those happen on a healthy link (around
        // keyframes, short spikes); only a large share (more than half the frames of
        // the last second) means the link can't keep up.
        let dropping = s.dropped_frames_delta > u64::from(self.fps()) / 2;

        loss || rtt_rising || dropping
    }

    /// fps level for the current bitrate, with hysteresis relative to the current level.
    fn next_level(&self) -> usize {
        let br = self.bitrate_kbps;
        match self.level {
            0 if br < TO_10_DOWN => 2,
            0 if br < TO_15_DOWN => 1,
            1 if br < TO_10_DOWN => 2,
            1 if br >= TO_30_UP => 0,
            2 if br >= TO_30_UP => 0,
            2 if br >= TO_15_UP => 1,
            l => l,
        }
    }
}

fn scale(kbps: u32, factor: f64, max_kbps: u32) -> u32 {
    ((kbps as f64 * factor).round() as u32).clamp(MIN_KBPS, max_kbps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean() -> LinkSample {
        LinkSample { rtt_ms: 40, lost_delta: 0, sent_delta: 500, dropped_frames_delta: 0 }
    }
    fn lossy() -> LinkSample {
        LinkSample { lost_delta: 50, ..clean() }
    }

    #[test]
    fn high_ceiling_ramps_faster() {
        let mut c = Controller::with_max(ShareSettings { bitrate_kbps: 10_000, fps: 120, ..Default::default() }, 40_000);
        assert_eq!(c.bitrate_kbps(), 10_000);
        for _ in 0..20 {
            c.update(clean());
        }
        // 10 increases of 15%: 10 Mbps → ~40 Mbps (capped).
        assert_eq!(c.bitrate_kbps(), 40_000);
        assert_eq!(c.fps(), 120);
        c.update(lossy());
        assert_eq!(c.bitrate_kbps(), 32_000);
    }

    fn ctl() -> Controller {
        Controller::new(ShareSettings::default())
    }

    #[test]
    fn starts_at_initial_settings() {
        let c = ctl();
        assert_eq!((c.bitrate_kbps(), c.fps()), (2500, 30));
        // Out-of-range initial bitrate is clamped; a low one starts at a lower fps.
        let c = Controller::new(ShareSettings { bitrate_kbps: 50, ..Default::default() });
        assert_eq!((c.bitrate_kbps(), c.fps()), (300, 10));
        let c = Controller::new(ShareSettings { bitrate_kbps: 99_999, ..Default::default() });
        assert_eq!(c.bitrate_kbps(), 6000);
    }

    #[test]
    fn backs_off_on_loss() {
        let mut c = ctl();
        assert_eq!(c.update(lossy()), Some((2000, 30)));
        assert_eq!(c.update(lossy()), Some((1600, 30)));
    }

    #[test]
    fn small_loss_is_tolerated() {
        let mut c = ctl();
        // 1% loss: below the 2% threshold.
        let s = LinkSample { lost_delta: 5, sent_delta: 500, ..clean() };
        assert_eq!(c.update(s), None);
    }

    #[test]
    fn backs_off_on_dropped_frames_and_rtt_rise() {
        let mut c = ctl();
        // A few dropped frames are normal and are ignored...
        assert_eq!(c.update(LinkSample { dropped_frames_delta: 15, ..clean() }), None);
        // ...but more than half the frame rate is congestion.
        assert_eq!(c.update(LinkSample { dropped_frames_delta: 16, ..clean() }), Some((2000, 30)));

        let mut c = ctl();
        assert_eq!(c.update(clean()), None); // baseline 40 ms
        assert_eq!(c.update(LinkSample { rtt_ms: 55, ..clean() }), None); // +37%: fine
        assert_eq!(c.update(LinkSample { rtt_ms: 120, ..clean() }), Some((2000, 30)));
    }

    #[test]
    fn rtt_jitter_at_low_rtt_is_not_congestion() {
        let mut c = ctl();
        c.update(LinkSample { rtt_ms: 4, ..clean() });
        // 3x the baseline but only +8 ms.
        assert_eq!(c.update(LinkSample { rtt_ms: 12, ..clean() }), None);
    }

    #[test]
    fn recovers_after_five_clean_seconds() {
        let mut c = ctl();
        c.update(lossy()); // 2000
        for _ in 0..4 {
            assert_eq!(c.update(clean()), None);
        }
        assert_eq!(c.update(clean()), Some((2200, 30)));
        // A congested sample restarts the clean streak.
        for _ in 0..4 {
            c.update(clean());
        }
        c.update(lossy()); // 1760
        for _ in 0..4 {
            assert_eq!(c.update(clean()), None);
        }
        assert_eq!(c.update(clean()), Some((1936, 30)));
    }

    #[test]
    fn clamps() {
        let mut c = ctl();
        for _ in 0..50 {
            c.update(lossy());
        }
        assert_eq!(c.bitrate_kbps(), MIN_KBPS);
        assert_eq!(c.update(lossy()), None, "already at the floor");

        let mut c = ctl();
        for _ in 0..500 {
            c.update(clean());
        }
        assert_eq!(c.bitrate_kbps(), MAX_KBPS);
        for _ in 0..4 {
            c.update(clean());
        }
        assert_eq!(c.update(clean()), None, "already at the ceiling");
    }

    #[test]
    fn fps_steps_down_and_up_with_hysteresis() {
        let mut c = ctl();
        let mut fps_seen = vec![];
        while c.bitrate_kbps() > MIN_KBPS {
            c.update(lossy());
            fps_seen.push((c.bitrate_kbps(), c.fps()));
        }
        // 2500→2000→1600→1280→1024→819→655→524→419→335→300
        assert!(fps_seen.contains(&(819, 30)));
        assert!(fps_seen.contains(&(655, 15)));
        assert!(fps_seen.contains(&(419, 15)));
        assert!(fps_seen.contains(&(335, 10)));
        assert_eq!(c.fps(), 10);

        // Recover: 300→330→363→399→439→483→531 (15 fps at >= 500)…
        let mut ups = vec![];
        while c.bitrate_kbps() < 1100 {
            if let Some(change) = c.update(clean()) {
                ups.push(change);
            }
        }
        assert!(ups.contains(&(483, 10)), "{ups:?}");
        assert!(ups.contains(&(531, 15)), "{ups:?}");
        // 800..1000 stays at 15 fps (hysteresis), 30 again at >= 1000.
        assert!(ups.iter().any(|&(b, f)| (800..1000).contains(&b) && f == 15), "{ups:?}");
        assert!(ups.iter().any(|&(b, f)| b >= 1000 && f == 30), "{ups:?}");
    }

    #[test]
    fn respects_lower_initial_fps() {
        let mut c = Controller::new(ShareSettings { fps: 12, ..Default::default() });
        assert_eq!(c.fps(), 12);
        for _ in 0..50 {
            c.update(lossy());
        }
        assert_eq!(c.fps(), 10);
        let c = Controller::new(ShareSettings { fps: 5, ..Default::default() });
        assert_eq!(c.fps(), 5);
    }

    #[test]
    fn no_change_returns_none() {
        let mut c = ctl();
        for _ in 0..4 {
            assert_eq!(c.update(clean()), None);
        }
        // No packets sent: no loss information, counts as clean.
        let mut c = ctl();
        assert_eq!(c.update(LinkSample::default()), None);
    }
}
