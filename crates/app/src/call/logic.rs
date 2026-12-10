//! Pure decision helpers for the controller and UI, kept free of I/O so they can be unit tested.

use std::time::Duration;

use call_net::ConnStats;
use call_proto::{MAX_ROOM_SIZE, MAX_ROSTER_MEMBERS, PeerMember, RoomId};
use call_video::{LinkSample, VideoCodec};

use super::{PeerStatus, Phase};
use crate::config::{SHARE_MAX_BITRATE_KBPS, SHARE_MIN_BITRATE_KBPS};

/// Shares starting on a relayed path begin below the ceiling so frame 0 doesn't fill
/// the relay's buffers; the controller then ramps up to `max_kbps`. On a direct path
/// a share starts at its ceiling: at most [`SHARE_MAX_BITRATE_KBPS`], which any direct
/// link carries.
pub const RELAY_START_KBPS: u32 = 1_000;
/// The automatic ceiling never goes below this, even for small, slow shares.
pub const AUTO_MIN_MAX_KBPS: u32 = 800;

/// How long a fresh incoming connection has to send its `Hello`.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an outgoing or incoming call rings before giving up.
pub const RING_TIMEOUT: Duration = Duration::from_secs(60);
/// How long we try to restore a dropped call.
pub const RECONNECT_WINDOW: Duration = Duration::from_secs(30);
/// How long after the lower id should have dialed the higher one dials itself, in case
/// the other side can't (see [`mesh_dial_delay`]).
pub const MESH_FALLBACK: Duration = Duration::from_secs(5);
/// How long someone who left stays out of the roster: others may still list them.
pub const LEFT_PEER_TTL: Duration = Duration::from_secs(30);

/// Longest name shown for a peer, in characters.
pub const MAX_NAME_CHARS: usize = 64;
/// Longest ticket accepted from a peer. Ours are a few hundred characters.
pub const MAX_TICKET_LEN: usize = 2048;

/// What the controller is doing, as far as an incoming call is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle,
    /// Dialing someone, or someone else is ringing here.
    Busy,
    /// In a call, connected or reconnecting.
    InRoom {
        room_id: RoomId,
        /// The caller is one of the people in it already (in any state).
        is_member: bool,
        /// The caller recently left or was declined in this room (`left_peers` tombstone).
        was_left: bool,
        /// People in it, ourselves and those still connecting included.
        size: usize,
    },
    /// Not ready (still starting).
    Unavailable,
}

