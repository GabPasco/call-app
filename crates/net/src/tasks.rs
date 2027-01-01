//! Background tasks driving one call's connection.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use call_proto::{AudioPacket, AudioStream, Control, EncodedFrame, MAX_VIDEO_FRAME_LEN};
use crossbeam_channel::{Sender, TrySendError};
use iroh::endpoint::{
    Connection, ConnectionError, ReadError, ReadExactError, RecvStream, SendStream, VarInt,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, trace, warn};

use crate::{MAX_CONCURRENT_UNI_STREAMS, NetEvent, Shared};

/// Application close codes.
pub(crate) const CLOSE_NORMAL: u32 = 0;
pub(crate) const CLOSE_PROTOCOL_ERROR: u32 = 1;
/// Error code used when resetting a superseded video stream.
const VIDEO_RESET_CODE: u32 = 0x10;
/// Most bytes of unfinished incoming video frames kept per connection. Enough for the
/// largest frame, and far more than the call cap can have on the way.
const MAX_VIDEO_READ_BYTES: usize = 32 * 1024 * 1024;
const VIDEO_READ_CHUNK: usize = 64 * 1024;
/// How long a complete frame waits for the app to take the ones before it: after a stall
/// more arrive at once than the channel holds, and dropping any would cost a keyframe.
/// (The app hands them straight to the decoder, whose own queue, `QUEUE_LEN` in
/// call-video, is then the limit.)
const VIDEO_CHANNEL_WAIT: Duration = Duration::from_millis(500);
const VIDEO_CHANNEL_POLL: Duration = Duration::from_millis(5);

/// Send priorities: control data goes out before video data.
pub(crate) const CONTROL_PRIORITY: i32 = 10;
/// The first video frame's priority; each following frame in flight gets one less
/// (see [`video_sender`]).
const VIDEO_PRIORITY: i32 = 0;

/// Bounds on the jitter/pacing slack added on top of `rtt + ACK_DELAY_ALLOWANCE`
/// before an unacknowledged delta frame is judged late (see [`stale_after`]).
const SUPERSEDE_SLACK_MIN: Duration = Duration::from_millis(50);
const SUPERSEDE_SLACK_MAX: Duration = Duration::from_millis(150);
/// How many times in a row a lost packet may be resent before its frame counts as late,
/// and the most time that adds (see [`recovery_time`]).
const RECOVERY_ROUNDS: u32 = 3;
const MAX_RECOVERY: Duration = Duration::from_secs(1);
/// A link whose ACKs pause for longer than this has stalled (see [`note_stall`]); a slow one
/// keeps delivering some. Longest pause forgiven.
const MIN_STALL: Duration = Duration::from_millis(100);
const MAX_STALL: Duration = Duration::from_secs(1);
/// Allowance for QUIC's default `max_ack_delay` (25 ms) before the peer's ACK returns.
const ACK_DELAY_ALLOWANCE: Duration = Duration::from_millis(25);
/// Per-step cap on `dt` when stretching in-flight `done_at` during a window throttle
/// (so an idle 1 s repeat gap cannot credit a long phantom ProbeRTT pause).
const MAX_THROTTLE_DT: Duration = Duration::from_millis(100);
/// Maximum cumulative `done_at` extension a single frame may receive from window
/// throttling: covers one BBRv3 ProbeRTT cycle (200 ms + RTT) while ensuring a
/// persistently collapsed window still sheds stale frames.
const MAX_THROTTLE_EXTENSION: Duration = Duration::from_millis(350);
/// Floor on RTT when computing `cwnd / rtt` so loopback/LAN paths never divide by zero.
const MIN_RTT_FOR_RATE: Duration = Duration::from_millis(1);
/// Floor for the delta backlog limit so transient `cwnd` dips (such as BBRv3 ProbeRTT
/// dropping `cwnd` to ~4 packets / ~5.8 KiB) don't reset every delta in flight.
const MIN_BACKLOG_BYTES: u64 = 64 * 1024;
/// Bounds for how old a delta frame must be before backlog shedding can reset it:
/// gives each frame at least a round trip (clamped to `[30 ms, 150 ms]`) to travel
/// and produce ACKs so BBRv3 doesn't starve at `0 kbps`.
const MIN_BACKLOG_AGE_FLOOR: Duration = Duration::from_millis(30);
const MIN_BACKLOG_AGE_CAP: Duration = Duration::from_millis(150);
/// Share of the path's estimated rate that video frames can count on: voice and
/// shared sound (datagrams, sent first) and control take the rest.
const VIDEO_RATE_SHARE: f64 = 0.8;
/// Round-trip time assumed while the path has no measurement yet.
const DEFAULT_RTT: Duration = Duration::from_millis(100);

/// How long a graceful close waits for queued control messages to be acknowledged.
const CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);
/// After the peer cleanly ends its control stream, how long to wait for it to close the
/// connection before closing it ourselves.
const PEER_EOF_GRACE: Duration = Duration::from_secs(2);

/// Commands for the control writer task.
pub(crate) enum WriterCmd {
    Send(Control),
    /// Flush queued messages, then close the connection with this reason.
    Close(String),
}

/// Convert the connection's terminal error into the user-facing close reason.
fn close_reason_text(err: &ConnectionError, shared: &Shared) -> String {
    match err {
        ConnectionError::LocallyClosed => shared
            .local_reason
            .lock()
            .expect("poisoned")
            .clone()
            .unwrap_or_else(|| "closed locally".to_string()),
        ConnectionError::ApplicationClosed(close) => {
            let reason = String::from_utf8_lossy(&close.reason).trim().to_string();
            if reason.is_empty() { "peer closed the connection".to_string() } else { reason }
        }
        ConnectionError::TimedOut => "connection timed out".to_string(),
        ConnectionError::Reset => "connection reset by peer".to_string(),
        other => other.to_string(),
    }
}

/// Close the connection locally, recording `reason` unless a reason was already set.
pub(crate) fn close_conn(conn: &Connection, shared: &Shared, code: u32, reason: &str) {
    {
        let mut local = shared.local_reason.lock().expect("poisoned");
        if local.is_none() {
            *local = Some(reason.to_string());
        }
    }
    conn.close(VarInt::from_u32(code), reason.as_bytes());
}

