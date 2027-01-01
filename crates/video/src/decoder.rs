//! Decoder thread: frame-id tracking with a reorder buffer, keyframe recovery, a
//! watchdog for decoders that never return, and the decoder backends (Media
//! Foundation on Windows, with DXVA where available; openh264 for H.264 everywhere).
//! Output is NV12.
//!
//! Frames travel on separate QUIC streams, so they can arrive out of order: a lost
//! packet delays its frame by about a round trip while the frames behind it keep
//! arriving, and a small delta overtakes the large keyframe before it. The state
//! machine ([`DecodeState`]) therefore:
//! * drops frames at or before the last decoded id (stale);
//! * decodes a newer keyframe immediately (resetting the decoder if it isn't the
//!   next frame in order);
//! * holds deltas it can't decode yet (ahead of the next expected id, or while
//!   waiting for a keyframe), and decodes them as soon as the frame they were waiting
//!   for arrives, however late;
//! * asks for a keyframe when that lasts [`reorder_wait`], and on any decode error.
//!
//! None of that helps when a decoder call never returns, which GPU drivers do: the
//! thread is gone. [`ReceiverInner::push`] notices (see [`Watch`]), leaves the stuck
//! thread behind and starts another one. The GPU gets a second chance, then that codec
//! is decoded on the CPU, while [`ReceiverInner::try_gpu`] looks now and then whether
//! the GPU works again.

use std::any::Any;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use call_proto::VideoCodec;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, TrySendError};
use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::formats::YUVSource;

use crate::watchdog::{CodecSet, DecoderInfo, Step, StepCell, Watch};
use crate::{DecodedFrame, EncodedFrame, ReceiverStats};

/// One codec's decoder.
pub(crate) trait FrameDecoder {
    /// Decode one access unit; the picture it completes, if any.
    fn decode(&mut self, data: &[u8]) -> Result<Option<DecodedFrame>>;
    /// Drop all reference state: the next frame is a keyframe that doesn't follow
    /// the previous one.
    fn reset(&mut self) -> Result<()>;
    fn name(&self) -> &str;
    /// Whether this decoder uses hardware acceleration (DXVA).
    fn is_hardware(&self) -> bool {
        false
    }
}

/// Which decoders [`new_decoder`] may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecoderChoice {
    /// The platform decoder when there is one (hardware where possible), else openh264.
    Auto,
    /// Only openh264 (H.264 only).
    #[allow(dead_code)]
    Software,
}

/// A decoder for `codec`, which reports its progress within a call to `step`.
pub(crate) fn new_decoder(
    codec: VideoCodec,
    choice: DecoderChoice,
    prefer_cpu: bool,
    step: &StepCell,
) -> Result<Box<dyn FrameDecoder>> {
    #[cfg(windows)]
    if choice == DecoderChoice::Auto {
        if prefer_cpu {
            match crate::win::decoder::MfDecoder::new_cpu(codec) {
                Ok(mut d) => {
                    d.step = step.clone();
                    tracing::info!(decoder = %d.name, codec = codec.name(), "video decoder (CPU fallback)");
                    return Ok(Box::new(d));
                }
                Err(e) => tracing::warn!("no CPU Media Foundation {} decoder: {e:#}", codec.name()),
            }
            if codec == VideoCodec::H264 {
                let d = OpenH264Decoder(new_openh264()?);
                tracing::info!(decoder = %d.name(), codec = codec.name(), "video decoder (CPU fallback)");
                return Ok(Box::new(d));
            }
        }
        match crate::win::decoder::MfDecoder::new(codec) {
            Ok(mut d) => {
                d.step = step.clone();
                tracing::info!(decoder = %d.name, codec = codec.name(), "video decoder");
                return Ok(Box::new(d));
            }
            Err(e) => tracing::info!("no Media Foundation {} decoder: {e:#}", codec.name()),
        }
    }
    let _ = (choice, prefer_cpu, step);
    match codec {
        VideoCodec::H264 => Ok(Box::new(OpenH264Decoder(new_openh264()?))),
        other => bail!("no {} decoder on this system", other.name()),
    }
}

#[cfg(windows)]
impl FrameDecoder for crate::win::decoder::MfDecoder {
    fn decode(&mut self, data: &[u8]) -> Result<Option<DecodedFrame>> {
        crate::win::decoder::MfDecoder::decode(self, data)
    }
    fn reset(&mut self) -> Result<()> {
        self.flush()
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn is_hardware(&self) -> bool {
        crate::win::decoder::MfDecoder::is_hardware(self)
    }
}

struct OpenH264Decoder(Decoder);

impl FrameDecoder for OpenH264Decoder {
    fn decode(&mut self, data: &[u8]) -> Result<Option<DecodedFrame>> {
        let Some(yuv) = self.0.decode(data).map_err(|e| anyhow!("{e}"))? else {
            return Ok(None);
        };
        let (w, h) = yuv.dimensions();
        let (ys, us, vs) = yuv.strides();
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut y = Vec::with_capacity(w * h);
        for row in 0..h {
            y.extend_from_slice(&yuv.y()[row * ys..][..w]);
        }
        let mut uv = vec![0; cw * 2 * ch];
        for (r, out) in uv.chunks_exact_mut(cw * 2).enumerate() {
            let (u, v) = (&yuv.u()[r * us..][..cw], &yuv.v()[r * vs..][..cw]);
            for (i, pair) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                pair[0] = u[i];
                pair[1] = v[i];
            }
        }
        Ok(Some(DecodedFrame { width: w as u32, height: h as u32, y, uv }))
    }

    fn reset(&mut self) -> Result<()> {
        self.0 = new_openh264()?;
        Ok(())
    }

    fn name(&self) -> &str {
        "openh264"
    }
}

fn new_openh264() -> Result<Decoder> {
    Decoder::with_api_config(OpenH264API::from_source(), DecoderConfig::new()).map_err(|e| anyhow!("create decoder: {e}"))
}

