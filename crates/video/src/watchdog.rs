//! What a decode thread is doing right now, readable from outside it.
//!
//! A GPU driver can block a decoder call forever. Nothing that thread was going to
//! do next happens then, so whoever feeds it has to notice and replace it (see
//! `ReceiverInner::push`). [`Watch`] is the little state the two share.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use call_proto::VideoCodec;

/// The decoder call in progress, so a stall report says where the driver blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Step {
    /// Opening a decoder (and its D3D11 device).
    Open,
    /// Flushing the decoder for a keyframe that doesn't follow the last frame.
    Flush,
    /// Submitting a frame.
    Input,
    /// Collecting a picture.
    Output,
    /// Copying a decoded GPU picture into system memory.
    ReadBack,
    /// Releasing a decoder.
    Close,
}

impl Step {
    const ALL: [Step; 6] = [Step::Open, Step::Flush, Step::Input, Step::Output, Step::ReadBack, Step::Close];

    /// How long the call may take before its thread is given up. Decoding takes
    /// milliseconds, and Windows resets a hung GPU after 2 s, which ends the call with
    /// an error. Opening a decoder loads DLLs and creates a device, which can be slow
    /// on a busy PC. So can closing one (seconds, with every core busy), but nothing
    /// needs the result.
    pub(crate) fn limit(self) -> Duration {
        match self {
            Step::Open => Duration::from_secs(5),
            Step::Close => Duration::from_secs(1),
            _ => Duration::from_secs(3),
        }
    }
}

/// The current [`Step`]. Decoders get a clone to say how far into a call they are.
#[derive(Debug, Clone, Default)]
pub(crate) struct StepCell(Arc<AtomicU8>);

impl StepCell {
    pub(crate) fn set(&self, step: Step) {
        self.0.store(step as u8, Ordering::Relaxed);
    }

    pub(crate) fn get(&self) -> Step {
        let v = self.0.load(Ordering::Relaxed);
        Step::ALL.into_iter().find(|s| *s as u8 == v).unwrap_or(Step::Open)
    }
}

/// The decoder a thread is using.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecoderInfo {
    pub(crate) codec: VideoCodec,
    /// `None` while it is being opened.
    pub(crate) name: Option<String>,
    /// Uses the GPU (while it is being opened: may use it).
    pub(crate) hardware: bool,
}

/// [`Watch::busy`]: no decoder call in progress.
const IDLE: u64 = 0;
/// [`Watch::busy`]: the thread has been given up, and nothing it still does counts.
const RETIRED: u64 = u64::MAX;

/// One decode thread's progress.
#[derive(Debug)]
pub(crate) struct Watch {
    /// How long each call may take.
    limit: fn(Step) -> Duration,
    epoch: Instant,
    /// [`IDLE`], [`RETIRED`], or µs since `epoch` (at least 1) when the decoder call
    /// in progress began.
    busy: AtomicU64,
    /// See [`on_trial`](Self::on_trial).
    trial: AtomicBool,
    /// Pictures decoded on trial since the thread last needed a keyframe.
    pub(crate) trial_pictures: AtomicU32,
    /// Messages the thread is done with.
    pub(crate) handled: AtomicU32,
    pub(crate) step: StepCell,
    /// Never locked during a decoder call.
    decoder: Mutex<Option<DecoderInfo>>,
}

impl Watch {
    pub(crate) fn new(limit: fn(Step) -> Duration, trial: bool) -> Self {
        Self {
            limit,
            epoch: Instant::now(),
            busy: AtomicU64::new(IDLE),
            trial: AtomicBool::new(trial),
            trial_pictures: AtomicU32::new(0),
            handled: AtomicU32::new(0),
            step: StepCell::default(),
            decoder: Mutex::new(None),
        }
    }

    /// Decode thread: make a decoder call. If it panics, the caller must catch that
    /// and call [`abort_call`](Self::abort_call).
    pub(crate) fn run<R>(&self, step: Step, call: impl FnOnce() -> R) -> R {
        self.step.set(step);
        let now = self.epoch.elapsed().as_micros() as u64;
        self.set_busy(now.max(1));
        let r = call();
        self.set_busy(IDLE);
        r
    }

    /// Decode thread, after catching a panic: whether it came out of a decoder call,
    /// which is now over.
    pub(crate) fn abort_call(&self) -> bool {
        self.set_busy(IDLE).is_some_and(|was| was != IDLE)
    }

    /// The previous value, or `None` (and no change) once retired.
    fn set_busy(&self, v: u64) -> Option<u64> {
        let was = self.busy.load(Ordering::Acquire);
        // Only retiring changes it behind this thread's back, so a failed exchange
        // means that.
        (was != RETIRED && self.busy.compare_exchange(was, v, Ordering::AcqRel, Ordering::Acquire).is_ok())
            .then_some(was)
    }

    /// Whether the thread has been given up. It must then end without publishing
    /// anything: another one has taken over, or the receiver is gone.
    pub(crate) fn retired(&self) -> bool {
        self.busy.load(Ordering::Acquire) == RETIRED
    }