/// Reads length-prefixed control messages, then emits exactly one `Closed` when the
/// connection ends. Being the only producer of events guarantees nothing follows `Closed`.
pub(crate) async fn control_reader(
    conn: Connection,
    mut recv: RecvStream,
    events: Sender<NetEvent>,
    shared: Arc<Shared>,
) {
    let result = read_control_loop(&mut recv, &events, &shared).await;
    match result {
        Ok(()) => {
            // Peer finished its control stream cleanly (graceful hang-up). Give it a moment
            // to close the connection itself so its reason reaches us.
            debug!("peer ended the control stream");
            if tokio::time::timeout(PEER_EOF_GRACE, conn.closed()).await.is_err() {
                close_conn(&conn, &shared, CLOSE_NORMAL, "peer ended the call");
            }
        }
        Err(e) => {
            if conn.close_reason().is_none() {
                warn!("control stream error: {e:#}");
                close_conn(&conn, &shared, CLOSE_PROTOCOL_ERROR, &format!("control stream error: {e}"));
            }
        }
    }
    let err = conn.closed().await;
    let reason = close_reason_text(&err, &shared);
    shared.closed.store(true, Ordering::SeqCst);
    debug!(%reason, "connection closed");
    // One slot in the bounded channel is always reserved for this terminal event.
    let _ = events.try_send(NetEvent::Closed { reason });
    drop(events);
    shared.events_notify.notify_waiters();
    shared.events_notify.notify_one();
}

/// Returns `Ok(())` on a clean end of stream at a message boundary.
async fn read_control_loop(
    recv: &mut RecvStream,
    events: &Sender<NetEvent>,
    shared: &Shared,
) -> Result<()> {
    let max_queued = events.capacity().unwrap_or(usize::MAX).saturating_sub(1);
    loop {
        let mut prefix = [0u8; 4];
        match recv.read_exact(&mut prefix).await {
            Ok(()) => {}
            Err(ReadExactError::FinishedEarly(0)) => return Ok(()),
            Err(e) => return Err(e).context("reading control length"),
        }
        let len = Control::decode_len(prefix)?;
        let mut body = vec![0u8; len];
        recv.read_exact(&mut body).await.context("reading control body")?;
        let msg = Control::decode(&body)?;
        trace!(?msg, "control received");
        if events.len() >= max_queued {
            bail!("control event queue overflow");
        }
        // The receiver lives as long as any `Call` or `events()` clone; ignore if gone.
        let _ = events.try_send(NetEvent::Control(msg));
        shared.events_notify.notify_one();
    }
}

/// Drains the control queue onto the control stream.
pub(crate) async fn control_writer(
    conn: Connection,
    mut send: SendStream,
    mut rx: mpsc::UnboundedReceiver<WriterCmd>,
    shared: Arc<Shared>,
) {
    loop {
        let cmd = tokio::select! {
            cmd = rx.recv() => cmd,
            _ = conn.closed() => break,
        };
        match cmd {
            Some(WriterCmd::Send(msg)) => {
                if let Err(e) = send.write_all(&msg.encode()).await {
                    debug!("control write failed: {e}");
                    break;
                }
            }
            Some(WriterCmd::Close(reason)) => {
                // Flush anything queued before the close request.
                while let Ok(WriterCmd::Send(msg)) = rx.try_recv() {
                    if send.write_all(&msg.encode()).await.is_err() {
                        break;
                    }
                }
                let _ = send.finish();
                let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, send.stopped()).await;
                close_conn(&conn, &shared, CLOSE_NORMAL, &reason);
                break;
            }
            None => break,
        }
    }
    trace!("control writer done");
}

/// Delivers incoming audio datagrams, voice and shared audio to their own channels.
pub(crate) async fn audio_receiver(
    conn: Connection,
    voice_tx: Sender<AudioPacket>,
    share_tx: Sender<AudioPacket>,
    shared: Arc<Shared>,
) {
    loop {
        let datagram = match conn.read_datagram().await {
            Ok(d) => d,
            Err(e) => {
                trace!("audio receiver done: {e}");
                break;
            }
        };
        match AudioPacket::parse_datagram(&datagram) {
            Ok((stream, pkt)) => {
                let tx = match stream {
                    AudioStream::Voice => &voice_tx,
                    AudioStream::Share => &share_tx,
                };
                if tx.try_send(pkt).is_err() {
                    shared.audio_rx_dropped.fetch_add(1, Ordering::Relaxed);
                    trace!("{stream:?} audio channel full, dropping packet");
                }
            }
            Err(e) => debug!("bad audio datagram: {e}"),
        }
    }
}

#[derive(Debug)]
enum ReadFrameError {
    Read(ReadError),
    TooLong,
    /// The peer's unfinished frames already hold [`MAX_VIDEO_READ_BYTES`].
    OverBudget,
}

/// Reads a whole frame, taking what it holds from `budget`; the permit gives it back.
async fn read_frame(
    recv: &mut RecvStream,
    budget: &Arc<Semaphore>,
) -> Result<(Vec<u8>, OwnedSemaphorePermit), ReadFrameError> {
    let take = |bytes: usize| budget.clone().try_acquire_many_owned(bytes as u32).map_err(|_| ReadFrameError::OverBudget);
    let mut buf = Vec::new();
    let mut held = take(0)?;
    while let Some(chunk) = recv.read_chunk(VIDEO_READ_CHUNK).await.map_err(ReadFrameError::Read)? {
        if buf.len() + chunk.len() > MAX_VIDEO_FRAME_LEN {
            return Err(ReadFrameError::TooLong);
        }
        held.merge(take(chunk.len())?);
        buf.extend_from_slice(&chunk);
    }
    Ok((buf, held))
}

/// Hands a frame to the app, waiting a little for room. `false` if it was dropped.
async fn deliver_frame(tx: &Sender<EncodedFrame>, mut frame: EncodedFrame, shared: &Shared) -> bool {
    let deadline = Instant::now() + VIDEO_CHANNEL_WAIT;
    loop {
        match tx.try_send(frame) {
            Ok(()) => return true,
            Err(TrySendError::Full(f)) if Instant::now() < deadline && shared.accept_video.load(Ordering::Acquire) => {
                frame = f;
            }
            Err(_) => return false,
        }
        tokio::time::sleep(VIDEO_CHANNEL_POLL).await;
    }
}

