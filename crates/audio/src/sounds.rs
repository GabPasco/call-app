//! Sound effects: the incoming-call ringtone, the outgoing ringback and short UI cues.
//!
//! Every sound is synthesized procedurally (soft bell-like notes) the first time it is
//! needed at a device rate and then cached, so there are no asset files and the
//! single `.exe` stays self-contained.
//!
//! Threads and stream lifecycle:
//! * [`SoundPlayer`] methods only push a command on a channel; they never block and
//!   are safe to call from the UI, tokio or media threads.
//! * One dedicated `sound-fx` thread owns the cpal output stream (cpal streams are
//!   not `Send` everywhere). It opens the stream lazily on the first sound, on the
//!   device the router names, and closes it again once nothing has played for
//!   [`IDLE_CLOSE`], so no stream stays open between sounds. While closed the thread
//!   sleeps in a blocking `recv`, unless a ringtone/ringback loop is wanted but has no
//!   stream (device gone or switching): then it retries every [`IDLE_POLL`], leaving a
//!   device that failed to open, or failed right after opening, alone for
//!   [`RETRY_FAILED`].
//! * During a call this is a second, short-lived shared-mode stream next to the
//!   [`crate::AudioEngine`]'s; the OS mixes them, the voice path is untouched.
//!
//! Real-time safety: the callback only pops [`MixCmd`]s from a lock-free SPSC ring
//! and mixes up to [`MAX_VOICES`] precomputed `Arc<[f32]>` buffers. The worker keeps
//! a clone of every buffer in its cache for as long as the stream lives, so a voice
//! finishing in the callback only decrements a refcount and never frees memory.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::convert::upmix;
use crate::devices;

/// Close the output stream after this long without anything playing.
const IDLE_CLOSE: Duration = Duration::from_secs(2);
/// How often the worker checks whether the open stream went idle (or retries a loop
/// whose stream is gone).
const IDLE_POLL: Duration = Duration::from_millis(250);
/// A stream that fails sooner than this after opening counts as a failed open, so a
/// flapping device is retried on the [`RETRY_FAILED`] throttle instead of every poll.
const FLAP_WINDOW: Duration = Duration::from_secs(2);
/// How long a device that failed to open (or flapped) is left alone.
const RETRY_FAILED: Duration = Duration::from_secs(5);
/// Sounds that can play at once (a cue over the ringtone, overlapping cues).
pub(crate) const MAX_VOICES: usize = 4;
/// Fade applied when a looping sound is stopped mid-way, avoids a click.
const STOP_FADE_SECONDS: f32 = 0.03;
/// Pending commands the callback has not consumed yet.
const CMD_RING: usize = 16;

/// A sound the app can play.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sound {
    /// Someone is calling us. Loops until stopped.
    Ringtone,
    /// We dialed and the peer's app is ringing. Loops until stopped.
    Ringback,
    /// The call connected.
    Connected,
    /// The call ended (either side hung up, or the dial failed/was declined).
    Ended,
    /// The connection dropped and the call is trying to reconnect.
    ConnectionLost,
    /// A dropped connection was restored.
    Reconnected,
    /// We started sharing our screen.
    ShareStarted,
    /// Our share stopped (by us, or because it failed to restart or crashed).
    ShareStopped,
    /// The peer started sharing.
    RemoteShareStarted,
    /// The peer stopped sharing.
    RemoteShareStopped,
    Muted,
    Unmuted,
    Deafened,
    Undeafened,
    /// Another person joined the active call.
    PeerJoined,
    /// Someone left the active call (others remain).
    PeerLeft,
    /// Someone is asking to join our active call.
    JoinRequest,
    /// A chat message arrived.
    Message,
}

