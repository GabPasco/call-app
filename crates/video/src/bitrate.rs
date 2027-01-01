//! AIMD bitrate / fps controller. Deterministic: time is the number of samples
//! (one per second), so it is fully unit-testable.

use crate::{LinkSample, ShareSettings};

pub(crate) const MIN_KBPS: u32 = 300;
/// Default ceiling: what a share gets under the call's 1.5 Mbps cap once voice and
/// packet overhead are budgeted (the app passes its own ceiling with `with_max`).
pub(crate) const MAX_KBPS: u32 = 1300;
/// Ceilings above this ramp up faster (see `with_max`).
const FAST_RAMP_ABOVE_KBPS: u32 = 6000;
/// Multiplicative decrease on congestion.
const DECREASE: f64 = 0.8;
/// Cautious increase (+10%) after this many clean samples in a row.
const INCREASE: f64 = 1.1;
const CLEAN_SAMPLES_TO_INCREASE: u32 = 5;
/// Faster ramp (+15% every 2 clean samples) used on high-ceiling hardware shares before
/// congestion is observed (or after sustained recovery).
const FAST_INCREASE: f64 = 1.15;
const FAST_CLEAN_SAMPLES: u32 = 2;
/// Consecutive cautious increases without congestion before re-enabling fast ramp.
const CAUTIOUS_STREAK_TO_REENABLE_FAST: u32 = 3;
/// Loss beyond what the path is known to lose anyway that makes us send less.
const LOSS_THRESHOLD: f64 = 0.02;
/// Weight of a new sample in the smoothed loss ratio: a second carries only 50 to 200
/// packets, so one sample says little.
const LOSS_SMOOTHING: f64 = 0.3;
/// Samples at the lower bitrate before [`LossTrial`] is judged: the smoothed loss then
/// consists almost only of packets sent since.
const TRIAL_SAMPLES: u32 = 5;
/// RTT above `baseline * RTT_RISE` (and at least `RTT_MIN_RISE_MS` above it) is congestion.
const RTT_RISE: f64 = 1.5;
const RTT_MIN_RISE_MS: f64 = 20.0;

/// fps ladder thresholds (kbps), with hysteresis: drop below `*_DOWN`, climb back at `*_UP`.
/// Sized for the 300–1300 kbps range a share has under the call's 1.5 Mbps cap: the
/// full rate (up to 60 fps) runs from 1 Mbps, and fewer, sharper frames take over as
/// the link degrades.
const TO_30_DOWN: u32 = 800;
const TO_FULL_UP: u32 = 1000;
const TO_15_DOWN: u32 = 450;
const TO_30_UP: u32 = 550;
const TO_10_DOWN: u32 = 330;
const TO_15_UP: u32 = 380;

/// Per-link smoothed RTT baseline and queue-buildup detector.
///
/// Tracks an asymmetric EWMA (`alpha = 0.5` on drops, `0.05` on rises) so a queue
/// building up keeps reading as rising while a real path change is absorbed over ~20 s.
/// A queue lasts, so one high sample alone, normal on Wi-Fi and mobile, isn't one.
/// Kept separate so a group sharer can track one baseline per watching peer rather than
/// collapsing heterogeneous RTTs into a single max.
#[derive(Debug, Clone, Default)]
pub struct RttTracker {
    baseline: Option<f64>,
    /// The previous sample was high.
    was_high: bool,
}