/// Accepts one unidirectional stream per video frame and reads them concurrently. At most
/// [`MAX_CONCURRENT_UNI_STREAMS`] are read or waiting for the app at a time: QUIC's own
/// limit doesn't count the waiting ones, which a peer could pile up with tiny frames.
pub(crate) async fn video_receiver(
    conn: Connection,
    tx: Sender<EncodedFrame>,
    shared: Arc<Shared>,
) {
    let budget = Arc::new(Semaphore::new(MAX_VIDEO_READ_BYTES));
    let slots = Arc::new(Semaphore::new(MAX_CONCURRENT_UNI_STREAMS as usize));
    loop {
        let mut recv = match conn.accept_uni().await {
            Ok(r) => r,
            Err(e) => {
                trace!("video receiver done: {e}");
                break;
            }
        };
        if !shared.accept_video.load(Ordering::Acquire) {
            let _ = recv.stop(VarInt::from_u32(VIDEO_RESET_CODE));
            continue;
        }
        let Ok(slot) = slots.clone().acquire_owned().await else {
            break;
        };
        if !shared.accept_video.load(Ordering::Acquire) {
            let _ = recv.stop(VarInt::from_u32(VIDEO_RESET_CODE));
            continue;
        }
        let budget = budget.clone();
        let tx = tx.clone();
        let shared = shared.clone();
        tokio::spawn(async move {
            let _slot = slot;
            match read_frame(&mut recv, &budget).await {
                Ok((buf, _held)) => match EncodedFrame::from_bytes(&buf) {
                    Ok(frame) => {
                        drop(buf);
                        if !deliver_frame(&tx, frame, &shared).await {
                            shared.video_rx_dropped.fetch_add(1, Ordering::Relaxed);
                            debug!("video channel full, dropping frame");
                        }
                    }
                    Err(e) => debug!("bad video frame: {e}"),
                },
                Err(ReadFrameError::Read(ReadError::Reset(_))) => {
                    shared.video_rx_reset.fetch_add(1, Ordering::Relaxed);
                    trace!("video frame reset by sender");
                }
                Err(ReadFrameError::TooLong) => {
                    warn!("video frame exceeds {MAX_VIDEO_FRAME_LEN} bytes, ignoring");
                    let _ = recv.stop(VarInt::from_u32(VIDEO_RESET_CODE));
                }
                Err(ReadFrameError::OverBudget) => {
                    shared.video_rx_dropped.fetch_add(1, Ordering::Relaxed);
                    warn!("unfinished video frames exceed {MAX_VIDEO_READ_BYTES} bytes, dropping one");
                    let _ = recv.stop(VarInt::from_u32(VIDEO_RESET_CODE));
                }
                Err(ReadFrameError::Read(e)) => trace!("video stream ended: {e}"),
            }
        });
    }
}