/// Minimum spacing between keyframe requests while waiting for one.
pub(crate) const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(500);
/// How long a missing frame may be outstanding before we ask for a keyframe, at least and
/// at most: see [`reorder_wait`].
pub(crate) const REORDER_WAIT: Duration = Duration::from_millis(150);
pub(crate) const MAX_REORDER_WAIT: Duration = Duration::from_secs(1);
/// Deltas held while waiting for an earlier frame (two seconds at 60 fps, ~320 KB at the
/// call's bitrate cap). Beyond that the oldest go.
pub(crate) const MAX_PENDING: usize = 120;
/// How long a delta is held. By then the missing frame or a keyframe would have come, so
/// the share is over or the delta is a late one of the share before.
pub(crate) const PENDING_EXPIRY: Duration = Duration::from_secs(2);
/// How long a missing frame may be outstanding before we ask for a keyframe. Until that
/// arrives the missing frame is still welcome, but the sender stops resending it once it
/// makes a keyframe. A lost packet arrives 9/8 of a round trip late, or twice that if it
/// gets lost again, and asking any sooner makes things worse: the keyframe takes a round
/// trip and the time to send it, and is large enough to lose packets itself.
pub(crate) fn reorder_wait(rtt: Duration) -> Duration {
    (rtt * 9 / 4 + Duration::from_millis(50)).clamp(REORDER_WAIT, MAX_REORDER_WAIT)
}

/// Frames queued for the decoder before `push` starts dropping (which shows up
/// as a frame-id gap and triggers keyframe recovery). Also how many may arrive at once
/// after a stall, plus what is decoded meanwhile: about half a second at 60 fps.
pub(crate) const QUEUE_LEN: usize = 32;
/// Log a warning on the first queue drop and every N drops thereafter so a wedged
/// decoder shows up in default-level call logs.
const QUEUE_FULL_WARN_INTERVAL: u64 = 60;
/// Consecutive `decode()` calls producing `Ok(None)` before treating the decoder as
/// stalled and recreating it. Low-latency decoders buffer at most 1–2 frames.
pub(crate) const MAX_EMPTY_DECODES: u32 = 16;
/// Consecutive hardware decode failures (or output stalls) before falling back to
/// CPU decoding for that codec.
pub(crate) const DXVA_FALLBACK_FAILURES: u32 = 2;
/// Consecutive stale frames without forward progress before treating `expected` as
/// desynchronized (e.g. poisoned by a late frame from a previous share) and resyncing.
pub(crate) const STALE_RESYNC_THRESHOLD: u32 = 30;
/// Distance from 0 (and `u32::MAX`) beyond which an incoming `frame_id == 0` keyframe
/// is treated as a stream restart rather than a stale duplicate.
const STREAM_RESTART_MIN_EXPECTED: u32 = 32;
/// Stuck decode threads left behind before video stops until one of them returns: each
/// keeps its stack and its decoder.
pub(crate) const MAX_STUCK_THREADS: usize = 5;
/// How long a codec is decoded on the CPU before the GPU is tried again. Doubles with
/// every try, as each costs a keyframe, and a driver that hangs again after it passed
/// costs a few seconds of video.
const GPU_RETRY_WAIT: Duration = Duration::from_secs(60);
const MAX_GPU_RETRY_WAIT: Duration = Duration::from_secs(16 * 60);
/// Pictures in a row that show that the GPU works again.
pub(crate) const TRIAL_PICTURES: u32 = 30;
/// Frames queued for a decoder on trial: over 5 s at 60 fps, the longest [`Step::limit`].
/// So a slow start is fine, one that hangs is seen to hang, and only one that is slower
/// than the stream fills the queue.
pub(crate) const TRIAL_QUEUE_LEN: usize = 320;
/// How long dropping the receiver waits for its thread to end.
const STOP_WAIT: Duration = Duration::from_millis(500);

/// How long a simulated decoder call may take: they have no reason to be slow.
#[cfg(test)]
pub(crate) const MOCK_STEP_LIMIT: Duration = Duration::from_millis(500);

#[cfg(test)]
pub(crate) type DecoderFactory =
    Box<dyn Fn(VideoCodec, bool) -> Result<Box<dyn FrameDecoder>> + Send + Sync>;

enum DecoderBackend {
    Standard(DecoderChoice),
    #[cfg(test)]
    Custom(DecoderFactory),
}

impl DecoderBackend {
    fn create(&self, codec: VideoCodec, prefer_cpu: bool, step: &StepCell) -> Result<Box<dyn FrameDecoder>> {
        match self {
            Self::Standard(choice) => new_decoder(codec, *choice, prefer_cpu, step),
            #[cfg(test)]
            Self::Custom(factory) => factory(codec, prefer_cpu),
        }
    }
}

enum DecodeMsg {
    Frame(u64, EncodedFrame),
    Reset,
}

#[derive(Default)]
struct ReceiverCounters {
    received_frames: AtomicU64,
    decoded_frames: AtomicU64,
    keyframes_decoded: AtomicU64,
    stale_frames: AtomicU64,
    queue_dropped_frames: AtomicU64,
    decode_errors: AtomicU64,
    keyframe_requests: AtomicU64,
    decoder_stalls: AtomicU64,
    width: AtomicU32,
    height: AtomicU32,
    disconnected_logged: AtomicBool,
}

struct Callbacks {
    on_decoded: Box<dyn FnMut(DecodedFrame) + Send>,
    on_need_keyframe: Box<dyn FnMut() + Send>,
}

/// What outlives a decode thread, so that another one can take over.
struct Shared {
    backend: DecoderBackend,
    /// Codecs to decode on the CPU: their hardware decoder failed repeatedly, panicked
    /// or kept hanging. Kept across share resets so restarts don't stall again, until
    /// [`ReceiverInner::try_gpu`] finds that it works.
    cpu_codecs: CodecSet,
    /// Codecs the CPU decoder takes without ever returning a picture, as Windows' HEVC
    /// one does in 4K. A GPU decoder that breaks now and then is still better. Only for
    /// this share: the next one may be smaller.
    gpu_only: CodecSet,
    generation: AtomicU64,
    /// Round-trip time to the peer whose share is being received, ms (0 = unknown).
    rtt_ms: AtomicU32,
    counters: ReceiverCounters,
    /// Never locked during a decoder call. `None` once the receiver is dropped.
    callbacks: Mutex<Option<Callbacks>>,
}

