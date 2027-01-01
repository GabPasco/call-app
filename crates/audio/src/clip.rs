//! Plays the sound of a video file (chat attachment) on its own shared-mode output
//! stream, next to (never inside) a call's audio engine.
//!
//! CONTRACT: used by `call-app`. All methods are non-blocking and any-thread, except
//! [`ClipOutput::open`], which waits for the device.
//!
//! The pusher resamples to the device rate and fills a lock-free ring; the callback only
//! drains it and notes, in one atomic, which frame is heard when. Flushing moves a mark
//! that the callback skips to, so neither side ever waits for the other.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use call_proto::SAMPLE_RATE;
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::convert::{AtomicF32, upmix};
use crate::devices::{self, dispatch_format};
use crate::resample::StreamResampler;

/// Ring capacity, in seconds of device-rate audio.
const RING_SECONDS: f32 = 0.5;
/// Units of [`Shared::heard`]'s clock.
const TICKS_PER_SECOND: u64 = 10_000;
/// Bits of [`Shared::heard`] holding the time; the rest count frames.
const TICK_BITS: u32 = 28;
const TICK_MASK: u64 = (1 << TICK_BITS) - 1;

/// What the callback and the other threads exchange.
struct Shared {
    playing: AtomicBool,
    volume: AtomicF32,
    /// Frames pushed before this one were flushed: the callback skips to it.
    start: AtomicU64,
    /// Frames handed to the device since opening (upper bits) and when the last of them
    /// will be heard, in wrapping ticks since `epoch`. One word, so a reader never sees
    /// the two halves of different callbacks.
    heard: AtomicU64,
    epoch: Instant,
    rate: u32,
    device_lost: AtomicBool,
}

impl Shared {
    fn new(rate: u32) -> Self {
        Self {
            playing: AtomicBool::new(false),
            volume: AtomicF32::new(1.0),
            start: AtomicU64::new(0),
            heard: AtomicU64::new(0),
            epoch: Instant::now(),
            rate,
            device_lost: AtomicBool::new(false),
        }
    }

    fn ticks(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64 * TICKS_PER_SECOND / 1_000_000
    }

    /// Frames heard since opening or the last flush, `now` in ticks.
    fn played_frames(&self, now: u64) -> u64 {
        let heard = self.heard.load(Ordering::Acquire);
        let given = (heard >> TICK_BITS).saturating_sub(self.start.load(Ordering::Acquire));
        // Sound still on its way through the device. More than a second of it only means
        // that the clock wrapped since the last callback.
        let left = (heard & TICK_MASK).wrapping_sub(now) & TICK_MASK;
        let left = if left > TICKS_PER_SECOND { 0 } else { left };
        given.saturating_sub(left * u64::from(self.rate) / TICKS_PER_SECOND)
    }
}

/// The callback's side.
struct Feed {
    cons: HeapCons<f32>,
    shared: Arc<Shared>,
    /// Frames taken out of the ring since opening.
    taken: u64,
    /// Gain at the end of the last block; ramps to the wanted one without a click.
    gain: f32,
}

impl Feed {
    /// Real-time: no allocation, locks or blocking. `latency` is how long until the first
    /// frame of this block is heard.
    fn fill<T>(&mut self, out: &mut [T], channels: usize, latency: Duration)
    where
        T: SizedSample + FromSample<f32>,
    {
        let shared = &self.shared;
        if !shared.playing.load(Ordering::Acquire) {
            self.gain = 0.0;
            out.fill(T::EQUILIBRIUM);
            return;
        }
        let flushed = shared.start.load(Ordering::Acquire).saturating_sub(self.taken);
        if flushed > 0 {
            self.taken += (self.cons.skip(flushed as usize * 2) / 2) as u64;
            self.gain = 0.0;
        }
        let frames = (out.len() / channels.max(1)).min(self.cons.occupied_len() / 2);
        let step = (shared.volume.load() - self.gain) / frames.max(1) as f32;
        let (cons, gain) = (&mut self.cons, &mut self.gain);
        let mut left = frames;
        upmix(out, channels, || {
            if left == 0 {
                return (0.0, 0.0);
            }
            left -= 1;
            *gain += step;
            (cons.try_pop().unwrap_or(0.0) * *gain, cons.try_pop().unwrap_or(0.0) * *gain)
        });
        if frames > 0 {
            self.taken += frames as u64;
            let heard_in = latency.min(Duration::from_millis(900)).as_micros() as u64 * TICKS_PER_SECOND / 1_000_000
                + frames as u64 * TICKS_PER_SECOND / u64::from(shared.rate);
            let at = (shared.ticks() + heard_in) & TICK_MASK;
            shared.heard.store(self.taken << TICK_BITS | at, Ordering::Release);
        }
    }
}