impl Sound {
    pub const ALL: [Sound; 18] = [
        Sound::Ringtone,
        Sound::Ringback,
        Sound::Connected,
        Sound::Ended,
        Sound::ConnectionLost,
        Sound::Reconnected,
        Sound::ShareStarted,
        Sound::ShareStopped,
        Sound::RemoteShareStarted,
        Sound::RemoteShareStopped,
        Sound::Muted,
        Sound::Unmuted,
        Sound::Deafened,
        Sound::Undeafened,
        Sound::PeerJoined,
        Sound::PeerLeft,
        Sound::JoinRequest,
        Sound::Message,
    ];

    /// Ringtone and ringback repeat until stopped; everything else plays once.
    pub fn is_loop(self) -> bool {
        matches!(self, Sound::Ringtone | Sound::Ringback)
    }
}

/// Where and how loud a sound plays.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SoundOutput {
    /// Output device name; `None` = system default.
    pub device: Option<String>,
    /// Gain, 0.0 to 2.0 (1.0 = as synthesized).
    pub volume: f32,
}

/// Decides, on the sound thread, whether a sound plays and where (e.g. from the
/// app's settings). Returning `None` skips it. It runs off every caller's thread,
/// so it may lock the app's config without risking a deadlock.
pub type SoundRouter = Box<dyn Fn(Sound) -> Option<SoundOutput> + Send>;

enum Cmd {
    Play(Sound),
    Loop(Sound),
    StopLoop,
}

/// Plays [`Sound`]s on a dedicated thread. Cheap to clone; the thread exits when
/// the last clone is dropped.
#[derive(Clone)]
pub struct SoundPlayer {
    tx: Sender<Cmd>,
}

impl SoundPlayer {
    /// Spawn the sound thread. No audio device is opened until a sound plays.
    pub fn start(router: SoundRouter) -> Result<Self> {
        let (tx, rx) = crossbeam_channel::unbounded();
        thread::Builder::new()
            .name("sound-fx".into())
            .spawn(move || Worker::new(router).run(rx))
            .context("spawning the sound thread")?;
        Ok(Self { tx })
    }

    /// Play a one-shot sound over whatever else is playing. Non-blocking.
    pub fn play(&self, sound: Sound) {
        let _ = self.tx.send(Cmd::Play(sound));
    }

    /// Start a looping sound, replacing (with a short fade) any loop already playing.
    /// Non-blocking.
    pub fn start_loop(&self, sound: Sound) {
        let _ = self.tx.send(Cmd::Loop(sound));
    }

    /// Fade out the looping sound, if any. One-shot cues keep playing. Non-blocking.
    pub fn stop_loop(&self) {
        let _ = self.tx.send(Cmd::StopLoop);
    }
}

// ------------------------------------------------------------------ worker

struct Out {
    // Field order matters: the stream (and the callback's voices) drop first.
    _stream: Stream,
    prod: HeapProd<MixCmd>,
    device: Option<String>,
    rate: u32,
    busy: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    opened: Instant,
}

struct Worker {
    // Declared before `cache` so the stream is gone before the cached buffers.
    out: Option<Out>,
    cache: HashMap<(Sound, u32), Arc<[f32]>>,
    router: SoundRouter,
    last_cmd: Instant,
    /// The device that last failed to open, to avoid retrying it on every cue.
    failed_device: Option<(Option<String>, Instant)>,
    /// The loop that should be playing. Restarted while it has no stream (its stream
    /// failed, e.g. the default device switched while ringing, or the device couldn't
    /// open yet), throttled per device by `failed_device`.
    looping: Option<Sound>,
}