struct InFlight {
    sending: Sending,
    frame_id: u32,
    cancel: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

/// What the reset rules know about a frame in flight.
#[derive(Debug, Clone, Copy)]
struct Sending {
    keyframe: bool,
    bytes: u64,
    /// When it was handed to the link, and when it should be fully sent (see
    /// [`expected_done`]).
    sent_at: Instant,
    done_at: Instant,
    /// Send rate (bytes/s) that `done_at` was computed against, so window throttling
    /// only extends frames scheduled at a faster rate than `cwnd / rtt`.
    scheduled_rate: Option<u64>,
    /// Cumulative `done_at` shift already granted while `cwnd / rtt` throttled sending.
    extended: Duration,
    /// A packet was lost since this frame was handed over, maybe one of its own.
    losing: bool,
    /// Longest pause in the peer's ACKs while this frame was in flight (see [`note_stall`]).
    stalled: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResetReason {
    Keyframe,
    Late,
    Backlog,
}

/// Path pacing inputs sampled from the active QUIC path.
#[derive(Debug, Clone, Copy)]
struct PathRates {
    rtt: Duration,
    /// Packets lost on the path so far.
    lost_packets: u64,
    /// ACK frames received on the path so far.
    acks: u64,
    cwnd: Option<u64>,
    /// Video's share (`VIDEO_RATE_SHARE`) of `cwnd / rtt`, bytes/s.
    window_rate: Option<u64>,
    /// Effective video drain rate: `min(bw_rate, window_rate)` when both are known.
    effective_rate: Option<u64>,
}

/// From a batch of queued frames keep only the newest one, plus the newest keyframe if the
/// newest frame is not itself a keyframe. Returns the frames to send, in order, and the
/// number dropped.
pub(crate) fn select_from_batch(mut batch: Vec<EncodedFrame>) -> (Vec<EncodedFrame>, u64) {
    let total = batch.len();
    let Some(last) = batch.pop() else { return (Vec::new(), 0) };
    let mut keep = Vec::with_capacity(2);
    if !last.keyframe
        && let Some(pos) = batch.iter().rposition(|f| f.keyframe)
    {
        keep.push(batch.swap_remove(pos));
    }
    keep.push(last);
    let dropped = (total - keep.len()) as u64;
    (keep, dropped)
}

/// Compute video's bandwidth-estimate rate, window-limited rate, and their minimum.
fn compute_path_rates(rtt: Duration, cwnd: Option<u64>, bandwidth_bps: Option<u64>) -> PathRates {
    let bw_rate = bandwidth_bps
        .map(|bps| (bps as f64 / 8.0 * VIDEO_RATE_SHARE) as u64)
        .filter(|&r| r > 0);
    let rtt_secs = rtt.max(MIN_RTT_FOR_RATE).as_secs_f64();
    let window_rate = cwnd
        .map(|c| (c as f64 / rtt_secs * VIDEO_RATE_SHARE) as u64)
        .filter(|&r| r > 0);
    let effective_rate = match (bw_rate, window_rate) {
        (Some(bw), Some(win)) => Some(bw.min(win)),
        (Some(bw), None) => Some(bw),
        (None, _) => None,
    };
    PathRates { rtt, lost_packets: 0, acks: 0, cwnd, window_rate, effective_rate }
}

/// Round-trip time, congestion window and estimated video send rates (bytes/s) of
/// the selected path, if there is one.
fn path_rates(conn: &Connection) -> PathRates {
    let paths = conn.paths();
    match paths.iter().find(|p| p.is_selected()) {
        Some(p) => {
            let s = p.stats();
            PathRates {
                lost_packets: s.lost_packets,
                acks: s.frame_rx.acks + s.frame_rx.path_acks,
                ..compute_path_rates(s.rtt, Some(s.cwnd), s.bandwidth_estimate)
            }
        }
        None => PathRates {
            rtt: DEFAULT_RTT,
            lost_packets: 0,
            acks: 0,
            cwnd: None,
            window_rate: None,
            effective_rate: None,
        },
    }
}

/// How far past `done_at` a delta frame may stay unacknowledged before being reset.
/// Covers one round trip for the peer's ACK, QUIC's default 25 ms max ACK delay,
/// and bounded RTT jitter / BBRv3 ProbeBW_DOWN pacing slack.
fn stale_after(rtt: Duration) -> Duration {
    let jitter = (rtt / 2).clamp(SUPERSEDE_SLACK_MIN, SUPERSEDE_SLACK_MAX);
    rtt + jitter + ACK_DELAY_ALLOWANCE
}

/// Extra time for a frame that may have lost a packet: QUIC notices 9/8 of a round trip
/// after sending it and sends it again, and that one can get lost too. Waiting costs less
/// than resetting the frame: nothing after it can be decoded, so the viewer would need a
/// keyframe, which takes a round trip to ask for, about half a second to send, and is
/// itself large enough to lose packets.
fn recovery_time(rtt: Duration) -> Duration {
    (rtt * 9 / 8 * RECOVERY_ROUNDS).min(MAX_RECOVERY)
}

/// Note how long the peer's ACKs (the last one came at `last_ack`) have paused while each
/// frame was in flight. A relay carries the call over TCP, which at times delivers nothing
/// for a few hundred ms and then everything at once: the frames in flight aren't held up by
/// a slow link, and resetting them gains nothing.
fn note_stall<'a>(in_flight: impl IntoIterator<Item = &'a mut Sending>, now: Instant, last_ack: Instant) {
    for f in in_flight {
        let pause = now.saturating_duration_since(last_ack.max(f.sent_at));
        if pause > MIN_STALL {
            f.stalled = f.stalled.max(pause.min(MAX_STALL));
        }
    }
}

/// Not-yet-sent delta-frame bytes allowed before backlog shedding starts resetting
/// older deltas. Uses `2 × cwnd` (floored at [`MIN_BACKLOG_BYTES`]) because `in_flight`
/// holds frames until their peer ACK returns (at least one full RTT) and BBRv3 briefly
/// drops `cwnd` to ~4 packets during ProbeRTT.
fn backlog_limit(cwnd: Option<u64>) -> Option<u64> {
    cwnd.map(|c| c.saturating_mul(2).max(MIN_BACKLOG_BYTES))
}

fn min_backlog_age(rtt: Duration) -> Duration {
    rtt.clamp(MIN_BACKLOG_AGE_FLOOR, MIN_BACKLOG_AGE_CAP)
}

/// Whether an in-flight frame (keyframe or not, handed to the link at `sent_at` and
/// expected to be fully sent by `done_at`) should be reset now that a newer frame is
/// being sent.
///
/// A new keyframe supersedes everything, and a delta never resets an in-flight keyframe.
/// Otherwise the older delta is reset only if it is late (still in flight `stale_after`
/// past when it should have been sent) or the link is backlogged *and* this frame has
/// already been in flight for at least `min_backlog_age`. Being unacknowledged alone is
/// normal: once the RTT exceeds the frame interval (17 ms at 60 fps), every frame is
/// still unacknowledged when the next one is ready. And under the 1.5 Mbps call cap a
/// frame takes a while to send (8 KiB ≈ 45 ms, a keyframe or a page of text ≈ 0.5 s),
/// so lateness counts from `done_at`, not from `sent_at`: resetting a frame that is on
/// its way breaks the decode chain and costs a keyframe, the most expensive frame of all.
#[allow(clippy::too_many_arguments)]
fn supersedes(
    new_keyframe: bool,
    old_keyframe: bool,
    sent_at: Instant,
    done_at: Instant,
    now: Instant,
    stale_after: Duration,
    backlogged: bool,
    min_backlog_age: Duration,
) -> Option<ResetReason> {
    if !old_keyframe {
        let age = now.saturating_duration_since(sent_at);
        let overdue = now.saturating_duration_since(done_at);
        if overdue > stale_after {
            return Some(ResetReason::Late);
        }
        if backlogged && age >= min_backlog_age {
            return Some(ResetReason::Backlog);
        }
    }
    if new_keyframe {
        return Some(ResetReason::Keyframe);
    }
    None
}

/// When a frame handed to the link at `sent_at` should be fully sent if the link
/// drains frames in order at `rate` bytes/s: after the frame ahead of it (`after`:
/// that one's own estimate, if it is still in flight), then its own bytes. With no
/// rate estimate, at once. Worked out once, when the frame is handed over, so a frame
/// ahead finishing (and leaving the in-flight list) doesn't make the ones that queued
/// behind it look late.
fn expected_done(after: Option<Instant>, sent_at: Instant, bytes: u64, rate: Option<u64>) -> Instant {
    match rate {
        Some(r) => after.map_or(sent_at, |a| a.max(sent_at)) + Duration::from_secs_f64(bytes as f64 / r as f64),
        None => sent_at,
    }
}

/// While `cwnd / rtt` throttles sending below the rate a frame was scheduled at
/// (primarily when BBRv3 ProbeRTT starts mid-flight), shift that frame's `done_at`
/// later by the fraction of `dt` lost to window throttling. Frames already scheduled
/// at or below `window_rate` are not extended again (avoiding double-counting). Both
/// per-step `dt` and cumulative extension per frame are capped so idle gaps don't
/// over-credit and a persistently collapsed window still sheds stale frames.
fn extend_inflight_while_throttled<'a>(
    in_flight: impl IntoIterator<Item = &'a mut Sending>,
    dt: Duration,
    window_rate: Option<u64>,
) {
    let Some(win) = window_rate else { return };
    if dt.is_zero() {
        return;
    }
    let step = dt.min(MAX_THROTTLE_DT);
    for f in in_flight {
        let Some(sched) = f.scheduled_rate else { continue };
        if win >= sched || sched == 0 {
            continue;
        }
        let stall_frac = 1.0 - (win as f64 / sched as f64);
        let extra = Duration::from_secs_f64(step.as_secs_f64() * stall_frac);
        let remaining = MAX_THROTTLE_EXTENSION.saturating_sub(f.extended);
        let add = extra.min(remaining);
        if !add.is_zero() {
            f.done_at += add;
            f.extended += add;
        }
    }
}

/// Upper-bound each in-flight frame's `done_at` by the time to drain the frames still
/// present in `in_flight` starting from `now`. Everything ahead of `in_flight[0]` has
/// already been acknowledged or reset, so no remaining frame can legitimately finish
/// later than `now + prefix_bytes / rate`. This prevents unbounded drift when video
/// encodes above `VIDEO_RATE_SHARE × bandwidth_estimate`, clears stale startup rates
/// once BBR converges, and removes phantom delay after resets, while leaving frames
/// already past `done_at` untouched.
fn cap_inflight_done_at<'a>(
    in_flight: impl IntoIterator<Item = &'a mut Sending>,
    now: Instant,
    rate: Option<u64>,
) {
    let Some(r) = rate else { return };
    let mut prefix_bytes: u64 = 0;
    for f in in_flight {
        prefix_bytes = prefix_bytes.saturating_add(f.bytes);
        let cap = now + Duration::from_secs_f64(prefix_bytes as f64 / r as f64);
        if f.done_at > cap {
            f.done_at = cap;
            f.scheduled_rate = Some(r);
        }
    }
}

