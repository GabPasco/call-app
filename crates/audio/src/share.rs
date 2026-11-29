//! Thread behind [`crate::ShareAudioCapture`]: drains the OS loopback stream, keeps
//! the stream continuous through silence, and encodes 20 ms stereo Opus frames.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use call_proto::{AudioPacket, FRAME_SAMPLES, SAMPLE_RATE};

use crate::codec::OpusEncoder;
use crate::engine::random_u16;
use crate::{ShareAudioStats, ShareAudioTarget};

/// Interleaved channels of shared audio.
const CHANNELS: usize = 2;
/// Wake-up period when the OS signals nothing (the target is silent).
const POLL: Duration = Duration::from_millis(10);
/// How long a broken stream waits before it is reopened.
const REOPEN_AFTER: Duration = Duration::from_secs(1);
/// Captured audio kept at most if encoding falls behind (frames per channel).
const MAX_BACKLOG: usize = FRAME_SAMPLES * 10;

/// Keeps the shared-audio stream continuous. Process loopback delivers nothing while
/// the target is silent; the receiver would then rebuffer (and grow its delay) each
/// time sound resumes. So once no audio has come for a while, this tops the stream up
/// with silence to stay a little behind the wall clock. While audio flows, it never
/// inserts anything: it only forgives clock drift.
pub(crate) struct GapFiller {
    start: Instant,
    /// Frames emitted so far, real and padded.
    produced: u64,
    last_data: Instant,
}

impl GapFiller {
    /// No audio for this long counts as a gap.
    const GAP: Duration = Duration::from_millis(100);
    /// Fill gaps up to this far behind real time (in frames, 60 ms), so audio that
    /// resumes within a normal capture latency lands after the padding, not on top.
    const LAG: u64 = SAMPLE_RATE as u64 * 60 / 1000;
    /// Never pad more than this at once (200 ms): after a long stall, drop the deficit.
    const MAX_PAD: u64 = SAMPLE_RATE as u64 / 5;

    pub(crate) fn new(now: Instant) -> Self {
        Self {
            start: now,
            produced: 0,
            last_data: now,
        }
    }

    /// Account for `delivered` captured frames at `now`; returns how many frames of
    /// silence to append after them.
    pub(crate) fn advance(&mut self, now: Instant, delivered: usize) -> usize {
        self.produced += delivered as u64;
        let due = (now.saturating_duration_since(self.start).as_secs_f64() * f64::from(SAMPLE_RATE))
            as u64;
        let target = due.saturating_sub(Self::LAG);
        if delivered > 0 {
            self.last_data = now;
            // Sound is flowing: a growing lag is clock drift or capture latency, not
            // silence. Forgive it rather than pad in the middle of the sound.
            self.produced = self.produced.max(target.saturating_sub(Self::LAG));
            return 0;
        }
        if now.saturating_duration_since(self.last_data) < Self::GAP || self.produced >= target {
            return 0;
        }
        let pad = (target - self.produced).min(Self::MAX_PAD);
        self.produced = target;
        pad as usize
    }
}

#[derive(Default)]
struct ShareCounters {
    packets_sent: AtomicU64,
    bytes_sent: AtomicU64,
    silence_padded_frames: AtomicU64,
    backlog_drops: AtomicU64,
    reopens: AtomicU64,
}

/// Handle to the capture thread.
pub(crate) struct Running {
    stop: Arc<AtomicBool>,
    counters: Arc<ShareCounters>,
    thread: Option<JoinHandle<()>>,
}

