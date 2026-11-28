//! Threads behind [`crate::AudioEngine`].
//!
//! * **io thread**: opens the cpal devices, owns the (possibly `!Send`) streams
//!   and keeps them alive until the engine is dropped.
//! * **worker thread**: drains the capture ring, encodes, decodes, runs the
//!   jitter buffers and keeps the playback ring topped up. It is woken by the
//!   cpal callbacks and by incoming packets, with a timeout as a fallback.
//!
//! Playback mixes two streams: the peer's voice (mono) and, while the peer shares
//! its screen with sound, the shared audio (stereo). Each has its own jitter buffer
//! and decoder; the voice stream paces playout and shared audio is pulled to match.

use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use call_proto::{AudioPacket, FRAME_SAMPLES, SAMPLE_RATE};
use cpal::traits::StreamTrait;
use crossbeam_channel::{Receiver, Sender, TrySendError};
use ringbuf::traits::{Consumer, Observer, Producer};
use ringbuf::{HeapCons, HeapProd};

use crate::AudioConfig;
use crate::codec::{MAX_DECODED, OpusDecoder, OpusEncoder};
use crate::convert::{AtomicF32, peak, time_compress, update_level};
use crate::denoise::Denoiser;
use crate::devices::{self, Waker};
use crate::jitter::{JitterBuffer, Playout};
use crate::resample::StreamResampler;

/// Bound on queued incoming packets (~5 s) so a flood can't grow memory.
const INCOMING_QUEUE: usize = 256;
/// Fallback wake-up period for the worker.
const WORKER_TICK: Duration = Duration::from_millis(5);
/// Captured audio older than this is dropped if the worker falls behind.
const MAX_CAPTURE_BACKLOG: usize = FRAME_SAMPLES * 10;
/// Time-compressed frame length (5% faster) used to drain excess delay.
const COMPRESSED_FRAME: usize = FRAME_SAMPLES * 95 / 100;
/// The output ring carries interleaved stereo.
const OUT_CHANNELS: usize = 2;
/// Shared-audio playback is dropped after this long without a packet.
const SHARE_IDLE: Duration = Duration::from_secs(3);

/// State shared between the engine handle, the worker and the callbacks.
#[derive(Default)]
pub struct Shared {
    pub running: AtomicBool,
    pub muted: AtomicBool,
    pub denoise: AtomicBool,
    pub volume: AtomicF32,
    /// Gain of the peer's shared audio, on top of `volume`.
    pub share_volume: AtomicF32,
    pub input_level: AtomicF32,
    pub output_level: AtomicF32,
    pub jitter_ms: AtomicU32,
    pub lost: AtomicU64,
    pub late: AtomicU64,
    /// Frames the output callback asked for last time.
    pub out_callback_frames: Arc<AtomicUsize>,
}

/// Everything the worker needs from the io thread once devices are open.
struct Setup {
    output: (u32, HeapProd<f32>),
    input: Option<(u32, HeapCons<f32>)>,
}

/// What the network hands the worker.
pub enum Incoming {
    Voice(AudioPacket, Instant),
    Share(AudioPacket, Instant),
    /// The peer's shared audio ended (or a new share starts): drop its playback state.
    ShareEnd,
}

pub struct Running {
    pub shared: Arc<Shared>,
    pub incoming: Sender<Incoming>,
    pub waker: Waker,
    pub has_input: bool,
    worker: Option<JoinHandle<()>>,
    io: Option<JoinHandle<()>>,
    io_stop: Option<mpsc::Sender<()>>,
}

