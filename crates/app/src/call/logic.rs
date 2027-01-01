//! Pure decision helpers for the controller and UI, kept free of I/O so they can be unit tested.

use std::collections::VecDeque;
use std::future::Future;
use std::time::Duration;

use anyhow::Result;
use call_net::{AudioPacket, ConnStats};
use call_proto::{FRAME_SAMPLES, MAX_ROOM_SIZE, MAX_ROSTER_MEMBERS, PeerMember, RoomId};
use call_video::{LinkSample, RttTracker, VideoCodec};
use tokio::task::JoinSet;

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
/// How long we try to restore a dropped call. A peer whose relay connection died without a
/// word needs about 20 s to notice and reconnect to the relay before we can reach them, so
/// this leaves room for that to take two tries.
pub const RECONNECT_WINDOW: Duration = Duration::from_secs(60);
/// How long after the lower id should have dialed the higher one dials itself, in case
/// the other side can't (see [`mesh_dial_delay`]).
pub const MESH_FALLBACK: Duration = Duration::from_secs(5);
/// How long someone who left stays out of the roster: others may still list them.
pub const LEFT_PEER_TTL: Duration = Duration::from_secs(30);

/// Fewest packets a second of a share's link is judged by, see [`aggregate_link_sample`].
pub const MIN_LOSS_PACKETS: u64 = 100;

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
    /// Show the Answer / Decline prompt.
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

/// Tells the seconds in which a link was cut off from those in which it was slow. Nothing
/// at all comes back during an outage (a live one returns at least a ping every second).
/// The frames dropped meanwhile, and the packets found lost when the link returns, say
/// nothing about how much it carries: lowering the bitrate for them only leaves the viewer
/// with a minute of poor picture after every outage.
#[derive(Debug, Clone, Copy, Default)]
pub struct OutageWatch {
    /// How long nothing has arrived.
    silent: Duration,
}

impl OutageWatch {
    /// Whether the sample of a poll that saw `recv_bytes` arrive in `interval` belongs to
    /// an outage.
    pub fn is_outage(&mut self, recv_bytes: u64, interval: Duration) -> bool {
        let was_silent = !self.silent.is_zero();
        self.silent = if recv_bytes == 0 { self.silent + interval } else { Duration::ZERO };
        was_silent || !self.silent.is_zero()
    }

    /// The ping to show, given the last one measured: no answer for seconds means it is at
    /// least that long, not that it is still what it was.
    pub fn ping_ms(&self, last: Option<u32>) -> Option<u32> {
        let silent = self.silent.as_millis() as u32;
        last.map(|ms| if silent >= 2_000 { ms.max(silent) } else { ms })
    }
}

/// Decides whether voice to a peer is sent with [`VoiceCopies`], from the loss measured on
/// everything we send them. Update all of them about once a second with [`Self::update_all`].
///
/// Copies help against loss the link has anyway and make it worse when our own packets
/// overfill it, which can't be told beforehand: a full queue that lasts looks like a longer
/// path, and a short one hardly delays anything. So they are tried, and given up for a
/// while if the loss or the RTT goes up with them. Loss makes everyone's stop: they share
/// our uplink, and those who started later only know the loss it had by then.
#[derive(Debug, Default)]
pub struct LossWatch {
    prev: Option<ConnStats>,
    rtt: RttTracker,
    /// Packets lost and sent lately, older ones counting less.
    lost: f64,
    sent: f64,
    /// Updates in a row that spoke for a change: starting copies, or giving them up.
    streak: u32,
    /// Copies are on: the loss ratio when they started.
    before: Option<f64>,
    /// Updates they have been on.
    on_for: u32,
    /// Updates left before they are tried again.
    hold_off: u32,
    /// Times in a row they were given up.
    failures: u32,
    /// Updates left to ignore because of an outage.
    skip: u32,
}