impl Worker {
    fn new(router: SoundRouter) -> Self {
        Self {
            out: None,
            cache: HashMap::new(),
            router,
            last_cmd: Instant::now(),
            failed_device: None,
            looping: None,
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            let cmd = if self.out.is_some() || self.looping.is_some() {
                match rx.recv_timeout(IDLE_POLL) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => break,
                }
            };
            if let Some(cmd) = cmd {
                self.last_cmd = Instant::now();
                self.handle(cmd);
            }
            if let Some(o) = &self.out {
                let failed = o.failed.load(Ordering::Relaxed);
                let idle = !o.busy.load(Ordering::Relaxed) && self.last_cmd.elapsed() >= IDLE_CLOSE;
                if failed || idle {
                    tracing::debug!("closing sound output (failed: {failed})");
                    if failed && o.opened.elapsed() < FLAP_WINDOW {
                        self.failed_device = Some((o.device.clone(), Instant::now()));
                    }
                    self.out = None;
                }
            }
            // Keep a wanted loop ringing on whatever device is current now.
            if self.out.is_none()
                && let Some(s) = self.looping
            {
                self.last_cmd = Instant::now();
                self.handle(Cmd::Loop(s));
            }
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        let (sound, looping) = match cmd {
            Cmd::Play(s) => (s, s.is_loop()),
            Cmd::Loop(s) => (s, true),
            Cmd::StopLoop => {
                self.looping = None;
                self.push(MixCmd::StopLoop);
                return;
            }
        };
        if looping {
            self.looping = None;
        }
        let Some(target) = (self.router)(sound) else {
            // A loop the user turned off still replaces the previous loop.
            if looping {
                self.push(MixCmd::StopLoop);
            }
            return;
        };
        let gain = if target.volume.is_finite() {
            target.volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        if gain <= 0.001 {
            if looping {
                self.push(MixCmd::StopLoop);
            }
            return;
        }
        if looping {
            // Wanted from now on, even if the device can't open yet (retried by `run`).
            self.looping = Some(sound);
        }
        if !self.ensure_output(target.device) {
            return;
        }
        let Some(rate) = self.out.as_ref().map(|o| o.rate) else {
            return;
        };
        let samples = self
            .cache
            .entry((sound, rate))
            .or_insert_with(|| synthesize(sound, rate).into())
            .clone();
        self.push(MixCmd::Play {
            samples,
            gain,
            looping,
        });
    }

    fn push(&mut self, cmd: MixCmd) {
        if let Some(o) = self.out.as_mut()
            && o.prod.try_push(cmd).is_err()
        {
            tracing::debug!("sound command ring full; dropping a sound");
        }
    }

    /// Make sure a healthy stream is open on `device`. False if it can't be opened.
    fn ensure_output(&mut self, device: Option<String>) -> bool {
        if let Some(o) = &self.out {
            if o.device == device && !o.failed.load(Ordering::Relaxed) {
                return true;
            }
            self.out = None;
        }
        if let Some((d, at)) = &self.failed_device
            && *d == device
            && at.elapsed() < RETRY_FAILED
        {
            return false;
        }
        match open(device.as_deref()) {
            Ok(mut o) => {
                o.device = device;
                self.failed_device = None;
                self.out = Some(o);
                true
            }
            Err(e) => {
                tracing::warn!("could not open the output device for sounds: {e:#}");
                self.failed_device = Some((device, Instant::now()));
                false
            }
        }
    }
}

macro_rules! dispatch_format {
    ($fmt:expr, $f:ident, $($args:expr),*) => {
        match $fmt {
            SampleFormat::F32 => $f::<f32>($($args),*),
            SampleFormat::F64 => $f::<f64>($($args),*),
            SampleFormat::I8 => $f::<i8>($($args),*),
            SampleFormat::I16 => $f::<i16>($($args),*),
            SampleFormat::I24 => $f::<cpal::I24>($($args),*),
            SampleFormat::I32 => $f::<i32>($($args),*),
            SampleFormat::I64 => $f::<i64>($($args),*),
            SampleFormat::U8 => $f::<u8>($($args),*),
            SampleFormat::U16 => $f::<u16>($($args),*),
            SampleFormat::U24 => $f::<cpal::U24>($($args),*),
            SampleFormat::U32 => $f::<u32>($($args),*),
            SampleFormat::U64 => $f::<u64>($($args),*),
            other => bail!("unsupported sample format {other}"),
        }
    };
}

fn open(name: Option<&str>) -> Result<Out> {
    let host = devices::host();
    let device =
        devices::find(&host, name, false).ok_or_else(|| anyhow!("no output device available"))?;
    let dev_name = devices::device_name(&device).unwrap_or_else(|| "<unknown>".into());
    let supported = devices::choose_config(&device, false)
        .with_context(|| format!("output device {dev_name:?}"))?;
    // The default buffer size: cues don't need low latency, and it costs the least.
    let config = supported.config();
    let (prod, cons) = HeapRb::<MixCmd>::new(CMD_RING).split();
    let busy = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    let mixer = Mixer::new(config.sample_rate);
    let stream = dispatch_format!(
        supported.sample_format(),
        build,
        &device,
        &config,
        cons,
        mixer,
        busy.clone(),
        failed.clone()
    )
    .with_context(|| format!("opening {dev_name:?} for sounds"))?;
    stream.play().context("starting the sound stream")?;
    tracing::debug!(
        "sound output {dev_name:?}: {} Hz, {} ch",
        config.sample_rate,
        config.channels
    );
    Ok(Out {
        _stream: stream,
        prod,
        device: None,
        rate: config.sample_rate,
        busy,
        failed,
        opened: Instant::now(),
    })
}

fn build<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut cons: HeapCons<MixCmd>,
    mut mixer: Mixer,
    busy: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let stream = device.build_output_stream::<T, _, _>(
        *config,
        move |data: &mut [T], _| {
            // Real-time: pop commands, mix precomputed buffers. No allocation or locks.
            while let Some(cmd) = cons.try_pop() {
                mixer.apply(cmd);
            }
            upmix(data, channels, || {
                let s = mixer.next_sample();
                (s, s)
            });
            busy.store(mixer.active(), Ordering::Relaxed);
        },
        // Runs on cpal's stream thread: only an atomic store, no logging. The worker
        // logs when it closes the failed stream.
        move |e| {
            if devices::is_device_lost(e.kind()) {
                failed.store(true, Ordering::Relaxed);
            }
        },
        None,
    )?;
    Ok(stream)
}