/// Decide which indices in `in_flight` (ordered oldest-first) should be reset when a new
/// frame with `new_keyframe` arrives, and why. `rate` is the path's effective send rate in
/// bytes/s, if known. Pure helper so `video_sender`'s delta-budget and oldest-first
/// shedding rules are directly unit-testable.
///
/// Note: `crates/video/src/quality/sim.rs` mirrors these reset rules for the offline
/// quality harness — keep the two in sync when changing them.
fn select_inflight_resets(
    in_flight: &[Sending],
    new_keyframe: bool,
    now: Instant,
    rtt: Duration,
    cwnd: Option<u64>,
    rate: Option<u64>,
) -> Vec<(usize, ResetReason)> {
    let limit = backlog_limit(cwnd);
    // Bytes of a frame not sent yet: all of them without a rate estimate.
    let unsent = |idx: usize| -> u64 {
        let f = &in_flight[idx];
        match rate {
            Some(r) => ((f.done_at.saturating_duration_since(now).as_secs_f64() * r as f64) as u64).min(f.bytes),
            None => f.bytes,
        }
    };
    // Only count in-flight deltas: an un-cancelable keyframe shouldn't cause every
    // freshly sent delta behind it to be reset immediately.
    let mut delta_unsent: u64 =
        (0..in_flight.len()).filter(|&i| !in_flight[i].keyframe).map(unsent).sum();
    let backlog_age = min_backlog_age(rtt);
    let mut to_reset = Vec::new();
    for (idx, f) in in_flight.iter().enumerate() {
        let old_keyframe = f.keyframe;
        let backlogged = limit.is_some_and(|l| delta_unsent > l);
        let Some(reason) = supersedes(
            new_keyframe,
            old_keyframe,
            f.sent_at,
            f.done_at,
            now,
            stale_after(rtt) + f.stalled + if f.losing { recovery_time(rtt) } else { Duration::ZERO },
            backlogged,
            backlog_age,
        ) else {
            continue;
        };
        if !old_keyframe {
            delta_unsent = delta_unsent.saturating_sub(unsent(idx));
        }
        to_reset.push((idx, reason));
    }
    to_reset
}