impl LossWatch {
    /// Loss ratio from which copies are sent, and below which they stop. Opus' own FEC
    /// hides less than that.
    const START: f64 = 0.05;
    const STOP: f64 = 0.02;
    /// How much of the past is kept per update: a memory of about five.
    const KEEP: f64 = 0.8;
    /// Too few packets to judge by: about two seconds of voice.
    const MIN_SENT: f64 = 100.0;
    /// Updates the loss has to last before copies start, so that what it was without them
    /// is known.
    const SETTLE: u32 = 5;
    /// Updates in a row that the loss has to be up for copies to be blamed: a link that
    /// loses packets in bursts has bad seconds anyway.
    const WORSE: u32 = 3;
    /// Updates without copies after they made things worse, doubled for each time in a row
    /// up to this many times: every try costs a full uplink some seconds of voice. Copies
    /// that last that long worked.
    const HOLD_OFF: u32 = 60;
    const MAX_DOUBLINGS: u32 = 3;
    /// An outage says nothing about the loss. What was in flight is found lost in the two
    /// updates after the last silent one.
    const SKIP: u32 = 3;

    /// Loss ratio with copies that they are to blame for, when it was `before` without.
    fn worse_than(before: f64) -> f64 {
        before * 1.5 + 0.04
    }

    pub fn update_all<'a>(peers: impl Iterator<Item = (&'a mut LossWatch, ConnStats)>) {
        let mut worse = false;
        let all: Vec<_> = peers
            .map(|(watch, cur)| {
                worse |= watch.update(cur);
                watch
            })
            .collect();
        if worse {
            all.into_iter().for_each(Self::give_up);
        }
    }

    /// Whether to send copies.
    pub fn copies(&self) -> bool {
        self.before.is_some()
    }

    fn give_up(&mut self) {
        self.before = None;
        self.streak = 0;
        self.hold_off = Self::HOLD_OFF << self.failures.min(Self::MAX_DOUBLINGS);
        self.failures += 1;
    }

    /// Returns true if copies made the loss worse.
    fn update(&mut self, cur: ConnStats) -> bool {
        if self.prev.as_ref().is_some_and(|p| cur.recv_bytes == p.recv_bytes) {
            self.skip = Self::SKIP;
        }
        if self.skip > 0 {
            self.skip -= 1;
            self.prev = Some(cur);
            return false;
        }
        let s = link_sample(self.prev.as_ref(), &cur);
        // A growing queue: these losses are congestion, more packets would add to it.
        let congested = self.rtt.observe(cur.rtt_ms);
        self.prev = Some(cur);
        self.lost = self.lost * Self::KEEP + s.lost_delta as f64;
        self.sent = self.sent * Self::KEEP + s.sent_delta as f64;
        let loss = if self.sent >= Self::MIN_SENT { self.lost / self.sent } else { 0.0 };
        if let Some(before) = self.before {
            self.on_for += 1;
            if self.on_for >= Self::HOLD_OFF {
                self.failures = 0;
            }
            // This second by itself too: the average remembers a short dropout for longer.
            let limit = Self::worse_than(before);
            let worse = loss > limit && s.lost_delta as f64 > limit * s.sent_delta as f64;
            self.streak = if worse { self.streak + 1 } else { 0 };
            if self.streak >= Self::WORSE {
                return true;
            }
            if congested {
                self.give_up();
            } else if loss < Self::STOP {
                self.before = None;
                self.streak = 0;
            }
        } else if self.hold_off > 0 {
            self.hold_off -= 1;
        } else if congested || loss < Self::START {
            self.streak = 0;
        } else {
            self.streak += 1;
            if self.streak >= Self::SETTLE {
                self.streak = 0;
                self.on_for = 0;
                self.before = Some(loss);
            }
        }
        false
    }

    pub fn loss_pct(&self) -> f32 {
        if self.sent > 0.0 { (self.lost / self.sent * 100.0) as f32 } else { 0.0 }
    }
}

