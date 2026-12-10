//! Threads behind [`crate::AudioEngine`].
//!
//! * **io thread**: opens the cpal devices, owns the (possibly `!Send`) streams
//!   and keeps them alive until the engine is dropped.
//! * **worker thread**: drains the capture ring, encodes, decodes, runs the
//!   jitter buffers and keeps the playback ring topped up. It is woken by the
//!   cpal callbacks and by incoming packets, with a timeout as a fallback.
//!
//! Playback mixes the voice of everyone in the call (mono) and, while watching a screen
//! shared with sound, its audio (stereo). Each stream has its own jitter buffer and
//! decoder; see [`crate::mixer`].

use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use call_proto::{AudioPacket, FRAME_SAMPLES, SAMPLE_RATE};
use cpal::traits::StreamTrait;
use crossbeam_channel::{Receiver, Sender, TrySendError};
use ringbuf::traits::{Consumer, Observer, Producer};
use ringbuf::{HeapCons, HeapProd};

use crate::codec::{MAX_DECODED, OpusEncoder};
use crate::convert::{AtomicF32, peak, update_level};
use crate::denoise::Denoiser;
use crate::devices::{self, Waker};
use crate::mixer::{Mixer, OUT_CHANNELS};
use crate::resample::StreamResampler;
use crate::{AudioConfig, AudioDiagnostics, AudioEngineInfo, ShareAudioPlaybackStats};

/// Bound on queued incoming packets (over a second with a full call) so a flood can't
/// grow memory.
const INCOMING_QUEUE: usize = 512;
/// How long a change of a peer's playback may wait for room in a full queue. The worker
/// empties it every few milliseconds, so this only matters if it is stuck.
const COMMAND_TIMEOUT: Duration = Duration::from_millis(20);
/// Fallback wake-up period for the worker.
const WORKER_TICK: Duration = Duration::from_millis(5);
/// Captured audio older than this is dropped if the worker falls behind.
const MAX_CAPTURE_BACKLOG: usize = FRAME_SAMPLES * 10;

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
    /// Each peer's voice level, ordered by peer. Shared by the worker and the engine
    /// handle only; the cpal callbacks never touch this lock.
    pub peer_levels: Mutex<Vec<(u64, f32)>>,
    pub jitter_ms: AtomicU32,
    pub jitter_buffered_ms: AtomicU32,
    pub jitter_target_ms: AtomicU32,
    pub output_ring_ms: AtomicU32,
    pub packets_sent: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub packets_received: AtomicU64,
    pub bytes_received: AtomicU64,
    pub lost: AtomicU64,
    pub late: AtomicU64,
    pub dropped: AtomicU64,
    pub resets: AtomicU64,
    pub fec_recovered: AtomicU64,
    pub plc_frames: AtomicU64,
    pub silence_frames: AtomicU64,
    pub compressed_frames: AtomicU64,
    pub input_overruns: Arc<AtomicU64>,
    pub output_underruns: Arc<AtomicU64>,
    pub capture_backlog_drops: AtomicU64,
    pub incoming_queue_drops: AtomicU64,
    pub share_active: AtomicBool,
    pub share_jitter_buffered_ms: AtomicU32,
    pub share_jitter_target_ms: AtomicU32,
    pub share_packets_received: AtomicU64,
    pub share_bytes_received: AtomicU64,
    pub share_lost: AtomicU64,
    pub share_late: AtomicU64,
    pub share_dropped: AtomicU64,
    pub share_resets: AtomicU64,
    pub share_fec_recovered: AtomicU64,
    pub share_plc_frames: AtomicU64,
    pub share_silence_frames: AtomicU64,
    pub share_compressed_frames: AtomicU64,
    /// Frames the output callback asked for last time.
    pub out_callback_frames: Arc<AtomicUsize>,
    /// Set by the cpal error callbacks when a stream's device is gone or invalidated.
    pub device_lost: Arc<AtomicBool>,
}

/// Everything the worker needs from the io thread once devices are open.
struct Setup {
    output: (u32, HeapProd<f32>),
    input: Option<(u32, HeapCons<f32>)>,
    info: AudioEngineInfo,
}

/// What the network hands the worker.
pub enum Incoming {
    Voice(u64, AudioPacket, Instant),
    Share(AudioPacket, Instant),
    /// The shared audio ended (or a new share starts): drop its playback state.
    ShareEnd,
    /// This peer left: drop its playback state.
    RemovePeer(u64),
    PeerVolume(u64, f32),
}