// ------------------------------------------------------------------ mixer

/// A command for the real-time mixer.
pub(crate) enum MixCmd {
    Play {
        samples: Arc<[f32]>,
        gain: f32,
        looping: bool,
    },
    StopLoop,
}

struct Voice {
    samples: Arc<[f32]>,
    pos: usize,
    gain: f32,
    looping: bool,
    /// Samples left in a stop fade, if stopping.
    fade_left: Option<u32>,
}

/// Mixes a fixed number of voices. Never allocates; dropping a voice only
/// decrements its buffer's refcount (the owner keeps the buffer alive).
pub(crate) struct Mixer {
    voices: [Option<Voice>; MAX_VOICES],
    fade_len: u32,
}

impl Mixer {
    pub(crate) fn new(rate: u32) -> Self {
        Self {
            voices: Default::default(),
            fade_len: ((rate as f32 * STOP_FADE_SECONDS) as u32).max(1),
        }
    }

    pub(crate) fn apply(&mut self, cmd: MixCmd) {
        match cmd {
            MixCmd::StopLoop => self.stop_loops(),
            MixCmd::Play {
                samples,
                gain,
                looping,
            } => {
                if samples.is_empty() {
                    return;
                }
                if looping {
                    self.stop_loops();
                }
                let voice = Voice {
                    samples,
                    pos: 0,
                    gain,
                    looping,
                    fade_left: None,
                };
                // A free slot, else the one closest to its end (or already fading).
                let slot = self
                    .voices
                    .iter()
                    .position(Option::is_none)
                    .or_else(|| {
                        self.voices
                            .iter()
                            .enumerate()
                            .filter_map(|(i, v)| v.as_ref().map(|v| (i, v)))
                            .max_by_key(|(_, v)| {
                                (
                                    v.fade_left.is_some(),
                                    !v.looping,
                                    v.pos * 1024 / v.samples.len(),
                                )
                            })
                            .map(|(i, _)| i)
                    })
                    .unwrap_or(0);
                self.voices[slot] = Some(voice);
            }
        }
    }