/// Sends each frame on its own uni stream, resetting superseded in-flight frames that are
/// late or backing up the link.
pub(crate) async fn video_sender(
    conn: Connection,
    mut rx: mpsc::UnboundedReceiver<EncodedFrame>,
    shared: Arc<Shared>,
) {
    let mut in_flight: Vec<InFlight> = Vec::new();
    // Frames go out whole and in order: each gets a lower priority than the one before
    // it (noq round-robins streams of equal priority). The decoder can't use a frame
    // before the ones it follows, so sharing the link between them only delays all of
    // them, and under the call cap a keyframe takes ~0.5 s: deltas overtaking it made
    // the receiver give up on the stream. Reset to the base whenever nothing is in
    // flight, so the counter never runs down.
    let mut next_priority = VIDEO_PRIORITY;
    let mut last_check: Option<Instant> = None;
    let mut lost_packets = 0;
    let (mut acks, mut last_ack) = (0, Instant::now());
    loop {
        let first = tokio::select! {
            f = rx.recv() => match f {
                Some(f) => f,
                None => break,
            },
            _ = conn.closed() => break,
        };
        let mut batch = vec![first];
        while let Ok(f) = rx.try_recv() {
            batch.push(f);
        }
        let (frames, dropped) = select_from_batch(batch);
        if dropped > 0 {
            trace!(dropped, "dropped queued video frames");
            shared.video_dropped.fetch_add(dropped, Ordering::Relaxed);
            shared.video_tx_queued_dropped.fetch_add(dropped, Ordering::Relaxed);
        }
        for frame in frames {
            in_flight.retain(|f| !f.task.is_finished());
            let rates = path_rates(&conn);
            let now = Instant::now();
            let dt = last_check.map_or(Duration::ZERO, |prev| now.saturating_duration_since(prev));
            last_check = Some(now);
            if rates.lost_packets != lost_packets {
                lost_packets = rates.lost_packets;
                in_flight.iter_mut().for_each(|f| f.sending.losing = true);
            }
            if rates.acks != acks {
                acks = rates.acks;
                last_ack = now;
            }
            note_stall(in_flight.iter_mut().map(|f| &mut f.sending), now, last_ack);
            extend_inflight_while_throttled(
                in_flight.iter_mut().map(|f| &mut f.sending),
                dt,
                rates.window_rate,
            );
            cap_inflight_done_at(
                in_flight.iter_mut().map(|f| &mut f.sending),
                now,
                rates.effective_rate,
            );
            let snapshot: Vec<Sending> = in_flight.iter().map(|f| f.sending).collect();
            for (idx, reason) in select_inflight_resets(
                &snapshot,
                frame.keyframe,
                now,
                rates.rtt,
                rates.cwnd,
                rates.effective_rate,
            ) {
                let old = &mut in_flight[idx];
                if let Some(cancel) = old.cancel.take()
                    && cancel.send(()).is_ok()
                {
                    trace!(frame_id = old.frame_id, ?reason, "resetting superseded video frame");
                    shared.video_tx_inflight_reset.fetch_add(1, Ordering::Relaxed);
                    match reason {
                        ResetReason::Late => {
                            shared.video_dropped.fetch_add(1, Ordering::Relaxed);
                            shared.video_tx_inflight_reset_late.fetch_add(1, Ordering::Relaxed);
                        }
                        ResetReason::Backlog => {
                            shared.video_dropped.fetch_add(1, Ordering::Relaxed);
                            shared.video_tx_inflight_reset_backlog.fetch_add(1, Ordering::Relaxed);
                        }
                        ResetReason::Keyframe => {
                            // A new keyframe supersedes healthy in-flight deltas; don't
                            // count that as link congestion or BitrateController cuts
                            // bitrate/fps on recovery keyframes.
                            shared.video_tx_inflight_reset_keyframe.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            in_flight.retain(|f| f.cancel.is_some());
            cap_inflight_done_at(
                in_flight.iter_mut().map(|f| &mut f.sending),
                now,
                rates.effective_rate,
            );
            if in_flight.is_empty() {
                next_priority = VIDEO_PRIORITY;
            }
            let priority = next_priority;
            next_priority = next_priority.saturating_sub(1);
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let bytes = frame.data.len() as u64;
            let after = in_flight.last().map(|f| f.sending.done_at);
            let sending = Sending {
                keyframe: frame.keyframe,
                bytes,
                sent_at: now,
                done_at: expected_done(after, now, bytes, rates.effective_rate),
                scheduled_rate: rates.effective_rate,
                extended: Duration::ZERO,
                losing: false,
                stalled: Duration::ZERO,
            };
            let frame_id = frame.frame_id;
            let task = tokio::spawn(send_frame(conn.clone(), frame, priority, cancel_rx));
            in_flight.push(InFlight { sending, frame_id, cancel: Some(cancel_tx), task });
        }
    }
    trace!("video sender done");
}

/// Sends one frame; returns once the peer acknowledged it all, or on cancel/error.
async fn send_frame(conn: Connection, frame: EncodedFrame, priority: i32, mut cancel: oneshot::Receiver<()>) {
    let data = frame.to_bytes();
    let mut stream = tokio::select! {
        s = conn.open_uni() => match s {
            Ok(s) => s,
            Err(e) => {
                trace!("open_uni failed: {e}");
                return;
            }
        },
        Ok(()) = &mut cancel => return,
    };
    let _ = stream.set_priority(priority);
    let outcome = tokio::select! {
        r = write_frame(&mut stream, &data) => Some(r),
        Ok(()) = &mut cancel => None,
    };
    match outcome {
        None => {
            let _ = stream.reset(VarInt::from_u32(VIDEO_RESET_CODE));
        }
        Some(Err(e)) => trace!(frame_id = frame.frame_id, "video frame not delivered: {e:#}"),
        Some(Ok(())) => {}
    }
}

async fn write_frame(stream: &mut SendStream, data: &[u8]) -> Result<()> {
    stream.write_all(data).await?;
    stream.finish()?;
    if let Some(code) = stream.stopped().await? {
        bail!("peer stopped the stream with code {code}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(id: u32, keyframe: bool) -> EncodedFrame {
        EncodedFrame { frame_id: id, timestamp_ms: 0, keyframe, codec: Default::default(), data: vec![] }
    }

    fn ids(batch: &[EncodedFrame]) -> Vec<u32> {
        batch.iter().map(|f| f.frame_id).collect()
    }

    /// Frames `(keyframe, bytes, sent_at)` handed over one after another at `rate`.
    fn chain(frames: &[(bool, u64, Instant)], rate: Option<u64>) -> Vec<Sending> {
        let mut after = None;
        frames
            .iter()
            .map(|&(keyframe, bytes, sent_at)| {
                let done_at = expected_done(after, sent_at, bytes, rate);
                after = Some(done_at);
                Sending {
                    keyframe,
                    bytes,
                    sent_at,
                    done_at,
                    scheduled_rate: rate,
                    extended: Duration::ZERO,
                    losing: false,
                    stalled: Duration::ZERO,
                }
            })
            .collect()
    }

    fn reset_indices(resets: Vec<(usize, ResetReason)>) -> Vec<usize> {
        resets.into_iter().map(|(i, _)| i).collect()
    }

    #[test]
    fn superseding_needs_a_late_frame_or_an_aged_backlog() {
        let t0 = Instant::now();
        let stale = Duration::from_millis(140);
        let min_age = Duration::from_millis(90);
        let fresh = t0 + Duration::from_millis(17);
        let aged = t0 + Duration::from_millis(95);
        let late = t0 + Duration::from_millis(141);
        // An unacknowledged delta that is still on time survives the next delta...
        assert_eq!(supersedes(false, false, t0, t0, fresh, stale, false, min_age), None);
        // ...even if backlogged, a brand-new delta is not killed before `min_age`
        // so frames can still traverse the link and produce ACKs.
        assert_eq!(supersedes(false, false, t0, t0, fresh, stale, true, min_age), None);
        // Once old enough, backlog shedding resets it; any late frame is always reset.
        assert_eq!(
            supersedes(false, false, t0, t0, aged, stale, true, min_age),
            Some(ResetReason::Backlog)
        );
        assert_eq!(supersedes(false, false, t0, t0, aged, stale, false, min_age), None);
        assert_eq!(
            supersedes(false, false, t0, t0, late, stale, false, min_age),
            Some(ResetReason::Late)
        );
        // A frame that takes long to send is late only past its expected send time.
        let big_done = t0 + Duration::from_millis(400);
        assert_eq!(supersedes(false, false, t0, big_done, late, stale, false, min_age), None);
        assert_eq!(
            supersedes(false, false, t0, big_done, big_done + stale + Duration::from_millis(1), stale, false, min_age),
            Some(ResetReason::Late)
        );
        // A delta never resets an in-flight keyframe; a keyframe resets anything,
        // preserving Late/Backlog reasons for deltas that were already congested.
        assert_eq!(supersedes(false, true, t0, t0, late, stale, true, min_age), None);
        assert_eq!(
            supersedes(true, true, t0, t0, fresh, stale, false, min_age),
            Some(ResetReason::Keyframe)
        );
        assert_eq!(
            supersedes(true, false, t0, t0, fresh, stale, false, min_age),
            Some(ResetReason::Keyframe)
        );
        assert_eq!(
            supersedes(true, false, t0, t0, late, stale, false, min_age),
            Some(ResetReason::Late)
        );
        assert_eq!(
            supersedes(true, false, t0, t0, aged, stale, true, min_age),
            Some(ResetReason::Backlog)
        );
    }

    #[test]
    fn frames_on_their_way_over_a_slow_link_are_not_reset() {
        // 1.5 Mbps: 187 500 B/s.
        let rate = Some(187_500);
        let now = Instant::now();
        let rtt = Duration::from_millis(40);
        let cwnd = Some(16_000);
        // A 60 KiB delta (a page of text, ~330 ms to send) handed over 300 ms ago, and a
        // small one behind it. Without the rate both look late; with it, they are on schedule.
        let page = [
            (false, 60 * 1024, now - Duration::from_millis(300)),
            (false, 4 * 1024, now - Duration::from_millis(120)),
        ];
        assert_eq!(
            reset_indices(select_inflight_resets(&chain(&page, None), false, now, rtt, cwnd, None)),
            vec![0, 1]
        );
        let sending = chain(&page, rate);
        assert!(select_inflight_resets(&sending, false, now, rtt, cwnd, rate).is_empty());
        // Nearly sent, so not a backlog either, even though 64 KiB is unacknowledged.
        assert_eq!(sending[0].done_at, now - Duration::from_millis(300) + Duration::from_secs_f64(61_440.0 / 187_500.0));

        // Still late once well past when it should have been through.
        let stuck = chain(&[(false, 8 * 1024, now - Duration::from_millis(300))], rate);
        assert_eq!(
            select_inflight_resets(&stuck, false, now, rtt, cwnd, rate),
            vec![(0, ResetReason::Late)]
        );

        // A real backlog (far more unsent than the link can clear) is still shed.
        let piled = [
            (false, 60 * 1024, now - Duration::from_millis(100)),
            (false, 60 * 1024, now - Duration::from_millis(60)),
            (false, 4 * 1024, now - Duration::from_millis(10)),
        ];
        assert_eq!(
            select_inflight_resets(&chain(&piled, rate), false, now, rtt, cwnd, rate),
            vec![(0, ResetReason::Backlog)]
        );
    }

    #[test]
    fn a_frame_that_may_have_lost_a_packet_gets_time_to_recover() {
        let rate = Some(187_500);
        let now = Instant::now();
        let rtt = Duration::from_millis(300);
        // Small frames handed over 500 ms to 1.7 s ago on a 300 ms path.
        let ago = |ms| now - Duration::from_millis(ms);
        let mut sending = chain(&[(false, 1_000, ago(1_700)), (false, 1_000, ago(700)), (false, 1_000, ago(520))], rate);
        let late = |s: &[Sending]| reset_indices(select_inflight_resets(s, false, now, rtt, Some(50_000), rate));
        // Nothing lost: the link is too slow for them.
        assert_eq!(late(&sending), vec![0, 1, 2]);
        // Something lost: one needs 9/8 RTT + RTT, and twice that if it is lost again.
        sending.iter_mut().for_each(|f| f.losing = true);
        assert_eq!(late(&sending), vec![0]);
    }

    #[test]
    fn a_stalled_link_is_not_a_slow_one() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let rate = Some(187_500);
        let rtt = Duration::from_millis(200);
        let late = |s: &[Sending], now| reset_indices(select_inflight_resets(s, false, now, rtt, Some(50_000), rate));
        // ACKs paused from 100 to 400 ms; the frame is acknowledged 500 ms after it was sent.
        let mut stalled = chain(&[(false, 1_000, t0)], rate);
        for ms in (33..=462).step_by(33) {
            let last_ack = if ms < 400 { at(ms.min(100)) } else { at(ms) };
            note_stall(&mut stalled, at(ms), last_ack);
            assert!(late(&stalled, at(ms)).is_empty(), "reset after {ms} ms");
        }
        // The same frame on a link that keeps acknowledging others (40 ms apart) is late.
        let mut slow = chain(&[(false, 1_000, t0)], rate);
        for ms in (33..=462).step_by(33) {
            note_stall(&mut slow, at(ms), at(ms - ms % 40));
        }
        assert_eq!(slow[0].stalled, Duration::ZERO);
        assert_eq!(late(&slow, at(462)), vec![0]);
        // A link that stays dead doesn't hold on to frames forever.
        note_stall(&mut stalled, at(5_000), at(100));
        assert_eq!(late(&stalled, at(5_000)), vec![0]);
    }

    #[test]
    fn frames_queued_behind_a_finished_one_keep_their_schedule() {
        // A 32 KiB keyframe (~175 ms at 187.5 KB/s) with small frames handed over behind
        // it. Once it is through and acknowledged it leaves the list; the frames that
        // waited behind it were sent after it, so they aren't late.
        let rate = Some(187_500);
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let rtt = Duration::from_millis(40);
        let sending = chain(
            &[(true, 32 * 1024, at(0)), (false, 5_000, at(70)), (false, 150, at(105)), (false, 40, at(120))],
            rate,
        );
        let mut remaining = sending[1..].to_vec();
        cap_inflight_done_at(&mut remaining, at(250), rate);
        assert!(select_inflight_resets(&remaining, false, at(250), rtt, Some(16_000), rate).is_empty());
        // Recomputed as if each had the link to itself from when it was handed over,
        // they would all look late.
        let fresh = chain(&[(false, 5_000, at(70)), (false, 150, at(105)), (false, 40, at(120))], rate);
        assert_eq!(
            reset_indices(select_inflight_resets(&fresh, false, at(250), rtt, Some(16_000), rate)),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn inflight_done_at_is_bounded_by_remaining_bytes() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let rate = Some(150_000); // 1.2 Mbps (80% of 1.5 Mbps cap)
        let rtt = Duration::from_millis(40);

        // 1. Continuous streaming at 1.3 Mbps (162.5 KB/s > 150 KB/s) with a 40 ms RTT:
        //    `in_flight` never empties, yet `done_at` must not drift into the future.
        let mut inflight: Vec<Sending> = Vec::new();
        for i in 0..600u64 {
            let now = at(i * 33);
            inflight.retain(|f| now.saturating_duration_since(f.sent_at) < rtt);
            cap_inflight_done_at(&mut inflight, now, rate);
            let bytes = 5_417; // ~1300 kbps at 30 fps
            let after = inflight.last().map(|f| f.done_at);
            inflight.push(Sending {
                keyframe: false,
                bytes,
                sent_at: now,
                done_at: expected_done(after, now, bytes, rate),
                scheduled_rate: rate,
                extended: Duration::ZERO,
                losing: false,
                stalled: Duration::ZERO,
            });
        }
        let end = at(600 * 33);
        let max_ahead = inflight.last().unwrap().done_at.saturating_duration_since(end);
        assert!(max_ahead < Duration::from_millis(120), "done_at drifted ahead by {max_ahead:?}");

        // 2. A low startup rate (e.g. voice-only BBR estimate) poisons frame 0's `done_at`,
        //    but capping recovers as soon as the path rate converges.
        let mut poisoned = chain(&[(false, 5_000, at(0))], Some(4_000));
        assert!(poisoned[0].done_at > at(1000));
        cap_inflight_done_at(&mut poisoned, at(100), rate);
        assert!(poisoned[0].done_at < at(140), "still poisoned: {:?}", poisoned[0].done_at - at(0));

        // 3. Cancelling a large frame at index 0 drops its phantom delay from followers.
        let mut piled = chain(&[(false, 60_000, at(0)), (false, 4_000, at(10))], rate);
        piled.remove(0);
        cap_inflight_done_at(&mut piled, at(50), rate);
        assert!(piled[0].done_at < at(80), "phantom delay kept: {:?}", piled[0].done_at - at(0));
    }

    #[test]
    fn path_rates_and_stale_after_handle_probe_rtt_and_bounds() {
        let rtt = Duration::from_millis(85);
        // Normal ProbeBW: cwnd ≈ 2 * BDP (~32 KiB) -> window_rate > bw_rate, effective = bw_rate.
        let normal = compute_path_rates(rtt, Some(32_000), Some(1_500_000));
        assert_eq!(normal.effective_rate, Some(150_000));
        assert!(normal.window_rate.unwrap() > normal.effective_rate.unwrap());

        // ProbeRTT: cwnd drops to 5808 B -> window_rate (~54.6 KB/s) < bw_rate (150 KB/s).
        let probe = compute_path_rates(rtt, Some(5_808), Some(1_500_000));
        assert_eq!(probe.effective_rate, probe.window_rate);
        assert!(probe.effective_rate.unwrap() < 60_000);

        // Zero RTT (loopback) never divides by zero; unknown bandwidth stays None.
        let zero_rtt = compute_path_rates(Duration::ZERO, Some(10_000), Some(1_500_000));
        assert_eq!(zero_rtt.effective_rate, Some(150_000));
        assert_eq!(compute_path_rates(rtt, Some(5_808), None).effective_rate, None);

        // `recovery_time` covers three losses in a row of one packet, up to 1 s.
        assert_eq!(recovery_time(Duration::from_millis(40)), Duration::from_millis(135));
        assert_eq!(recovery_time(Duration::from_millis(400)), MAX_RECOVERY);

        // `stale_after` covers RTT + bounded jitter + 25 ms ACK delay.
        assert_eq!(stale_after(Duration::from_millis(40)), Duration::from_millis(115));
        assert_eq!(stale_after(Duration::from_millis(80)), Duration::from_millis(155));
        assert_eq!(stale_after(Duration::from_millis(160)), Duration::from_millis(265));
        assert_eq!(stale_after(Duration::from_millis(500)), Duration::from_millis(675));
    }

    #[test]
    fn window_throttle_extends_done_at_with_caps() {
        let t0 = Instant::now();
        let bw = Some(150_000);
        let win = Some(50_000); // 1/3 of bw -> stall_frac = 2/3
        let mut inflight = chain(&[(false, 5_000, t0)], bw);
        let initial_done = inflight[0].done_at;

        // A 1 s idle gap is clamped to MAX_THROTTLE_DT (100 ms), so only ~66.7 ms is added.
        extend_inflight_while_throttled(&mut inflight, Duration::from_secs(1), win);
        let after_one = inflight[0].done_at.duration_since(initial_done);
        assert!(after_one >= Duration::from_millis(65) && after_one <= Duration::from_millis(68), "{after_one:?}");

        // Sustained window collapse never exceeds MAX_THROTTLE_EXTENSION (350 ms).
        for _ in 0..20 {
            extend_inflight_while_throttled(&mut inflight, Duration::from_millis(100), win);
        }
        assert_eq!(inflight[0].done_at.duration_since(initial_done), MAX_THROTTLE_EXTENSION);
        assert_eq!(inflight[0].extended, MAX_THROTTLE_EXTENSION);

        // A frame already scheduled at `window_rate` is NOT double-extended.
        let mut during_probe = chain(&[(false, 5_000, t0)], win);
        let probe_done = during_probe[0].done_at;
        extend_inflight_while_throttled(&mut during_probe, Duration::from_millis(100), win);
        assert_eq!(during_probe[0].done_at, probe_done);
        assert_eq!(during_probe[0].extended, Duration::ZERO);
    }

    #[test]
    fn backlog_limit_floors_probe_rtt_dips() {
        assert_eq!(backlog_limit(None), None);
        // BBRv3 ProbeRTT cwnd (~5.8 KiB) must not starve deltas below the floor.
        assert_eq!(backlog_limit(Some(5_808)), Some(MIN_BACKLOG_BYTES));
        assert_eq!(backlog_limit(Some(50_000)), Some(100_000));
        assert_eq!(min_backlog_age(Duration::from_millis(6)), MIN_BACKLOG_AGE_FLOOR);
        assert_eq!(min_backlog_age(Duration::from_millis(90)), Duration::from_millis(90));
        assert_eq!(min_backlog_age(Duration::from_millis(400)), MIN_BACKLOG_AGE_CAP);
    }

    #[test]
    fn inflight_keyframe_is_excluded_from_delta_backlog_and_shedding_is_oldest_first() {
        let now = Instant::now();
        let rtt = Duration::from_millis(90);
        // Large 120 KiB keyframe + two small deltas (20 KiB total < 64 KiB floor):
        // even with a tiny ProbeRTT cwnd (5.8 KiB), neither delta should be reset.
        let with_kf = chain(
            &[
                (true, 120 * 1024, now - Duration::from_millis(120)),
                (false, 10 * 1024, now - Duration::from_millis(100)),
                (false, 10 * 1024, now - Duration::from_millis(20)),
            ],
            None,
        );
        assert!(select_inflight_resets(&with_kf, false, now, rtt, Some(5_808), None).is_empty());

        // True delta backlog (90 KiB across 3 deltas > 64 KiB limit): sheds oldest aged
        // delta (30 KiB -> remaining 60 KiB <= 64 KiB) and stops without resetting newer ones.
        let backlogged = chain(
            &[
                (false, 30 * 1024, now - Duration::from_millis(110)),
                (false, 30 * 1024, now - Duration::from_millis(95)),
                (false, 30 * 1024, now - Duration::from_millis(20)),
            ],
            None,
        );
        assert_eq!(
            select_inflight_resets(&backlogged, false, now, rtt, Some(20_000), None),
            vec![(0, ResetReason::Backlog)]
        );

        // A new keyframe supersedes everything (including an older in-flight keyframe).
        assert_eq!(
            select_inflight_resets(&with_kf, true, now, rtt, Some(5_808), None),
            vec![(0, ResetReason::Keyframe), (1, ResetReason::Keyframe), (2, ResetReason::Keyframe)]
        );
    }

    #[test]
    fn batch_keeps_newest() {
        let (keep, dropped) = select_from_batch(vec![f(1, false), f(2, false), f(3, false)]);
        assert_eq!((ids(&keep), dropped), (vec![3], 2));
        let (keep, dropped) = select_from_batch(vec![f(1, false)]);
        assert_eq!((ids(&keep), dropped), (vec![1], 0));
        assert_eq!(select_from_batch(vec![]).1, 0);
    }

    #[test]
    fn batch_keeps_newest_keyframe_before_delta() {
        let (keep, dropped) =
            select_from_batch(vec![f(1, true), f(2, false), f(3, true), f(4, false), f(5, false)]);
        assert_eq!((ids(&keep), dropped), (vec![3, 5], 3));
        // A newest keyframe supersedes everything.
        let (keep, dropped) = select_from_batch(vec![f(1, true), f(2, false), f(3, true)]);
        assert_eq!((ids(&keep), dropped), (vec![3], 2));
    }
}