/// Inputs for deciding what to do with an incoming call once its `Hello` arrived.
#[derive(Debug, Clone, Copy)]
pub struct IncomingCtx {
    pub activity: Activity,
    pub peer_version: u16,
    pub our_version: u16,
    pub only_contacts: bool,
    pub is_contact: bool,
    /// The room the caller is in, if any.
    pub room_id: Option<RoomId>,
    /// The caller takes us to be in that room already.
    pub rejoin: bool,
    /// The room we last left.
    pub left_room: Option<RoomId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncomingDecision {
    /// Show the Accept / Decline prompt.
    Ring,
    /// Someone in our room let them in: connect without asking.
    JoinMesh,
    /// Someone calls us while we are in a call: ask whether to let them in.
    JoinRequest,
    /// Someone in our room (re)connecting: accept without asking.
    Resume,
    Decline(String),
}

/// Decline reasons shown to the caller.
const BUSY: &str = "busy in another call";
const FULL: &str = "the call is full";
const CONTACTS_ONLY: &str = "only accepting calls from contacts";
const CALL_OVER: &str = "the call is over";

pub fn decide_incoming(ctx: IncomingCtx) -> IncomingDecision {
    if ctx.peer_version != ctx.our_version {
        return IncomingDecision::Decline(format!(
            "incompatible app version (they use protocol v{}, we use v{})",
            ctx.peer_version, ctx.our_version
        ));
    }
    let decline = |reason: &str| IncomingDecision::Decline(reason.into());
    let stranger = ctx.only_contacts && !ctx.is_contact;
    match ctx.activity {
        Activity::Unavailable => decline("not ready yet"),
        Activity::Busy => decline(BUSY),
        Activity::InRoom {
            room_id,
            is_member,
            was_left,
            size,
        } => match ctx.room_id {
            // They are in another call and want us there: two calls can't merge.
            Some(theirs) if theirs != room_id => decline(BUSY),
            // Also when the old connection still looks alive here, or their app was
            // restarted and forgot the room.
            _ if is_member => IncomingDecision::Resume,
            // Someone who recently left cannot silently re-enter via `JoinMesh`; require
            // explicit approval (and respect contacts-only) unless re-invited by us.
            Some(_) if was_left => {
                if stranger {
                    decline(CONTACTS_ONLY)
                } else if size >= MAX_ROOM_SIZE {
                    decline(FULL)
                } else {
                    IncomingDecision::JoinRequest
                }
            }
            // The room id is proof that a member let them in.
            Some(_) if size >= MAX_ROOM_SIZE => decline(FULL),
            Some(_) => IncomingDecision::JoinMesh,
            None if stranger => decline(CONTACTS_ONLY),
            None if size >= MAX_ROOM_SIZE => decline(FULL),
            None => IncomingDecision::JoinRequest,
        },
        // They didn't hear us leave: don't ring for a call we just ended.
        Activity::Idle if ctx.rejoin && ctx.room_id.is_some() && ctx.room_id == ctx.left_room => {
            decline(CALL_OVER)
        }
        Activity::Idle if stranger => decline(CONTACTS_ONLY),
        Activity::Idle => IncomingDecision::Ring,
    }
}

/// Which side of a pair in the same room dials the other, so that only one does: the
/// one with the lower id.
pub fn should_dial_mesh_peer(my_id: &str, peer_id: &str) -> bool {
    my_id < peer_id
}

/// When to dial someone who just appeared in our room. The higher id waits a little and
/// then dials too: the other side may not know about us, or still hold us for gone.
pub fn mesh_dial_delay(my_id: &str, peer_id: &str) -> Duration {
    if should_dial_mesh_peer(my_id, peer_id) {
        Duration::ZERO
    } else {
        MESH_FALLBACK
    }
}

/// Both sides dialed each other at once. Whether to keep our connection and refuse
/// theirs: only if ours got as far as our `Hello` and we are the side that dials. The
/// other side then decides the opposite, so exactly one connection survives.
pub fn keep_own_dial(my_id: &str, peer_id: &str, hello_sent: bool) -> bool {
    hello_sent && should_dial_mesh_peer(my_id, peer_id)
}

/// A peer-supplied name, safe to show: no control, BiDi override, zero-width, or
/// line/paragraph separator characters; bounded length.
pub fn clean_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{200B}'..='\u{200F}'
                        | '\u{2028}'
                        | '\u{2029}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2060}'..='\u{206F}'
                        | '\u{FEFF}'
                )
        })
        .collect();
    name.trim().chars().take(MAX_NAME_CHARS).collect()
}

/// Whether `reason` from a peer's `Control::Decline` during mesh connect is transient
/// (e.g. they haven't processed their own `Hello` yet and are still in `Ringing`).
pub fn is_transient_mesh_decline(reason: &str) -> bool {
    matches!(reason, BUSY | "not ready yet")
}

/// Normalize a peer's announced decoder list: unique entries in preference order,
/// always including H.264, bounded to `VideoCodec::PREFERENCE.len()` (3 items).
pub fn normalize_decoders(codecs: &[VideoCodec]) -> Vec<VideoCodec> {
    VideoCodec::PREFERENCE
        .into_iter()
        .filter(|c| *c == VideoCodec::H264 || codecs.contains(c))
        .collect()
}

/// Whether `id` is a canonical, valid peer endpoint ID (not a ticket or arbitrary bytes).
pub fn is_valid_peer_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_TICKET_LEN
        && id.bytes().all(|b| b.is_ascii_alphanumeric())
        && call_net::target_id(id).ok().as_deref() == Some(id)
}

/// A peer-supplied ticket, dropped unless it is a valid `EndpointTicket` for `peer_id`
/// with safe addresses (trusted relays, bounded IPs, no loopback/link-local unless `allow_local`).
/// Bare peer IDs return `None` so they never occupy `p.ticket` and block a real ticket upgrade.
pub fn clean_ticket_for(peer_id: &str, ticket: Option<String>, allow_local: bool) -> Option<String> {
    let t = clean_ticket(ticket)?;
    call_net::sanitize_peer_ticket(&t, peer_id, allow_local)
}

