//! Pure decision helpers for the controller and UI, kept free of I/O so they can be unit tested.

use std::time::Duration;

use call_net::ConnStats;
use call_video::{LinkSample, VideoCodec};

use crate::config::{SHARE_MAX_BITRATE_KBPS, SHARE_MIN_BITRATE_KBPS};

/// Hardware shares start no higher than this and ramp up on a clean link.
pub const HARDWARE_START_KBPS: u32 = 10_000;
/// Shares starting on a relayed path begin conservatively to avoid saturating the
/// relay's buffers on frame 0; the controller can still ramp up to `max_kbps`.
pub const RELAY_START_KBPS: u32 = 1_500;
/// Software shares use this default ceiling unless capped lower.
pub const SOFTWARE_MAX_KBPS: u32 = 6_000;

/// How long a fresh incoming connection has to send its `Hello`.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an outgoing or incoming call rings before giving up.
pub const RING_TIMEOUT: Duration = Duration::from_secs(60);
/// How long we try to restore a dropped call.
pub const RECONNECT_WINDOW: Duration = Duration::from_secs(30);

/// What the controller is doing, as far as an incoming call is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity<'a> {
    Idle,
    /// Ringing, dialing, or in a call with this peer (`None` while dialing before connect).
    Busy {
        peer_id: Option<&'a str>,
    },
    /// Waiting for `peer_id` to call back after a drop.
    AwaitingReconnect {
        peer_id: &'a str,
    },
    /// Not ready (still starting).
    Unavailable,
}

/// Inputs for deciding what to do with an incoming call once its `Hello` arrived.
#[derive(Debug, Clone, Copy)]
pub struct IncomingCtx<'a> {
    pub activity: Activity<'a>,
    pub peer_id: &'a str,
    pub peer_version: u16,
    pub our_version: u16,
    pub only_contacts: bool,
    pub is_contact: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncomingDecision {
    /// Show the Accept / Decline prompt.
    Ring,
    /// Same peer coming back after a drop: accept without asking.
    Resume,
    Decline(String),
}

pub fn decide_incoming(ctx: IncomingCtx<'_>) -> IncomingDecision {
    if ctx.peer_version != ctx.our_version {
        return IncomingDecision::Decline(format!(
            "incompatible app version (they use protocol v{}, we use v{})",
            ctx.peer_version, ctx.our_version
        ));
    }
    match ctx.activity {
        Activity::AwaitingReconnect { peer_id } if peer_id == ctx.peer_id => {
            IncomingDecision::Resume
        }
        // The peer redialed before we noticed the old connection died.
        Activity::Busy { peer_id: Some(p) } if p == ctx.peer_id => IncomingDecision::Resume,
        Activity::Busy { .. } | Activity::AwaitingReconnect { .. } => {
            IncomingDecision::Decline("busy in another call".into())
        }
        Activity::Unavailable => IncomingDecision::Decline("not ready yet".into()),
        Activity::Idle if ctx.only_contacts && !ctx.is_contact => {
            IncomingDecision::Decline("only accepting calls from contacts".into())
        }
        Activity::Idle => IncomingDecision::Ring,
    }
}

/// What to do when an established call's connection closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// Clean end (the peer said Bye, or we hung up).
    End,
    /// We dialed: redial until the window ends.
    Redial,
    /// They dialed: wait for them to call back.
    WaitForPeer,
}

pub fn on_close(got_bye: bool, we_are_caller: bool) -> CloseAction {
    match (got_bye, we_are_caller) {
        (true, _) => CloseAction::End,
        (false, true) => CloseAction::Redial,
        (false, false) => CloseAction::WaitForPeer,
    }
}

