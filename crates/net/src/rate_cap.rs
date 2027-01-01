//! Hard ceiling on how fast one call's QUIC connection may send, and tolerance for
//! packet loss that isn't congestion.
//!
//! The cap wraps BBRv3: BBR still measures the path and paces at the bottleneck it
//! finds, but the pacing rate it reports is clamped to [`crate::MAX_SEND_KBPS`]. The QUIC
//! pacer follows the controller's pacing rate, so the connection never sends faster
//! than the cap on average (bursts stay within the pacer's ~10 ms budget), whatever
//! the RTT and whatever the encoders produce. Voice still goes first under the cap:
//! datagrams are packed ahead of stream data, and video frames that fall behind are
//! reset (see `tasks::video_sender`).
//!
//! BBRv3 cuts its rate on every round trip with a loss, down to what just got through,
//! so loss that has nothing to do with our rate (bad Wi-Fi, mobile) makes it shrink
//! again and again: on a 10 Mbps path with an 80 ms RTT it settled at about 940 kbps with
//! 3% loss and 450 kbps with 10%. Loss that comes without a queue is therefore kept from
//! it (see [`LossFilter`]). It still paces at the rate the path delivers.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use noq_proto::RttEstimator;
use noq_proto::congestion::{Bbr3Config, Controller, ControllerFactory, ControllerMetrics};

/// Builds BBRv3 controllers whose pacing rate never exceeds `max_bytes_per_sec`.
#[derive(Debug)]
pub(crate) struct CappedBbr3Config {
    inner: Arc<Bbr3Config>,
    max_bytes_per_sec: u64,
}

impl CappedBbr3Config {
    pub(crate) fn new(max_kbps: u32) -> Self {
        Self {
            inner: Arc::new(Bbr3Config::default()),
            max_bytes_per_sec: kbps_to_bytes_per_sec(max_kbps),
        }
    }
}

/// Packets over which the loss rate is averaged.
const LOSS_WINDOW_PACKETS: f64 = 200.0;
/// Above this loss rate every loss counts as congestion, queue or not.
const MAX_RANDOM_LOSS: f64 = 0.2;
/// The RTT is this much above its recent minimum (the larger of a share of it and a fixed
/// time) when packets are waiting in a queue. As low as jitter allows: a shallow buffer
/// overflows before it delays anything by much.
const QUEUE_RTT_SHARE: f64 = 0.125;
const QUEUE_RTT_MIN: Duration = Duration::from_millis(7);
/// The minimum RTT is the lowest of the last one to two windows, so it follows a path
/// that became longer.
const MIN_RTT_WINDOW: Duration = Duration::from_secs(10);

/// Tells loss caused by congestion from loss the path has anyway. A full queue delays
/// everything behind it, so loss near the minimum RTT is probably not our doing. It can
/// be: a shallow buffer (15 ms, say) shared by a group call's connections is often empty
/// again by the time we notice, and some paths drop what exceeds a rate without queueing
/// it at all. Hiding some of that loss is safe enough: BBR still finds the rate from what
/// gets through, and losing more than [`MAX_RANDOM_LOSS`] always counts.
#[derive(Debug, Clone, Default)]
struct LossFilter {
    loss_rate: f64,
    rtt: Duration,
    /// Lowest smoothed RTT in the current window (with its start) and the one before.
    min: Option<(Instant, Duration)>,
    previous_min: Option<Duration>,
}

impl LossFilter {
    fn on_ack(&mut self, now: Instant, rtt: Duration) {
        self.loss_rate -= self.loss_rate / LOSS_WINDOW_PACKETS;
        self.rtt = rtt;
        match &mut self.min {
            Some((start, min)) if now.saturating_duration_since(*start) < MIN_RTT_WINDOW => *min = rtt.min(*min),
            _ => {
                self.previous_min = self.min.map(|(_, min)| min);
                self.min = Some((now, rtt));
            }
        }
    }