pub fn start(
    config: AudioConfig,
    on_packet: Box<dyn FnMut(AudioPacket) + Send>,
) -> Result<Running> {
    let shared = Arc::new(Shared {
        running: AtomicBool::new(true),
        denoise: AtomicBool::new(config.denoise),
        volume: AtomicF32::new(1.0),
        share_volume: AtomicF32::new(1.0),
        ..Default::default()
    });
    let waker: Waker = Arc::default();

    let (setup_tx, setup_rx) = mpsc::channel::<Result<Setup>>();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let io = {
        let waker = waker.clone();
        let cb_frames = shared.out_callback_frames.clone();
        thread::Builder::new()
            .name("audio-io".into())
            .spawn(move || run_io(config, waker, cb_frames, setup_tx, stop_rx))
            .context("spawning audio io thread")?
    };
    let setup = match setup_rx.recv() {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let _ = io.join();
            return Err(e);
        }
        Err(_) => {
            let _ = io.join();
            return Err(anyhow!("audio io thread exited during setup"));
        }
    };
    let has_input = setup.input.is_some();

    let (incoming_tx, incoming_rx) = crossbeam_channel::bounded(INCOMING_QUEUE);
    let worker = {
        let shared = shared.clone();
        thread::Builder::new()
            .name("audio-worker".into())
            .spawn(
                move || match Worker::new(setup, shared.clone(), on_packet, incoming_rx) {
                    Ok(mut w) => w.run(),
                    Err(e) => tracing::error!("audio worker failed to start: {e:#}"),
                },
            )
    };
    let worker = match worker {
        Ok(w) => w,
        Err(e) => {
            drop(stop_tx);
            let _ = io.join();
            return Err(e).context("spawning audio worker thread");
        }
    };
    let _ = waker.set(worker.thread().clone());

    Ok(Running {
        shared,
        incoming: incoming_tx,
        waker,
        has_input,
        worker: Some(worker),
        io: Some(io),
        io_stop: Some(stop_tx),
    })
}

impl Running {
    pub fn push_incoming(&self, pkt: AudioPacket) {
        self.send(Incoming::Voice(pkt, Instant::now()));
    }

    pub fn push_share(&self, pkt: AudioPacket) {
        self.send(Incoming::Share(pkt, Instant::now()));
    }

    pub fn end_share(&self) {
        self.send(Incoming::ShareEnd);
    }

    fn send(&self, msg: Incoming) {
        match self.incoming.try_send(msg) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                tracing::trace!("incoming audio queue full; dropping packet")
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
        if let Some(t) = self.waker.get() {
            t.unpark();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::SeqCst);
        if let Some(w) = self.worker.take() {
            w.thread().unpark();
            let _ = w.join();
        }
        // Closing the channel tells the io thread to drop the streams.
        self.io_stop.take();
        if let Some(io) = self.io.take() {
            let _ = io.join();
        }
    }
}

fn run_io(
    config: AudioConfig,
    waker: Waker,
    cb_frames: Arc<AtomicUsize>,
    setup_tx: mpsc::Sender<Result<Setup>>,
    stop_rx: mpsc::Receiver<()>,
) {
    let host = cpal::default_host();
    let output = match devices::open_output(
        &host,
        config.output_device.as_deref(),
        waker.clone(),
        cb_frames,
    ) {
        Ok(o) => o,
        Err(e) => {
            let _ = setup_tx.send(Err(e));
            return;
        }
    };
    if let Err(e) = output.stream.play() {
        let _ = setup_tx.send(Err(
            anyhow!(e).context(format!("starting output device {:?}", output.name))
        ));
        return;
    }

    let input = match devices::open_input(&host, config.input_device.as_deref(), waker) {
        Ok(i) => match i.stream.play() {
            Ok(()) => Some(i),
            Err(e) => {
                tracing::warn!(
                    "starting input device {:?} failed: {e}; running playback-only",
                    i.name
                );
                None
            }
        },
        Err(e) => {
            tracing::warn!("no microphone: {e:#}; running playback-only");
            None
        }
    };

    let (input_stream, input_setup) = match input {
        Some(i) => (Some(i.stream), Some((i.rate, i.ring))),
        None => (None, None),
    };
    let setup = Setup {
        output: (output.rate, output.ring),
        input: input_setup,
    };
    if setup_tx.send(Ok(setup)).is_err() {
        return;
    }
    // Keep the streams alive until the engine is dropped (sender closes).
    let _ = stop_rx.recv();
    drop(input_stream);
    drop(output.stream);
}