/// The pushing side.
struct Queue {
    prod: HeapProd<f32>,
    resampler: StreamResampler,
    /// Resampled sound that didn't fit in the ring yet.
    spare: Vec<f32>,
    /// Frames put in the ring since opening.
    pushed: u64,
}

impl Queue {
    fn new(rate: u32, shared: Arc<Shared>) -> Result<(Self, Feed)> {
        let capacity = ((rate as f32 * RING_SECONDS) as usize).max(4096) * 2;
        let (prod, cons) = HeapRb::<f32>::new(capacity).split();
        let resampler = StreamResampler::with_channels(SAMPLE_RATE, rate, 2)?;
        Ok((Self { prod, resampler, spare: Vec::new(), pushed: 0 }, Feed { cons, shared, taken: 0, gain: 0.0 }))
    }

    /// Move `spare` into the ring, whole frames only.
    fn drain_spare(&mut self) {
        let n = self.spare.len().min(self.prod.vacant_len() / 2 * 2);
        let n = self.prod.push_slice(&self.spare[..n]);
        self.spare.drain(..n);
        self.pushed += n as u64 / 2;
    }

    fn push(&mut self, pcm: &[f32], rate: u32) -> usize {
        self.drain_spare();
        if !self.spare.is_empty() {
            return 0;
        }
        let room = (self.prod.vacant_len() / 2) as u64 * u64::from(SAMPLE_RATE) / u64::from(rate);
        let n = (pcm.len() / 2).min(room as usize) * 2;
        self.resampler.process(&pcm[..n], &mut self.spare);
        self.drain_spare();
        n
    }

    fn flush(&mut self, shared: &Shared) {
        self.spare.clear();
        self.resampler.reset();
        shared.start.store(self.pushed, Ordering::Release);
    }
}

pub struct ClipOutput {
    stream: Stream,
    queue: Mutex<Queue>,
    shared: Arc<Shared>,
    /// The device asked for and the one opened, to notice when they should change.
    wanted: Option<String>,
    opened: String,
}