impl Shared {
    fn new(backend: DecoderBackend, callbacks: Option<Callbacks>) -> Arc<Self> {
        Arc::new(Self {
            backend,
            cpu_codecs: CodecSet::default(),
            gpu_only: CodecSet::default(),
            generation: AtomicU64::new(0),
            rtt_ms: AtomicU32::new(0),
            counters: ReceiverCounters::default(),
            callbacks: Mutex::new(callbacks),
        })
    }

    /// Decode `codec` on the CPU from now on, if the CPU can.
    fn avoid_hardware(&self, codec: VideoCodec) {
        if !self.gpu_only.contains(codec) && self.cpu_codecs.insert(codec) {
            tracing::warn!(codec = codec.name(), "switching to the CPU video decoder");
        }
    }

    /// The CPU can't decode `codec` after all.
    fn require_hardware(&self, codec: VideoCodec) {
        self.gpu_only.insert(codec);
        self.cpu_codecs.remove(codec);
        tracing::warn!(codec = codec.name(), "the CPU video decoder returns no pictures; going back to the GPU");
    }

    fn new_watch(&self, trial: bool) -> Arc<Watch> {
        let limit = match &self.backend {
            DecoderBackend::Standard(_) => Step::limit,
            #[cfg(test)]
            DecoderBackend::Custom(_) => |_| MOCK_STEP_LIMIT,
        };
        Arc::new(Watch::new(limit, trial))
    }