struct Capture {
    ring: HeapCons<f32>,
    resampler: StreamResampler,
    scratch: Vec<f32>,
    pending: Vec<f32>,
    encoder: OpusEncoder,
    denoiser: Option<Denoiser>,
    seq: u16,
    timestamp: u32,
}

struct Playback {
    /// Interleaved stereo at the device rate.
    ring: HeapProd<f32>,
    rate: u32,
    resampler: StreamResampler,
    jitter: JitterBuffer,
    decoder: OpusDecoder,
    pcm: Vec<f32>,
    compressed: Vec<f32>,
    /// The current frame as stereo, voice plus shared audio.
    mix: Vec<f32>,
    device_buf: Vec<f32>,
    callback_frames: usize,
}

/// Playout of the peer's shared audio, created when its first packet arrives.
struct SharePlayback {
    jitter: JitterBuffer,
    decoder: OpusDecoder,
    pcm: Vec<f32>,
    compressed: Vec<f32>,
    /// Decoded interleaved stereo not mixed yet.
    queued: Vec<f32>,
    last_packet: Instant,
}

impl SharePlayback {
    fn new(now: Instant) -> Result<Self> {
        Ok(Self {
            jitter: JitterBuffer::default(),
            decoder: OpusDecoder::with_channels(OUT_CHANNELS)?,
            pcm: vec![0.0; MAX_DECODED * OUT_CHANNELS],
            compressed: Vec::with_capacity(FRAME_SAMPLES * OUT_CHANNELS),
            queued: Vec::with_capacity(FRAME_SAMPLES * OUT_CHANNELS * 2),
            last_packet: now,
        })
    }

    /// Decode until at least `frames` stereo frames are queued.
    fn fill(&mut self, frames: usize) {
        while self.queued.len() < frames * OUT_CHANNELS {
            let compress = self.jitter.should_compress();
            let decoded = match self.jitter.pop() {
                Playout::Packet(data) => self.decoder.decode(&data, &mut self.pcm),
                Playout::Fec(next) => self.decoder.decode_fec(&next, &mut self.pcm),
                Playout::Conceal => self.decoder.conceal(&mut self.pcm),
                Playout::Silence => Ok(0),
            };
            let n = match decoded {
                Ok(n) if n > 0 => n.min(MAX_DECODED),
                other => {
                    if let Err(e) = other {
                        tracing::debug!("shared audio: {e:#}");
                    }
                    self.pcm[..FRAME_SAMPLES * OUT_CHANNELS].fill(0.0);
                    FRAME_SAMPLES
                }
            };
            let frame = &self.pcm[..n * OUT_CHANNELS];
            if compress && n == FRAME_SAMPLES {
                time_compress(frame, OUT_CHANNELS, COMPRESSED_FRAME, &mut self.compressed);
                self.queued.extend_from_slice(&self.compressed);
            } else {
                self.queued.extend_from_slice(frame);
            }
        }
    }
}

struct Worker {
    shared: Arc<Shared>,
    on_packet: Box<dyn FnMut(AudioPacket) + Send>,
    incoming: Receiver<Incoming>,
    epoch: Instant,
    capture: Option<Capture>,
    playback: Playback,
    share: Option<SharePlayback>,
}

/// A random 16-bit start seq, so a restarted peer is unlikely to look like the old stream.
pub(crate) fn random_u16() -> u16 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(Instant::now().elapsed().as_nanos() as u64);
    h.finish() as u16
}