impl ClipOutput {
    /// Open `device` (`None` = system default). Starts paused.
    pub fn open(device: Option<&str>) -> Result<Self> {
        let host = devices::host();
        let dev = devices::find(&host, device, false).ok_or_else(|| anyhow!("no output device available"))?;
        let opened = devices::device_name(&dev).unwrap_or_else(|| "<unknown>".into());
        let supported = devices::choose_config(&dev, false).with_context(|| format!("output device {opened:?}"))?;
        // The default buffer size: the delay is known and accounted for, so it can be long.
        let config = supported.config();
        let shared = Arc::new(Shared::new(config.sample_rate));
        let (queue, feed) = Queue::new(config.sample_rate, shared.clone())?;
        let stream = (|| dispatch_format!(supported.sample_format(), build, &dev, &config, feed))()
            .with_context(|| format!("opening {opened:?} for a video"))?;
        tracing::debug!("clip output {opened:?}: {} Hz, {} ch", config.sample_rate, config.channels);
        Ok(Self { stream, queue: Mutex::new(queue), shared, wanted: device.map(str::to_owned), opened })
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue interleaved stereo 48 kHz samples; returns how many were taken (0 when full).
    pub fn push(&self, pcm: &[f32]) -> usize {
        self.queue().push(pcm, self.shared.rate)
    }

    pub fn set_playing(&self, playing: bool) {
        if self.shared.playing.swap(playing, Ordering::AcqRel) == playing {
            return;
        }
        // A paused stream costs nothing; both calls only signal cpal's stream thread.
        let done = if playing { self.stream.play() } else { self.stream.pause() };
        if let Err(e) = done {
            tracing::warn!("clip output: {e}");
            self.shared.device_lost.store(true, Ordering::Release);
        }
    }

    /// Gain, 0.0 to 1.0.
    pub fn set_volume(&self, volume: f32) {
        self.shared.volume.store(if volume.is_finite() { volume.clamp(0.0, 1.0) } else { 1.0 });
    }

    /// Drop everything queued (after a seek) and restart `played` from zero.
    pub fn flush(&self) {
        self.queue().flush(&self.shared);
    }

    /// Sound actually played since opening or the last flush: the clip's master clock.
    /// Accounts for the device's own delay, and advances smoothly between its callbacks.
    pub fn played(&self) -> Duration {
        self.duration(self.shared.played_frames(self.shared.ticks()))
    }

    /// Sound queued and not heard yet.
    pub fn buffered(&self) -> Duration {
        let queued = self.queue().pushed - self.shared.start.load(Ordering::Acquire);
        self.duration(queued.saturating_sub(self.shared.played_frames(self.shared.ticks())))
    }

    fn duration(&self, frames: u64) -> Duration {
        Duration::from_micros(frames * 1_000_000 / u64::from(self.shared.rate))
    }

    /// The device is gone: nothing more will be heard from this output. Cheap.
    pub fn is_lost(&self) -> bool {
        self.shared.device_lost.load(Ordering::Acquire)
    }

    /// The device is gone, or another one should be used now (the system default moved, or
    /// the configured device is back): open a new output. Cheap.
    ///
    /// Unless it [is lost](Self::is_lost) this one still works, and the answer comes from
    /// the watcher's last scan: for up to a second after a change, a new output can be
    /// told to move to the device that was just unplugged.
    pub fn needs_reopen(&self) -> bool {
        if self.is_lost() {
            return true;
        }
        let devices = crate::watch::snapshot();
        !devices.outputs.is_empty()
            && crate::device_mismatch(
                self.wanted.as_deref(),
                Some(&self.opened),
                &devices.outputs,
                devices.default_output.as_deref(),
            )
    }
}

fn build<T>(device: &cpal::Device, config: &StreamConfig, mut feed: Feed) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let shared = feed.shared.clone();
    let stream = device.build_output_stream::<T, _, _>(
        *config,
        move |data: &mut [T], info| {
            let t = info.timestamp();
            feed.fill(data, channels, t.playback.saturating_duration_since(t.callback));
        },
        // Runs on cpal's stream thread: only an atomic store, no logging.
        move |e| {
            if devices::is_device_lost(e.kind()) {
                shared.device_lost.store(true, Ordering::Release);
            }
        },
        None,
    )?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(rate: u32) -> (Queue, Feed, Arc<Shared>) {
        let shared = Arc::new(Shared::new(rate));
        let (q, f) = Queue::new(rate, shared.clone()).unwrap();
        shared.playing.store(true, Ordering::Relaxed);
        (q, f, shared)
    }

    /// Frames played once everything given to the device was heard.
    fn all_heard(s: &Shared) -> u64 {
        s.played_frames((s.heard.load(Ordering::Relaxed) & TICK_MASK) + 1)
    }

    #[test]
    fn output_is_any_thread() {
        fn assert<T: Send + Sync>() {}
        assert::<ClipOutput>();
    }

    #[test]
    fn plays_what_was_pushed_and_counts_only_that() {
        let (mut q, mut f, s) = pair(48_000);
        let mut out = vec![1.0f32; 480 * 2];
        f.fill(&mut out, 2, Duration::ZERO);
        assert!(out.iter().all(|&v| v == 0.0), "silence while nothing is queued");
        assert_eq!(all_heard(&s), 0, "silence isn't played sound");

        assert_eq!(q.push(&[0.5; 700 * 2], 48_000), 1400);
        f.fill(&mut out, 2, Duration::ZERO);
        // The first block fades in, the next is at full level until the sound runs out.
        assert!(out[0] < 0.01 && out[959] > 0.49);
        f.fill(&mut out, 2, Duration::ZERO);
        assert!(out[..440].iter().all(|v| (v - 0.5).abs() < 1e-3) && out[440..].iter().all(|&v| v == 0.0));
        assert_eq!(all_heard(&s), 700);
    }