pub struct Running {
    pub shared: Arc<Shared>,
    pub incoming: Sender<Incoming>,
    pub waker: Waker,
    pub has_input: bool,
    pub info: AudioEngineInfo,
    /// The devices asked for (`None` = system default), to tell when to follow a change.
    pub devices: AudioConfig,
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
    let devices = AudioConfig {
        input_device: config.input_device.clone(),
        output_device: config.output_device.clone(),
        denoise: config.denoise,
    };

    let (setup_tx, setup_rx) = mpsc::channel::<Result<Setup>>();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let io = {
        let waker = waker.clone();
        let cb_frames = shared.out_callback_frames.clone();
        let input_overruns = shared.input_overruns.clone();
        let output_underruns = shared.output_underruns.clone();
        let device_lost = shared.device_lost.clone();
        thread::Builder::new()
            .name("audio-io".into())
            .spawn(move || {
                run_io(
                    config,
                    waker,
                    cb_frames,
                    input_overruns,
                    output_underruns,
                    device_lost,
                    setup_tx,
                    stop_rx,
                )
            })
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
    let info = setup.info.clone();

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
        info,
        devices,
        worker: Some(worker),
        io: Some(io),
        io_stop: Some(stop_tx),
    })
}

impl Running {
    pub fn push_peer(&self, peer: u64, pkt: AudioPacket) {
        self.send(Incoming::Voice(peer, pkt, Instant::now()));
    }

    pub fn push_share(&self, pkt: AudioPacket) {
        self.send(Incoming::Share(pkt, Instant::now()));
    }

    pub fn end_share(&self) {
        self.command(Incoming::ShareEnd);
    }

    pub fn remove_peer(&self, peer: u64) {
        self.command(Incoming::RemovePeer(peer));
    }

    pub fn set_peer_volume(&self, peer: u64, volume: f32) {
        self.command(Incoming::PeerVolume(peer, volume));
    }