    /// If the decoder call in progress has run past its limit, retire the thread and
    /// return where it is stuck and for how long. At most once per thread.
    pub(crate) fn retire_if_stalled(&self) -> Option<(Step, Duration)> {
        let busy = self.busy.load(Ordering::Acquire);
        if busy == IDLE || busy == RETIRED {
            return None;
        }
        let step = self.step.get();
        let stuck = self.epoch.elapsed().saturating_sub(Duration::from_micros(busy));
        if stuck < (self.limit)(step) {
            return None;
        }
        // Fails if the call returned meanwhile: then the thread is fine after all.
        self.busy.compare_exchange(busy, RETIRED, Ordering::AcqRel, Ordering::Acquire).ok()?;
        Some((step, stuck))
    }

    /// Retire the thread whatever it is doing.
    pub(crate) fn retire(&self) {
        self.busy.store(RETIRED, Ordering::Release);
    }

    /// Whether the thread only tries the GPU out, while another one shows the video.
    pub(crate) fn on_trial(&self) -> bool {
        self.trial.load(Ordering::Acquire)
    }

    /// End the trial: the decode thread when it failed, the one that feeds it when it
    /// passed. Only the first gets `true`, and its verdict counts.
    pub(crate) fn end_trial(&self) -> bool {
        self.trial.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn set_decoder(&self, decoder: Option<DecoderInfo>) {
        *self.decoder.lock().unwrap_or_else(|e| e.into_inner()) = decoder;
    }

    pub(crate) fn decoder(&self) -> Option<DecoderInfo> {
        self.decoder.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// A set of codecs, shared between threads.
#[derive(Debug, Default)]
pub(crate) struct CodecSet(AtomicU32);

impl CodecSet {
    /// Whether it was new.
    pub(crate) fn insert(&self, codec: VideoCodec) -> bool {
        self.0.fetch_or(1 << codec as u32, Ordering::Relaxed) & (1 << codec as u32) == 0
    }

    pub(crate) fn remove(&self, codec: VideoCodec) {
        self.0.fetch_and(!(1 << codec as u32), Ordering::Relaxed);
    }

    pub(crate) fn clear(&self) {
        self.0.store(0, Ordering::Relaxed);
    }

    pub(crate) fn contains(&self, codec: VideoCodec) -> bool {
        self.0.load(Ordering::Relaxed) & (1 << codec as u32) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A watch whose decoder call began `ago`.
    fn busy_since(step: Step, ago: Duration) -> Watch {
        let w = Watch { epoch: Instant::now() - ago - Duration::from_micros(1), ..Watch::new(Step::limit, false) };
        w.step.set(step);
        w.busy.store(1, Ordering::Relaxed);
        w
    }

    #[test]
    fn only_a_call_past_its_limit_is_a_stall() {
        assert_eq!(Watch::new(Step::limit, false).retire_if_stalled(), None, "idle");
        for step in Step::ALL {
            let almost = step.limit() - Duration::from_millis(500);
            let w = busy_since(step, almost);
            assert_eq!(w.retire_if_stalled(), None, "{step:?}");
            assert!(!w.retired());

            let w = busy_since(step, step.limit());
            let (at, stuck) = w.retire_if_stalled().expect("stalled");
            assert_eq!(at, step);
            assert!(stuck >= step.limit());
            assert!(w.retired());
            assert_eq!(w.retire_if_stalled(), None, "reported once");
        }
    }

    #[test]
    fn a_retired_thread_stays_retired() {
        let w = Watch::new(Step::limit, false);
        w.run(Step::Input, || {
            assert!(!w.retired());
            w.retire();
        });
        assert!(w.retired(), "the call returning doesn't bring it back");
        w.run(Step::Close, || {});
        assert!(!w.abort_call());
        assert!(w.retired());
    }

    #[test]
    fn panics_are_told_apart() {
        let w = Watch::new(Step::limit, false);
        assert!(!w.abort_call(), "no call in progress");
        let call = std::panic::AssertUnwindSafe(|| w.run(Step::Output, || panic!("simulated")));
        assert!(std::panic::catch_unwind(call).is_err());
        assert!(w.abort_call());
        assert!(!w.abort_call(), "over");
    }

    #[test]
    fn a_trial_ends_once() {
        let w = Watch::new(Step::limit, true);
        assert!(w.on_trial() && w.end_trial());
        assert!(!w.on_trial() && !w.end_trial());
        assert!(!Watch::new(Step::limit, false).end_trial(), "never was one");
    }

    #[test]
    fn codec_set() {
        let s = CodecSet::default();
        assert!(s.insert(VideoCodec::Hevc));
        assert!(!s.insert(VideoCodec::Hevc), "already there");
        assert!(s.contains(VideoCodec::Hevc));
        assert!(!s.contains(VideoCodec::H264) && !s.contains(VideoCodec::Av1));
        s.insert(VideoCodec::Av1);
        s.remove(VideoCodec::Hevc);
        assert!(!s.contains(VideoCodec::Hevc) && s.contains(VideoCodec::Av1));
    }
}