    /// `from`: the thread it comes from. `generation`: of the frame being decoded.
    fn deliver(&self, outcome: Outcome, from: &Watch, generation: u64) {
        let c = &self.counters;
        let mut callbacks = lock(&self.callbacks);
        if from.retired() {
            return; // while it waited for the lock
        }
        // `reset()` ran during the decoder call: this belongs to an older share, maybe
        // another peer's, and must not pass for the new one's.
        if self.generation.load(Ordering::Acquire) != generation {
            return;
        }
        match outcome {
            Outcome::Decoded(f) => {
                c.decoded_frames.fetch_add(1, Ordering::Relaxed);
                c.width.store(f.width, Ordering::Relaxed);
                c.height.store(f.height, Ordering::Relaxed);
                if let Some(cb) = callbacks.as_mut() {
                    (cb.on_decoded)(f);
                }
            }
            Outcome::NeedKeyframe => {
                c.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                if let Some(cb) = callbacks.as_mut() {
                    (cb.on_need_keyframe)();
                }
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a decode thread is started for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    First,
    /// Takes over mid-stream from a stuck thread.
    Replacement,
    /// Tries the GPU out mid-stream: see [`ReceiverInner::try_gpu`].
    Trial,
}

/// A decode thread and its queue.
struct Worker {
    tx: Sender<DecodeMsg>,
    /// Frames sent on trial.
    sent: u32,
    watch: Arc<Watch>,
    thread: JoinHandle<()>,
    /// Disconnects when the thread ends.
    done: Receiver<()>,
}

impl Worker {
    fn spawn(shared: Arc<Shared>, role: Role) -> std::io::Result<Self> {
        let (tx, rx) = crossbeam_channel::bounded(if role == Role::Trial { TRIAL_QUEUE_LEN } else { QUEUE_LEN });
        let (done_tx, done) = crossbeam_channel::bounded(0);
        let watch = shared.new_watch(role == Role::Trial);
        let watch2 = watch.clone();
        let thread = std::thread::Builder::new().name("video-decode".into()).spawn(move || {
            let _done: Sender<()> = done_tx;
            if let Err(payload) = catch_unwind(AssertUnwindSafe(move || {
                decode_loop(rx, shared, watch2, role);
            })) {
                tracing::error!(
                    panic = %panic_message(&*payload),
                    "video-decode thread terminated unexpectedly"
                );
            }
        })?;
        Ok(Self { tx, sent: 0, watch, thread, done })
    }

    /// End the thread, without waiting long.
    fn stop(self) {
        let Self { tx, watch, thread, done, .. } = self;
        drop(tx);
        if thread.thread().id() != std::thread::current().id() {
            if done.recv_timeout(STOP_WAIT) == Err(RecvTimeoutError::Disconnected) {
                let _ = thread.join();
            } else {
                watch.retire();
                tracing::warn!(step = ?watch.step.get(), "video decoder thread didn't stop in time; leaving it behind");
            }
        }
    }
}

struct Workers {
    /// `None` when there is no thread to feed: see [`MAX_STUCK_THREADS`].
    current: Option<Worker>,
    /// Tries the GPU out while `current` decodes on the CPU.
    trial: Option<Worker>,
    /// When the next trial starts. `None` while the GPU is in use.
    trial_at: Option<Instant>,
    trial_wait: Duration,
    /// Threads left behind in a decoder call. Each disconnects if it returns after all.
    stuck: Vec<Receiver<()>>,
    /// Codecs whose GPU decoder hung. The next time they move to the CPU.
    hung: CodecSet,
}

impl Workers {
    fn abandon_trial(&mut self) {
        if let Some(t) = self.trial.take() {
            t.watch.retire();
            self.stuck.push(t.done); // until the thread has ended
        }
    }
}

pub(crate) struct ReceiverInner {
    shared: Arc<Shared>,
    workers: Mutex<Workers>,
}

impl ReceiverInner {
    pub(crate) fn start(
        on_decoded: Box<dyn FnMut(DecodedFrame) + Send>,
        on_need_keyframe: Box<dyn FnMut() + Send>,
    ) -> Self {
        Self::start_with_backend(
            DecoderBackend::Standard(DecoderChoice::Auto),
            on_decoded,
            on_need_keyframe,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_with_factory(
        factory: DecoderFactory,
        on_decoded: Box<dyn FnMut(DecodedFrame) + Send>,
        on_need_keyframe: Box<dyn FnMut() + Send>,
    ) -> Self {
        Self::start_with_backend(DecoderBackend::Custom(factory), on_decoded, on_need_keyframe)
    }

    fn start_with_backend(
        backend: DecoderBackend,
        on_decoded: Box<dyn FnMut(DecodedFrame) + Send>,
        on_need_keyframe: Box<dyn FnMut() + Send>,
    ) -> Self {
        let shared = Shared::new(backend, Some(Callbacks { on_decoded, on_need_keyframe }));
        let worker = Worker::spawn(shared.clone(), Role::First).expect("spawn video decoder thread");
        let workers = Workers {
            current: Some(worker),
            trial: None,
            trial_at: None,
            trial_wait: GPU_RETRY_WAIT,
            stuck: Vec::new(),
            hung: CodecSet::default(),
        };
        Self { shared, workers: Mutex::new(workers) }
    }

    pub(crate) fn push(&self, frame: EncodedFrame) {
        let counters = &self.shared.counters;
        counters.received_frames.fetch_add(1, Ordering::Relaxed);
        let mut workers = lock(&self.workers);
        self.check_workers(&mut workers);
        self.try_gpu(&mut workers, frame.codec);
        let generation = self.shared.generation.load(Ordering::Acquire);
        if let Some(t) = &mut workers.trial {
            // Fits, or `try_gpu` would have ended the trial.
            let _ = t.tx.try_send(DecodeMsg::Frame(generation, frame.clone()));
            t.sent += 1;
        }
        let frame_id = frame.frame_id;
        let sent = match &workers.current {
            // The queue of one that was on trial is longer, which must not become lag.
            Some(w) if w.tx.len() >= QUEUE_LEN => Err(TrySendError::Full(DecodeMsg::Frame(generation, frame))),
            Some(w) => w.tx.try_send(DecodeMsg::Frame(generation, frame)),
            None => Err(TrySendError::Disconnected(DecodeMsg::Frame(generation, frame))),
        };
        match sent {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                let drops = counters.queue_dropped_frames.fetch_add(1, Ordering::Relaxed) + 1;
                if drops == 1 || drops % QUEUE_FULL_WARN_INTERVAL == 0 {
                    tracing::warn!(frame_id, drops, "video decoder queue full, dropping frame");
                } else {
                    tracing::debug!(frame_id, "video decoder queue full, dropping frame");
                }
            }
            Err(TrySendError::Disconnected(_)) => {
                counters.queue_dropped_frames.fetch_add(1, Ordering::Relaxed);
                if !counters.disconnected_logged.swap(true, Ordering::Relaxed) {
                    tracing::error!("video decoder thread is not running; dropping incoming frames");
                }
            }
        }
    }

    /// Make sure there is a decode thread that gets things done.
    fn check_workers(&self, workers: &mut Workers) {
        let Workers { current, stuck, hung, .. } = workers;
        stuck.retain(|done| {
            let returned = done.try_recv() == Err(TryRecvError::Disconnected);
            if returned {
                tracing::info!("a video decoder thread left behind has ended");
            }
            !returned
        });
        if let Some(w) = current
            && let Some((step, ran)) = w.watch.retire_if_stalled()
        {
            // Nothing can interrupt the call, so leave the thread there.
            self.handle_stall(&w.watch, step, ran, !stuck.is_empty(), hung);
            if let Some(w) = current.take() {
                stuck.push(w.done);
            }
            if stuck.len() >= MAX_STUCK_THREADS {
                tracing::error!("too many stuck video decoders; no video until one returns");
            }
        }
        if current.is_none() && stuck.len() < MAX_STUCK_THREADS {
            let unavailable = &self.shared.counters.disconnected_logged;
            match Worker::spawn(self.shared.clone(), Role::Replacement) {
                Ok(w) => {
                    *current = Some(w);
                    unavailable.store(false, Ordering::Relaxed);
                }
                Err(e) => {
                    if !unavailable.swap(true, Ordering::Relaxed) {
                        tracing::error!("can't start another video decoder thread: {e}");
                    }
                }
            }
        }
    }

    /// While `codec` is decoded on the CPU, try the GPU again now and then. A second
    /// thread does that with the same frames, showing nothing, and takes over once it
    /// has kept up for a while. So a try that hangs or fails doesn't disturb the video.
    fn try_gpu(&self, workers: &mut Workers, codec: VideoCodec) {
        if !self.shared.cpu_codecs.contains(codec) {
            workers.trial_at = None;
            workers.abandon_trial();
            return;
        }
        if let Some(t) = workers.trial.take() {
            let stalled = t.watch.retire_if_stalled();
            let too_slow = t.tx.is_full();
            // Its next picture is then the one after the last the CPU got.
            let kept_up = t.watch.handled.load(Ordering::Acquire) == t.sent
                && t.watch.trial_pictures.load(Ordering::Relaxed) >= TRIAL_PICTURES;
            let passed = kept_up && t.watch.end_trial();
            if stalled.is_none() && !too_slow && !passed && t.watch.on_trial() {
                workers.trial = Some(t);
                return;
            }
            workers.trial_wait = (workers.trial_wait * 2).min(MAX_GPU_RETRY_WAIT);
            workers.trial_at = None;
            if passed {
                tracing::info!(codec = codec.name(), "the GPU video decoder works again; switching to it");
                if let Some(cpu) = workers.current.replace(t) {
                    cpu.watch.retire(); // the pictures it still has to show are old
                }
                self.shared.cpu_codecs.remove(codec);
                return;
            }
            tracing::warn!(
                codec = codec.name(),
                stuck_in = ?stalled.map(|(step, _)| step),
                too_slow,
                "the GPU video decoder still doesn't work; staying on the CPU"
            );
            t.watch.retire();
            workers.stuck.push(t.done);
        }
        let now = Instant::now();
        let at = *workers.trial_at.get_or_insert(now + workers.trial_wait);
        // If this one hangs too, there must be room for the CPU decoder.
        if now >= at && workers.stuck.len() + 1 < MAX_STUCK_THREADS {
            match Worker::spawn(self.shared.clone(), Role::Trial) {
                Ok(t) => workers.trial = Some(t),
                Err(e) => {
                    tracing::warn!("can't start a thread to try the GPU video decoder: {e}");
                    workers.trial_at = None;
                }
            }
        }
    }

    /// Report the stall and choose between GPU and CPU for the next decoder.
    /// `others`: more threads are stuck.
    fn handle_stall(&self, watch: &Watch, step: Step, stuck: Duration, others: bool, hung: &CodecSet) {
        let stalls = self.shared.counters.decoder_stalls.fetch_add(1, Ordering::Relaxed) + 1;
        let decoder = watch.decoder();
        tracing::error!(
            ?step,
            stuck_ms = stuck.as_millis() as u64,
            codec = decoder.as_ref().map_or("none", |d| d.codec.name()),
            decoder = decoder.as_ref().and_then(|d| d.name.as_deref()).unwrap_or("none"),
            stalls,
            "video decoder stopped responding; restarting it"
        );
        // A busy PC can take seconds to close a decoder that worked fine until then.
        let Some(d) = decoder.filter(|d| d.hardware && (step != Step::Close || others)) else { return };
        // After a hang a new decoder has worked for minutes, on less CPU, so try that
        // once. One that can't even be opened isn't worth another wait.
        let hung_before = !hung.insert(d.codec);
        if hung_before || step == Step::Open {
            self.shared.avoid_hardware(d.codec);
        }
    }

    pub(crate) fn set_rtt(&self, rtt_ms: u32) {
        self.shared.rtt_ms.store(rtt_ms, Ordering::Relaxed);
    }

    pub(crate) fn reset(&self) {
        // Frames pushed before this carry an older generation and are discarded;
        // also wake the decoder thread so any held decoder/DXVA resources are dropped now.
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        self.shared.gpu_only.clear();
        let mut workers = lock(&self.workers);
        if let Some(w) = &workers.current {
            let _ = w.tx.try_send(DecodeMsg::Reset);
        }
        workers.abandon_trial(); // the next share starts another one
    }

    /// Try the GPU again after `wait`, not a minute.
    #[cfg(test)]
    pub(crate) fn retry_gpu_after(&self, wait: Duration) {
        let mut workers = lock(&self.workers);
        workers.trial_wait = wait;
        workers.trial_at = None;
    }

    /// As if the GPU had kept hanging.
    #[cfg(test)]
    pub(crate) fn avoid_hardware(&self, codec: VideoCodec) {
        self.shared.avoid_hardware(codec);
    }

    pub(crate) fn stats(&self) -> ReceiverStats {
        let c = &self.shared.counters;
        let decoder = lock(&self.workers).current.as_ref().and_then(|w| w.watch.decoder());
        ReceiverStats {
            received_frames: c.received_frames.load(Ordering::Relaxed),
            decoded_frames: c.decoded_frames.load(Ordering::Relaxed),
            keyframes_decoded: c.keyframes_decoded.load(Ordering::Relaxed),
            stale_frames: c.stale_frames.load(Ordering::Relaxed),
            queue_dropped_frames: c.queue_dropped_frames.load(Ordering::Relaxed),
            decode_errors: c.decode_errors.load(Ordering::Relaxed),
            keyframe_requests: c.keyframe_requests.load(Ordering::Relaxed),
            decoder_stalls: c.decoder_stalls.load(Ordering::Relaxed),
            width: c.width.load(Ordering::Relaxed),
            height: c.height.load(Ordering::Relaxed),
            codec: decoder.as_ref().map(|d| d.codec),
            decoder_name: decoder.and_then(|d| d.name),
        }
    }
}

impl Drop for ReceiverInner {
    fn drop(&mut self) {
        let workers = self.workers.get_mut().unwrap_or_else(|e| e.into_inner());
        // Skip what is still queued.
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(t) = workers.trial.take() {
            t.watch.retire();
            t.stop(); // so that it isn't in a callback below
        }
        if let Some(w) = workers.current.take() {
            w.stop();
        }
        // A thread left behind keeps `shared` forever, but must not keep what the
        // callbacks hold (the call). Busy only when dropped from inside a callback, or
        // if one hangs: waiting could then take forever.
        let callbacks = match self.shared.callbacks.try_lock() {
            Ok(mut c) => c.take(),
            Err(TryLockError::Poisoned(e)) => e.into_inner().take(),
            Err(TryLockError::WouldBlock) => None,
        };
        drop(callbacks);
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

fn decode_loop(rx: Receiver<DecodeMsg>, shared: Arc<Shared>, watch: Arc<Watch>, role: Role) {
    let local_gen = Cell::new(shared.generation.load(Ordering::Acquire));
    let mut state = DecodeState::with_shared(shared.clone(), watch.clone());
    let mut out = |o| {
        if watch.retired() {
            return;
        }
        if watch.on_trial() {
            match o {
                Outcome::Decoded(_) => {
                    watch.trial_pictures.fetch_add(1, Ordering::Relaxed);
                    return; // the CPU shows it
                }
                Outcome::NeedKeyframe => watch.trial_pictures.store(0, Ordering::Relaxed),
            }
        }
        shared.deliver(o, &watch, local_gen.get());
    };
    if role == Role::Replacement {
        // The stream's reference frames went with the old decoder. A trial has time to
        // wait for a keyframe that may come anyway, and asks for one if it doesn't.
        state.request_keyframe(Instant::now(), &mut out);
    }
    loop {
        // While a gap is open, wake up periodically to notice when it lasts too long.
        let msg = if state.has_pending() {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        };
        let handled = u32::from(msg.is_some());
        let step = catch_unwind(AssertUnwindSafe(|| {
            // Check generation before matching the message so a `reset()` whose
            // `DecodeMsg::Reset` was dropped on a full queue still drops the old
            // decoder immediately as queued frames are drained.
            let cur = shared.generation.load(Ordering::Acquire);
            if cur > local_gen.get() {
                local_gen.set(cur);
                let _ = state.reset();
            }
            match msg {
                None => state.tick_into(Instant::now(), &mut out),
                Some(DecodeMsg::Reset) => {}
                Some(DecodeMsg::Frame(g, _)) if g < cur => {} // pushed before a reset
                Some(DecodeMsg::Frame(_, frame)) => state.handle_into(&frame, Instant::now(), &mut out),
            }
        }));
        if let Err(payload) = step {
            tracing::error!(
                panic = %panic_message(&*payload),
                "video decoder panicked; resetting decoder state"
            );
            state.recover_from_panic(Instant::now(), &mut out);
        }
        watch.handled.fetch_add(handled, Ordering::Release);
        if watch.retired() {
            return;
        }
    }
    state.close_decoder();
}

#[derive(Debug)]
pub(crate) enum Outcome {
    Decoded(DecodedFrame),
    /// The decoder is stuck; a keyframe request should be sent now.
    NeedKeyframe,
}

/// `a` comes strictly before `b` in wrapping frame-id order.
fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// A delta that can't be decoded yet.
struct Held {
    frame: EncodedFrame,
    since: Instant,
}

/// Decoder plus recovery state machine. Separate from the thread so tests can
/// drive it directly with a fake clock.
pub(crate) struct DecodeState {
    shared: Arc<Shared>,
    /// Every call into the decoder goes through this.
    watch: Arc<Watch>,
    /// Created for the codec of the first keyframe; replaced when the codec changes,
    /// on a share reset, or after decode errors.
    decoder: Option<(VideoCodec, Box<dyn FrameDecoder>)>,
    /// Next frame id we can decode without a gap. `None` until the first keyframe.
    expected: Option<u32>,
    /// Nothing but a keyframe can be decoded: the stream hasn't started, or the
    /// decoder's reference frames are gone.
    waiting_for_keyframe: bool,
    last_request: Option<Instant>,
    /// Delta frames that couldn't be decoded yet (at most [`MAX_PENDING`]).
    pending: Vec<Held>,
    /// When the current gap opened.
    gap_since: Option<Instant>,
    /// Consecutive `decode()` calls returning `Ok(None)`.
    consecutive_empty_decodes: u32,
    /// Consecutive frames decoded successfully on the current decoder instance.
    consecutive_ok_frames: u32,
    /// Consecutive hardware decode failures or output stalls without recovering a stable stream.
    consecutive_hw_failures: u32,
    /// Consecutive frames dropped as stale without forward progress.
    consecutive_stale: u32,
}

impl DecodeState {
    #[cfg(test)]
    pub(crate) fn new() -> Result<Self> {
        Self::with_choice(DecoderChoice::Auto)
    }

    #[cfg(test)]
    pub(crate) fn with_choice(choice: DecoderChoice) -> Result<Self> {
        Ok(Self::with_backend(DecoderBackend::Standard(choice)))
    }

    #[cfg(test)]
    pub(crate) fn with_factory(factory: DecoderFactory) -> Self {
        Self::with_backend(DecoderBackend::Custom(factory))
    }

    #[cfg(test)]
    fn with_backend(backend: DecoderBackend) -> Self {
        let shared = Shared::new(backend, None);
        let watch = shared.new_watch(false);
        Self::with_shared(shared, watch)
    }

    fn with_shared(shared: Arc<Shared>, watch: Arc<Watch>) -> Self {
        Self {
            shared,
            watch,
            decoder: None,
            expected: None,
            waiting_for_keyframe: true,
            last_request: None,
            pending: Vec::new(),
            gap_since: None,
            consecutive_empty_decodes: 0,
            consecutive_ok_frames: 0,
            consecutive_hw_failures: 0,
            consecutive_stale: 0,
        }
    }

    /// Forget the stream (a share stopped or a new share started) and drop the
    /// decoder so the next keyframe starts from a clean instance rather than
    /// reusing a wedged transform. Per-codec CPU fallback decisions persist.
    pub(crate) fn reset(&mut self) -> Result<()> {
        self.close_decoder();
        self.expected = None;
        self.waiting_for_keyframe = true;
        self.last_request = None;
        self.pending.clear();
        self.gap_since = None;
        self.consecutive_empty_decodes = 0;
        self.consecutive_ok_frames = 0;
        self.consecutive_hw_failures = 0;
        self.consecutive_stale = 0;
        Ok(())
    }

    fn reset_stream_tracking(&mut self) {
        self.expected = None;
        self.waiting_for_keyframe = true;
        self.pending.clear();
        self.gap_since = None;
        self.consecutive_stale = 0;
    }

    /// A trial doesn't count: the thread showing the video gets the same frames.
    fn count(&self, counter: impl Fn(&ReceiverCounters) -> &AtomicU64) {
        if !self.watch.on_trial() {
            counter(&self.shared.counters).fetch_add(1, Ordering::Relaxed);
        }
    }

    fn count_error(&self) {
        self.count(|c| &c.decode_errors);
        self.fail_trial();
    }

    fn fail_trial(&self) {
        if self.watch.end_trial() {
            self.watch.retire();
        }
    }

    fn open_decoder(&mut self, codec: VideoCodec) -> Result<()> {
        let prefer_cpu = self.shared.cpu_codecs.contains(codec) && !self.watch.on_trial();
        self.watch.set_decoder(Some(DecoderInfo { codec, name: None, hardware: !prefer_cpu }));
        let create = || self.shared.backend.create(codec, prefer_cpu, &self.watch.step);
        match self.watch.run(Step::Open, create) {
            Ok(d) => {
                let (name, hardware) = (Some(d.name().to_string()), d.is_hardware());
                self.watch.set_decoder(Some(DecoderInfo { codec, name, hardware }));
                self.decoder = Some((codec, d));
                self.consecutive_empty_decodes = 0;
                self.consecutive_ok_frames = 0;
                if !hardware {
                    self.fail_trial(); // there is no GPU decoder any more
                }
                Ok(())
            }
            Err(e) => {
                self.watch.set_decoder(None);
                Err(e)
            }
        }
    }

    /// Whether there was one, using the GPU.
    fn close_decoder(&mut self) -> bool {
        let Some((_, d)) = self.decoder.take() else { return false };
        let hardware = d.is_hardware();
        self.watch.run(Step::Close, || drop(d));
        self.watch.set_decoder(None);
        hardware
    }

    fn recover_from_panic(&mut self, now: Instant, out: &mut dyn FnMut(Outcome)) {
        // A panic outside a decoder call (in a callback) says nothing about the decoder.
        if self.watch.abort_call()
            && let Some(d) = self.watch.decoder()
            && d.hardware
        {
            self.shared.avoid_hardware(d.codec);
        }
        if catch_unwind(AssertUnwindSafe(|| self.close_decoder())).is_err() {
            self.watch.abort_call();
        }
        self.watch.set_decoder(None);
        self.count_error();
        self.consecutive_empty_decodes = 0;
        self.consecutive_ok_frames = 0;
        self.consecutive_stale = 0;
        self.give_up(now, out);
    }

    /// The decoder in use, if one has been created.
    #[allow(dead_code)]
    pub(crate) fn decoder_name(&self) -> Option<&str> {
        self.decoder.as_ref().map(|(_, d)| d.name())
    }

    /// As if the GPU had kept hanging.
    #[cfg(all(test, windows))]
    pub(crate) fn avoid_hardware(&self, codec: VideoCodec) {
        self.shared.avoid_hardware(codec);
    }

    #[cfg(test)]
    pub(crate) fn decode_errors(&self) -> u64 {
        self.shared.counters.decode_errors.load(Ordering::Relaxed)
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The next frame id decodable without a gap (the last decoded id + 1).
    #[cfg(test)]
    pub(crate) fn next_expected(&self) -> Option<u32> {
        self.expected
    }

    #[cfg(test)]
    pub(crate) fn handle(&mut self, f: &EncodedFrame, now: Instant) -> Vec<Outcome> {
        let mut out = Vec::new();
        self.handle_into(f, now, &mut |o| out.push(o));
        out
    }

    /// A frame arrived. Outcomes go to `out` one by one rather than in a batch:
    /// a late frame can release a second of held ones, too many pictures to collect.
    pub(crate) fn handle_into(&mut self, f: &EncodedFrame, now: Instant, out: &mut dyn FnMut(Outcome)) {
        if let Some(exp) = self.expected
            && before(f.frame_id, exp)
        {
            let looks_like_restart = f.keyframe
                && f.frame_id == 0
                && exp > STREAM_RESTART_MIN_EXPECTED
                && exp < u32::MAX - STREAM_RESTART_MIN_EXPECTED;
            if looks_like_restart {
                tracing::warn!(
                    expected = exp,
                    "received keyframe 0 behind expected frame_id; resetting stream tracking"
                );
                self.reset_stream_tracking();
            } else {
                self.count(|c| &c.stale_frames);
                self.consecutive_stale += 1;
                if self.consecutive_stale >= STALE_RESYNC_THRESHOLD {
                    tracing::warn!(
                        expected = exp,
                        frame_id = f.frame_id,
                        consecutive_stale = self.consecutive_stale,
                        "too many consecutive stale frames; resyncing stream"
                    );
                    self.reset_stream_tracking();
                    if !f.keyframe {
                        self.give_up(now, out);
                        return;
                    }
                } else {
                    return; // at or before the last decoded frame: stale or duplicate
                }
            }
        } else {
            self.consecutive_stale = 0;
        }

        if f.keyframe {
            let in_order = !self.waiting_for_keyframe && self.expected == Some(f.frame_id);
            let mut reused = false;
            match &mut self.decoder {
                Some((codec, d)) if *codec == f.codec => {
                    if !in_order {
                        self.consecutive_empty_decodes = 0;
                        if let Err(e) = self.watch.run(Step::Flush, || d.reset()) {
                            tracing::warn!("video decoder reset failed: {e:#}");
                            self.close_decoder();
                        } else {
                            reused = true;
                        }
                    } else {
                        reused = true;
                    }
                }
                _ => {
                    self.close_decoder();
                }
            }
            if self.decoder.is_none()
                && let Err(e) = self.open_decoder(f.codec)
            {
                tracing::error!("can't decode {}: {e:#}", f.codec.name());
                self.fail_trial();
                self.give_up(now, out);
                return;
            }
            // Deltas that overtook it. One further ahead or of another codec is a late
            // frame of the share before: frames don't say which share they belong to.
            self.pending.retain(|h| {
                h.frame.codec == f.codec
                    && (1..=MAX_PENDING as u32).contains(&h.frame.frame_id.wrapping_sub(f.frame_id))
            });
            if reused {
                // If a reused (flushed) decoder rejects a keyframe, immediately retry
                // once on a fresh decoder instance without counting the reused failure
                // toward DXVA fallback or double-counting `decode_errors`.
                match self.decode(&f.data) {
                    _ if self.watch.retired() => return,
                    Ok(decoded) => self.finish_decode_ok(f, decoded, now, out),
                    Err(e) => {
                        tracing::warn!(
                            frame_id = f.frame_id,
                            "video decode error on reused decoder; recreating and retrying keyframe: {e:#}"
                        );
                        self.drop_broken_decoder(f.codec, false);
                        match self.open_decoder(f.codec) {
                            Ok(()) => self.decode_one(f, now, out),
                            Err(e) => {
                                self.count_error();
                                tracing::error!("can't decode {}: {e:#}", f.codec.name());
                                self.give_up(now, out);
                                return;
                            }
                        }
                    }
                }
            } else {
                self.decode_one(f, now, out);
            }
            self.drain(now, out);
            return;
        }

        if !self.waiting_for_keyframe
            && self.expected == Some(f.frame_id)
            && self.decoder.as_ref().is_some_and(|(c, _)| *c == f.codec)
        {
            self.decode_one(f, now, out);
            self.drain(now, out);
            return;
        }

        // Not decodable yet: either ahead of a gap, or waiting for a keyframe that
        // may still be in flight (a delta often overtakes the large keyframe before
        // it). Hold it; `check_stuck` decides when waiting has gone on too long.
        self.hold(f, now);
        self.check_stuck(now, out);
    }

    fn hold(&mut self, f: &EncodedFrame, now: Instant) {
        self.forget_expired(now);
        if self.pending.is_empty() {
            self.gap_since = Some(now);
        }
        // Two frames with the same id are from two shares; the older one is useless.
        self.pending.retain(|h| h.frame.frame_id != f.frame_id);
        self.pending.push(Held { frame: f.clone(), since: now });
        let id = |i: usize| self.pending[i].frame.frame_id;
        if self.pending.len() > MAX_PENDING
            && let Some(oldest) = (0..self.pending.len()).reduce(|a, b| if before(id(b), id(a)) { b } else { a })
        {
            self.pending.swap_remove(oldest);
        }
    }

    fn forget_expired(&mut self, now: Instant) {
        self.pending.retain(|h| now.duration_since(h.since) < PENDING_EXPIRY);
    }

    #[cfg(test)]
    pub(crate) fn tick(&mut self, now: Instant) -> Vec<Outcome> {
        let mut out = Vec::new();
        self.tick_into(now, &mut |o| out.push(o));
        out
    }

    /// Call periodically while [`has_pending`](Self::has_pending): asks for a
    /// keyframe when a gap has lasted too long.
    pub(crate) fn tick_into(&mut self, now: Instant, out: &mut dyn FnMut(Outcome)) {
        self.forget_expired(now);
        self.check_stuck(now, out);
    }

    #[cfg(test)]
    pub(crate) fn set_rtt(&self, rtt_ms: u32) {
        self.shared.rtt_ms.store(rtt_ms, Ordering::Relaxed);
    }

    /// To the peer whose share this is; zero while unknown.
    fn rtt(&self) -> Duration {
        Duration::from_millis(self.shared.rtt_ms.load(Ordering::Relaxed).into())
    }

    /// Ask for a keyframe if the gap has lasted too long. What is held stays: if the
    /// missing frame arrives first after all, decoding just goes on, and otherwise
    /// deltas after the keyframe may already be here when it arrives.
    fn check_stuck(&mut self, now: Instant, out: &mut dyn FnMut(Outcome)) {
        let wait = reorder_wait(self.rtt());
        if !self.pending.is_empty() && self.gap_since.is_some_and(|t| now.duration_since(t) >= wait) {
            tracing::debug!(
                expected = ?self.expected,
                waiting = self.waiting_for_keyframe,
                held = self.pending.len(),
                "video stream stuck, need a keyframe"
            );
            self.request_keyframe(now, out);
        }
    }

    /// The decoder can't go on from where it is: only a keyframe helps. Held deltas
    /// stay, as one may already be on its way ahead of them.
    fn give_up(&mut self, now: Instant, out: &mut dyn FnMut(Outcome)) {
        self.waiting_for_keyframe = true;
        self.request_keyframe(now, out);
    }

    /// Decode buffered frames that have become next in order.
    fn drain(&mut self, now: Instant, out: &mut dyn FnMut(Outcome)) {
        while !self.watch.retired()
            && !self.waiting_for_keyframe
            && let Some(exp) = self.expected
            && let Some((codec, _)) = self.decoder
            && let Some(i) = self.pending.iter().position(|h| h.frame.frame_id == exp && h.frame.codec == codec)
        {
            let h = self.pending.swap_remove(i);
            self.decode_one(&h.frame, now, out);
        }
        if let Some(exp) = self.expected {
            self.pending.retain(|h| !before(h.frame.frame_id, exp));
        }
        self.forget_expired(now);
        // A remaining entry means a further gap; time it from now.
        self.gap_since = (!self.pending.is_empty()).then_some(now);
    }

    fn decode_one(&mut self, f: &EncodedFrame, now: Instant, out: &mut dyn FnMut(Outcome)) {
        match self.decode(&f.data) {
            _ if self.watch.retired() => {} // another thread took over meanwhile
            Ok(decoded) => self.finish_decode_ok(f, decoded, now, out),
            Err(e) => {
                self.count_error();
                tracing::warn!(
                    frame_id = f.frame_id,
                    keyframe = f.keyframe,
                    "video decode error: {e:#}"
                );
                self.drop_broken_decoder(f.codec, true);
                self.give_up(now, out);
            }
        }
    }

    fn finish_decode_ok(
        &mut self,
        f: &EncodedFrame,
        decoded: Option<DecodedFrame>,
        now: Instant,
        out: &mut dyn FnMut(Outcome),
    ) {
        if let Some(d) = decoded {
            self.waiting_for_keyframe = false;
            self.expected = Some(f.frame_id.wrapping_add(1));
            self.consecutive_empty_decodes = 0;
            self.consecutive_ok_frames = self.consecutive_ok_frames.saturating_add(1);
            // Only clear hardware failure count once a stream actually progresses past
            // a single keyframe (e.g. a delta decodes too), so a driver that decodes
            // keyframes but fails on every delta still triggers CPU fallback.
            if !f.keyframe || self.consecutive_ok_frames >= 2 {
                self.consecutive_hw_failures = 0;
            }
            if f.keyframe {
                self.count(|c| &c.keyframes_decoded);
            }
            out(Outcome::Decoded(d));
            return;
        }
        self.consecutive_empty_decodes += 1;
        if self.consecutive_empty_decodes >= MAX_EMPTY_DECODES {
            self.count_error();
            tracing::warn!(
                frame_id = f.frame_id,
                empty_frames = self.consecutive_empty_decodes,
                "video decoder produced no output; recreating decoder"
            );
            let never_worked = self.consecutive_ok_frames == 0;
            let was_hw = self.drop_broken_decoder(f.codec, true);
            if never_worked && !was_hw && self.shared.cpu_codecs.contains(f.codec) {
                self.shared.require_hardware(f.codec);
            }
            self.give_up(now, out);
            return;
        }
        self.waiting_for_keyframe = false;
        self.expected = Some(f.frame_id.wrapping_add(1));
        if f.keyframe {
            self.count(|c| &c.keyframes_decoded);
        }
    }

    /// Whether it used the GPU.
    fn drop_broken_decoder(&mut self, codec: VideoCodec, count_hw_failure: bool) -> bool {
        let was_hw = self.close_decoder();
        self.consecutive_empty_decodes = 0;
        self.consecutive_ok_frames = 0;
        if count_hw_failure && was_hw {
            self.consecutive_hw_failures += 1;
            if self.consecutive_hw_failures >= DXVA_FALLBACK_FAILURES {
                self.shared.avoid_hardware(codec);
            }
        }
        was_hw
    }

    fn request_keyframe(&mut self, now: Instant, out: &mut dyn FnMut(Outcome)) {
        if self.last_request.is_some_and(|t| now.duration_since(t) < KEYFRAME_REQUEST_INTERVAL) {
            return;
        }
        self.last_request = Some(now);
        out(Outcome::NeedKeyframe);
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<DecodedFrame>> {
        match &mut self.decoder {
            Some((_, d)) => self.watch.run(Step::Input, || d.decode(data)),
            None => bail!("no decoder"),
        }
    }
}