    /// Whether a packet lost now is a sign of congestion.
    fn on_lost(&mut self) -> bool {
        self.loss_rate += (1.0 - self.loss_rate) / LOSS_WINDOW_PACKETS;
        self.loss_rate > MAX_RANDOM_LOSS || self.queueing()
    }

    fn queueing(&self) -> bool {
        // Nothing is known before the first ack.
        let Some((_, min)) = self.min else { return true };
        let min = self.previous_min.map_or(min, |p| p.min(min));
        self.rtt > min + min.mul_f64(QUEUE_RTT_SHARE).max(QUEUE_RTT_MIN)
    }
}

/// Kilobits per second → bytes per second (at least 1, a zero rate would stall).
pub(crate) fn kbps_to_bytes_per_sec(kbps: u32) -> u64 {
    (u64::from(kbps) * 1000 / 8).max(1)
}

impl ControllerFactory for CappedBbr3Config {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(CappedController {
            inner: self.inner.clone().build(now, current_mtu),
            max_bytes_per_sec: self.max_bytes_per_sec,
            loss: LossFilter::default(),
        })
    }
}

/// Delegates everything to the wrapped controller except the pacing rate, which is capped,
/// and packet loss that isn't congestion, which it isn't told about.
#[derive(Debug)]
struct CappedController {
    inner: Box<dyn Controller>,
    max_bytes_per_sec: u64,
    loss: LossFilter,
}

impl Controller for CappedController {
    fn on_sent(&mut self, now: Instant, bytes: u64, largest_pn: u64) {
        self.inner.on_sent(now, bytes, largest_pn);
    }

    fn on_packet_sent(&mut self, now: Instant, bytes: u16, pn: u64) {
        self.inner.on_packet_sent(now, bytes, pn);
    }

