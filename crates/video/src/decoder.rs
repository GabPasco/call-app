//! Decoder thread: frame-id tracking with a small reorder buffer, keyframe
//! recovery, and the decoder backends (Media Foundation on Windows, with DXVA where
//! available; openh264 for H.264 everywhere). Output is NV12.
//!
//! Frames travel on separate QUIC streams, so they can arrive out of order (a
//! small delta N+1 overtaking a large keyframe N). The state machine therefore:
//! * drops frames at or before the last decoded id (stale);
//! * decodes a newer keyframe immediately (resetting the decoder if it isn't the
//!   next frame in order);
//! * buffers deltas it can't decode yet (ahead of the next expected id, or
//!   while waiting for a keyframe), and only declares itself stuck (asking for a
//!   keyframe) when that lasts [`REORDER_WAIT`] or the stream gets more than
//!   [`MAX_AHEAD`] frames ahead;
//! * asks for a keyframe on any decode error.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use call_proto::VideoCodec;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::formats::YUVSource;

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

/// A decoder for `codec`.
fn new_decoder(
    codec: VideoCodec,
    choice: DecoderChoice,
    prefer_cpu: bool,
) -> Result<Box<dyn FrameDecoder>> {
    #[cfg(windows)]
    if choice == DecoderChoice::Auto {
        if prefer_cpu {
            match crate::win::decoder::MfDecoder::new_cpu(codec) {
                Ok(d) => {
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
            Ok(d) => {
                tracing::info!(decoder = %d.name, codec = codec.name(), "video decoder");
                return Ok(Box::new(d));
            }
            Err(e) => tracing::info!("no Media Foundation {} decoder: {e:#}", codec.name()),
        }
    }
    let _ = (choice, prefer_cpu);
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
/// How long a missing frame may be outstanding before we give up on it.
pub(crate) const REORDER_WAIT: Duration = Duration::from_millis(150);
/// How far ahead of the next expected id a buffered frame may be before we give up.
pub(crate) const MAX_AHEAD: u32 = 2;
/// Frames queued for the decoder before `push` starts dropping (which shows up
/// as a frame-id gap and triggers keyframe recovery).
const QUEUE_LEN: usize = 32;
/// Log a warning on the first queue drop and every N drops thereafter so a wedged
/// decoder shows up in default-level call logs.
const QUEUE_FULL_WARN_INTERVAL: u64 = 60;
/// Consecutive `decode()` calls producing `Ok(None)` before treating the decoder as
/// stalled and recreating it. Low-latency decoders buffer at most 1–2 frames.
pub(crate) const MAX_EMPTY_DECODES: u32 = 16;
/// Consecutive hardware decode failures (or output stalls) before falling back to
/// CPU decoding for that codec for the rest of the call.
pub(crate) const DXVA_FALLBACK_FAILURES: u32 = 2;
/// Consecutive stale frames without forward progress before treating `expected` as
/// desynchronized (e.g. poisoned by a late frame from a previous share) and resyncing.
pub(crate) const STALE_RESYNC_THRESHOLD: u32 = 30;
/// Distance from 0 (and `u32::MAX`) beyond which an incoming `frame_id == 0` keyframe
/// is treated as a stream restart rather than a stale duplicate.
const STREAM_RESTART_MIN_EXPECTED: u32 = 32;

#[cfg(test)]
pub(crate) type DecoderFactory =
    Box<dyn FnMut(VideoCodec, bool) -> Result<Box<dyn FrameDecoder>> + Send>;

enum DecoderBackend {
    Standard(DecoderChoice),
    #[cfg(test)]
    Custom(DecoderFactory),
}

impl DecoderBackend {
    fn create(&mut self, codec: VideoCodec, prefer_cpu: bool) -> Result<Box<dyn FrameDecoder>> {
        match self {
            Self::Standard(choice) => new_decoder(codec, *choice, prefer_cpu),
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
    width: AtomicU32,
    height: AtomicU32,
    decoder_info: Mutex<Option<(VideoCodec, String)>>,
    disconnected_logged: AtomicBool,
}

pub(crate) struct ReceiverInner {
    tx: Option<Sender<DecodeMsg>>,
    generation: Arc<AtomicU64>,
    counters: Arc<ReceiverCounters>,
    thread: Option<JoinHandle<()>>,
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
        let (tx, rx) = crossbeam_channel::bounded(QUEUE_LEN);
        let generation = Arc::new(AtomicU64::new(0));
        let counters = Arc::new(ReceiverCounters::default());
        let gen2 = generation.clone();
        let c2 = counters.clone();
        let thread = std::thread::Builder::new()
            .name("video-decode".into())
            .spawn(move || {
                if let Err(payload) = catch_unwind(AssertUnwindSafe(move || {
                    decode_loop(rx, gen2, c2, backend, on_decoded, on_need_keyframe);
                })) {
                    tracing::error!(
                        panic = %panic_message(&*payload),
                        "video-decode thread terminated unexpectedly"
                    );
                }
            })
            .expect("spawn video decoder thread");
        Self { tx: Some(tx), generation, counters, thread: Some(thread) }
    }

    pub(crate) fn push(&self, frame: EncodedFrame) {
        let Some(tx) = &self.tx else { return };
        self.counters.received_frames.fetch_add(1, Ordering::Relaxed);
        let generation = self.generation.load(Ordering::Acquire);
        let frame_id = frame.frame_id;
        match tx.try_send(DecodeMsg::Frame(generation, frame)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                let drops = self.counters.queue_dropped_frames.fetch_add(1, Ordering::Relaxed) + 1;
                if drops == 1 || drops % QUEUE_FULL_WARN_INTERVAL == 0 {
                    tracing::warn!(frame_id, drops, "video decoder queue full, dropping frame");
                } else {
                    tracing::debug!(frame_id, "video decoder queue full, dropping frame");
                }
            }
            Err(TrySendError::Disconnected(_)) => {
                self.counters.queue_dropped_frames.fetch_add(1, Ordering::Relaxed);
                if !self.counters.disconnected_logged.swap(true, Ordering::Relaxed) {
                    tracing::error!("video decoder thread is not running; dropping incoming frames");
                }
            }
        }
    }

    pub(crate) fn reset(&self) {
        // Frames pushed before this carry an older generation and are discarded;
        // also wake the decoder thread so any held decoder/DXVA resources are dropped now.
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(DecodeMsg::Reset);
        }
    }

    pub(crate) fn stats(&self) -> ReceiverStats {
        let c = &self.counters;
        let info = c
            .decoder_info
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        ReceiverStats {
            received_frames: c.received_frames.load(Ordering::Relaxed),
            decoded_frames: c.decoded_frames.load(Ordering::Relaxed),
            keyframes_decoded: c.keyframes_decoded.load(Ordering::Relaxed),
            stale_frames: c.stale_frames.load(Ordering::Relaxed),
            queue_dropped_frames: c.queue_dropped_frames.load(Ordering::Relaxed),
            decode_errors: c.decode_errors.load(Ordering::Relaxed),
            keyframe_requests: c.keyframe_requests.load(Ordering::Relaxed),
            width: c.width.load(Ordering::Relaxed),
            height: c.height.load(Ordering::Relaxed),
            codec: info.as_ref().map(|(codec, _)| *codec),
            decoder_name: info.map(|(_, name)| name),
        }
    }
}

impl Drop for ReceiverInner {
    fn drop(&mut self) {
        self.tx = None; // disconnects the channel, ending the loop
        if let Some(t) = self.thread.take()
            && t.thread().id() != std::thread::current().id()
        {
            let _ = t.join();
        }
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

fn decode_loop(
    rx: Receiver<DecodeMsg>,
    generation: Arc<AtomicU64>,
    counters: Arc<ReceiverCounters>,
    backend: DecoderBackend,
    mut on_decoded: Box<dyn FnMut(DecodedFrame) + Send>,
    mut on_need_keyframe: Box<dyn FnMut() + Send>,
) {
    let mut state = DecodeState::with_backend(backend);
    let mut local_gen = 0;
    let mut published_decoder: Option<(VideoCodec, String)> = None;
    loop {
        // While a gap is open, wake up periodically to notice when it lasts too long.
        let msg = if state.has_pending() {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => return,
            }
        };
        let hw_codec = state.hardware_decoder_codec();
        let step = catch_unwind(AssertUnwindSafe(|| {
            // Check generation before matching the message so a `reset()` whose
            // `DecodeMsg::Reset` was dropped on a full queue still drops the old
            // decoder immediately as queued frames are drained.
            let cur = generation.load(Ordering::Acquire);
            if cur > local_gen {
                local_gen = cur;
                let _ = state.reset();
            }
            match msg {
                None => state.tick(Instant::now()),
                Some(DecodeMsg::Reset) => Vec::new(),
                Some(DecodeMsg::Frame(g, frame)) => {
                    if g < cur {
                        return Vec::new(); // pushed before a reset
                    }
                    state.handle(&frame, Instant::now())
                }
            }
        }));
        let outcomes = match step {
            Ok(outcomes) => outcomes,
            Err(payload) => {
                tracing::error!(
                    panic = %panic_message(&*payload),
                    "video decoder panicked; resetting decoder state"
                );
                state.recover_from_panic(hw_codec, Instant::now())
            }
        };
        counters
            .keyframes_decoded
            .store(state.keyframes_decoded, Ordering::Relaxed);
        counters
            .stale_frames
            .store(state.stale_frames, Ordering::Relaxed);
        counters
            .decode_errors
            .store(state.decode_errors, Ordering::Relaxed);
        let cur_decoder = state.decoder_info();
        let pub_ref = published_decoder
            .as_ref()
            .map(|(codec, name)| (*codec, name.as_str()));
        if cur_decoder != pub_ref {
            let owned = cur_decoder.map(|(codec, name)| (codec, name.to_string()));
            published_decoder = owned.clone();
            *counters
                .decoder_info
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = owned;
        }
        // If `reset()` ran while `state.handle` was decoding a frame from a previous
        // stream/peer, discard the stale outcomes instead of delivering them as the new peer's.
        if generation.load(Ordering::Acquire) != local_gen {
            continue;
        }
        for o in outcomes {
            match o {
                Outcome::Decoded(f) => {
                    counters.decoded_frames.fetch_add(1, Ordering::Relaxed);
                    counters.width.store(f.width, Ordering::Relaxed);
                    counters.height.store(f.height, Ordering::Relaxed);
                    on_decoded(f);
                }
                Outcome::NeedKeyframe => {
                    counters.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                    on_need_keyframe();
                }
            }
        }
    }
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

/// Decoder plus recovery state machine. Separate from the thread so tests can
/// drive it directly with a fake clock.
pub(crate) struct DecodeState {
    backend: DecoderBackend,
    /// Created for the codec of the first keyframe; replaced when the codec changes,
    /// on a share reset, or after decode errors.
    decoder: Option<(VideoCodec, Box<dyn FrameDecoder>)>,
    /// Codecs whose hardware decoder repeatedly failed (or panicked) during this call,
    /// kept on CPU decoding across share resets so restarts don't stall again.
    cpu_fallback_codecs: Vec<VideoCodec>,
    /// Next frame id we can decode without a gap. `None` until the first keyframe.
    expected: Option<u32>,
    waiting_for_keyframe: bool,
    last_request: Option<Instant>,
    /// Delta frames that couldn't be decoded yet (at most `MAX_AHEAD`).
    pending: Vec<EncodedFrame>,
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
    pub(crate) keyframes_decoded: u64,
    pub(crate) stale_frames: u64,
    pub(crate) decode_errors: u64,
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

    fn with_backend(backend: DecoderBackend) -> Self {
        Self {
            backend,
            decoder: None,
            cpu_fallback_codecs: Vec::new(),
            expected: None,
            waiting_for_keyframe: true,
            last_request: None,
            pending: Vec::new(),
            gap_since: None,
            consecutive_empty_decodes: 0,
            consecutive_ok_frames: 0,
            consecutive_hw_failures: 0,
            consecutive_stale: 0,
            keyframes_decoded: 0,
            stale_frames: 0,
            decode_errors: 0,
        }
    }

    /// Forget the stream (a share stopped or a new share started) and drop the
    /// decoder so the next keyframe starts from a clean instance rather than
    /// reusing a wedged transform. Per-codec CPU fallback decisions persist for
    /// the lifetime of the receiver (one call).
    pub(crate) fn reset(&mut self) -> Result<()> {
        self.decoder = None;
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

    fn prefer_cpu_for(&self, codec: VideoCodec) -> bool {
        self.cpu_fallback_codecs.contains(&codec)
    }

    fn mark_cpu_fallback(&mut self, codec: VideoCodec) {
        if !self.cpu_fallback_codecs.contains(&codec) {
            self.cpu_fallback_codecs.push(codec);
        }
    }

    fn install_decoder(&mut self, codec: VideoCodec, decoder: Box<dyn FrameDecoder>) {
        self.decoder = Some((codec, decoder));
        self.consecutive_empty_decodes = 0;
        self.consecutive_ok_frames = 0;
    }

    fn hardware_decoder_codec(&self) -> Option<VideoCodec> {
        self.decoder
            .as_ref()
            .and_then(|(codec, d)| d.is_hardware().then_some(*codec))
    }

    fn recover_from_panic(&mut self, hw_codec: Option<VideoCodec>, now: Instant) -> Vec<Outcome> {
        let old = self.decoder.take();
        if let Some(old) = old {
            let _ = catch_unwind(AssertUnwindSafe(move || drop(old)));
        }
        self.decode_errors += 1;
        self.consecutive_empty_decodes = 0;
        self.consecutive_ok_frames = 0;
        self.consecutive_stale = 0;
        if let Some(codec) = hw_codec {
            self.mark_cpu_fallback(codec);
        }
        let mut out = Vec::new();
        self.give_up(now, &mut out);
        out
    }

    /// The decoder in use, if one has been created.
    #[allow(dead_code)]
    pub(crate) fn decoder_name(&self) -> Option<&str> {
        self.decoder.as_ref().map(|(_, d)| d.name())
    }

    pub(crate) fn decoder_info(&self) -> Option<(VideoCodec, &str)> {
        self.decoder.as_ref().map(|(c, d)| (*c, d.name()))
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The next frame id decodable without a gap (the last decoded id + 1).
    #[cfg(test)]
    pub(crate) fn next_expected(&self) -> Option<u32> {
        self.expected
    }

    pub(crate) fn handle(&mut self, f: &EncodedFrame, now: Instant) -> Vec<Outcome> {
        let mut out = Vec::new();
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
                self.stale_frames += 1;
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
                        self.give_up(now, &mut out);
                        return out;
                    }
                } else {
                    return out; // at or before the last decoded frame: stale or duplicate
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
                        if let Err(e) = d.reset() {
                            tracing::warn!("video decoder reset failed: {e:#}");
                            self.decoder = None;
                        } else {
                            reused = true;
                        }
                    } else {
                        reused = true;
                    }
                }
                _ => self.decoder = None,
            }
            if self.decoder.is_none() {
                let prefer_cpu = self.prefer_cpu_for(f.codec);
                match self.backend.create(f.codec, prefer_cpu) {
                    Ok(d) => self.install_decoder(f.codec, d),
                    Err(e) => {
                        tracing::error!("can't decode {}: {e:#}", f.codec.name());
                        self.give_up(now, &mut out);
                        return out;
                    }
                }
            }
            self.pending.retain(|p| before(f.frame_id, p.frame_id));
            if reused {
                // If a reused (flushed) decoder rejects a keyframe, immediately retry
                // once on a fresh decoder instance without counting the reused failure
                // toward DXVA fallback or double-counting `decode_errors`.
                match self.decode(&f.data) {
                    Ok(decoded) => self.finish_decode_ok(f, decoded, now, &mut out),
                    Err(e) => {
                        tracing::warn!(
                            frame_id = f.frame_id,
                            "video decode error on reused decoder; recreating and retrying keyframe: {e:#}"
                        );
                        self.drop_broken_decoder(f.codec, false);
                        let prefer_cpu = self.prefer_cpu_for(f.codec);
                        match self.backend.create(f.codec, prefer_cpu) {
                            Ok(d) => {
                                self.install_decoder(f.codec, d);
                                self.decode_one(f, now, &mut out);
                            }
                            Err(e) => {
                                self.decode_errors += 1;
                                tracing::error!("can't decode {}: {e:#}", f.codec.name());
                                self.give_up(now, &mut out);
                                return out;
                            }
                        }
                    }
                }
            } else {
                self.decode_one(f, now, &mut out);
            }
            self.drain(now, &mut out);
            return out;
        }

        if !self.waiting_for_keyframe
            && self.expected == Some(f.frame_id)
            && self.decoder.as_ref().is_some_and(|(c, _)| *c == f.codec)
        {
            self.decode_one(f, now, &mut out);
            self.drain(now, &mut out);
            return out;
        }

        // Not decodable yet: either ahead of a gap, or waiting for a keyframe that
        // may still be in flight (a delta often overtakes the large keyframe before
        // it). Hold it; `check_stuck` decides when waiting has gone on too long.
        if !self.pending.iter().any(|p| p.frame_id == f.frame_id) {
            self.pending.push(f.clone());
        }
        self.gap_since.get_or_insert(now);
        self.check_stuck(now, &mut out);
        out
    }

    /// Call periodically while [`has_pending`](Self::has_pending): gives up on a
    /// gap that has lasted too long.
    pub(crate) fn tick(&mut self, now: Instant) -> Vec<Outcome> {
        let mut out = Vec::new();
        self.check_stuck(now, &mut out);
        out
    }

    fn check_stuck(&mut self, now: Instant, out: &mut Vec<Outcome>) {
        if self.pending.is_empty() {
            return;
        }
        let too_far = match (self.waiting_for_keyframe, self.expected) {
            (false, Some(exp)) => self.pending.iter().any(|p| p.frame_id.wrapping_sub(exp) > MAX_AHEAD),
            // No reference to measure from: count the frames we couldn't decode.
            _ => self.pending.len() as u32 > MAX_AHEAD,
        };
        let too_long = self.gap_since.is_some_and(|t| now.duration_since(t) >= REORDER_WAIT);
        if too_far || too_long {
            tracing::debug!(
                expected = ?self.expected,
                waiting = self.waiting_for_keyframe,
                buffered = self.pending.len(),
                "video stream stuck, need a keyframe"
            );
            self.give_up(now, out);
        }
    }

    fn give_up(&mut self, now: Instant, out: &mut Vec<Outcome>) {
        self.pending.clear();
        self.gap_since = None;
        self.waiting_for_keyframe = true;
        self.request_keyframe(now, out);
    }

    /// Decode buffered frames that have become next in order.
    fn drain(&mut self, now: Instant, out: &mut Vec<Outcome>) {
        while !self.waiting_for_keyframe
            && let Some(exp) = self.expected
            && let Some(i) = self.pending.iter().position(|p| p.frame_id == exp)
        {
            let f = self.pending.swap_remove(i);
            self.decode_one(&f, now, out);
        }
        if let Some(exp) = self.expected {
            self.pending.retain(|p| !before(p.frame_id, exp));
        }
        // A remaining entry means a further gap; time it from now.
        self.gap_since = (!self.pending.is_empty()).then_some(now);
    }

    fn decode_one(&mut self, f: &EncodedFrame, now: Instant, out: &mut Vec<Outcome>) {
        match self.decode(&f.data) {
            Ok(decoded) => self.finish_decode_ok(f, decoded, now, out),
            Err(e) => {
                self.decode_errors += 1;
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
        out: &mut Vec<Outcome>,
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
                self.keyframes_decoded += 1;
            }
            out.push(Outcome::Decoded(d));
            return;
        }
        self.consecutive_empty_decodes += 1;
        if self.consecutive_empty_decodes >= MAX_EMPTY_DECODES {
            self.decode_errors += 1;
            tracing::warn!(
                frame_id = f.frame_id,
                empty_frames = self.consecutive_empty_decodes,
                "video decoder produced no output; recreating decoder"
            );
            self.drop_broken_decoder(f.codec, true);
            self.give_up(now, out);
            return;
        }
        self.waiting_for_keyframe = false;
        self.expected = Some(f.frame_id.wrapping_add(1));
        if f.keyframe {
            self.keyframes_decoded += 1;
        }
    }

    fn drop_broken_decoder(&mut self, codec: VideoCodec, count_hw_failure: bool) {
        let was_hw = self.decoder.take().is_some_and(|(_, d)| d.is_hardware());
        self.consecutive_empty_decodes = 0;
        self.consecutive_ok_frames = 0;
        if count_hw_failure && was_hw {
            self.consecutive_hw_failures += 1;
            if self.consecutive_hw_failures >= DXVA_FALLBACK_FAILURES
                && !self.prefer_cpu_for(codec)
            {
                tracing::warn!(
                    codec = codec.name(),
                    failures = self.consecutive_hw_failures,
                    "DXVA video decoder failed repeatedly; switching to CPU decoder"
                );
                self.mark_cpu_fallback(codec);
            }
        }
    }

    fn request_keyframe(&mut self, now: Instant, out: &mut Vec<Outcome>) {
        if self.last_request.is_some_and(|t| now.duration_since(t) < KEYFRAME_REQUEST_INTERVAL) {
            return;
        }
        self.last_request = Some(now);
        out.push(Outcome::NeedKeyframe);
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<DecodedFrame>> {
        match &mut self.decoder {
            Some((_, d)) => d.decode(data),
            None => bail!("no decoder"),
        }
    }
}
