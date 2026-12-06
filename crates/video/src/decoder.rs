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

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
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
pub(crate) fn new_decoder(codec: VideoCodec, choice: DecoderChoice) -> Result<Box<dyn FrameDecoder>> {
    #[cfg(windows)]
    if choice == DecoderChoice::Auto {
        match crate::win::decoder::MfDecoder::new(codec) {
            Ok(d) => {
                tracing::info!(decoder = %d.name, codec = codec.name(), "video decoder");
                return Ok(Box::new(d));
            }
            Err(e) => tracing::info!("no Media Foundation {} decoder: {e:#}", codec.name()),
        }
    }
    let _ = choice;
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
}

pub(crate) struct ReceiverInner {
    tx: Option<Sender<(u64, EncodedFrame)>>,
    generation: Arc<AtomicU64>,
    counters: Arc<ReceiverCounters>,
    thread: Option<JoinHandle<()>>,
}

impl ReceiverInner {
    pub(crate) fn start(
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
            .spawn(move || decode_loop(rx, gen2, c2, on_decoded, on_need_keyframe))
            .expect("spawn video decoder thread");
        Self { tx: Some(tx), generation, counters, thread: Some(thread) }
    }

    pub(crate) fn push(&self, frame: EncodedFrame) {
        let Some(tx) = &self.tx else { return };
        self.counters.received_frames.fetch_add(1, Ordering::Relaxed);
        let generation = self.generation.load(Ordering::Acquire);
        match tx.try_send((generation, frame)) {
            Ok(()) => {}
            Err(TrySendError::Full(f)) => {
                self.counters.queue_dropped_frames.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(frame_id = f.1.frame_id, "video decoder queue full, dropping frame");
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    pub(crate) fn reset(&self) {
        // Frames pushed before this carry an older generation and are discarded; the
        // first frame of the new generation resets the decoder.
        self.generation.fetch_add(1, Ordering::AcqRel);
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

fn decode_loop(
    rx: Receiver<(u64, EncodedFrame)>,
    generation: Arc<AtomicU64>,
    counters: Arc<ReceiverCounters>,
    mut on_decoded: Box<dyn FnMut(DecodedFrame) + Send>,
    mut on_need_keyframe: Box<dyn FnMut() + Send>,
) {
    let mut state = match DecodeState::new() {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("video decoder init failed: {e:#}");
            return;
        }
    };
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
        let outcomes = match msg {
            None => state.tick(Instant::now()),
            Some((g, frame)) => {
                if g < generation.load(Ordering::Acquire) {
                    continue; // pushed before a reset
                }
                if g != local_gen {
                    local_gen = g;
                    if let Err(e) = state.reset() {
                        tracing::error!("video decoder reset failed: {e:#}");
                        return;
                    }
                }
                state.handle(&frame, Instant::now())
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
    choice: DecoderChoice,
    /// Created for the codec of the first keyframe; replaced when the codec changes.
    decoder: Option<(VideoCodec, Box<dyn FrameDecoder>)>,
    /// Next frame id we can decode without a gap. `None` until the first keyframe.
    expected: Option<u32>,
    waiting_for_keyframe: bool,
    last_request: Option<Instant>,
    /// Delta frames that couldn't be decoded yet (at most `MAX_AHEAD`).
    pending: Vec<EncodedFrame>,
    /// When the current gap opened.
    gap_since: Option<Instant>,
    pub(crate) keyframes_decoded: u64,
    pub(crate) stale_frames: u64,
    pub(crate) decode_errors: u64,
}

impl DecodeState {
    pub(crate) fn new() -> Result<Self> {
        Self::with_choice(DecoderChoice::Auto)
    }

    pub(crate) fn with_choice(choice: DecoderChoice) -> Result<Self> {
        Ok(Self {
            choice,
            decoder: None,
            expected: None,
            waiting_for_keyframe: true,
            last_request: None,
            pending: Vec::new(),
            gap_since: None,
            keyframes_decoded: 0,
            stale_frames: 0,
            decode_errors: 0,
        })
    }

    /// Forget the stream (a new share starts). Keeps the decoder itself, flushed.
    pub(crate) fn reset(&mut self) -> Result<()> {
        let decoder = self.decoder.take();
        let (keyframes_decoded, stale_frames, decode_errors) =
            (self.keyframes_decoded, self.stale_frames, self.decode_errors);
        *self = Self::with_choice(self.choice)?;
        self.keyframes_decoded = keyframes_decoded;
        self.stale_frames = stale_frames;
        self.decode_errors = decode_errors;
        if let Some((codec, mut d)) = decoder
            && d.reset().is_ok()
        {
            self.decoder = Some((codec, d));
        }
        Ok(())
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
            self.stale_frames += 1;
            return out; // at or before the last decoded frame: stale or duplicate
        }

        if f.keyframe {
            let in_order = !self.waiting_for_keyframe && self.expected == Some(f.frame_id);
            match &mut self.decoder {
                Some((codec, d)) if *codec == f.codec => {
                    if !in_order && let Err(e) = d.reset() {
                        tracing::warn!("video decoder reset failed: {e:#}");
                        self.decoder = None;
                    }
                }
                _ => self.decoder = None,
            }
            if self.decoder.is_none() {
                match new_decoder(f.codec, self.choice) {
                    Ok(d) => self.decoder = Some((f.codec, d)),
                    Err(e) => {
                        tracing::error!("can't decode {}: {e:#}", f.codec.name());
                        self.give_up(now, &mut out);
                        return out;
                    }
                }
            }
            self.pending.retain(|p| before(f.frame_id, p.frame_id));
            self.decode_one(f, now, &mut out);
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
            Ok(decoded) => {
                self.waiting_for_keyframe = false;
                self.expected = Some(f.frame_id.wrapping_add(1));
                if f.keyframe {
                    self.keyframes_decoded += 1;
                }
                if let Some(d) = decoded {
                    out.push(Outcome::Decoded(d));
                }
            }
            Err(e) => {
                self.decode_errors += 1;
                tracing::debug!(frame_id = f.frame_id, "video decode error: {e:#}");
                self.give_up(now, out);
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