/// A second copy of each voice packet, to send along with the one [`Self::BACK`] later.
/// Opus' FEC recovers a single lost packet; this covers losing that many in a row. The
/// receiver drops the copies it doesn't need, so any version understands them.
#[derive(Debug, Default)]
pub struct VoiceCopies {
    recent: VecDeque<AudioPacket>,
}

impl VoiceCopies {
    pub const BACK: usize = 2;

    /// `pkt` is being sent: the earlier packet to repeat with it.
    pub fn next(&mut self, pkt: &AudioPacket) -> Option<AudioPacket> {
        let copy = (self.recent.len() >= Self::BACK)
            .then(|| self.recent.pop_front())
            .flatten();
        self.recent.push_back(pkt.clone());
        // Not across a pause (muted meanwhile): far too late to be of use.
        let gap = (Self::BACK * FRAME_SAMPLES) as u32;
        copy.filter(|c| pkt.timestamp.wrapping_sub(c.timestamp) == gap)
    }
}

/// Dial `targets` in order, each `stagger` after the one before without giving up on the
/// earlier ones, until one connects. Fails when all of them have.
///
/// A lone attempt retransmits its first packet after 1, 3 and 7 s, so a peer who becomes
/// reachable in between is noticed seconds late; a fresh attempt asks again right away.
pub async fn dial_staggered<T, F>(
    targets: Vec<String>,
    stagger: Duration,
    dial: impl Fn(String) -> F,
    discard: impl Fn(T),
) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    let mut targets = targets.into_iter().peekable();
    let mut dials = JoinSet::new();
    let mut error = anyhow::anyhow!("nowhere to dial");
    let mut timer = tokio::time::interval(stagger);
    while targets.peek().is_some() || !dials.is_empty() {
        tokio::select! {
            _ = timer.tick(), if targets.peek().is_some() => {
                if let Some(t) = targets.next() {
                    dials.spawn(dial(t));
                }
            }
            Some(done) = dials.join_next() => match done {
                Ok(Ok(conn)) => {
                    while let Some(other) = dials.try_join_next() {
                        if let Ok(Ok(other)) = other {
                            discard(other);
                        }
                    }
                    return Ok(conn);
                }
                Ok(Err(e)) => error = e,
                Err(e) => error = e.into(),
            },
        }
    }
    Err(error)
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
///
/// A link that carried only a few packets says little about its loss (one lost of ten is
/// not 10%), so it is counted as if it had carried [`MIN_LOSS_PACKETS`].
pub fn aggregate_link_sample(watchers: &[LinkSample]) -> Option<LinkSample> {
    let sent = |s: &LinkSample| s.sent_delta.max(MIN_LOSS_PACKETS);
    let ratio = |s: &LinkSample| s.lost_delta as f64 / sent(s) as f64;
    let lossiest = watchers
        .iter()
        .max_by(|a, b| ratio(a).total_cmp(&ratio(b)))?;
    Some(LinkSample {
        rtt_ms: watchers.iter().map(|s| s.rtt_ms).max()?,
        lost_delta: lossiest.lost_delta,
        sent_delta: if lossiest.lost_delta > 0 { sent(lossiest) } else { lossiest.sent_delta },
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
        // 5 of 50 (counted as 5 of 100) is worse than 8 of 1000.
        let worst = aggregate_link_sample(&[
            sample(20, 8, 1000, 0),
            sample(90, 0, 0, 1),
            sample(40, 5, 50, 4),
        ])
        .unwrap();
        assert_eq!(
            (worst.rtt_ms, worst.lost_delta, worst.sent_delta, worst.dropped_frames_delta),
            (90, 5, 100, 4)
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

    /// One second of a link, as the 1 Hz poll sees it.
    fn second(sent: u64, lost: u64, dropped: u64) -> LinkSample {
        LinkSample {
            rtt_ms: 140,
            lost_delta: lost,
            sent_delta: sent,
            dropped_frames_delta: dropped,
        }
    }

    /// A viewer's 10 s outage from a real call log: (bytes received, sample) per second.
    /// The link had been carrying a growing share before, and did again after.
    fn outage() -> Vec<(u64, LinkSample)> {
        let mut secs = vec![(1_100, second(124, 0, 19))];
        secs.extend([32, 28, 19, 15, 11, 3, 4, 11, 10].map(|dropped| (0, second(2, 0, dropped))));
        // It comes back: what was in flight turns out to be lost.
        secs.push((9_000, second(60, 40, 6)));
        secs
    }

    #[test]
    fn an_outage_does_not_cost_the_viewer_the_bitrate() {
        use call_video::{BitrateController, ShareSettings};
        // Bitrate after the outage, and seconds until it is back where it was.
        let replay = |ignore_outage: bool| {
            let settings = ShareSettings { bitrate_kbps: 827, fps: 60, ..Default::default() };
            let mut c = BitrateController::with_max_kbps(settings, 1_300);
            let mut watch = OutageWatch::default();
            for (recv, s) in outage() {
                if !watch.is_outage(recv, Duration::from_secs(1)) || !ignore_outage {
                    c.update_with_rtt(s, false);
                }
            }
            let after = c.bitrate_kbps();
            let mut secs = 0;
            while c.bitrate_kbps() < 827 {
                c.update_with_rtt(second(160, 0, 0), false);
                secs += 1;
            }
            (after, secs)
        };
        let (before, now) = (replay(false), replay(true));
        println!("after the outage (kbps, seconds to recover): {before:?} -> {now:?}");
        assert!(now.0 >= 827 * 3 / 4, "{now:?}");
        assert!(now.1 < before.1 / 2, "{before:?} -> {now:?}");
    }

    #[test]
    fn outage_watch_skips_silent_seconds_and_the_one_after() {
        let mut w = OutageWatch::default();
        let mut poll = |recv| (w.is_outage(recv, Duration::from_secs(1)), w.ping_ms(Some(80)));
        assert_eq!([poll(500), poll(300)], [(false, Some(80)); 2]);
        // One quiet second proves nothing about the ping; from then on it is that long.
        assert_eq!([poll(0), poll(0)], [(true, Some(80)), (true, Some(2_000))]);
        assert_eq!(poll(0), (true, Some(3_000)));
        assert_eq!([poll(900), poll(900)], [(true, Some(80)), (false, Some(80))]);
        assert_eq!(w.ping_ms(None), None);
    }

    #[test]
    fn a_handful_of_packets_is_not_a_loss_rate() {
        // One lost of ten says less than 30 of 500, and isn't congestion by itself.
        let (quiet, lossy) = (second(10, 1, 0), second(500, 30, 0));
        let agg = aggregate_link_sample(&[quiet, lossy]).unwrap();
        assert_eq!((agg.lost_delta, agg.sent_delta), (30, 500));
        let agg = aggregate_link_sample(&[quiet]).unwrap();
        assert!(loss_pct(&agg) <= 1.0, "{agg:?}");
        // Losing a good part of them still shows.
        let agg = aggregate_link_sample(&[second(40, 8, 0)]).unwrap();
        assert!(loss_pct(&agg) >= 8.0, "{agg:?}");
        // Nothing lost: passed on as it is.
        assert_eq!(aggregate_link_sample(&[second(10, 0, 3)]).unwrap().sent_delta, 10);
    }

    /// Feed a second of `sent` packets with `lost` of them gone.
    fn lose(w: &mut LossWatch, total: &mut ConnStats, rtt_ms: u32, sent: u64, lost: u64) -> bool {
        total.rtt_ms = rtt_ms;
        total.sent_packets += sent;
        total.lost_packets += lost;
        total.recv_bytes += 5_000;
        LossWatch::update_all([(&mut *w, total.clone())].into_iter());
        w.copies()
    }

    #[test]
    fn voice_is_repeated_only_on_lossy_uncongested_links() {
        let (mut w, mut t) = (LossWatch::default(), ConnStats::default());
        // What was lost before we looked doesn't count, nor do the first few packets.
        assert!(!lose(&mut w, &mut t, 80, 1_000, 500));
        assert!(!lose(&mut w, &mut t, 80, 50, 10));
        for _ in 0..10 {
            lose(&mut w, &mut t, 80, 60, 0);
        }
        // A single bad second of a good link is not enough...
        assert!(!lose(&mut w, &mut t, 80, 60, 6));
        // ...8% that stays is, until it is nearly gone.
        assert!((0..15).any(|_| lose(&mut w, &mut t, 80, 60, 5)));
        assert!((0..10).all(|_| lose(&mut w, &mut t, 80, 60, 2)), "3% keeps them on");
        assert!((0..10).any(|_| !lose(&mut w, &mut t, 80, 60, 0)));

        // The same loss with a growing queue is congestion, also once the queue has lasted
        // so long that it passes for the normal RTT.
        assert!((0..15).any(|_| lose(&mut w, &mut t, 80, 60, 6)));
        assert!((0..3).any(|_| !lose(&mut w, &mut t, 400, 60, 6)));
        assert!((0..40).all(|_| !lose(&mut w, &mut t, 400, 60, 6)));
    }

    /// What [`LossWatch`] does to the link it watches: voice to `peers` shares an uplink of
    /// `kbps` that queues up to `buffer_ms` and drops the rest, and loses `random` of the
    /// packets anyway, `burst` at a time on average. Returns the loss before copies could
    /// start, the average afterwards, and the share of the time they were on.
    fn closed_loop(
        peers: usize,
        kbps: f64,
        buffer_ms: f64,
        random: f64,
        burst: f64,
    ) -> [f64; 3] {
        const SECS: usize = 600;
        const PACKET_BITS: f64 = call_audio::VOICE_KBPS as f64 * 20.0;
        let mut seed = 7u64;
        let mut unit = || {
            seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(0x1405_7b7e_f767_814f);
            (seed >> 33) as f64 / (1u64 << 31) as f64
        };
        let mut watches: Vec<_> =
            (0..peers).map(|_| (LossWatch::default(), ConnStats::default(), false)).collect();
        let (mut queue, mut on) = (0.0f64, 0);
        let mut per_sec = Vec::new();
        for _ in 0..SECS {
            let (mut lost, mut sent) = (0, 0);
            for frame in 0..50 {
                queue = (queue - kbps * 20.0).max(0.0);
                for i in 0..peers {
                    let (watch, stats, losing) = &mut watches[(i + frame) % peers];
                    for _ in 0..1 + usize::from(watch.copies()) {
                        let full = queue >= kbps * buffer_ms;
                        queue += if full { 0.0 } else { PACKET_BITS };
                        *losing = unit()
                            < if *losing {
                                1.0 - 1.0 / burst
                            } else {
                                random / (1.0 - random) / burst
                            };
                        let gone = u64::from(full || *losing);
                        stats.sent_packets += 1;
                        stats.lost_packets += gone;
                        (lost, sent) = (lost + gone, sent + 1);
                    }
                }
            }
            per_sec.push(lost as f64 / sent as f64);
            LossWatch::update_all(watches.iter_mut().map(|(watch, stats, _)| {
                stats.rtt_ms = 60 + (queue / kbps) as u32;
                stats.recv_bytes += 5_000;
                (watch, stats.clone())
            }));
            on += watches.iter().filter(|(w, ..)| w.copies()).count();
        }
        let mean = |s: &[f64]| s.iter().sum::<f64>() / s.len() as f64;
        [mean(&per_sec[..5]), mean(&per_sec[5..]), on as f64 / (SECS * peers) as f64]
    }

    #[test]
    fn someones_dropout_does_not_stop_the_copies_of_others() {
        // Packets sent and lost and whether anything arrived, by second. The dropout lasts
        // 3 s and is found out at once or a second later, or is too short for a silent one.
        let (sent, lost) = (100, 8);
        let silent = (100, 0, false);
        let dropouts: [&[(u64, u64, bool)]; 3] = [
            &[silent, silent, silent, (100, 300, true)],
            &[silent, silent, silent, (100, 20, true), (100, 290, true)],
            &[(100, 80, true), (100, 70, true)],
        ];
        for dropout in dropouts {
            let mut watches: [(LossWatch, ConnStats); 2] = Default::default();
            let mut second = |theirs: (u64, u64, bool)| {
                LossWatch::update_all(watches.iter_mut().zip([theirs, (sent, lost, true)]).map(
                    |((watch, stats), (sent, lost, heard))| {
                        stats.rtt_ms = 80;
                        stats.sent_packets += sent;
                        stats.lost_packets += lost;
                        stats.recv_bytes += if heard { 5_000 } else { 0 };
                        (watch, stats.clone())
                    },
                ));
                [watches[0].0.copies(), watches[1].0.copies()]
            };
            for _ in 0..20 {
                second((sent, lost, true));
            }
            for &s in dropout.iter().chain([&(sent, lost, true); 20]) {
                assert_eq!(second(s), [true, true], "{dropout:?}");
            }
        }
    }

    #[test]
    fn an_outage_of_a_good_link_does_not_start_copies() {
        let (mut w, mut t) = (LossWatch::default(), ConnStats::default());
        for _ in 0..10 {
            assert!(!lose(&mut w, &mut t, 80, 100, 0));
        }
        for _ in 0..3 {
            t.sent_packets += 100;
            LossWatch::update_all([(&mut w, t.clone())].into_iter());
        }
        assert!(!lose(&mut w, &mut t, 80, 100, 200));
        assert!(!lose(&mut w, &mut t, 80, 100, 100));
        assert!((0..20).all(|_| !lose(&mut w, &mut t, 80, 100, 0)));
    }

    #[test]
    fn copies_that_make_the_loss_worse_are_given_up() {
        let run = |name: &str, r: [f64; 3]| {
            let [before, after, on] = r.map(|x| x * 100.0);
            println!("{name}: loss {before:.1}% -> {after:.1}%, copies on {on:.0}%");
            r
        };
        // Our own voice overfills the uplink: a queue that lasts, and one too short to notice.
        for buffer_ms in [20.0, 300.0] {
            for (peers, kbps) in [(3, 145.0), (7, 340.0)] {
                let name = format!("{peers} peers, {kbps} kbps, {buffer_ms} ms buffer");
                let [_, loss, on] = run(&name, closed_loop(peers, kbps, buffer_ms, 0.0, 1.0));
                assert!(on < 0.03 && loss < 0.085, "about 7% without copies");
            }
            // It carries the voice, and loses some anyway, but not twice the voice.
            let name = format!("7 peers, 600 kbps, {buffer_ms} ms buffer, 6% random");
            let [_, loss, on] = run(&name, closed_loop(7, 600.0, buffer_ms, 0.06, 1.0));
            assert!(on < 0.3 && loss < 0.08);
        }
        // Loss that isn't ours keeps them on, in bursts too.
        for (random, burst, least) in [(0.08, 1.0, 0.95), (0.2, 1.0, 0.95), (0.08, 5.0, 0.8)] {
            let name = format!("5 Mbps, {random} random, bursts of {burst}");
            let [_, _, on] = run(&name, closed_loop(1, 5_000.0, 20.0, random, burst));
            assert!(on > least);
        }
        let r = closed_loop(7, 5_000.0, 20.0, 0.08, 5.0);
        let [_, _, on] = run("7 peers, 5 Mbps, 0.08 random, bursts of 5", r);
        assert!(on > 0.7, "one peer's bad seconds rarely stop everyone's");
    }

    #[test]
    fn voice_copies_follow_two_packets_later_but_not_across_a_pause() {
        let pkt = |seq: u16, frame: u32| AudioPacket {
            seq,
            timestamp: frame * FRAME_SAMPLES as u32,
            data: vec![seq as u8],
        };
        let mut c = VoiceCopies::default();
        let mut next = |seq, frame| c.next(&pkt(seq, frame)).map(|p| p.seq);
        assert_eq!([next(7, 0), next(8, 1)], [None, None]);
        assert_eq!([next(9, 2), next(10, 3)], [Some(7), Some(8)]);
        // Muted for 100 frames: seqs go on, the packets from before are worthless.
        assert_eq!([next(11, 104), next(12, 105), next(13, 106)], [None, None, Some(11)]);
    }

    #[tokio::test]
    async fn staggered_dials_take_the_first_that_answers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let stagger = Duration::from_millis(40);
        let (started, discarded) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let dial = |target: String| {
            started.fetch_add(1, Ordering::Relaxed);
            async move {
                match target.as_str() {
                    "dead" => std::future::pending().await,
                    "refused" => Err(anyhow::anyhow!("refused")),
                    _ => Ok(target),
                }
            }
        };
        let run = |targets: &[&str]| {
            let targets = targets.iter().map(|t| t.to_string()).collect();
            dial_staggered(targets, stagger, dial, |_| {
                discarded.fetch_add(1, Ordering::Relaxed);
            })
        };
        // The first one hangs: the next starts without waiting for it to give up.
        let t0 = std::time::Instant::now();
        assert_eq!(run(&["dead", "refused", "up", "up"]).await.unwrap(), "up");
        assert!(t0.elapsed() >= stagger * 2);
        assert_eq!(started.load(Ordering::Relaxed), 3, "no more dials once connected");
        assert_eq!(discarded.load(Ordering::Relaxed), 0);
        let e = run(&["refused", "refused"]).await.unwrap_err();
        assert_eq!(e.to_string(), "refused");
        assert!(run(&[]).await.is_err());
    }

    /// Real endpoints on this PC: an old address that no longer answers doesn't hold up the
    /// good one, and several dials answered at once leave a single connection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn staggered_dials_reach_a_real_peer_once() {
        use call_net::{Call, Node};
        let (us, gone, peer) = (
            Node::bind_local(None).await.unwrap(),
            Node::bind_local(None).await.unwrap(),
            Node::bind_local(None).await.unwrap(),
        );
        let (dead, good) = (gone.ticket().await.unwrap(), peer.ticket().await.unwrap());
        gone.shutdown().await;
        let accepted = tokio::spawn(async move {
            // Busy for a moment, so that more than one dial is waiting.
            tokio::time::sleep(Duration::from_millis(700)).await;
            let mut calls = Vec::new();
            while let Ok(Ok(Some(c))) =
                tokio::time::timeout(Duration::from_secs(2), peer.accept()).await
            {
                calls.push(c);
            }
            calls
        });
        let dial = |t: String| {
            let us = us.clone();
            async move { us.dial(&t).await }
        };
        let targets = vec![dead, good.clone(), good.clone(), good];
        let stagger = Duration::from_millis(200);
        let call = tokio::time::timeout(
            Duration::from_secs(10),
            dial_staggered(targets, stagger, dial, |c: Call| c.close("duplicate connection")),
        )
        .await
        .expect("must not wait for the dead address")
        .unwrap();
        let calls = accepted.await.unwrap();
        assert!(!call.is_closed());
        let open = calls.iter().filter(|c| !c.is_closed()).count();
        assert_eq!(open, 1, "of {} accepted", calls.len());
        call.close("done");
    }
}