    #[test]
    fn clock_waits_for_the_device_delay_and_runs_between_callbacks() {
        let (mut q, mut f, s) = pair(48_000);
        q.push(&[0.1; 4800 * 2], 48_000);
        let mut out = vec![0.0f32; 4800 * 2];
        f.fill(&mut out, 2, Duration::from_millis(50));
        // 100 ms of sound, heard from 50 to 150 ms from now.
        let end = s.heard.load(Ordering::Relaxed) & TICK_MASK;
        let at = |ms: u64| s.played_frames((end + TICK_MASK + 1 - 1500 + ms * 10) & TICK_MASK);
        assert_eq!((at(0), at(50), at(100), at(150), at(400)), (0, 0, 2400, 4800, 4800));
    }

    #[test]
    fn flush_drops_the_queue_and_restarts_the_clock() {
        let (mut q, mut f, s) = pair(48_000);
        let mut out = vec![0.0f32; 480 * 2];
        q.push(&[0.9; 2000 * 2], 48_000);
        f.fill(&mut out, 2, Duration::ZERO);
        assert_eq!(all_heard(&s), 480);
        q.flush(&s);
        assert_eq!(all_heard(&s), 0, "at once, before the callback runs again");
        q.push(&[0.2; 480 * 2], 48_000);
        f.fill(&mut out, 2, Duration::ZERO);
        assert!(out.iter().all(|&v| v <= 0.201), "none of the old sound");
        assert_eq!(all_heard(&s), 480);
    }

    #[test]
    fn full_ring_takes_no_more_and_pausing_stops_the_clock() {
        for rate in [44_100, 48_000, 96_000] {
            let (mut q, mut f, s) = pair(rate);
            let pcm = vec![0.3; 4800 * 2];
            let mut taken = 0;
            loop {
                let n = q.push(&pcm, rate);
                taken += n / 2;
                if n == 0 {
                    break;
                }
                assert!(taken < 480_000, "never full at {rate} Hz");
            }
            assert!((20_000..80_000).contains(&taken), "{taken} frames at {rate} Hz");
            s.playing.store(false, Ordering::Relaxed);
            let mut out = vec![1i16; 960];
            f.fill(&mut out, 2, Duration::ZERO);
            assert!(out.iter().all(|&v| v == 0));
            assert_eq!(all_heard(&s), 0);
            // Played out, the resampled length matches what was taken.
            s.playing.store(true, Ordering::Relaxed);
            let mut out = vec![0.0f32; 960];
            for _ in 0..2000 {
                q.drain_spare();
                f.fill(&mut out, 2, Duration::ZERO);
            }
            let secs = all_heard(&s) as f64 / f64::from(rate);
            assert!((secs - taken as f64 / 48_000.0).abs() < 0.03, "{secs} s at {rate} Hz");
        }
    }

    /// The real device, silently (volume 0). Skipped where there is none.
    #[test]
    fn real_device_clock_keeps_time() {
        let out = match ClipOutput::open(None) {
            Ok(o) => o,
            Err(e) => return eprintln!("skipped: no output device: {e:#}"),
        };
        out.set_volume(0.0);
        let pcm = vec![0.0; 960];
        assert!(out.push(&pcm) > 0);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(out.played(), Duration::ZERO, "opens paused");
        out.set_playing(true);
        let feed_for = |ms: u64| {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end {
                while out.push(&pcm) > 0 {}
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        feed_for(300);
        if out.played().is_zero() {
            return eprintln!("skipped: the output device isn't running");
        }
        let (from, t0) = (out.played(), Instant::now());
        feed_for(700);
        let (heard, real) = ((out.played() - from).as_secs_f64(), t0.elapsed().as_secs_f64());
        assert!((heard - real).abs() < 0.06, "{heard} s heard in {real} s");
        out.set_playing(false);
        std::thread::sleep(Duration::from_millis(100));
        let paused = out.played();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(out.played(), paused);
        out.flush();
        assert_eq!((out.played(), out.buffered()), (Duration::ZERO, Duration::ZERO));
    }
}