impl Worker {
    fn new(
        setup: Setup,
        shared: Arc<Shared>,
        on_packet: Box<dyn FnMut(AudioPacket) + Send>,
        incoming: Receiver<Incoming>,
    ) -> Result<Self> {
        let capture = match setup.input {
            Some((rate, ring)) => Some(Capture {
                ring,
                resampler: StreamResampler::new(rate, SAMPLE_RATE)?,
                scratch: vec![0.0; 4096],
                pending: Vec::with_capacity(MAX_CAPTURE_BACKLOG * 2),
                encoder: OpusEncoder::new()?,
                denoiser: None,
                seq: random_u16(),
                timestamp: 0,
            }),
            None => None,
        };
        let (rate, ring) = setup.output;
        let playback = Playback {
            ring,
            rate,
            resampler: StreamResampler::with_channels(SAMPLE_RATE, rate, OUT_CHANNELS)?,
            jitter: JitterBuffer::default(),
            decoder: OpusDecoder::new()?,
            pcm: vec![0.0; MAX_DECODED],
            compressed: Vec::with_capacity(FRAME_SAMPLES),
            mix: Vec::with_capacity(MAX_DECODED * OUT_CHANNELS),
            device_buf: Vec::with_capacity(FRAME_SAMPLES * OUT_CHANNELS * 4),
            callback_frames: 0,
        };
        Ok(Self {
            shared,
            on_packet,
            incoming,
            epoch: Instant::now(),
            capture,
            playback,
            share: None,
        })
    }

    fn run(&mut self) {
        while self.shared.running.load(Ordering::SeqCst) {
            self.capture();
            self.receive();
            self.play();
            self.publish_stats();
            thread::park_timeout(WORKER_TICK);
        }
    }

    fn capture(&mut self) {
        let Some(cap) = self.capture.as_mut() else {
            return;
        };
        loop {
            let n = cap.ring.pop_slice(&mut cap.scratch);
            if n == 0 {
                break;
            }
            cap.resampler.process(&cap.scratch[..n], &mut cap.pending);
        }
        if cap.pending.len() > MAX_CAPTURE_BACKLOG {
            let excess = cap.pending.len() - MAX_CAPTURE_BACKLOG;
            let drop_frames = excess.div_ceil(FRAME_SAMPLES) * FRAME_SAMPLES;
            let drop_frames = drop_frames.min(cap.pending.len());
            cap.pending.drain(..drop_frames);
            cap.timestamp = cap.timestamp.wrapping_add(drop_frames as u32);
        }

        let mut offset = 0;
        while cap.pending.len() - offset >= FRAME_SAMPLES {
            let frame = &mut cap.pending[offset..offset + FRAME_SAMPLES];
            offset += FRAME_SAMPLES;
            // The meter runs even while muted so the user can test their mic.
            update_level(&self.shared.input_level, peak(frame));
            let timestamp = cap.timestamp;
            cap.timestamp = cap.timestamp.wrapping_add(FRAME_SAMPLES as u32);
            if self.shared.muted.load(Ordering::Relaxed) {
                continue;
            }
            if self.shared.denoise.load(Ordering::Relaxed) {
                cap.denoiser
                    .get_or_insert_with(Denoiser::default)
                    .process(frame);
            } else {
                cap.denoiser = None;
            }
            match cap.encoder.encode(frame) {
                Ok(data) => {
                    let seq = cap.seq;
                    cap.seq = cap.seq.wrapping_add(1);
                    (self.on_packet)(AudioPacket {
                        seq,
                        timestamp,
                        data,
                    });
                }
                Err(e) => tracing::warn!("{e:#}"),
            }
        }
        cap.pending.drain(..offset);
    }

    fn receive(&mut self) {
        while let Ok(msg) = self.incoming.try_recv() {
            match msg {
                Incoming::Voice(pkt, at) => {
                    let arrival_ms = self.arrival_ms(at);
                    self.playback.jitter.push(pkt, arrival_ms);
                }
                Incoming::Share(pkt, at) => {
                    let arrival_ms = self.arrival_ms(at);
                    if self.share.is_none() {
                        match SharePlayback::new(at) {
                            Ok(s) => self.share = Some(s),
                            Err(e) => {
                                tracing::warn!("shared audio playback: {e:#}");
                                continue;
                            }
                        }
                    }
                    if let Some(share) = self.share.as_mut() {
                        share.last_packet = at;
                        share.jitter.push(pkt, arrival_ms);
                    }
                }
                Incoming::ShareEnd => self.share = None,
            }
        }
        if self
            .share
            .as_ref()
            .is_some_and(|s| s.last_packet.elapsed() > SHARE_IDLE)
        {
            self.share = None;
        }
    }