    fn stop_loops(&mut self) {
        let fade = self.fade_len;
        for v in self.voices.iter_mut().flatten() {
            if v.looping && v.fade_left.is_none() {
                v.fade_left = Some(fade);
            }
        }
    }

    /// The next mixed mono sample, clamped to [-1, 1].
    pub(crate) fn next_sample(&mut self) -> f32 {
        let mut sum = 0.0;
        let fade_len = self.fade_len as f32;
        for slot in self.voices.iter_mut() {
            let Some(v) = slot else { continue };
            let mut g = v.gain;
            if let Some(left) = v.fade_left.as_mut() {
                if *left == 0 {
                    *slot = None;
                    continue;
                }
                g *= *left as f32 / fade_len;
                *left -= 1;
            }
            sum += v.samples[v.pos] * g;
            v.pos += 1;
            if v.pos >= v.samples.len() {
                if v.looping {
                    v.pos = 0;
                } else {
                    *slot = None;
                }
            }
        }
        sum.clamp(-1.0, 1.0)
    }

    /// True while any voice still has sound to play.
    pub(crate) fn active(&self) -> bool {
        self.voices.iter().any(Option::is_some)
    }
}

// ------------------------------------------------------------------ synthesis

/// Peak level of short cues and of the ringtone/ringback, before the volume gain.
const CUE_PEAK: f32 = 0.22;
const SOFT_CUE_PEAK: f32 = 0.15;
const RING_PEAK: f32 = 0.28;
const RINGBACK_PEAK: f32 = 0.14;

const A4: f32 = 440.0;
const C5: f32 = 523.25;
const D4: f32 = 293.66;
const D5: f32 = 587.33;
const E5: f32 = 659.25;
const F5: f32 = 698.46;
const G4: f32 = 392.0;
const G5: f32 = 783.99;
const GS5: f32 = 830.61;
const B5: f32 = 987.77;
const C6: f32 = 1046.5;

/// One note: frequency (Hz), start and length (ms).
type Note = (f32, f32, f32);

struct Recipe {
    notes: &'static [Note],
    /// Total length, ms (loops include their trailing silence).
    total_ms: f32,
    /// Exponential decay time constant of each note, ms.
    decay_ms: f32,
    peak: f32,
}