/// Link health since the previous stats poll. Counters are cumulative per
/// connection, so a reconnect resets them; saturating math keeps the deltas sane.
pub fn link_sample(prev: Option<&ConnStats>, cur: &ConnStats) -> LinkSample {
    let (lost, sent, dropped) = match prev {
        Some(p) => (
            cur.lost_packets.saturating_sub(p.lost_packets),
            cur.sent_packets.saturating_sub(p.sent_packets),
            cur.video_frames_dropped
                .saturating_sub(p.video_frames_dropped),
        ),
        None => (0, 0, 0),
    };
    LinkSample {
        rtt_ms: cur.rtt_ms,
        lost_delta: lost,
        sent_delta: sent,
        dropped_frames_delta: dropped,
    }
}

pub fn loss_pct(sample: &LinkSample) -> f32 {
    if sample.sent_delta == 0 {
        0.0
    } else {
        (sample.lost_delta as f32 / sample.sent_delta as f32 * 100.0).min(100.0)
    }
}

/// Bytes over an interval → kilobits per second.
/// The video's share of a `total_kbps` link budget when the share's audio (about
/// [`call_audio::SHARE_AUDIO_KBPS`]) rides along: what is left, but never less than half.
pub fn video_kbps(total_kbps: u32, with_audio: bool) -> u32 {
    if !with_audio {
        return total_kbps;
    }
    total_kbps
        .saturating_sub(call_audio::SHARE_AUDIO_KBPS)
        .max(total_kbps / 2)
}

pub fn kbps(bytes: u64, interval: Duration) -> u32 {
    let secs = interval.as_secs_f64();
    if secs <= 0.0 {
        return 0;
    }
    (bytes as f64 * 8.0 / 1000.0 / secs).round() as u32
}

/// Clean up a pasted ticket or id: strip whitespace (also inside, since chat apps
/// wrap long strings), surrounding quotes, backticks and angle brackets.
pub fn normalize_target(input: &str) -> Result<String, &'static str> {
    let trim_chars: &[char] = &['"', '\'', '`', '<', '>', '“', '”', '‘', '’'];
    let cleaned: String = input
        .trim()
        .trim_matches(trim_chars)
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '\u{200b}' | '\u{feff}'))
        .collect();
    let cleaned = cleaned.trim_matches(trim_chars).to_string();
    if cleaned.is_empty() {
        return Err("Paste an invite code first.");
    }
    if cleaned.len() < 16 {
        return Err("That invite code looks too short.");
    }
    Ok(cleaned)
}

/// A short, readable form of a public id for display.
pub fn short_id(id: &str) -> String {
    let n = id.chars().count();
    if n <= 12 {
        id.to_string()
    } else {
        let head: String = id.chars().take(6).collect();
        let tail: String = id.chars().skip(n - 4).collect();
        format!("{head}…{tail}")
    }
}

/// Pick the codec for a screen share: honor `preferred` when both sides support it,
/// otherwise pick the best common codec.
pub fn choose_share_codec(
    preferred: Option<VideoCodec>,
    ours: &[VideoCodec],
    theirs: &[VideoCodec],
) -> VideoCodec {
    if let Some(c) = preferred
        && ours.contains(&c)
        && theirs.contains(&c)
    {
        return c;
    }
    VideoCodec::best_common(ours, theirs)
}

/// Compute `(start_kbps, max_kbps)` for a screen share given hardware availability,
/// target dimensions/fps, codec, default base bitrate, optional manual ceiling, and
/// whether the call is currently on a relayed path.
#[allow(clippy::too_many_arguments)]
pub fn share_bitrate_bounds(
    hardware: bool,
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodec,
    base_kbps: u32,
    cap_kbps: Option<u32>,
    relayed: bool,
) -> (u32, u32) {
    let (start, max) = if hardware {
        let want = call_video::suggested_bitrate_kbps(width, height, fps, codec);
        match cap_kbps {
            Some(cap) => {
                let max = cap.clamp(SHARE_MIN_BITRATE_KBPS, SHARE_MAX_BITRATE_KBPS);
                let start = want.min(HARDWARE_START_KBPS).max(base_kbps).min(max);
                (start, max)
            }
            None => {
                let start = want.min(HARDWARE_START_KBPS).max(base_kbps);
                let max = (want.saturating_mul(3) / 2)
                    .clamp(8_000, SHARE_MAX_BITRATE_KBPS)
                    .max(start);
                (start, max)
            }
        }
    } else {
        match cap_kbps {
            Some(cap) => {
                let max = cap.clamp(SHARE_MIN_BITRATE_KBPS, SOFTWARE_MAX_KBPS);
                let start = base_kbps.min(max);
                (start, max)
            }
            None => (base_kbps, SOFTWARE_MAX_KBPS),
        }
    };
    let start = if relayed {
        start.min(RELAY_START_KBPS).min(max)
    } else {
        start
    };
    (start, max)
}