    fn arrival_ms(&self, at: Instant) -> f64 {
        at.saturating_duration_since(self.epoch).as_secs_f64() * 1000.0
    }

    /// Keep the output ring holding a bit more than one device callback's worth.
    fn play(&mut self) {
        let pb = &mut self.playback;
        let share = &mut self.share;
        let frame_dev = (pb.rate as usize / 50).max(1);
        // Slowly decaying max of recent callback sizes (the first WASAPI callback
        // fills the whole device buffer; later ones are one period).
        let last_cb = self.shared.out_callback_frames.load(Ordering::Relaxed);
        pb.callback_frames = last_cb.max(pb.callback_frames.saturating_sub(2));
        let cb = pb.callback_frames;
        // Frames are pushed 20 ms at a time, so a small margin over the callback size suffices.
        let want = if cb == 0 {
            frame_dev
        } else {
            cb + frame_dev / 4
        };
        for _ in 0..8 {
            if pb.ring.occupied_len() / OUT_CHANNELS >= want {
                break;
            }
            let compress = pb.jitter.should_compress();
            let decoded = match pb.jitter.pop() {
                Playout::Packet(data) => pb.decoder.decode(&data, &mut pb.pcm),
                Playout::Fec(next) => pb.decoder.decode_fec(&next, &mut pb.pcm),
                Playout::Conceal => pb.decoder.conceal(&mut pb.pcm),
                Playout::Silence => {
                    pb.pcm[..FRAME_SAMPLES].fill(0.0);
                    Ok(FRAME_SAMPLES)
                }
            };
            let n = match decoded {
                Ok(n) => n.min(pb.pcm.len()),
                Err(e) => {
                    tracing::debug!("{e:#}");
                    pb.pcm[..FRAME_SAMPLES].fill(0.0);
                    FRAME_SAMPLES
                }
            };
            let mut frame: &mut [f32] = &mut pb.pcm[..n];
            if compress && n == FRAME_SAMPLES {
                time_compress(frame, 1, COMPRESSED_FRAME, &mut pb.compressed);
                frame = &mut pb.compressed[..];
            }
            let volume = self.shared.volume.load();
            pb.mix.clear();
            for &s in frame.iter() {
                let v = s * volume;
                pb.mix.extend_from_slice(&[v, v]);
            }
            if let Some(sh) = share.as_mut() {
                sh.fill(frame.len());
                let gain = volume * self.shared.share_volume.load();
                let take = frame.len() * OUT_CHANNELS;
                for (m, s) in pb.mix.iter_mut().zip(sh.queued.drain(..take)) {
                    *m += s * gain;
                }
            }
            for s in pb.mix.iter_mut() {
                *s = s.clamp(-1.0, 1.0);
            }
            update_level(&self.shared.output_level, peak(&pb.mix));

            pb.device_buf.clear();
            pb.resampler.process(&pb.mix, &mut pb.device_buf);
            // Whole frames only, so a full ring can never swap left and right.
            let room = pb.ring.vacant_len() / OUT_CHANNELS * OUT_CHANNELS;
            let len = pb.device_buf.len().min(room);
            pb.ring.push_slice(&pb.device_buf[..len]);
        }
    }

    fn publish_stats(&self) {
        let pb = &self.playback;
        let stats = pb.jitter.stats();
        let ring_frames = (pb.ring.occupied_len() / OUT_CHANNELS) as u64;
        let ring_ms = (ring_frames * 1000 / u64::from(pb.rate.max(1))) as u32;
        self.shared
            .jitter_ms
            .store(pb.jitter.buffered_ms() + ring_ms, Ordering::Relaxed);
        self.shared.lost.store(stats.lost, Ordering::Relaxed);
        self.shared.late.store(stats.late, Ordering::Relaxed);
    }
}
