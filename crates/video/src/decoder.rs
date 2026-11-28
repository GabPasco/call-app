//! Decoder thread: frame-id tracking with a small reorder buffer, keyframe
//! recovery, I420→RGBA.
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

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::formats::YUVSource;

use crate::{DecodedFrame, EncodedFrame};

/// Minimum spacing between keyframe requests while waiting for one.
pub(crate) const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(500);
/// How long a missing frame may be outstanding before we give up on it.
pub(crate) const REORDER_WAIT: Duration = Duration::from_millis(150);
/// How far ahead of the next expected id a buffered frame may be before we give up.
pub(crate) const MAX_AHEAD: u32 = 2;
/// Frames queued for the decoder before `push` starts dropping (which shows up
/// as a frame-id gap and triggers keyframe recovery).
const QUEUE_LEN: usize = 32;

pub(crate) struct ReceiverInner {
    tx: Option<Sender<(u64, EncodedFrame)>>,
    generation: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl ReceiverInner {
    pub(crate) fn start(
        on_decoded: Box<dyn FnMut(DecodedFrame) + Send>,
        on_need_keyframe: Box<dyn FnMut() + Send>,
    ) -> Self {
        let (tx, rx) = crossbeam_channel::bounded(QUEUE_LEN);
        let generation = Arc::new(AtomicU64::new(0));
        let gen2 = generation.clone();
        let thread = std::thread::Builder::new()
            .name("video-decode".into())
            .spawn(move || decode_loop(rx, gen2, on_decoded, on_need_keyframe))
            .expect("spawn video decoder thread");
        Self { tx: Some(tx), generation, thread: Some(thread) }
    }

    pub(crate) fn push(&self, frame: EncodedFrame) {
        let Some(tx) = &self.tx else { return };
        let generation = self.generation.load(Ordering::Acquire);
        match tx.try_send((generation, frame)) {
            Ok(()) => {}
            Err(TrySendError::Full(f)) => {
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
        for o in outcomes {
            match o {
                Outcome::Decoded(f) => on_decoded(f),
                Outcome::NeedKeyframe => on_need_keyframe(),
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
    decoder: Decoder,
    /// Next frame id we can decode without a gap. `None` until the first keyframe.
    expected: Option<u32>,
    waiting_for_keyframe: bool,
    last_request: Option<Instant>,
    /// Delta frames that couldn't be decoded yet (at most `MAX_AHEAD`).
    pending: Vec<EncodedFrame>,
    /// When the current gap opened.
    gap_since: Option<Instant>,
}

impl DecodeState {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            decoder: new_decoder()?,
            expected: None,
            waiting_for_keyframe: true,
            last_request: None,
            pending: Vec::new(),
            gap_since: None,
        })
    }

    pub(crate) fn reset(&mut self) -> Result<()> {
        *self = Self::new()?;
        Ok(())
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn handle(&mut self, f: &EncodedFrame, now: Instant) -> Vec<Outcome> {
        let mut out = Vec::new();
        if let Some(exp) = self.expected
            && before(f.frame_id, exp)
        {
            return out; // at or before the last decoded frame: stale or duplicate
        }

        if f.keyframe {
            let in_order = !self.waiting_for_keyframe && self.expected == Some(f.frame_id);
            if !in_order {
                match new_decoder() {
                    Ok(d) => self.decoder = d,
                    Err(e) => tracing::error!("video decoder reset failed: {e:#}"),
                }
            }
            self.pending.retain(|p| before(f.frame_id, p.frame_id));
            self.decode_one(f, now, &mut out);
            self.drain(now, &mut out);
            return out;
        }

        if !self.waiting_for_keyframe && self.expected == Some(f.frame_id) {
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
                if let Some(d) = decoded {
                    out.push(Outcome::Decoded(d));
                }
            }
            Err(e) => {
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
        let Some(yuv) = self.decoder.decode(data).map_err(|e| anyhow!("{e}"))? else {
            return Ok(None);
        };
        let (w, h) = yuv.dimensions();
        let mut rgba = vec![0; w * h * 4];
        yuv.write_rgba8(&mut rgba);
        Ok(Some(DecodedFrame { width: w as u32, height: h as u32, rgba }))
    }
}

fn new_decoder() -> Result<Decoder> {
    Decoder::with_api_config(OpenH264API::from_source(), DecoderConfig::new()).map_err(|e| anyhow!("create decoder: {e}"))
}