/// What an active screen share should do when the user changes share settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareUpdateAction {
    /// Video parameters and actual audio capture state already match.
    Noop,
    /// Video parameters are unchanged; start (`true`) or stop (`false`) share audio live.
    ToggleAudio(bool),
    /// Video parameters (source, resolution, fps, codec, bitrate) changed; restart share.
    Restart,
}

/// Decide how to apply updated share settings to an active share.
/// Compares against *actual* audio capture state (`audio_capturing`) so a failed
/// initial audio capture can be retried without restarting video.
pub fn decide_share_update(
    same_video_params: bool,
    audio_capturing: bool,
    want_audio: bool,
) -> ShareUpdateAction {
    if !same_video_params {
        ShareUpdateAction::Restart
    } else if audio_capturing != want_audio {
        ShareUpdateAction::ToggleAudio(want_audio)
    } else {
        ShareUpdateAction::Noop
    }
}

/// State transition for toggling deafen. Deafening also mutes the microphone and
/// remembers whether it was already muted; undeafening restores that mute state.
/// Returns `(deafened, muted, muted_before_deafen)`.
pub fn deafen_transition(
    was_deafened: bool,
    was_muted: bool,
    muted_before_deafen: bool,
    want_deafen: bool,
) -> (bool, bool, bool) {
    if want_deafen == was_deafened {
        return (was_deafened, was_muted, muted_before_deafen);
    }
    if want_deafen {
        (true, true, was_muted)
    } else {
        (false, muted_before_deafen, false)
    }
}