impl RttTracker {
    /// Fold a 1 Hz RTT sample into the baseline; returns `true` if the RTT has been far
    /// enough above baseline for two samples in a row to indicate queueing congestion.
    pub fn observe(&mut self, rtt_ms: u32) -> bool {
        if rtt_ms == 0 {
            return false;
        }
        let rtt = f64::from(rtt_ms);
        match self.baseline {
            None => {
                self.baseline = Some(rtt);
                false
            }
            Some(base) => {
                let high = rtt > base * RTT_RISE && rtt - base > RTT_MIN_RISE_MS;
                let was_high = std::mem::replace(&mut self.was_high, high);
                let alpha = if rtt < base { 0.5 } else { 0.05 };
                self.baseline = Some(base + alpha * (rtt - base));
                high && was_high
            }
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Packet loss without other signs of congestion may be ours or the path's (bad Wi-Fi,
/// mobile). Sending less tells: it only helps against our own.
#[derive(Debug, Clone)]
struct LossTrial {
    /// Bitrate and loss before the cut.
    kbps: u32,
    loss: f64,
    samples: u32,
}

impl LossTrial {
    /// Whether the loss stayed closer to what it was than to what a full link would lose
    /// now: that one drops what it can't carry, `1 - capacity / rate`.
    fn is_random(&self, loss_now: f64) -> bool {
        let if_ours = ((self.loss - (1.0 - DECREASE)) / DECREASE).max(0.0);
        loss_now > (self.loss + if_ours) / 2.0
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Controller {
    bitrate_kbps: u32,
    max_kbps: u32,
    /// Fast ramp is enabled on high-ceiling shares until congestion is hit, then
    /// switches to cautious probing to avoid sawtoothing on constrained links (e.g. relay).
    fast_ramp: bool,
    cautious_increases: u32,
    /// Index into the fps ladder: 0 = full fps, 1 = 30, 2 = 15, 3 = 10.
    level: usize,
    ladder: [u32; 4],
    clean_samples: u32,
    /// Smoothed "uncongested" RTT in ms; used by single-link `update`.
    rtt: RttTracker,
    /// Smoothed loss ratio, and how much of it is there whatever we send.
    loss: f64,
    background_loss: f64,
    trial: Option<LossTrial>,
}

impl Controller {
    pub(crate) fn new(initial: ShareSettings) -> Self {
        Self::with_max(initial, MAX_KBPS)
    }

    /// Like `new`, but up to `max_kbps`. Above 6 Mbps the controller ramps
    /// faster (+15% every 2 clean seconds) until congestion is observed, then falls back
    /// to cautious probing (+10% every 5 clean seconds).
    pub(crate) fn with_max(initial: ShareSettings, max_kbps: u32) -> Self {
        let full = initial.fps.max(1);
        let max_kbps = max_kbps.max(MIN_KBPS);
        let mut c = Self {
            bitrate_kbps: initial.bitrate_kbps.clamp(MIN_KBPS, max_kbps),
            max_kbps,
            fast_ramp: max_kbps > FAST_RAMP_ABOVE_KBPS,
            cautious_increases: 0,
            level: 0,
            ladder: [full, full.min(30), full.min(15), full.min(10)],
            clean_samples: 0,
            rtt: RttTracker::default(),
            loss: 0.0,
            background_loss: 0.0,
            trial: None,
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
        let rtt_rising = self.rtt.observe(s.rtt_ms);
        self.update_with_rtt(s, rtt_rising)
    }

    /// Like `update`, but uses an externally evaluated `rtt_rising` signal (for group
    /// shares that track an [`RttTracker`] per watching peer).
    pub(crate) fn update_with_rtt(&mut self, s: LinkSample, rtt_rising: bool) -> Option<(u32, u32)> {
        let before = (self.bitrate_kbps, self.fps());
        self.track_loss(&s);

        if rtt_rising || self.is_dropping(&s) {
            self.trial = None;
            self.cut();
        } else if let Some(trial) = self.trial.as_mut().filter(|t| t.samples + 1 < TRIAL_SAMPLES) {
            trial.samples += 1;
            let clean = loss_ratio(&s).is_none_or(|l| l <= LOSS_THRESHOLD) && s.dropped_frames_delta == 0;
            self.clean_samples = if clean { self.clean_samples + 1 } else { 0 };
        } else if let Some(trial) = self.trial.take_if(|t| t.is_random(self.loss)) {
            self.background_loss = self.loss;
            self.clean_samples = 0;
            self.bitrate_kbps = trial.kbps.min(self.ceiling());
        } else if self.loss > self.background_loss * 1.5 + LOSS_THRESHOLD {
            // The smoothed loss lags behind. That matters when a cut can't end our own loss,
            // as that would then look as if the cut hadn't helped.
            let loss = loss_ratio(&s).filter(|&l| l > 1.0 - DECREASE).unwrap_or(0.0).max(self.loss);
            self.trial = Some(LossTrial { kbps: self.bitrate_kbps, loss, samples: 0 });
            self.cut();
        } else if s.dropped_frames_delta > 0 {
            self.trial = None;
            // Mild frame dropping isn't enough to cut bitrate yet, but the link is near
            // capacity: hold steady instead of ramping higher.
            self.clean_samples = 0;
        } else {
            self.trial = None;
            self.clean_samples += 1;
            let (needed, factor) = if self.fast_ramp {
                (FAST_CLEAN_SAMPLES, FAST_INCREASE)
            } else {
                (CLEAN_SAMPLES_TO_INCREASE, INCREASE)
            };
            if self.clean_samples >= needed {
                self.clean_samples = 0;
                self.bitrate_kbps = scale(self.bitrate_kbps, factor, self.ceiling());
                if !self.fast_ramp && self.max_kbps > FAST_RAMP_ABOVE_KBPS {
                    self.cautious_increases += 1;
                    if self.cautious_increases >= CAUTIOUS_STREAK_TO_REENABLE_FAST {
                        self.fast_ramp = true;
                        self.cautious_increases = 0;
                    }
                }
            }
        }
        self.level = self.next_level();

        let after = (self.bitrate_kbps, self.fps());
        (after != before).then_some(after)
    }

    fn cut(&mut self) {
        self.clean_samples = 0;
        self.fast_ramp = false;
        self.cautious_increases = 0;
        self.bitrate_kbps = scale(self.bitrate_kbps, DECREASE, self.max_kbps);
    }

    fn track_loss(&mut self, s: &LinkSample) {
        let Some(ratio) = loss_ratio(s) else { return };
        self.loss += LOSS_SMOOTHING * (ratio - self.loss);
        if self.loss < self.background_loss {
            self.background_loss += 0.1 * (self.loss - self.background_loss);
        }
    }

    /// What is lost is sent again, which must fit the link (and the call's cap) too.
    fn ceiling(&self) -> u32 {
        ((f64::from(self.max_kbps) * (1.0 - self.background_loss)) as u32).max(MIN_KBPS)
    }

    /// More than ~10% of frames dropped in a second (at least > 2 frames) means the link
    /// can't keep up at this bitrate.
    fn is_dropping(&self, s: &LinkSample) -> bool {
        s.dropped_frames_delta > (u64::from(self.fps()) / 10).max(2)
    }

    /// fps level for the current bitrate, with hysteresis relative to the current level.
    fn next_level(&self) -> usize {
        let br = self.bitrate_kbps;
        match self.level {
            0 if br < TO_10_DOWN => 3,
            0 if br < TO_15_DOWN => 2,
            0 if br < TO_30_DOWN => 1,
            1 if br < TO_10_DOWN => 3,
            1 if br < TO_15_DOWN => 2,
            1 if br >= TO_FULL_UP => 0,
            2 if br < TO_10_DOWN => 3,
            2 if br >= TO_FULL_UP => 0,
            2 if br >= TO_30_UP => 1,
            3 if br >= TO_FULL_UP => 0,
            3 if br >= TO_30_UP => 1,
            3 if br >= TO_15_UP => 2,
            l => l,
        }
    }
}

/// `None` if nothing was sent.
fn loss_ratio(s: &LinkSample) -> Option<f64> {
    (s.sent_delta > 0).then(|| (s.lost_delta as f64 / s.sent_delta as f64).min(1.0))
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
    /// Loss with frames falling behind: the link is full.
    fn congested() -> LinkSample {
        LinkSample { dropped_frames_delta: 10, ..lossy() }
    }
    /// Loses `loss` of the packets.
    fn losing(loss: f64) -> LinkSample {
        LinkSample { lost_delta: (loss * 500.0).round() as u64, ..clean() }
    }

    #[test]
    fn high_ceiling_ramps_faster() {
        let mut c = Controller::with_max(ShareSettings { bitrate_kbps: 10_000, fps: 60, ..Default::default() }, 40_000);
        assert_eq!(c.bitrate_kbps(), 10_000);
        for _ in 0..20 {
            c.update(clean());
        }
        // 10 increases of 15%: 10 Mbps → ~40 Mbps (capped).
        assert_eq!(c.bitrate_kbps(), 40_000);
        assert_eq!(c.fps(), 60);
        c.update(lossy());
        assert_eq!(c.bitrate_kbps(), 32_000);
    }

    fn ctl() -> Controller {
        Controller::new(ShareSettings::default())
    }

    #[test]
    fn starts_at_initial_settings() {
        let c = ctl();
        assert_eq!((c.bitrate_kbps(), c.fps()), (1000, 30));
        // Out-of-range initial bitrate is clamped; a low one starts at a lower fps.
        let c = Controller::new(ShareSettings { bitrate_kbps: 50, ..Default::default() });
        assert_eq!((c.bitrate_kbps(), c.fps()), (300, 10));
        let c = Controller::new(ShareSettings { bitrate_kbps: 99_999, ..Default::default() });
        assert_eq!(c.bitrate_kbps(), 1300);
    }

    #[test]
    fn backs_off_on_loss() {
        let mut c = ctl();
        assert_eq!(c.update(lossy()), Some((800, 30)));
        // Whether sending less helps takes a few seconds to tell...
        assert_eq!(c.update(lossy()), None);
        // ...unless frames fall behind too.
        assert_eq!(c.update(congested()), Some((640, 30)));
    }

    #[test]
    fn loss_that_sending_less_does_not_help_is_lived_with() {
        for loss in [0.03, 0.05, 0.1] {
            let mut c = Controller::new(ShareSettings { bitrate_kbps: 1300, ..Default::default() });
            let mut lowest = MAX_KBPS;
            for _ in 0..60 {
                c.update(losing(loss));
                lowest = lowest.min(c.bitrate_kbps());
            }
            assert_eq!(lowest, 1040, "{loss}: cut once to find out");
            // What is resent needs room under the cap.
            let ceiling = f64::from(MAX_KBPS) * (1.0 - loss);
            assert!((f64::from(c.bitrate_kbps()) - ceiling).abs() < 20.0, "{loss}: {} kbps", c.bitrate_kbps());
            // The path clears up: so does the ceiling.
            for _ in 0..60 {
                c.update(clean());
            }
            assert!(c.bitrate_kbps() > MAX_KBPS * 99 / 100, "{}", c.bitrate_kbps());
        }
    }

    #[test]
    fn loss_from_sending_more_than_the_link_takes_is_backed_off() {
        // Drops what exceeds 700 kbps, with no queue and no late frames to show for it.
        for random in [0.0, 0.03] {
            let mut c = Controller::new(ShareSettings { bitrate_kbps: 1300, ..Default::default() });
            let mut late = vec![];
            for i in 0..120 {
                let over = (1.0 - 700.0 / f64::from(c.bitrate_kbps())).max(0.0);
                c.update(losing(over + random));
                if i >= 30 {
                    late.push(c.bitrate_kbps());
                }
            }
            let mean = late.iter().sum::<u32>() / late.len() as u32;
            assert!((560..=800).contains(&mean), "{random}: {mean} kbps, {late:?}");
        }
    }

    #[test]
    fn a_single_high_rtt_is_not_a_queue() {
        let mut rtt = RttTracker::default();
        for sample in [200, 200, 450, 200, 450, 210, 200, 450, 200] {
            assert!(!rtt.observe(sample), "{sample}");
        }
        assert!(!rtt.observe(450));
        assert!(rtt.observe(450));
        rtt.reset();
        assert!(!rtt.observe(450));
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
        // A few dropped frames (<= 10% of 30 fps = 3) hold steady without backing off
        // or counting toward a clean ramp-up...
        for _ in 0..10 {
            assert_eq!(c.update(LinkSample { dropped_frames_delta: 3, ..clean() }), None);
        }
        // ...but more than 10% (> 3 at 30 fps) is congestion.
        assert_eq!(c.update(LinkSample { dropped_frames_delta: 4, ..clean() }), Some((800, 30)));

        let mut c = ctl();
        assert_eq!(c.update(clean()), None); // baseline 40 ms
        assert_eq!(c.update(LinkSample { rtt_ms: 55, ..clean() }), None); // +37%: fine
        assert_eq!(c.update(LinkSample { rtt_ms: 120, ..clean() }), None); // maybe a hiccup
        assert_eq!(c.update(LinkSample { rtt_ms: 120, ..clean() }), Some((800, 30)));
    }

    #[test]
    fn per_peer_rtt_trackers_handle_heterogeneous_viewers() {
        let mut c = Controller::new(ShareSettings { bitrate_kbps: 1300, fps: 60, ..Default::default() });
        let mut peer_a = RttTracker::default();
        let mut peer_b = RttTracker::default();

        // Peer A is on LAN (20 ms) watching cleanly.
        for _ in 0..3 {
            let rising = peer_a.observe(20);
            assert!(!rising);
            assert_eq!(c.update_with_rtt(clean(), rising), None);
        }
        // Peer B joins from another region (120 ms, healthy): must NOT trigger congestion.
        for _ in 0..5 {
            let rising = peer_a.observe(20) | peer_b.observe(120);
            assert!(!rising);
            assert_eq!(c.update_with_rtt(clean(), rising), None);
        }
        assert_eq!((c.bitrate_kbps(), c.fps()), (1300, 60));

        // Now Peer A builds a queue (20 ms -> 90 ms) while Peer B stays healthy at 120 ms:
        // per-peer tracking detects Peer A's spike instead of being masked by Peer B.
        assert!(!(peer_a.observe(90) | peer_b.observe(120)));
        let rising = peer_a.observe(90) | peer_b.observe(120);
        assert!(rising);
        assert_eq!(c.update_with_rtt(clean(), rising), Some((1040, 60)));
    }

    #[test]
    fn congestion_switches_high_ceiling_to_cautious_ramp_then_recovers() {
        let mut c = Controller::with_max(
            ShareSettings { bitrate_kbps: 1_000, fps: 60, ..Default::default() },
            12_000,
        );
        // Hit congestion: drops to 800 kbps (still 60 fps) and leaves fast ramp.
        assert_eq!(c.update(lossy()), Some((800, 60)));
        // Needs 5 clean seconds (not 2) for the next +10% increase.
        for _ in 0..4 {
            assert_eq!(c.update(clean()), None);
        }
        assert_eq!(c.update(clean()), Some((880, 60)));
        // After 2 more cautious increases (3 total = 15 clean seconds), fast ramp resumes.
        for _ in 0..10 {
            c.update(clean());
        }
        let after_cautious = c.bitrate_kbps();
        assert_eq!(c.update(clean()), None);
        let ramped = c.update(clean()).expect("fast ramp should resume after 2 clean samples");
        assert!(ramped.0 > after_cautious);
    }

    #[test]
    fn sixty_fps_steps_through_30_fps_before_15_fps() {
        let mut c = Controller::with_max(
            ShareSettings { bitrate_kbps: 1_000, fps: 60, ..Default::default() },
            MAX_KBPS,
        );
        assert_eq!(c.fps(), 60);
        // 1000 -> 800 (stays 60) -> 640 (drops to 30, not straight to 15).
        assert_eq!(c.update(congested()), Some((800, 60)));
        assert_eq!(c.update(congested()), Some((640, 30)));
        // Stays at 30 fps in hysteresis band 800..1000, returns to 60 at >= 1000.
        let mut ups = vec![];
        while c.bitrate_kbps() < 1100 {
            if let Some(change) = c.update(clean()) {
                ups.push(change);
            }
        }
        assert!(ups.iter().any(|&(b, f)| (800..1000).contains(&b) && f == 30), "{ups:?}");
        assert!(ups.iter().any(|&(b, f)| b >= 1000 && f == 60), "{ups:?}");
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
        c.update(lossy()); // 800
        for _ in 0..4 {
            assert_eq!(c.update(clean()), None);
        }
        assert_eq!(c.update(clean()), Some((880, 30)));
        // A congested sample restarts the clean streak.
        for _ in 0..4 {
            c.update(clean());
        }
        c.update(lossy()); // 704
        for _ in 0..4 {
            assert_eq!(c.update(clean()), None);
        }
        assert_eq!(c.update(clean()), Some((774, 30)));
    }

    #[test]
    fn clamps() {
        let mut c = ctl();
        for _ in 0..50 {
            c.update(congested());
        }
        assert_eq!(c.bitrate_kbps(), MIN_KBPS);
        assert_eq!(c.update(congested()), None, "already at the floor");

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
            c.update(congested());
            fps_seen.push((c.bitrate_kbps(), c.fps()));
        }
        // 1000→800→640→512→410→328→300
        assert!(fps_seen.contains(&(512, 30)));
        assert!(fps_seen.contains(&(410, 15)));
        assert!(fps_seen.contains(&(328, 10)));
        assert_eq!(c.fps(), 10);

        // Recover: 300→330→363→399 (15 fps at >= 380)…
        let mut ups = vec![];
        while c.bitrate_kbps() < 1100 {
            if let Some(change) = c.update(clean()) {
                ups.push(change);
            }
        }
        assert!(ups.contains(&(363, 10)), "{ups:?}");
        assert!(ups.contains(&(399, 15)), "{ups:?}");
        // 450..550 stays at 15 fps (hysteresis), 30 again at >= 550.
        assert!(ups.iter().any(|&(b, f)| (450..550).contains(&b) && f == 15), "{ups:?}");
        assert!(ups.contains(&(584, 30)), "{ups:?}");
    }

    #[test]
    fn respects_lower_initial_fps() {
        let mut c = Controller::new(ShareSettings { fps: 12, ..Default::default() });
        assert_eq!(c.fps(), 12);
        for _ in 0..50 {
            c.update(congested());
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