/// A peer-supplied ticket, dropped unless it could be one.
pub fn clean_ticket(ticket: Option<String>) -> Option<String> {
    ticket.filter(|t| {
        !t.is_empty() && t.len() <= MAX_TICKET_LEN && t.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// The people in a received roster we still have to connect to: not us, nobody we
/// already have (`known`, in any state) or who just left, only valid endpoint IDs,
/// and no more than fit in the room. Names and tickets come out cleaned (with tickets
/// cryptographically verified to match each member's `id`).
pub fn reconcile_roster(
    my_id: &str,
    known: &[&str],
    left: &[&str],
    members: &[PeerMember],
    allow_local: bool,
) -> Vec<PeerMember> {
    let room_left = (MAX_ROOM_SIZE - 1).saturating_sub(known.len());
    let mut new: Vec<PeerMember> = Vec::new();
    for m in members.iter().take(MAX_ROSTER_MEMBERS) {
        let id = m.id.as_str();
        if new.len() >= room_left {
            break;
        }
        if !is_valid_peer_id(id)
            || id == my_id
            || known.contains(&id)
            || left.contains(&id)
            || new.iter().any(|n| n.id == id)
        {
            continue;
        }
        new.push(PeerMember {
            id: m.id.clone(),
            ticket: clean_ticket_for(id, m.ticket.clone(), allow_local),
            display_name: clean_name(&m.display_name),
        });
    }
    new
}

/// Which screen share to watch, given who shares (in the order they started): stay with
/// the current one, else the first.
pub fn choose_watched_share(current: Option<&str>, sharers: &[&str]) -> Option<String> {
    current
        .filter(|c| sharers.contains(c))
        .or_else(|| sharers.first().copied())
        .map(str::to_string)
}

/// The app-wide phase while in a room. One live connection is enough to be in a call;
/// the room as a whole reconnects when only dropped connections are left.
pub fn room_phase(statuses: &[PeerStatus]) -> Phase {
    let deadline = statuses.iter().filter_map(|s| match s {
        PeerStatus::Reconnecting { deadline } => Some(*deadline),
        _ => None,
    });
    match deadline.max() {
        Some(deadline) if !statuses.contains(&PeerStatus::Connected) => {
            Phase::Reconnecting { deadline }
        }
        _ => Phase::InCall,
    }
}

/// "Bob", "Bob, Carol", "Bob, Carol +2": as many names as `max`, then a count.
pub fn join_names<S: AsRef<str>>(names: &[S], max: usize) -> String {
    let shown: Vec<&str> = names.iter().take(max.max(1)).map(AsRef::as_ref).collect();
    let mut text = shown.join(", ");
    if names.len() > shown.len() {
        text.push_str(&format!(" +{}", names.len() - shown.len()));
    }
    text
}

/// What to do when the connection to someone in our room closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// Clean end: they said Bye.
    End,
    /// Our side dials (see [`should_dial_mesh_peer`]): redial until the window ends.
    Redial,
    /// Their side dials: wait for them to call back.
    WaitForPeer,
}

pub fn on_close(got_bye: bool, we_dial: bool) -> CloseAction {
    match (got_bye, we_dial) {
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

/// One sample for the whole audience of a share, which is encoded once for everybody:
/// the worst of each measure, so it adapts to the weakest link. `None` when nobody
/// watches (nothing to adapt to).
pub fn aggregate_link_sample(watchers: &[LinkSample]) -> Option<LinkSample> {
    let ratio = |s: &LinkSample| match s.sent_delta {
        0 => 0.0,
        sent => s.lost_delta as f64 / sent as f64,
    };
    let lossiest = watchers
        .iter()
        .max_by(|a, b| ratio(a).total_cmp(&ratio(b)))?;
    Some(LinkSample {
        rtt_ms: watchers.iter().map(|s| s.rtt_ms).max()?,
        lost_delta: lossiest.lost_delta,
        sent_delta: lossiest.sent_delta,
        dropped_frames_delta: watchers.iter().map(|s| s.dropped_frames_delta).max()?,
    })
}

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

/// Bytes over an interval → kilobits per second.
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

/// Pick the codec for a screen share, which is encoded once for everyone in the call:
/// honor `preferred` when we can encode it and every one of `peers` can decode it,
/// otherwise the best codec common to all.
pub fn choose_group_share_codec(
    preferred: Option<VideoCodec>,
    ours: &[VideoCodec],
    peers: &[&[VideoCodec]],
) -> VideoCodec {
    if let Some(c) = preferred
        && ours.contains(&c)
        && peers.iter().all(|p| p.contains(&c))
    {
        return c;
    }
    VideoCodec::best_common_all(ours, peers)
}

/// Compute `(start_kbps, max_kbps)` for a screen share (video and its sound together)
/// given hardware availability, target dimensions/fps, codec, optional manual ceiling,
/// and whether the call is currently on a relayed path.
///
/// Every ceiling stays within [`SHARE_MAX_BITRATE_KBPS`], the share's slice of the
/// call's 1.5 Mbps cap. Automatic mode asks for 1.5× what a busy scene needs at this
/// size, so small, slow shares don't spend bandwidth they can't use.
pub fn share_bitrate_bounds(
    hardware: bool,
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodec,
    cap_kbps: Option<u32>,
    relayed: bool,
) -> (u32, u32) {
    // The software fallback only encodes H.264.
    let codec = if hardware { codec } else { VideoCodec::H264 };
    let max = match cap_kbps {
        Some(cap) => cap.clamp(SHARE_MIN_BITRATE_KBPS, SHARE_MAX_BITRATE_KBPS),
        None => (call_video::suggested_bitrate_kbps(width, height, fps, codec).saturating_mul(3) / 2)
            .clamp(AUTO_MIN_MAX_KBPS, SHARE_MAX_BITRATE_KBPS),
    };
    let start = if relayed { max.min(RELAY_START_KBPS) } else { max };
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

    const ROOM: RoomId = [7; 16];
    const OTHER_ROOM: RoomId = [8; 16];

    fn ctx(activity: Activity) -> IncomingCtx {
        IncomingCtx {
            activity,
            peer_version: 1,
            our_version: 1,
            only_contacts: false,
            is_contact: false,
            room_id: None,
            rejoin: false,
            left_room: None,
        }
    }

    /// In `ROOM` with `size` people, the caller being one of them if `is_member`.
    fn in_room(is_member: bool, size: usize) -> Activity {
        Activity::InRoom {
            room_id: ROOM,
            is_member,
            was_left: false,
            size,
        }
    }

    fn declines_with(c: IncomingCtx, text: &str) -> bool {
        matches!(decide_incoming(c), IncomingDecision::Decline(r) if r.contains(text))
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
        // Even someone reconnecting, or let in by the others, must match versions.
        for activity in [in_room(true, 2), in_room(false, 2)] {
            let mut c = ctx(activity);
            c.room_id = Some(ROOM);
            c.rejoin = true;
            c.peer_version = 2;
            assert!(declines_with(c, "version"));
        }
    }

    #[test]
    fn incoming_declined_while_dialing_ringing_or_starting() {
        assert!(declines_with(ctx(Activity::Busy), "busy"));
        let invite = IncomingCtx {
            room_id: Some(ROOM),
            ..ctx(Activity::Busy)
        };
        assert!(declines_with(invite, "busy"));
        assert!(declines_with(ctx(Activity::Unavailable), "not ready"));
    }

    #[test]
    fn incoming_member_resumes() {
        let rejoin = IncomingCtx {
            room_id: Some(ROOM),
            rejoin: true,
            ..ctx(in_room(true, 2))
        };
        assert_eq!(decide_incoming(rejoin), IncomingDecision::Resume);
        // Their app was restarted and calls as if for the first time.
        assert_eq!(
            decide_incoming(ctx(in_room(true, 2))),
            IncomingDecision::Resume
        );
        // A full room doesn't keep out someone who is in it, contact or not.
        let full = IncomingCtx {
            only_contacts: true,
            ..ctx(in_room(true, MAX_ROOM_SIZE))
        };
        assert_eq!(decide_incoming(full), IncomingDecision::Resume);
    }

    #[test]
    fn incoming_with_our_room_id_joins_the_mesh() {
        let c = IncomingCtx {
            room_id: Some(ROOM),
            rejoin: true,
            // Someone in the room let them in, so our own filter doesn't apply.
            only_contacts: true,
            ..ctx(in_room(false, MAX_ROOM_SIZE - 1))
        };
        assert_eq!(decide_incoming(c), IncomingDecision::JoinMesh);
        let full = IncomingCtx {
            activity: in_room(false, MAX_ROOM_SIZE),
            ..c
        };
        assert!(declines_with(full, "full"));
    }

    #[test]
    fn incoming_from_recently_left_peer_cannot_silently_join_mesh() {
        let mut c = IncomingCtx {
            room_id: Some(ROOM),
            rejoin: true,
            activity: Activity::InRoom {
                room_id: ROOM,
                is_member: false,
                was_left: true,
                size: 2,
            },
            ..ctx(in_room(false, 2))
        };
        assert_eq!(decide_incoming(c), IncomingDecision::JoinRequest);
        c.only_contacts = true;
        assert!(declines_with(c, "contacts"));
        c.is_contact = true;
        assert_eq!(decide_incoming(c), IncomingDecision::JoinRequest);
    }

    #[test]
    fn incoming_while_in_a_call_asks_to_join() {
        let c = ctx(in_room(false, 2));
        assert_eq!(decide_incoming(c), IncomingDecision::JoinRequest);
        assert_eq!(
            decide_incoming(ctx(in_room(false, MAX_ROOM_SIZE - 1))),
            IncomingDecision::JoinRequest
        );
        assert!(declines_with(ctx(in_room(false, MAX_ROOM_SIZE)), "full"));
        let stranger = IncomingCtx {
            only_contacts: true,
            ..c
        };
        assert!(declines_with(stranger, "contacts"));
        let contact = IncomingCtx {
            is_contact: true,
            ..stranger
        };
        assert_eq!(decide_incoming(contact), IncomingDecision::JoinRequest);
    }

    #[test]
    fn incoming_from_another_room_is_busy() {
        for is_member in [false, true] {
            let c = IncomingCtx {
                room_id: Some(OTHER_ROOM),
                ..ctx(in_room(is_member, 2))
            };
            assert!(declines_with(c, "busy"));
        }
    }

    #[test]
    fn incoming_for_a_room_we_left_does_not_ring() {
        let c = IncomingCtx {
            room_id: Some(ROOM),
            rejoin: true,
            left_room: Some(ROOM),
            ..ctx(Activity::Idle)
        };
        assert!(declines_with(c, "over"));
        // Being invited back does ring.
        let invite = IncomingCtx { rejoin: false, ..c };
        assert_eq!(decide_incoming(invite), IncomingDecision::Ring);
        // So does a call we can't have left (our app was restarted).
        let restarted = IncomingCtx {
            left_room: None,
            ..c
        };
        assert_eq!(decide_incoming(restarted), IncomingDecision::Ring);
        let plain = IncomingCtx {
            rejoin: true,
            ..ctx(Activity::Idle)
        };
        assert_eq!(decide_incoming(plain), IncomingDecision::Ring);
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
    fn exactly_one_side_of_a_pair_dials() {
        assert!(should_dial_mesh_peer("a", "b"));
        assert!(!should_dial_mesh_peer("b", "a"));
        assert!(!should_dial_mesh_peer("a", "a"));
        assert_eq!(mesh_dial_delay("a", "b"), Duration::ZERO);
        assert_eq!(mesh_dial_delay("b", "a"), MESH_FALLBACK);
    }

    #[test]
    fn glare_keeps_exactly_one_connection() {
        // Both said hello on their own connection: the lower id's survives on both sides.
        assert!(keep_own_dial("a", "b", true));
        assert!(!keep_own_dial("b", "a", true));
        // Ours isn't up yet: take theirs, whoever is lower.
        assert!(!keep_own_dial("a", "b", false));
        assert!(!keep_own_dial("b", "a", false));
    }

    async fn test_node_id_and_ticket(seed: u8) -> (String, String) {
        let node = call_net::Node::bind_local(Some([seed; 32])).await.unwrap();
        let id = node.id();
        let ticket = node.ticket().await.unwrap();
        node.shutdown().await;
        (id, ticket)
    }

    fn member_with(id: &str, ticket: Option<String>, name: &str) -> PeerMember {
        PeerMember {
            id: id.into(),
            ticket,
            display_name: name.into(),
        }
    }

    fn ids(members: &[PeerMember]) -> Vec<&str> {
        members.iter().map(|m| m.id.as_str()).collect()
    }

    #[tokio::test]
    async fn roster_yields_only_new_people() {
        let (me, _) = test_node_id_and_ticket(1).await;
        let (a, ta) = test_node_id_and_ticket(2).await;
        let (b, tb) = test_node_id_and_ticket(3).await;
        let (gone, tg) = test_node_id_and_ticket(4).await;
        let (c, tc) = test_node_id_and_ticket(5).await;
        let members = [
            member_with(&me, None, "Me"),
            member_with(&a, Some(ta), "A"),
            member_with(&b, Some(tb.clone()), "B"),
            member_with(&gone, Some(tg), "Gone"),
            member_with(&c, Some(tc.clone()), "C"),
            member_with(&b, Some(tb.clone()), "B dup"),
        ];
        let new = reconcile_roster(&me, &[&a], &[&gone], &members, true);
        assert_eq!(
            new,
            vec![
                member_with(&b, Some(tb), "B"),
                member_with(&c, Some(tc), "C"),
            ]
        );
        assert!(reconcile_roster(&me, &[&a, &b, &c], &[&gone], &members, true).is_empty());
        assert!(reconcile_roster(&me, &[], &[], &[], true).is_empty());
        // Once the tombstone expired they can come back.
        assert_eq!(
            ids(&reconcile_roster(&me, &[&a, &b, &c], &[], &members, true)),
            [gone.as_str()]
        );
    }

    #[tokio::test]
    async fn roster_is_bounded_by_the_room() {
        let (me, _) = test_node_id_and_ticket(10).await;
        let mut many = Vec::new();
        for seed in 11..25u8 {
            let (id, ticket) = test_node_id_and_ticket(seed).await;
            many.push(member_with(&id, Some(ticket), &format!("P{seed}")));
        }
        assert_eq!(
            reconcile_roster(&me, &[], &[], &many, true).len(),
            MAX_ROOM_SIZE - 1
        );
        let known: Vec<String> = (0..MAX_ROOM_SIZE - 2).map(|i| format!("k{i}")).collect();
        let known: Vec<&str> = known.iter().map(String::as_str).collect();
        assert_eq!(
            ids(&reconcile_roster(&me, &known, &[], &many, true)),
            [many[0].id.as_str()]
        );
        let full = [known.as_slice(), &["x"]].concat();
        assert!(reconcile_roster(&me, &full, &[], &many, true).is_empty());
    }

    #[tokio::test]
    async fn roster_names_ids_and_tickets_are_verified_and_cleaned() {
        let (me, _) = test_node_id_and_ticket(30).await;
        let (alice, alice_ticket) = test_node_id_and_ticket(31).await;
        let (eve, eve_ticket) = test_node_id_and_ticket(32).await;

        // Valid member ID with oversized ticket and control-char name: ticket dropped, name cleaned.
        let hostile = PeerMember {
            id: alice.clone(),
            ticket: Some("x".repeat(MAX_TICKET_LEN + 1)),
            display_name: format!(" \u{7}{}\n", "é".repeat(500)),
        };
        let new = reconcile_roster(&me, &[], &[], &[hostile], true);
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].ticket, None);
        assert_eq!(new[0].display_name, "é".repeat(MAX_NAME_CHARS));

        // Spoofed ticket: Eve's ticket attached to Alice's ID must be dropped!
        let spoofed = PeerMember {
            id: alice.clone(),
            ticket: Some(eve_ticket.clone()),
            display_name: "Alice".into(),
        };
        let new = reconcile_roster(&me, &[], &[], &[spoofed], true);
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].id, alice);
        assert_eq!(new[0].ticket, None);

        // Matching local ticket is kept when allow_local=true, dropped when allow_local=false.
        assert_eq!(
            clean_ticket_for(&alice, Some(alice_ticket.clone()), true),
            Some(alice_ticket.clone())
        );
        assert_eq!(clean_ticket_for(&alice, Some(alice_ticket.clone()), false), None);
        assert_eq!(clean_ticket_for(&alice, Some(eve_ticket), true), None);
        // Bare IDs are not tickets (so they don't occupy `p.ticket` and block ticket upgrades).
        assert_eq!(clean_ticket_for(&alice, Some(alice.clone()), true), None);
        assert_eq!(clean_ticket_for(&alice, Some(eve), true), None);

        // Invalid / non-canonical / ticket-as-id / oversized member IDs are rejected.
        let bad_ids = [
            member_with("", None, "Empty"),
            member_with("not-a-valid-endpoint-id", None, "Bad"),
            member_with(&alice_ticket, None, "TicketAsId"),
            member_with(&"a".repeat(10_000), None, "Huge"),
        ];
        assert!(reconcile_roster(&me, &[], &[], &bad_ids, true).is_empty());

        assert_eq!(clean_name(" \t "), "");
        assert_eq!(clean_name("Ana\r\nMaria"), "AnaMaria");
        assert_eq!(clean_name("A\u{202E}lice\u{200B}\u{FEFF}\u{2028}B"), "AliceB");
        assert_eq!(clean_ticket(Some("endpointab12".into())), Some("endpointab12".into()));
        assert_eq!(clean_ticket(Some("with space".into())), None);
        assert_eq!(clean_ticket(Some(String::new())), None);
        assert_eq!(clean_ticket(None), None);
    }

    #[test]
    fn transient_mesh_declines_and_decoder_normalization() {
        assert!(is_transient_mesh_decline("busy in another call"));
        assert!(is_transient_mesh_decline("not ready yet"));
        assert!(!is_transient_mesh_decline("the call is over"));
        assert!(!is_transient_mesh_decline("the call is full"));
        assert!(!is_transient_mesh_decline("declined"));

        use VideoCodec::{Av1, H264, Hevc};
        assert_eq!(normalize_decoders(&[]), vec![H264]);
        let flood = vec![Av1; 10_000];
        assert_eq!(normalize_decoders(&flood), vec![Av1, H264]);
        assert_eq!(
            normalize_decoders(&[H264, Hevc, Av1, Hevc]),
            vec![Av1, Hevc, H264]
        );
    }

    #[test]
    fn watched_share_is_sticky_and_falls_back() {
        // Nobody shares; the first sharer is picked up.
        assert_eq!(choose_watched_share(None, &[]), None);
        assert_eq!(choose_watched_share(None, &["bob"]).as_deref(), Some("bob"));
        // Another share doesn't take over, wherever it is in the list.
        for sharers in [["bob", "carol"], ["carol", "bob"]] {
            assert_eq!(
                choose_watched_share(Some("bob"), &sharers).as_deref(),
                Some("bob")
            );
        }
        // The watched one stopped or left.
        assert_eq!(
            choose_watched_share(Some("bob"), &["carol", "dan"]).as_deref(),
            Some("carol")
        );
        assert_eq!(choose_watched_share(Some("bob"), &[]), None);
    }

    #[test]
    fn room_reconnects_only_when_nobody_is_connected() {
        use std::time::Instant;
        let deadline = Instant::now() + RECONNECT_WINDOW;
        let later = deadline + Duration::from_secs(5);
        let dropped = PeerStatus::Reconnecting { deadline };
        assert_eq!(room_phase(&[PeerStatus::Connected, dropped]), Phase::InCall);
        assert_eq!(room_phase(&[dropped]), Phase::Reconnecting { deadline });
        assert_eq!(
            room_phase(&[dropped, PeerStatus::Reconnecting { deadline: later }]),
            Phase::Reconnecting { deadline: later }
        );
        // Waiting for someone to answer or connect is not reconnecting.
        assert_eq!(room_phase(&[PeerStatus::Ringing]), Phase::InCall);
        assert_eq!(room_phase(&[PeerStatus::Connecting]), Phase::InCall);
    }

    #[test]
    fn names_are_joined_and_counted() {
        assert_eq!(join_names::<&str>(&[], 2), "");
        assert_eq!(join_names(&["Bob"], 2), "Bob");
        assert_eq!(join_names(&["Bob", "Carol"], 2), "Bob, Carol");
        assert_eq!(join_names(&["Bob", "Carol", "Dan", "Eve"], 2), "Bob, Carol +2");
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
    fn share_adapts_to_the_worst_watching_link() {
        assert!(aggregate_link_sample(&[]).is_none(), "nobody watches");
        let sample = |rtt_ms, lost_delta, sent_delta, dropped_frames_delta| LinkSample {
            rtt_ms,
            lost_delta,
            sent_delta,
            dropped_frames_delta,
        };
        let one = aggregate_link_sample(&[sample(30, 1, 100, 2)]).unwrap();
        assert_eq!(
            (one.rtt_ms, one.lost_delta, one.sent_delta, one.dropped_frames_delta),
            (30, 1, 100, 2)
        );
        // Each measure from the link that is worst at it. Loss is compared as a ratio:
        // 5 of 50 is worse than 8 of 1000.
        let worst = aggregate_link_sample(&[
            sample(20, 8, 1000, 0),
            sample(90, 0, 0, 1),
            sample(40, 5, 50, 4),
        ])
        .unwrap();
        assert_eq!(
            (worst.rtt_ms, worst.lost_delta, worst.sent_delta, worst.dropped_frames_delta),
            (90, 5, 50, 4)
        );
        // An idle link has no loss.
        assert_eq!(loss_pct(&aggregate_link_sample(&[sample(10, 0, 0, 0)]).unwrap()), 0.0);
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
        let theirs: &[VideoCodec] = &[VideoCodec::Hevc, VideoCodec::H264];
        assert_eq!(
            choose_group_share_codec(None, &ours, &[theirs]),
            VideoCodec::Hevc
        );
        assert_eq!(
            choose_group_share_codec(Some(VideoCodec::H264), &ours, &[theirs]),
            VideoCodec::H264
        );
        // Preferred codec not supported by peer → falls back to best common.
        assert_eq!(
            choose_group_share_codec(Some(VideoCodec::Av1), &ours, &[theirs]),
            VideoCodec::Hevc
        );
    }

    #[test]
    fn group_codec_is_one_everybody_decodes() {
        use VideoCodec::{Av1, H264, Hevc};
        let ours = [Av1, Hevc, H264];
        let (all, no_av1, basic): (&[_], &[_], &[_]) = (&[Av1, Hevc, H264], &[Hevc, H264], &[H264]);
        assert_eq!(choose_group_share_codec(None, &ours, &[all, all]), Av1);
        assert_eq!(choose_group_share_codec(None, &ours, &[all, no_av1]), Hevc);
        assert_eq!(choose_group_share_codec(None, &ours, &[all, no_av1, basic]), H264);
        // One peer without it is enough to overrule the preference.
        assert_eq!(choose_group_share_codec(Some(Av1), &ours, &[all, no_av1]), Hevc);
        assert_eq!(choose_group_share_codec(Some(Hevc), &ours, &[all, no_av1]), Hevc);
        // We can't encode it ourselves.
        assert_eq!(choose_group_share_codec(Some(Av1), &[Hevc, H264], &[all]), Hevc);
        // Nobody else here yet: our own best.
        assert_eq!(choose_group_share_codec(None, &ours, &[]), Av1);
    }

    #[test]
    fn bitrate_bounds_stay_within_the_call_budget() {
        // Auto: big or fast shares get the whole share budget and start there on a
        // direct path.
        for (w, h, fps) in [(1920, 1080, 60), (3840, 2160, 60), (1920, 1080, 30)] {
            let (start, max) =
                share_bitrate_bounds(true, w, h, fps, VideoCodec::Av1, None, false);
            assert_eq!((start, max), (SHARE_MAX_BITRATE_KBPS, SHARE_MAX_BITRATE_KBPS));
        }
        // A small, slow AV1 share doesn't need it all: 720p15 ≈ 691 kbps × 1.5.
        let (start, max) = share_bitrate_bounds(true, 1280, 720, 15, VideoCodec::Av1, None, false);
        assert_eq!((start, max), (1_036, 1_036));
        // ...but never less than the auto floor.
        let (_, max) = share_bitrate_bounds(true, 640, 360, 15, VideoCodec::Av1, None, false);
        assert_eq!(max, AUTO_MIN_MAX_KBPS);
        // Software encodes H.264, which needs more for the same picture.
        let (_, sw) = share_bitrate_bounds(false, 1280, 720, 15, VideoCodec::Av1, None, false);
        assert_eq!(sw, SHARE_MAX_BITRATE_KBPS);

        // A manual cap is honored, and clamped to the budget.
        let capped = share_bitrate_bounds(true, 1920, 1080, 60, VideoCodec::Hevc, Some(750), false);
        assert_eq!(capped, (750, 750));
        let (_, high) =
            share_bitrate_bounds(true, 1920, 1080, 60, VideoCodec::Hevc, Some(50_000), false);
        assert_eq!(high, SHARE_MAX_BITRATE_KBPS);
        let (_, low) = share_bitrate_bounds(false, 1920, 1080, 30, VideoCodec::H264, Some(10), false);
        assert_eq!(low, SHARE_MIN_BITRATE_KBPS);

        // Relayed: start below the ceiling, keep the ceiling for the ramp-up.
        let (start, max) =
            share_bitrate_bounds(true, 1920, 1080, 60, VideoCodec::Hevc, None, true);
        assert_eq!((start, max), (RELAY_START_KBPS, SHARE_MAX_BITRATE_KBPS));
        // A manual cap below the relay start wins.
        let low_relay = share_bitrate_bounds(true, 1920, 1080, 60, VideoCodec::Hevc, Some(500), true);
        assert_eq!(low_relay, (500, 500));
    }

    #[test]
    fn share_and_voice_fit_under_the_transport_cap() {
        // Everything a call sends at the top of its budget, plus ~8% for packet
        // overhead, stays under the hard cap the transport enforces.
        let top = SHARE_MAX_BITRATE_KBPS + call_audio::VOICE_KBPS;
        assert!(top * 108 / 100 <= call_net::MAX_SEND_KBPS, "{top} kbps");
        // With shared sound on, video still gets most of the share budget.
        assert!(video_kbps(SHARE_MAX_BITRATE_KBPS, true) >= 1_150);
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