impl Running {
    pub(crate) fn stats(&self) -> ShareAudioStats {
        let c = &self.counters;
        ShareAudioStats {
            packets_sent: c.packets_sent.load(Ordering::Relaxed),
            bytes_sent: c.bytes_sent.load(Ordering::Relaxed),
            silence_padded_frames: c.silence_padded_frames.load(Ordering::Relaxed),
            backlog_drops: c.backlog_drops.load(Ordering::Relaxed),
            reopens: c.reopens.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start capturing; returns once the loopback stream is running (or failed to open).
pub(crate) fn start(
    target: ShareAudioTarget,
    on_packet: Box<dyn FnMut(AudioPacket) + Send>,
) -> Result<Running> {
    let stop = Arc::new(AtomicBool::new(false));
    let counters = Arc::new(ShareCounters::default());
    let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
    let thread = {
        let stop = stop.clone();
        let counters = counters.clone();
        thread::Builder::new()
            .name("share-audio".into())
            .spawn(move || run(target, on_packet, stop, counters, ready_tx))
            .context("spawning share audio thread")?
    };
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(Running {
            stop,
            counters,
            thread: Some(thread),
        }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(anyhow!("share audio thread exited during setup"))
        }
    }
}

struct Encoder {
    opus: OpusEncoder,
    on_packet: Box<dyn FnMut(AudioPacket) + Send>,
    pending: Vec<f32>,
    seq: u16,
    timestamp: u32,
    counters: Arc<ShareCounters>,
}

impl Encoder {
    /// Encode and send every whole frame in `pending`.
    fn flush(&mut self) {
        let frame_len = FRAME_SAMPLES * CHANNELS;
        if self.pending.len() > MAX_BACKLOG * CHANNELS {
            let excess = self.pending.len() - MAX_BACKLOG * CHANNELS;
            let drop_len = excess.div_ceil(frame_len) * frame_len;
            self.pending.drain(..drop_len.min(self.pending.len()));
            let dropped_frames = (drop_len / frame_len * FRAME_SAMPLES) as u32;
            self.timestamp = self.timestamp.wrapping_add(dropped_frames);
            self.counters
                .backlog_drops
                .fetch_add((drop_len / frame_len) as u64, Ordering::Relaxed);
        }
        let mut offset = 0;
        while self.pending.len() - offset >= frame_len {
            let frame = &self.pending[offset..offset + frame_len];
            offset += frame_len;
            let timestamp = self.timestamp;
            self.timestamp = self.timestamp.wrapping_add(FRAME_SAMPLES as u32);
            match self.opus.encode(frame) {
                Ok(data) => {
                    let seq = self.seq;
                    self.seq = self.seq.wrapping_add(1);
                    self.counters.packets_sent.fetch_add(1, Ordering::Relaxed);
                    self.counters
                        .bytes_sent
                        .fetch_add(data.len() as u64, Ordering::Relaxed);
                    (self.on_packet)(AudioPacket {
                        seq,
                        timestamp,
                        data,
                    });
                }
                Err(e) => tracing::warn!("{e:#}"),
            }
        }
        self.pending.drain(..offset);
    }
}

#[cfg(windows)]
fn run(
    target: ShareAudioTarget,
    on_packet: Box<dyn FnMut(AudioPacket) + Send>,
    stop: Arc<AtomicBool>,
    counters: Arc<ShareCounters>,
    ready: mpsc::Sender<Result<()>>,
) {
    use crate::loopback::LoopbackStream;

    let setup = OpusEncoder::music().and_then(|opus| Ok((opus, LoopbackStream::open(target)?)));
    let (opus, stream) = match setup {
        Ok(s) => s,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    tracing::info!("capturing shared audio: {target:?}");

    let mut stream = Some(stream);
    let mut enc = Encoder {
        opus,
        on_packet,
        pending: Vec::with_capacity(MAX_BACKLOG * CHANNELS * 2),
        seq: random_u16(),
        timestamp: 0,
        counters: counters.clone(),
    };
    let mut gaps = GapFiller::new(Instant::now());
    let mut broken_since: Option<Instant> = None;

    while !stop.load(Ordering::SeqCst) {
        let delivered = match stream.as_mut() {
            Some(s) => {
                s.wait(POLL);
                let before = enc.pending.len();
                match s.read(&mut enc.pending) {
                    Ok(_) => (enc.pending.len() - before) / CHANNELS,
                    Err(e) => {
                        // Keep what was read; the stream itself is reopened below.
                        tracing::warn!("shared audio capture failed: {e:#}; reopening");
                        stream = None;
                        broken_since = Some(Instant::now());
                        (enc.pending.len() - before) / CHANNELS
                    }
                }
            }
            None => {
                thread::sleep(POLL);
                if broken_since.is_some_and(|t| t.elapsed() >= REOPEN_AFTER) {
                    match LoopbackStream::open(target) {
                        Ok(s) => {
                            counters.reopens.fetch_add(1, Ordering::Relaxed);
                            stream = Some(s);
                            broken_since = None;
                        }
                        Err(e) => {
                            tracing::debug!("reopening shared audio failed: {e:#}");
                            broken_since = Some(Instant::now());
                        }
                    }
                }
                0
            }
        };
        // Silence while the target is quiet (or the stream is being reopened).
        let pad = gaps.advance(Instant::now(), delivered);
        if pad > 0 {
            counters
                .silence_padded_frames
                .fetch_add(pad as u64, Ordering::Relaxed);
        }
        enc.pending.resize(enc.pending.len() + pad * CHANNELS, 0.0);
        enc.flush();
    }
    drop(stream);
    tracing::debug!("shared audio capture stopped");
}

#[cfg(not(windows))]
fn run(
    _target: ShareAudioTarget,
    _on_packet: Box<dyn FnMut(AudioPacket) + Send>,
    _stop: Arc<AtomicBool>,
    _counters: Arc<ShareCounters>,
    ready: mpsc::Sender<Result<()>>,
) {
    let _ = ready.send(Err(anyhow!("sharing audio is only supported on Windows")));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn silence_fills_gaps_to_just_behind_real_time() {
        let t0 = Instant::now();
        let mut g = GapFiller::new(t0);
        // Quiet start: nothing until the gap threshold, then top up to 60 ms behind.
        assert_eq!(g.advance(t0 + ms(50), 0), 0);
        assert_eq!(g.advance(t0 + ms(110), 0), 48 * 50);
        assert_eq!(g.advance(t0 + ms(120), 0), 48 * 10);
        // Sound resumes: real frames pass, nothing is inserted.
        assert_eq!(g.advance(t0 + ms(130), 480), 0);
        assert_eq!(g.advance(t0 + ms(140), 480), 0);
        // And a new gap is filled again once it lasts long enough.
        assert_eq!(g.advance(t0 + ms(200), 0), 0);
        assert!(g.advance(t0 + ms(260), 0) > 0);
    }

    #[test]
    fn flowing_audio_is_never_padded_even_when_lagging() {
        let t0 = Instant::now();
        let mut g = GapFiller::new(t0);
        // The capture clock runs 1% slow for 20 s: no padding while data flows.
        for i in 1..=2000u64 {
            assert_eq!(g.advance(t0 + ms(i * 10), 475), 0);
        }
        // A quiet spell afterwards pads only a bounded amount, not the accumulated lag.
        let pad = g.advance(t0 + ms(20_200), 0);
        assert!(pad <= (GapFiller::MAX_PAD) as usize, "pad {pad}");
    }

    #[test]
    fn long_stall_pads_a_bounded_amount() {
        let t0 = Instant::now();
        let mut g = GapFiller::new(t0);
        assert_eq!(g.advance(t0 + ms(5_000), 0), GapFiller::MAX_PAD as usize);
        // The rest of the deficit is forgiven, not paid back in a burst.
        assert_eq!(g.advance(t0 + ms(5_010), 0), 480);
    }
}
