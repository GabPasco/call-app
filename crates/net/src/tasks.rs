//! Background tasks driving one call's connection.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use call_proto::{AudioPacket, AudioStream, Control, EncodedFrame, MAX_VIDEO_FRAME_LEN};
use crossbeam_channel::Sender;
use iroh::endpoint::{
    Connection, ConnectionError, ReadError, ReadExactError, ReadToEndError, RecvStream, SendStream,
    VarInt,
};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, trace, warn};

use crate::{NetEvent, Shared};

/// Application close codes.
pub(crate) const CLOSE_NORMAL: u32 = 0;
pub(crate) const CLOSE_PROTOCOL_ERROR: u32 = 1;
/// Error code used when resetting a superseded video stream.
const VIDEO_RESET_CODE: u32 = 0x10;

/// Send priorities: control data goes out before video data.
pub(crate) const CONTROL_PRIORITY: i32 = 10;
const VIDEO_PRIORITY: i32 = 0;

/// A delta frame replaced by a newer one is reset only once it has been in flight this
/// much longer than one round trip (or when the link is genuinely backlogged, see
/// [`supersedes`]). Until then it is on track to arrive, and resetting it would break
/// the decode chain.
const SUPERSEDE_SLACK: Duration = Duration::from_millis(50);
/// Floor for the delta backlog limit so transient `cwnd` dips (such as BBRv3 ProbeRTT
/// dropping `cwnd` to ~4 packets / ~5.8 KiB) don't reset every delta in flight.
const MIN_BACKLOG_BYTES: u64 = 64 * 1024;
/// Bounds for how old a delta frame must be before backlog shedding can reset it:
/// gives each frame at least a round trip (clamped to `[30 ms, 150 ms]`) to travel
/// and produce ACKs so BBRv3 doesn't starve at `0 kbps`.
const MIN_BACKLOG_AGE_FLOOR: Duration = Duration::from_millis(30);
const MIN_BACKLOG_AGE_CAP: Duration = Duration::from_millis(150);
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
    let result = read_control_loop(&mut recv, &events).await;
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
    let _ = events.send(NetEvent::Closed { reason });
}