    fn on_cwnd_limited(&mut self) {
        self.inner.on_cwnd_limited();
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        pn: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.loss.on_ack(now, rtt.get());
        self.inner.on_ack(now, sent, bytes, pn, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.inner.on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        is_ecn: bool,
        lost_bytes: u64,
        largest_lost_pn: u64,
    ) {
        self.inner.on_congestion_event(
            now,
            sent,
            is_persistent_congestion,
            is_ecn,
            lost_bytes,
            largest_lost_pn,
        );
    }

    fn on_packet_lost(&mut self, lost_bytes: u16, pn: u64, now: Instant) {
        if self.loss.on_lost() {
            self.inner.on_packet_lost(lost_bytes, pn, now);
        }
    }

    fn on_spurious_congestion_event(&mut self) {
        self.inner.on_spurious_congestion_event();
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.inner.on_mtu_update(new_mtu);
    }

    fn on_ack_frequency_update(&mut self, ack_eliciting_threshold: u64, requested_max_ack_delay: Duration) {
        self.inner.on_ack_frequency_update(ack_eliciting_threshold, requested_max_ack_delay);
    }

    fn window(&self) -> u64 {
        self.inner.window()
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut m = self.inner.metrics();
        // Without a rate of its own the pacer would derive one from window / RTT, which
        // is unbounded at LAN RTTs: always report a capped rate.
        m.pacing_rate = Some(m.pacing_rate.map_or(self.max_bytes_per_sec, |r| r.min(self.max_bytes_per_sec)));
        // Nothing gets through faster than the cap: report the path's usable rate
        // (call-net sizes its video reset rules from it).
        m.bandwidth_estimate = m.bandwidth_estimate.map(|bps| bps.min(self.max_bytes_per_sec * 8));
        m
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(CappedController {
            inner: self.inner.clone_box(),
            max_bytes_per_sec: self.max_bytes_per_sec,
            loss: self.loss.clone(),
        })
    }

    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacing_rate_is_capped() {
        let cap_kbps = 1_500;
        let cap = kbps_to_bytes_per_sec(cap_kbps);
        assert_eq!(cap, 187_500);
        let factory = Arc::new(CappedBbr3Config::new(cap_kbps));
        let ctl = factory.build(Instant::now(), 1200);
        let rate = ctl.metrics().pacing_rate.expect("always reports a rate");
        assert!(rate <= cap, "{rate} > {cap}");
        // The window is BBR's own; only the rate is clamped.
        assert!(ctl.window() > 0);
        assert_eq!(ctl.metrics().congestion_window, ctl.window());
        // Path migration clones the controller: the clone keeps the cap.
        let cloned = ctl.clone_box();
        assert!(cloned.metrics().pacing_rate.unwrap() <= cap);
    }

    #[test]
    fn a_rate_below_the_cap_is_kept() {
        // A huge cap leaves BBR's own rate untouched.
        let factory = Arc::new(CappedBbr3Config::new(u32::MAX));
        let ctl = factory.build(Instant::now(), 1200);
        let bbr = Arc::new(Bbr3Config::default()).build(Instant::now(), 1200);
        assert_eq!(ctl.metrics().pacing_rate, bbr.metrics().pacing_rate);
        assert_eq!(kbps_to_bytes_per_sec(0), 1);
    }

    /// Feeds `filter` packets every 10 ms for `secs`, losing one in `one_in` (0: none), and
    /// returns how many losses it called congestion, out of how many.
    fn feed(filter: &mut LossFilter, start: Instant, secs: u64, rtt_ms: u64, one_in: u64) -> (u32, u32) {
        let (mut congestion, mut lost) = (0, 0);
        for i in 0..secs * 100 {
            if one_in > 0 && i % one_in == one_in - 1 {
                lost += 1;
                congestion += u32::from(filter.on_lost());
            } else {
                filter.on_ack(start + Duration::from_millis(i * 10), Duration::from_millis(rtt_ms));
            }
        }
        (congestion, lost)
    }

    #[test]
    fn loss_without_a_queue_is_kept_from_bbr() {
        let t0 = Instant::now();
        for (rtt, one_in) in [(20, 30), (80, 10), (300, 10)] {
            let (congestion, lost) = feed(&mut LossFilter::default(), t0, 30, rtt, one_in);
            assert!(lost >= 100);
            assert_eq!(congestion, 0, "{rtt} ms, 1 in {one_in}");
        }
    }

    #[test]
    fn loss_behind_a_queue_is_congestion() {
        let t0 = Instant::now();
        let mut filter = LossFilter::default();
        // Before the first ack nothing is known: BBR hears of it.
        assert!(filter.on_lost());
        feed(&mut filter, t0, 5, 60, 0);
        let (congestion, lost) = feed(&mut filter, t0 + Duration::from_secs(5), 5, 120, 50);
        assert_eq!(congestion, lost);
        // So is loss behind a shallow one, like the 15 ms buffer of some home routers...
        let mut filter = LossFilter::default();
        feed(&mut filter, t0, 5, 40, 0);
        let (congestion, lost) = feed(&mut filter, t0 + Duration::from_secs(5), 5, 50, 50);
        assert_eq!(congestion, lost);
        // ...but small variations aren't a queue.
        for (rtt, varied) in [(40, 46), (200, 224)] {
            let mut filter = LossFilter::default();
            feed(&mut filter, t0, 5, rtt, 0);
            assert_eq!(feed(&mut filter, t0 + Duration::from_secs(5), 5, varied, 50).0, 0);
        }
    }

    #[test]
    fn heavy_loss_is_congestion_even_without_a_queue() {
        // A path that drops everything above a rate (no queue) loses a large share.
        let (congestion, lost) = feed(&mut LossFilter::default(), Instant::now(), 30, 40, 3);
        assert!(congestion * 10 > lost * 9, "{congestion} of {lost}");
    }

    #[test]
    fn a_path_that_became_longer_is_not_a_queue_for_long() {
        let t0 = Instant::now();
        let mut filter = LossFilter::default();
        feed(&mut filter, t0, 5, 40, 0);
        let at = |s| t0 + Duration::from_secs(s);
        assert!(feed(&mut filter, at(5), 2, 200, 50).0 > 0);
        feed(&mut filter, at(7), 21, 200, 0);
        assert_eq!(feed(&mut filter, at(28), 5, 200, 50).0, 0);
    }
}