/// Call timer text: `m:ss`, or `h:mm:ss` after an hour.
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(activity: Activity<'a>) -> IncomingCtx<'a> {
        IncomingCtx {
            activity,
            peer_id: "peer",
            peer_version: 1,
            our_version: 1,
            only_contacts: false,
            is_contact: false,
        }
    }

    #[test]
    fn incoming_rings_when_idle() {
        assert_eq!(decide_incoming(ctx(Activity::Idle)), IncomingDecision::Ring);
    }

    #[test]
    fn incoming_version_mismatch_declines() {
        let mut c = ctx(Activity::Idle);
        c.peer_version = 2;
        assert!(
            matches!(decide_incoming(c), IncomingDecision::Decline(r) if r.contains("version"))
        );
        // Even a reconnecting peer must match versions.
        let mut c = ctx(Activity::AwaitingReconnect { peer_id: "peer" });
        c.peer_version = 2;
        assert!(matches!(decide_incoming(c), IncomingDecision::Decline(_)));
    }

    #[test]
    fn incoming_busy_declines_other_peers() {
        let c = ctx(Activity::Busy {
            peer_id: Some("someone-else"),
        });
        assert!(matches!(decide_incoming(c), IncomingDecision::Decline(r) if r.contains("busy")));
        let c = ctx(Activity::Busy { peer_id: None });
        assert!(matches!(decide_incoming(c), IncomingDecision::Decline(_)));
        let c = ctx(Activity::AwaitingReconnect {
            peer_id: "someone-else",
        });
        assert!(matches!(decide_incoming(c), IncomingDecision::Decline(_)));
        let c = ctx(Activity::Unavailable);
        assert!(matches!(decide_incoming(c), IncomingDecision::Decline(_)));
    }

    #[test]
    fn incoming_same_peer_resumes() {
        assert_eq!(
            decide_incoming(ctx(Activity::AwaitingReconnect { peer_id: "peer" })),
            IncomingDecision::Resume
        );
        assert_eq!(
            decide_incoming(ctx(Activity::Busy {
                peer_id: Some("peer")
            })),
            IncomingDecision::Resume
        );
    }

    #[test]
    fn incoming_contacts_only() {
        let mut c = ctx(Activity::Idle);
        c.only_contacts = true;
        assert!(
            matches!(decide_incoming(c), IncomingDecision::Decline(r) if r.contains("contacts"))
        );
        c.is_contact = true;
        assert_eq!(decide_incoming(c), IncomingDecision::Ring);
    }

    #[test]
    fn close_actions() {
        assert_eq!(on_close(true, true), CloseAction::End);
        assert_eq!(on_close(true, false), CloseAction::End);
        assert_eq!(on_close(false, true), CloseAction::Redial);
        assert_eq!(on_close(false, false), CloseAction::WaitForPeer);
    }

    #[test]
    fn link_sample_deltas() {
        let a = ConnStats {
            lost_packets: 5,
            sent_packets: 100,
            video_frames_dropped: 1,
            ..Default::default()
        };
        let b = ConnStats {
            rtt_ms: 40,
            lost_packets: 7,
            sent_packets: 150,
            video_frames_dropped: 4,
            ..Default::default()
        };
        let s = link_sample(Some(&a), &b);
        assert_eq!(
            (s.rtt_ms, s.lost_delta, s.sent_delta, s.dropped_frames_delta),
            (40, 2, 50, 3)
        );
        assert!((loss_pct(&s) - 4.0).abs() < 1e-4);
        // Counters reset (new connection): no underflow.
        let s = link_sample(Some(&b), &a);
        assert_eq!((s.lost_delta, s.sent_delta), (0, 0));
        assert_eq!(loss_pct(&s), 0.0);
        let s = link_sample(None, &b);
        assert_eq!(s.sent_delta, 0);
    }

    #[test]
    fn kbps_math() {
        assert_eq!(kbps(125_000, Duration::from_secs(1)), 1000);
        assert_eq!(kbps(125_000, Duration::from_millis(500)), 2000);
        assert_eq!(kbps(1, Duration::ZERO), 0);
    }

    #[test]
    fn normalize_trims_pasted_tickets() {
        let t = "endpointabcdefghijklmnopqrstuvwxyz0123456789";
        assert_eq!(normalize_target(&format!("  {t}\n")).unwrap(), t);
        assert_eq!(normalize_target(&format!("\"{t}\"")).unwrap(), t);
        assert_eq!(normalize_target(&format!("`{t}`")).unwrap(), t);
        assert_eq!(normalize_target(&format!("“{t}”")).unwrap(), t);
        // Line-wrapped by a chat app.
        assert_eq!(
            normalize_target(&format!("{}\n{}", &t[..20], &t[20..])).unwrap(),
            t
        );
        assert_eq!(normalize_target(&format!("\u{200b}{t}")).unwrap(), t);
        assert!(normalize_target("   ").is_err());
        assert!(normalize_target("abc").is_err());
    }

    #[test]
    fn short_ids() {
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id("0123456789abcdef"), "012345…cdef");
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(Duration::from_secs(0)), "0:00");
        assert_eq!(format_duration(Duration::from_secs(75)), "1:15");
        assert_eq!(format_duration(Duration::from_secs(3600 + 62)), "1:01:02");
    }

    #[test]
    fn shared_audio_is_budgeted_out_of_video() {
        let audio = call_audio::SHARE_AUDIO_KBPS;
        assert_eq!(video_kbps(2500, false), 2500);
        assert_eq!(video_kbps(2500, true), 2500 - audio);
        // On a starved link video keeps half rather than vanishing.
        assert_eq!(video_kbps(200, true), 100);
    }

    #[test]
    fn codec_preference_honored_when_supported() {
        let ours = [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264];
        let theirs = [VideoCodec::Hevc, VideoCodec::H264];
        assert_eq!(choose_share_codec(None, &ours, &theirs), VideoCodec::Hevc);
        assert_eq!(
            choose_share_codec(Some(VideoCodec::H264), &ours, &theirs),
            VideoCodec::H264
        );
        // Preferred codec not supported by peer → falls back to best common.
        assert_eq!(
            choose_share_codec(Some(VideoCodec::Av1), &ours, &theirs),
            VideoCodec::Hevc
        );
    }

    #[test]
    fn bitrate_bounds_respect_manual_cap_and_relay() {
        // Hardware auto vs capped.
        let (start, max) =
            share_bitrate_bounds(true, 1920, 1080, 60, VideoCodec::Hevc, 2500, None, false);
        assert!(start >= 2500 && (8_000..=SHARE_MAX_BITRATE_KBPS).contains(&max));
        let (start_cap, max_cap) = share_bitrate_bounds(
            true,
            1920,
            1080,
            60,
            VideoCodec::Hevc,
            2500,
            Some(4_000),
            false,
        );
        assert_eq!(max_cap, 4_000);
        assert!(start_cap <= 4_000);
        // Relayed path starts conservatively while keeping the full ceiling for ramp-up/direct upgrade.
        let (relay_start, relay_max) =
            share_bitrate_bounds(true, 1920, 1080, 60, VideoCodec::Hevc, 2500, None, true);
        assert_eq!(relay_start, RELAY_START_KBPS);
        assert_eq!(relay_max, max);
        // Relayed path still respects a lower manual cap.
        let (relay_low_start, relay_low_max) = share_bitrate_bounds(
            true,
            1920,
            1080,
            60,
            VideoCodec::Hevc,
            2500,
            Some(1_000),
            true,
        );
        assert_eq!((relay_low_start, relay_low_max), (1_000, 1_000));
        // Software cap below 6 Mbps.
        let (sw_start, sw_max) = share_bitrate_bounds(
            false,
            1920,
            1080,
            30,
            VideoCodec::H264,
            2500,
            Some(1_500),
            false,
        );
        assert_eq!((sw_start, sw_max), (1_500, 1_500));
        // Software cap above 6 Mbps clamps to software max.
        let (_, sw_high) = share_bitrate_bounds(
            false,
            1920,
            1080,
            30,
            VideoCodec::H264,
            2500,
            Some(25_000),
            false,
        );
        assert_eq!(sw_high, SOFTWARE_MAX_KBPS);
    }

    #[test]
    fn deafen_restores_prior_mute_state() {
        // Unmuted → deafen → mutes, remembers false → undeafen → unmuted.
        let (d, m, prev) = deafen_transition(false, false, false, true);
        assert_eq!((d, m, prev), (true, true, false));
        let (d, m, prev) = deafen_transition(d, m, prev, false);
        assert_eq!((d, m, prev), (false, false, false));

        // Already muted → deafen → stays muted, remembers true → undeafen → stays muted.
        let (d, m, prev) = deafen_transition(false, true, false, true);
        assert_eq!((d, m, prev), (true, true, true));
        let (d, m, prev) = deafen_transition(d, m, prev, false);
        assert_eq!((d, m, prev), (false, true, false));
    }

    #[test]
    fn share_update_retries_failed_audio_without_restarting_video() {
        // Initial audio capture failed (audio_capturing=false) while user wanted audio;
        // clicking "Sound off" requests want_audio=true again → must retry live.
        assert_eq!(
            decide_share_update(true, false, true),
            ShareUpdateAction::ToggleAudio(true)
        );
        // Active audio turned off → stop audio live.
        assert_eq!(
            decide_share_update(true, true, false),
            ShareUpdateAction::ToggleAudio(false)
        );
        // Already capturing and still wanted → noop.
        assert_eq!(
            decide_share_update(true, true, true),
            ShareUpdateAction::Noop
        );
        // Any video parameter changed → restart.
        assert_eq!(
            decide_share_update(false, true, true),
            ShareUpdateAction::Restart
        );
    }
}