/// Returns `Ok(())` on a clean end of stream at a message boundary.
async fn read_control_loop(recv: &mut RecvStream, events: &Sender<NetEvent>) -> Result<()> {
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
        // The receiver lives as long as any `Call` or `events()` clone; ignore if gone.
        let _ = events.send(NetEvent::Control(msg));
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

/// Accepts one unidirectional stream per video frame and reads them concurrently.
pub(crate) async fn video_receiver(
    conn: Connection,
    tx: Sender<EncodedFrame>,
    shared: Arc<Shared>,
) {
    loop {
        let mut recv = match conn.accept_uni().await {
            Ok(r) => r,
            Err(e) => {
                trace!("video receiver done: {e}");
                break;
            }
        };
        let tx = tx.clone();
        let shared = shared.clone();
        tokio::spawn(async move {
            match recv.read_to_end(MAX_VIDEO_FRAME_LEN).await {
                Ok(buf) => match EncodedFrame::from_bytes(&buf) {
                    Ok(frame) => {
                        if tx.try_send(frame).is_err() {
                            shared.video_rx_dropped.fetch_add(1, Ordering::Relaxed);
                            debug!("video channel full, dropping frame");
                        }
                    }
                    Err(e) => debug!("bad video frame: {e}"),
                },
                Err(ReadToEndError::Read(ReadError::Reset(_))) => {
                    shared.video_rx_reset.fetch_add(1, Ordering::Relaxed);
                    trace!("video frame reset by sender");
                }
                Err(ReadToEndError::TooLong) => {
                    warn!("video frame exceeds {MAX_VIDEO_FRAME_LEN} bytes, ignoring");
                    let _ = recv.stop(VarInt::from_u32(VIDEO_RESET_CODE));
                }
                Err(e) => trace!("video stream ended: {e}"),
            }
        });
    }
}

struct InFlight {
    keyframe: bool,
    frame_id: u32,
    bytes: u64,
    sent_at: Instant,
    cancel: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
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

/// Round-trip time and congestion window of the selected path, if there is one.
fn path_rtt_cwnd(conn: &Connection) -> (Duration, Option<u64>) {
    let paths = conn.paths();
    match paths.iter().find(|p| p.is_selected()) {
        Some(p) => {
            let s = p.stats();
            (s.rtt, Some(s.cwnd))
        }
        None => (DEFAULT_RTT, None),
    }
}

/// Unacknowledged delta-frame bytes allowed before backlog shedding starts resetting
/// older deltas. Uses `2 × cwnd` (floored at [`MIN_BACKLOG_BYTES`]) because `in_flight`
/// holds frames until their peer ACK returns (at least one full RTT) and BBRv3 briefly
/// drops `cwnd` to ~4 packets during ProbeRTT.
fn backlog_limit(cwnd: Option<u64>) -> Option<u64> {
    cwnd.map(|c| c.saturating_mul(2).max(MIN_BACKLOG_BYTES))
}

fn min_backlog_age(rtt: Duration) -> Duration {
    rtt.clamp(MIN_BACKLOG_AGE_FLOOR, MIN_BACKLOG_AGE_CAP)
}

/// Whether an in-flight frame (keyframe or not, sent at `sent_at`) should be reset now that
/// a newer frame is being sent.
///
/// A new keyframe supersedes everything, and a delta never resets an in-flight keyframe.
/// Otherwise the older delta is reset only if it is late (in flight longer than
/// `stale_after`) or the link is backlogged *and* this frame has already been in flight
/// for at least `min_backlog_age`. Being unacknowledged alone is normal: once the RTT
/// exceeds the frame interval (17 ms at 60 fps), every frame is still unacknowledged when
/// the next one is ready.
fn supersedes(
    new_keyframe: bool,
    old_keyframe: bool,
    sent_at: Instant,
    now: Instant,
    stale_after: Duration,
    backlogged: bool,
    min_backlog_age: Duration,
) -> bool {
    if new_keyframe {
        return true;
    }
    if old_keyframe {
        return false;
    }
    let age = now.saturating_duration_since(sent_at);
    age > stale_after || (backlogged && age >= min_backlog_age)
}

/// Decide which indices in `in_flight` (ordered oldest-first) should be reset when a new
/// frame with `new_keyframe` arrives. Pure helper so `video_sender`'s delta-budget and
/// oldest-first shedding rules are directly unit-testable.
fn select_inflight_resets(
    in_flight: &[(bool, u64, Instant)],
    new_keyframe: bool,
    now: Instant,
    rtt: Duration,
    cwnd: Option<u64>,
) -> Vec<usize> {
    let limit = backlog_limit(cwnd);
    // Only count in-flight deltas: an un-cancelable keyframe shouldn't cause every
    // freshly sent delta behind it to be reset immediately.
    let mut delta_unacked: u64 =
        in_flight.iter().filter(|(kf, _, _)| !kf).map(|(_, bytes, _)| *bytes).sum();
    let stale_after = rtt + SUPERSEDE_SLACK;
    let backlog_age = min_backlog_age(rtt);
    let mut to_reset = Vec::new();
    for (idx, &(old_keyframe, bytes, sent_at)) in in_flight.iter().enumerate() {
        let backlogged = limit.is_some_and(|l| delta_unacked > l);
        if !supersedes(new_keyframe, old_keyframe, sent_at, now, stale_after, backlogged, backlog_age) {
            continue;
        }
        if !old_keyframe {
            delta_unacked = delta_unacked.saturating_sub(bytes);
        }
        to_reset.push(idx);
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
            let (rtt, cwnd) = path_rtt_cwnd(&conn);
            let now = Instant::now();
            let snapshot: Vec<(bool, u64, Instant)> =
                in_flight.iter().map(|f| (f.keyframe, f.bytes, f.sent_at)).collect();
            for idx in select_inflight_resets(&snapshot, frame.keyframe, now, rtt, cwnd) {
                let old = &mut in_flight[idx];
                if let Some(cancel) = old.cancel.take()
                    && cancel.send(()).is_ok()
                {
                    trace!(frame_id = old.frame_id, "resetting superseded video frame");
                    shared.video_dropped.fetch_add(1, Ordering::Relaxed);
                    shared.video_tx_inflight_reset.fetch_add(1, Ordering::Relaxed);
                }
            }
            in_flight.retain(|f| f.cancel.is_some());
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let keyframe = frame.keyframe;
            let frame_id = frame.frame_id;
            let bytes = frame.data.len() as u64;
            let task = tokio::spawn(send_frame(conn.clone(), frame, cancel_rx));
            in_flight.push(InFlight {
                keyframe,
                frame_id,
                bytes,
                sent_at: now,
                cancel: Some(cancel_tx),
                task,
            });
        }
    }
    trace!("video sender done");
}

/// Sends one frame; returns once the peer acknowledged it all, or on cancel/error.
async fn send_frame(conn: Connection, frame: EncodedFrame, mut cancel: oneshot::Receiver<()>) {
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
    let _ = stream.set_priority(VIDEO_PRIORITY);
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

    #[test]
    fn superseding_needs_a_late_frame_or_an_aged_backlog() {
        let t0 = Instant::now();
        let stale = Duration::from_millis(140);
        let min_age = Duration::from_millis(90);
        let fresh = t0 + Duration::from_millis(17);
        let aged = t0 + Duration::from_millis(95);
        let late = t0 + Duration::from_millis(141);
        // An unacknowledged delta that is still on time survives the next delta...
        assert!(!supersedes(false, false, t0, fresh, stale, false, min_age));
        // ...even if backlogged, a brand-new delta is not killed before `min_age`
        // so frames can still traverse the link and produce ACKs.
        assert!(!supersedes(false, false, t0, fresh, stale, true, min_age));
        // Once old enough, backlog shedding resets it; any late frame is always reset.
        assert!(supersedes(false, false, t0, aged, stale, true, min_age));
        assert!(!supersedes(false, false, t0, aged, stale, false, min_age));
        assert!(supersedes(false, false, t0, late, stale, false, min_age));
        // A delta never resets an in-flight keyframe; a keyframe resets anything.
        assert!(!supersedes(false, true, t0, late, stale, true, min_age));
        assert!(supersedes(true, true, t0, fresh, stale, false, min_age));
        assert!(supersedes(true, false, t0, fresh, stale, false, min_age));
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
        let with_kf = vec![
            (true, 120 * 1024, now - Duration::from_millis(120)),
            (false, 10 * 1024, now - Duration::from_millis(100)),
            (false, 10 * 1024, now - Duration::from_millis(20)),
        ];
        assert!(select_inflight_resets(&with_kf, false, now, rtt, Some(5_808)).is_empty());

        // True delta backlog (90 KiB across 3 deltas > 64 KiB limit): sheds oldest aged
        // delta (30 KiB -> remaining 60 KiB <= 64 KiB) and stops without resetting newer ones.
        let backlogged = vec![
            (false, 30 * 1024, now - Duration::from_millis(110)),
            (false, 30 * 1024, now - Duration::from_millis(95)),
            (false, 30 * 1024, now - Duration::from_millis(20)),
        ];
        assert_eq!(select_inflight_resets(&backlogged, false, now, rtt, Some(20_000)), vec![0]);

        // A new keyframe supersedes everything (including an older in-flight keyframe).
        assert_eq!(select_inflight_resets(&with_kf, true, now, rtt, Some(5_808)), vec![0, 1, 2]);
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