fn recipe(sound: Sound) -> Recipe {
    match sound {
        // Two rising marimba-like arpeggios, then a pause: about 1.5 s of sound per 3 s.
        Sound::Ringtone => Recipe {
            notes: &[
                (E5, 0.0, 260.0),
                (GS5, 130.0, 260.0),
                (B5, 260.0, 420.0),
                (E5, 700.0, 260.0),
                (GS5, 830.0, 260.0),
                (B5, 960.0, 520.0),
            ],
            total_ms: 3000.0,
            decay_ms: 180.0,
            peak: RING_PEAK,
        },
        // Two soft, low dyad pulses, then a long pause.
        Sound::Ringback => Recipe {
            notes: &[
                (C5, 0.0, 420.0),
                (G5, 0.0, 420.0),
                (C5, 520.0, 420.0),
                (G5, 520.0, 420.0),
            ],
            total_ms: 3500.0,
            decay_ms: 350.0,
            peak: RINGBACK_PEAK,
        },
        Sound::Connected => Recipe {
            notes: &[(G5, 0.0, 170.0), (C6, 90.0, 280.0)],
            total_ms: 380.0,
            decay_ms: 120.0,
            peak: CUE_PEAK,
        },
        Sound::Ended => Recipe {
            notes: &[(E5, 0.0, 190.0), (A4, 110.0, 340.0)],
            total_ms: 460.0,
            decay_ms: 140.0,
            peak: CUE_PEAK,
        },
        Sound::ConnectionLost => Recipe {
            notes: &[(E5, 0.0, 180.0), (C5, 130.0, 180.0), (A4, 260.0, 340.0)],
            total_ms: 620.0,
            decay_ms: 140.0,
            peak: CUE_PEAK,
        },
        Sound::Reconnected => Recipe {
            notes: &[(D5, 0.0, 170.0), (A4 * 2.0, 90.0, 280.0)],
            total_ms: 380.0,
            decay_ms: 120.0,
            peak: CUE_PEAK,
        },
        Sound::ShareStarted => Recipe {
            notes: &[(C5, 0.0, 200.0), (E5, 70.0, 200.0), (G5, 140.0, 300.0)],
            total_ms: 460.0,
            decay_ms: 100.0,
            peak: CUE_PEAK,
        },
        Sound::ShareStopped => Recipe {
            notes: &[(G5, 0.0, 200.0), (E5, 70.0, 200.0), (C5, 140.0, 300.0)],
            total_ms: 460.0,
            decay_ms: 100.0,
            peak: CUE_PEAK,
        },
        Sound::RemoteShareStarted => Recipe {
            notes: &[(F5, 0.0, 180.0), (C6, 80.0, 260.0)],
            total_ms: 360.0,
            decay_ms: 90.0,
            peak: CUE_PEAK,
        },
        Sound::RemoteShareStopped => Recipe {
            notes: &[(C6, 0.0, 180.0), (F5, 80.0, 260.0)],
            total_ms: 360.0,
            decay_ms: 90.0,
            peak: CUE_PEAK,
        },
        Sound::Muted => Recipe {
            notes: &[(D5, 0.0, 90.0), (A4, 60.0, 150.0)],
            total_ms: 230.0,
            decay_ms: 70.0,
            peak: SOFT_CUE_PEAK,
        },
        Sound::Unmuted => Recipe {
            notes: &[(A4, 0.0, 90.0), (D5, 60.0, 150.0)],
            total_ms: 230.0,
            decay_ms: 70.0,
            peak: SOFT_CUE_PEAK,
        },
        Sound::Deafened => Recipe {
            notes: &[(G4, 0.0, 100.0), (D4, 60.0, 170.0)],
            total_ms: 250.0,
            decay_ms: 80.0,
            peak: SOFT_CUE_PEAK,
        },
        Sound::Undeafened => Recipe {
            notes: &[(D4, 0.0, 100.0), (G4, 60.0, 170.0)],
            total_ms: 250.0,
            decay_ms: 80.0,
            peak: SOFT_CUE_PEAK,
        },
        Sound::PeerJoined => Recipe {
            notes: &[(E5, 0.0, 140.0), (G5, 75.0, 220.0)],
            total_ms: 310.0,
            decay_ms: 100.0,
            peak: SOFT_CUE_PEAK,
        },
        Sound::PeerLeft => Recipe {
            notes: &[(G5, 0.0, 140.0), (D5, 75.0, 220.0)],
            total_ms: 310.0,
            decay_ms: 100.0,
            peak: SOFT_CUE_PEAK,
        },
        // Gentle double knock when someone asks to join an active call.
        Sound::JoinRequest => Recipe {
            notes: &[(E5, 0.0, 120.0), (B5, 90.0, 200.0)],
            total_ms: 300.0,
            decay_ms: 95.0,
            peak: CUE_PEAK,
        },
        // Two quick, soft drops: it can come often, and during a call.
        Sound::Message => Recipe {
            notes: &[(G5, 0.0, 90.0), (C6, 55.0, 190.0)],
            total_ms: 260.0,
            decay_ms: 65.0,
            peak: SOFT_CUE_PEAK,
        },
    }
}