    pub fn peer_levels(&self) -> Vec<(u64, f32)> {
        self.shared
            .peer_levels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn diagnostics(&self) -> AudioDiagnostics {
        let s = &self.shared;
        AudioDiagnostics {
            jitter_buffer_ms: s.jitter_ms.load(Ordering::Relaxed),
            jitter_buffered_ms: s.jitter_buffered_ms.load(Ordering::Relaxed),
            jitter_target_ms: s.jitter_target_ms.load(Ordering::Relaxed),
            output_ring_ms: s.output_ring_ms.load(Ordering::Relaxed),
            output_callback_frames: s
                .out_callback_frames
                .load(Ordering::Relaxed)
                .min(u32::MAX as usize) as u32,
            packets_sent: s.packets_sent.load(Ordering::Relaxed),
            bytes_sent: s.bytes_sent.load(Ordering::Relaxed),
            packets_received: s.packets_received.load(Ordering::Relaxed),
            bytes_received: s.bytes_received.load(Ordering::Relaxed),
            packets_lost: s.lost.load(Ordering::Relaxed),
            packets_late: s.late.load(Ordering::Relaxed),
            packets_dropped: s.dropped.load(Ordering::Relaxed),
            jitter_resets: s.resets.load(Ordering::Relaxed),
            fec_recovered: s.fec_recovered.load(Ordering::Relaxed),
            plc_frames: s.plc_frames.load(Ordering::Relaxed),
            silence_frames: s.silence_frames.load(Ordering::Relaxed),
            compressed_frames: s.compressed_frames.load(Ordering::Relaxed),
            input_overruns: s.input_overruns.load(Ordering::Relaxed),
            output_underruns: s.output_underruns.load(Ordering::Relaxed),
            capture_backlog_drops: s.capture_backlog_drops.load(Ordering::Relaxed),
            incoming_queue_drops: s.incoming_queue_drops.load(Ordering::Relaxed),
            share: ShareAudioPlaybackStats {
                active: s.share_active.load(Ordering::Relaxed),
                jitter_buffered_ms: s.share_jitter_buffered_ms.load(Ordering::Relaxed),
                jitter_target_ms: s.share_jitter_target_ms.load(Ordering::Relaxed),
                packets_received: s.share_packets_received.load(Ordering::Relaxed),
                bytes_received: s.share_bytes_received.load(Ordering::Relaxed),
                packets_lost: s.share_lost.load(Ordering::Relaxed),
                packets_late: s.share_late.load(Ordering::Relaxed),
                packets_dropped: s.share_dropped.load(Ordering::Relaxed),
                resets: s.share_resets.load(Ordering::Relaxed),
                fec_recovered: s.share_fec_recovered.load(Ordering::Relaxed),
                plc_frames: s.share_plc_frames.load(Ordering::Relaxed),
                silence_frames: s.share_silence_frames.load(Ordering::Relaxed),
                compressed_frames: s.share_compressed_frames.load(Ordering::Relaxed),
            },
        }
    }

    /// Queue something that must not be lost, unlike a packet.
    fn command(&self, msg: Incoming) {
        if self.incoming.send_timeout(msg, COMMAND_TIMEOUT).is_err() {
            tracing::warn!("audio worker not responding; playback change dropped");
        }
        self.wake();
    }

    fn send(&self, msg: Incoming) {
        match self.incoming.try_send(msg) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.shared
                    .incoming_queue_drops
                    .fetch_add(1, Ordering::Relaxed);
                tracing::trace!("incoming audio queue full; dropping packet")
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
        self.wake();
    }

    fn wake(&self) {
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

#[allow(clippy::too_many_arguments)]
fn run_io(
    config: AudioConfig,
    waker: Waker,
    cb_frames: Arc<AtomicUsize>,
    input_overruns: Arc<AtomicU64>,
    output_underruns: Arc<AtomicU64>,
    device_lost: Arc<AtomicBool>,
    setup_tx: mpsc::Sender<Result<Setup>>,
    stop_rx: mpsc::Receiver<()>,
) {
    let host = devices::host();
    let output = match devices::open_output(
        &host,
        config.output_device.as_deref(),
        waker.clone(),
        cb_frames,
        output_underruns,
        device_lost.clone(),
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

    let input = match devices::open_input(
        &host,
        config.input_device.as_deref(),
        waker,
        input_overruns,
        device_lost,
    ) {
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

    let (input_stream, input_setup, input_info) = match input {
        Some(i) => (Some(i.stream), Some((i.rate, i.ring)), Some(i.info)),
        None => (None, None, None),
    };
    let setup = Setup {
        output: (output.rate, output.ring),
        input: input_setup,
        info: AudioEngineInfo {
            input: input_info,
            output: output.info,
        },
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
    /// The current frame as stereo, everyone's voice plus shared audio.
    mix: Vec<f32>,
    device_buf: Vec<f32>,
    callback_frames: usize,
}

#[derive(Default)]
struct WorkerStats {
    packets_sent: u64,
    bytes_sent: u64,
    packets_received: u64,
    bytes_received: u64,
    capture_backlog_drops: u64,
    share_packets_received: u64,
    share_bytes_received: u64,
}

struct Worker {
    shared: Arc<Shared>,
    on_packet: Box<dyn FnMut(AudioPacket) + Send>,
    incoming: Receiver<Incoming>,
    epoch: Instant,
    capture: Option<Capture>,
    playback: Playback,
    mixer: Mixer,
    stats: WorkerStats,
    last_stats: Option<Instant>,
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
            mixer: Mixer::default(),
            stats: WorkerStats::default(),
            last_stats: None,
        })
    }

    fn run(&mut self) {
        const STATS_INTERVAL: Duration = Duration::from_millis(20);
        while self.shared.running.load(Ordering::SeqCst) {
            self.capture();
            self.receive();
            let played = self.play();
            let now = Instant::now();
            if played
                || self
                    .last_stats
                    .is_none_or(|t| now.saturating_duration_since(t) >= STATS_INTERVAL)
            {
                self.publish_stats(now);
                self.last_stats = Some(now);
            }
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
            self.stats.capture_backlog_drops += (drop_frames / FRAME_SAMPLES) as u64;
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
                    self.stats.packets_sent += 1;
                    self.stats.bytes_sent += data.len() as u64;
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
                Incoming::Voice(peer, pkt, at) => {
                    let arrival_ms = self.arrival_ms(at);
                    self.stats.packets_received += 1;
                    self.stats.bytes_received += pkt.data.len() as u64;
                    self.mixer.push_voice(peer, pkt, at, arrival_ms);
                }
                Incoming::Share(pkt, at) => {
                    let arrival_ms = self.arrival_ms(at);
                    self.stats.share_packets_received += 1;
                    self.stats.share_bytes_received += pkt.data.len() as u64;
                    self.mixer.push_share(pkt, at, arrival_ms);
                }
                Incoming::ShareEnd => self.mixer.end_share(),
                Incoming::RemovePeer(peer) => self.mixer.remove_peer(peer),
                Incoming::PeerVolume(peer, volume) => self.mixer.set_volume(peer, volume),
            }
        }
        self.mixer.expire_share(Instant::now());
    }

    fn arrival_ms(&self, at: Instant) -> f64 {
        at.saturating_duration_since(self.epoch).as_secs_f64() * 1000.0
    }

    /// Keep the output ring holding a bit more than one device callback's worth.
    /// Returns true if at least one frame was mixed and pushed.
    fn play(&mut self) -> bool {
        let pb = &mut self.playback;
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
        let mut played = false;
        for _ in 0..8 {
            if pb.ring.occupied_len() / OUT_CHANNELS >= want {
                break;
            }
            played = true;
            self.mixer.mix(
                Instant::now(),
                self.shared.volume.load(),
                self.shared.share_volume.load(),
                &mut pb.mix,
            );
            update_level(&self.shared.output_level, peak(&pb.mix));

            pb.device_buf.clear();
            pb.resampler.process(&pb.mix, &mut pb.device_buf);
            // Whole frames only, so a full ring can never swap left and right.
            let room = pb.ring.vacant_len() / OUT_CHANNELS * OUT_CHANNELS;
            let len = pb.device_buf.len().min(room);
            pb.ring.push_slice(&pb.device_buf[..len]);
        }
        played
    }

    fn publish_stats(&self, now: Instant) {
        let pb = &self.playback;
        let voice = self.mixer.voice_stats(now);
        let (stats, buffered_ms, target_ms) = (voice.jitter, voice.buffered_ms, voice.target_ms);
        let ring_frames = (pb.ring.occupied_len() / OUT_CHANNELS) as u64;
        let ring_ms = (ring_frames * 1000 / u64::from(pb.rate.max(1))) as u32;
        let s = &self.shared;
        self.mixer
            .levels(&mut s.peer_levels.lock().unwrap_or_else(PoisonError::into_inner));
        s.jitter_ms.store(buffered_ms + ring_ms, Ordering::Relaxed);
        s.jitter_buffered_ms.store(buffered_ms, Ordering::Relaxed);
        s.jitter_target_ms.store(target_ms, Ordering::Relaxed);
        s.output_ring_ms.store(ring_ms, Ordering::Relaxed);
        s.packets_sent.store(self.stats.packets_sent, Ordering::Relaxed);
        s.bytes_sent.store(self.stats.bytes_sent, Ordering::Relaxed);
        s.packets_received
            .store(self.stats.packets_received, Ordering::Relaxed);
        s.bytes_received
            .store(self.stats.bytes_received, Ordering::Relaxed);
        s.lost.store(stats.lost, Ordering::Relaxed);
        s.late.store(stats.late, Ordering::Relaxed);
        s.dropped.store(stats.dropped, Ordering::Relaxed);
        s.resets.store(stats.resets, Ordering::Relaxed);
        s.fec_recovered
            .store(voice.counters.fec_recovered, Ordering::Relaxed);
        s.plc_frames
            .store(voice.counters.plc_frames, Ordering::Relaxed);
        s.silence_frames
            .store(voice.counters.silence_frames, Ordering::Relaxed);
        s.compressed_frames
            .store(voice.counters.compressed_frames, Ordering::Relaxed);
        s.capture_backlog_drops
            .store(self.stats.capture_backlog_drops, Ordering::Relaxed);

        let (share_active, share) = self.mixer.share_stats();
        s.share_active.store(share_active, Ordering::Relaxed);
        s.share_jitter_buffered_ms.store(share.buffered_ms, Ordering::Relaxed);
        s.share_jitter_target_ms.store(share.target_ms, Ordering::Relaxed);
        s.share_packets_received
            .store(self.stats.share_packets_received, Ordering::Relaxed);
        s.share_bytes_received
            .store(self.stats.share_bytes_received, Ordering::Relaxed);
        s.share_lost.store(share.jitter.lost, Ordering::Relaxed);
        s.share_late.store(share.jitter.late, Ordering::Relaxed);
        s.share_dropped
            .store(share.jitter.dropped, Ordering::Relaxed);
        s.share_resets
            .store(share.jitter.resets, Ordering::Relaxed);
        s.share_fec_recovered
            .store(share.counters.fec_recovered, Ordering::Relaxed);
        s.share_plc_frames
            .store(share.counters.plc_frames, Ordering::Relaxed);
        s.share_silence_frames
            .store(share.counters.silence_frames, Ordering::Relaxed);
        s.share_compressed_frames
            .store(share.counters.compressed_frames, Ordering::Relaxed);
    }
}