/// Partials of each note (harmonic number, weight): a warm, bell-ish timbre.
const PARTIALS: [(f32, f32); 3] = [(1.0, 1.0), (2.0, 0.3), (3.0, 0.1)];
/// Attack and release ramps of each note, ms (smooth: no clicks).
const ATTACK_MS: f32 = 6.0;
const RELEASE_MS: f32 = 15.0;

/// Render `sound` as mono f32 samples at `rate`. Starts and ends at silence and
/// peaks at the recipe's level.
pub(crate) fn synthesize(sound: Sound, rate: u32) -> Vec<f32> {
    let r = recipe(sound);
    let rate_f = rate.max(1) as f32;
    let to_samples = |ms: f32| (ms * rate_f / 1000.0).round() as usize;
    let len = to_samples(r.total_ms).max(1);
    let mut out = vec![0.0f32; len];
    let norm: f32 = PARTIALS.iter().map(|(_, w)| w).sum();
    let attack = to_samples(ATTACK_MS).max(1) as f32;
    let release = to_samples(RELEASE_MS).max(1) as f32;
    let decay = r.decay_ms / 1000.0 * rate_f;
    for &(freq, start_ms, len_ms) in r.notes {
        let start = to_samples(start_ms);
        let n = to_samples(len_ms).min(len.saturating_sub(start));
        let w = std::f32::consts::TAU * freq / rate_f;
        for i in 0..n {
            let t = i as f32;
            // Raised-cosine attack and release around an exponential decay.
            let a = if t < attack {
                0.5 - 0.5 * (std::f32::consts::PI * t / attack).cos()
            } else {
                1.0
            };
            let left = (n - i) as f32;
            let rel = if left < release {
                0.5 - 0.5 * (std::f32::consts::PI * left / release).cos()
            } else {
                1.0
            };
            let env = a * rel * (-t / decay).exp();
            let tone: f32 = PARTIALS
                .iter()
                .map(|&(h, wt)| wt * (w * h * t).sin())
                .sum::<f32>()
                / norm;
            out[start + i] += env * tone;
        }
    }
    let peak = out.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if peak > 0.0 {
        let scale = r.peak / peak;
        for s in &mut out {
            *s *= scale;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sound_is_bounded_and_starts_and_ends_silent() {
        for rate in [44_100, 48_000, 96_000] {
            for sound in Sound::ALL {
                let s = synthesize(sound, rate);
                assert!(!s.is_empty(), "{sound:?}");
                assert!(s.iter().all(|x| x.is_finite()), "{sound:?}");
                let peak = s.iter().fold(0.0f32, |m, x| m.max(x.abs()));
                assert!(
                    peak > 0.1 && peak <= RING_PEAK + 1e-4,
                    "{sound:?} peak {peak}"
                );
                // Fade in and out: no click at the edges (or at a loop's wrap point).
                assert!(s[0].abs() < 1e-3, "{sound:?} starts at {}", s[0]);
                assert!(
                    s[s.len() - 1].abs() < 1e-3,
                    "{sound:?} ends at {}",
                    s[s.len() - 1]
                );
                let edge = rate as usize / 1000; // first/last 1 ms stays quiet
                assert!(s[..edge].iter().all(|x| x.abs() < 0.05), "{sound:?} attack");
                // No discontinuities anywhere: neighbouring samples stay close.
                let max_step = s.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
                assert!(max_step < 0.1, "{sound:?} jumps by {max_step} at {rate} Hz");
            }
        }
    }

    #[test]
    fn loops_have_a_gap_and_cues_are_short() {
        let rate = 48_000;
        for sound in Sound::ALL {
            let s = synthesize(sound, rate);
            let secs = s.len() as f32 / rate as f32;
            if sound.is_loop() {
                assert!(secs >= 2.5, "{sound:?} loop is {secs} s");
                // The tail is a real pause of at least a second.
                let tail = &s[s.len() - rate as usize..];
                assert!(tail.iter().all(|x| x.abs() < 1e-3), "{sound:?} has no gap");
            } else {
                assert!(secs <= 0.7, "{sound:?} cue is {secs} s");
            }
        }
    }

    /// Opens the default output device and plays every sound at a barely audible
    /// level. `cargo test -p call-audio sounds_on_device -- --ignored`
    #[test]
    #[ignore = "needs an audio output device"]
    fn sounds_on_device() {
        let played = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = played.clone();
        let player = SoundPlayer::start(Box::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            Some(SoundOutput {
                device: None,
                volume: 0.02,
            })
        }))
        .unwrap();
        player.start_loop(Sound::Ringtone);
        thread::sleep(Duration::from_millis(400));
        for s in Sound::ALL.into_iter().filter(|s| !s.is_loop()) {
            player.play(s);
            thread::sleep(Duration::from_millis(150));
        }
        player.start_loop(Sound::Ringback);
        thread::sleep(Duration::from_millis(400));
        player.stop_loop();
        thread::sleep(Duration::from_millis(500));
        assert_eq!(played.load(Ordering::Relaxed), Sound::ALL.len());
    }

    fn buf(v: &[f32]) -> Arc<[f32]> {
        v.to_vec().into()
    }

    #[test]
    fn mixer_plays_one_shots_once() {
        let mut m = Mixer::new(48_000);
        assert!(!m.active());
        m.apply(MixCmd::Play {
            samples: buf(&[0.5, 0.25, 0.1]),
            gain: 2.0,
            looping: false,
        });
        assert!(m.active());
        let out: Vec<f32> = (0..5).map(|_| m.next_sample()).collect();
        assert_eq!(out, vec![1.0, 0.5, 0.2, 0.0, 0.0]);
        assert!(!m.active());
    }

    #[test]
    fn mixer_loops_until_stopped_with_a_smooth_fade() {
        let mut m = Mixer::new(1_000); // 30-sample fade
        m.apply(MixCmd::Play {
            samples: buf(&[0.5; 10]),
            gain: 1.0,
            looping: true,
        });
        for _ in 0..100 {
            assert_eq!(m.next_sample(), 0.5);
        }
        assert!(m.active());
        m.apply(MixCmd::StopLoop);
        let mut prev = 0.5f32;
        let mut n = 0;
        while m.active() {
            let s = m.next_sample();
            assert!(s <= prev && prev - s < 0.05, "fade step {prev} -> {s}");
            prev = s;
            n += 1;
            assert!(n < 100, "fade never ended");
        }
        assert!(prev < 0.05);
    }

    #[test]
    fn mixer_mixes_clamps_and_replaces_loops() {
        let mut m = Mixer::new(48_000);
        let a = buf(&[0.8; 4]);
        m.apply(MixCmd::Play {
            samples: a.clone(),
            gain: 1.0,
            looping: true,
        });
        m.apply(MixCmd::Play {
            samples: buf(&[0.8; 4]),
            gain: 1.0,
            looping: false,
        });
        assert_eq!(m.next_sample(), 1.0); // clamped sum
        // A new loop fades the old one out instead of stacking with it.
        m.apply(MixCmd::Play {
            samples: buf(&[0.1; 4]),
            gain: 1.0,
            looping: true,
        });
        let fading = m
            .voices
            .iter()
            .flatten()
            .filter(|v| v.fade_left.is_some())
            .count();
        assert_eq!(fading, 1);
        // The mixer never holds more than MAX_VOICES and never drops the caller's buffer.
        for _ in 0..10 {
            m.apply(MixCmd::Play {
                samples: a.clone(),
                gain: 1.0,
                looping: false,
            });
        }
        assert_eq!(m.voices.iter().flatten().count(), MAX_VOICES);
        drop(m);
        assert_eq!(Arc::strong_count(&a), 1);
    }
}
