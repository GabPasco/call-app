//! Call sounds: turns call-state changes into the ringtone, the ringback and short
//! cues played by [`call_audio::SoundPlayer`].
//!
//! [`crate::call::Shared::update`] takes a tiny [`SoundDigest`] of the state before
//! and after every change and hands both to [`CallSounds::on_change`], so every
//! state change made by the controller or the media thread is covered, including a
//! share that fails to restart or crashes. [`actions`] is the pure mapping. Playing is a
//! non-blocking channel send; the sound thread reads the settings (toggles, output
//! device, volume) from the config when it plays.
//!
//! Rules:
//! * The ringtone loops while a call comes in; the ringback loops while the peer's
//!   app rings for a call we placed. Leaving those phases stops the loop.
//! * In-call cues (sharing, mute, connection lost/restored) are skipped while
//!   deafened, since deafen means "I don't want to hear the call". The deafen and
//!   undeafen cues themselves always play (feedback for the action), and so do the
//!   connect and end cues (they mark the call's edges; deafen resets per call).
//! * A chat message plays a soft cue, outside of calls too, unless deafened. The chat
//!   service decides when ([`crate::call::Shared::play_message_sound`]).
//! * After a reconnect the shares restart on their own; their cues are skipped for
//!   [`RESUME_QUIET`] so a dropped link doesn't sound like four share changes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use call_audio::{Sound, SoundOutput, SoundPlayer};

use crate::call::{Phase, UiState, lock};
use crate::config::Config;

/// How long share start/stop cues stay quiet after a connection is resumed.
const RESUME_QUIET: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PhaseKind {
    #[default]
    Other,
    Outgoing {
        ringing: bool,
    },
    Incoming,
    InCall,
    Reconnecting,
}

impl PhaseKind {
    fn in_call(self) -> bool {
        matches!(self, PhaseKind::InCall | PhaseKind::Reconnecting)
    }
}

/// The parts of a call that make sounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CallBits {
    pub muted: bool,
    pub deafened: bool,
    pub sharing: bool,
    pub remote_sharing: bool,
    /// Number of connected peers in the call (drives join/leave cues in groups).
    pub connected_peers: usize,
    /// Pending join requests while in-call (plays a gentle cue on new knock).
    pub incoming_joins: usize,
}

/// What the sound rules look at in [`UiState`]. Cheap to compute and copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SoundDigest {
    pub phase: PhaseKind,
    pub call: Option<CallBits>,
}

impl SoundDigest {
    pub fn of(s: &UiState) -> Self {
        let phase = match &s.phase {
            Phase::Outgoing { ringing, .. } => PhaseKind::Outgoing { ringing: *ringing },
            Phase::Incoming { .. } => PhaseKind::Incoming,
            Phase::InCall => PhaseKind::InCall,
            Phase::Reconnecting { .. } => PhaseKind::Reconnecting,
            Phase::Starting | Phase::Failed { .. } | Phase::Idle => PhaseKind::Other,
        };
        let call = s.call.as_ref().map(|c| CallBits {
            muted: c.muted,
            deafened: c.deafened,
            sharing: c.sharing.is_some(),
            remote_sharing: c.sharers().next().is_some(),
            connected_peers: c.peers.iter().filter(|p| p.is_connected()).count(),
            incoming_joins: c.incoming_joins.len(),
        });
        Self { phase, call }
    }

    /// The looping sound this state wants, if any.
    fn wanted_loop(&self) -> Option<Sound> {
        match self.phase {
            PhaseKind::Incoming => Some(Sound::Ringtone),
            PhaseKind::Outgoing { ringing: true } => Some(Sound::Ringback),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Play(Sound),
    Loop(Sound),
    StopLoop,
}

/// The sounds a state change makes. `quiet_shares` skips share start/stop cues
/// (a resumed connection restarting its shares).
pub fn actions(before: SoundDigest, after: SoundDigest, quiet_shares: bool) -> Vec<Action> {
    let mut out = Vec::new();
    let (was, now) = (before.wanted_loop(), after.wanted_loop());
    if was != now {
        out.push(match now {
            Some(s) => Action::Loop(s),
            None => Action::StopLoop,
        });
    }

    let deafened = after.call.is_some_and(|c| c.deafened);
    match (before.phase, after.phase) {
        (PhaseKind::Outgoing { .. } | PhaseKind::Incoming, PhaseKind::InCall) => {
            out.push(Action::Play(Sound::Connected));
        }
        (PhaseKind::Reconnecting, PhaseKind::InCall) => {
            if !deafened {
                out.push(Action::Play(Sound::Reconnected));
            }
        }
        (PhaseKind::InCall, PhaseKind::Reconnecting) => {
            if !deafened {
                out.push(Action::Play(Sound::ConnectionLost));
            }
        }
        // Hung up (either side), or a call we placed was declined, cancelled or failed.
        // A missed or declined incoming call just stops ringing.
        (b, a) if (b.in_call() || matches!(b, PhaseKind::Outgoing { .. })) && !a.in_call() => {
            if !matches!(a, PhaseKind::Outgoing { .. } | PhaseKind::Incoming) {
                out.push(Action::Play(Sound::Ended));
            }
        }
        (PhaseKind::InCall, PhaseKind::InCall) => {
            if let (Some(b), Some(a)) = (before.call, after.call) {
                in_call_cues(b, a, quiet_shares, &mut out);
            }
        }
        _ => {}
    }
    out
}

fn in_call_cues(b: CallBits, a: CallBits, quiet_shares: bool, out: &mut Vec<Action>) {
    if b.deafened != a.deafened {
        // Deafen also mutes; one cue for the pair.
        let s = if a.deafened {
            Sound::Deafened
        } else {
            Sound::Undeafened
        };
        out.push(Action::Play(s));
    } else if b.muted != a.muted && !a.deafened {
        let s = if a.muted {
            Sound::Muted
        } else {
            Sound::Unmuted
        };
        out.push(Action::Play(s));
    }
    if a.deafened {
        return;
    }
    if a.incoming_joins > b.incoming_joins {
        out.push(Action::Play(Sound::JoinRequest));
    }
    if a.connected_peers > b.connected_peers {
        out.push(Action::Play(Sound::PeerJoined));
    } else if a.connected_peers < b.connected_peers {
        out.push(Action::Play(Sound::PeerLeft));
    }
    if quiet_shares {
        return;
    }
    if b.sharing != a.sharing {
        let s = if a.sharing {
            Sound::ShareStarted
        } else {
            Sound::ShareStopped
        };
        out.push(Action::Play(s));
    }
    if b.remote_sharing != a.remote_sharing {
        let s = if a.remote_sharing {
            Sound::RemoteShareStarted
        } else {
            Sound::RemoteShareStopped
        };
        out.push(Action::Play(s));
    }
}

/// Which settings allow `sound`, and where it plays.
pub fn route(cfg: &Config, sound: Sound) -> Option<SoundOutput> {
    let enabled = match sound {
        Sound::Ringtone => cfg.ringtone_enabled,
        _ => cfg.sounds_enabled,
    };
    enabled.then(|| SoundOutput {
        device: cfg.output_device.clone(),
        volume: cfg.output_volume,
    })
}

/// The app's sound effects. Shared by the controller and media threads through
/// [`crate::call::Shared`].
pub struct CallSounds {
    player: SoundPlayer,
    quiet_until: Mutex<Option<Instant>>,
    /// Set once the app shuts down: no more sounds.
    silenced: AtomicBool,
}

impl CallSounds {
    /// Start the sound thread (no device is opened until something plays).
    pub fn start(config: Arc<Mutex<Config>>) -> Option<Self> {
        let router = Box::new(move |sound: Sound| route(&lock(&config), sound));
        match SoundPlayer::start(router) {
            Ok(player) => Some(Self {
                player,
                quiet_until: Mutex::new(None),
                silenced: AtomicBool::new(false),
            }),
            Err(e) => {
                tracing::warn!("call sounds are unavailable: {e:#}");
                None
            }
        }
    }

    /// Skip share start/stop cues for a while: the connection is being resumed.
    pub fn quiet_shares(&self) {
        *lock(&self.quiet_until) = Some(Instant::now() + RESUME_QUIET);
    }

    /// The app is closing: stop the ringtone/ringback now (shutdown can take a couple
    /// of seconds while the call is closed) and play nothing more.
    pub fn silence(&self) {
        self.silenced.store(true, Ordering::Relaxed);
        self.player.stop_loop();
    }

    /// A chat message arrived.
    pub fn message(&self) {
        if !self.silenced.load(Ordering::Relaxed) {
            self.player.play(Sound::Message);
        }
    }

    /// React to a state change. Non-blocking. Called under the state lock, so changes
    /// from different threads are seen in order (a stop never overtakes its start).
    pub fn on_change(&self, before: SoundDigest, after: SoundDigest) {
        if before == after || self.silenced.load(Ordering::Relaxed) {
            return;
        }
        let quiet = {
            let mut q = lock(&self.quiet_until);
            if before.phase == PhaseKind::Reconnecting && after.phase == PhaseKind::InCall {
                *q = Some(Instant::now() + RESUME_QUIET);
            } else if !after.phase.in_call() {
                // A resume's quiet window must not swallow the next call's cues.
                *q = None;
            }
            q.is_some_and(|t| Instant::now() < t)
        };
        for a in actions(before, after, quiet) {
            match a {
                Action::Play(s) => self.player.play(s),
                Action::Loop(s) => self.player.start_loop(s),
                Action::StopLoop => self.player.stop_loop(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phase(p: PhaseKind) -> SoundDigest {
        SoundDigest {
            phase: p,
            call: None,
        }
    }

    fn in_call(bits: CallBits) -> SoundDigest {
        SoundDigest {
            phase: PhaseKind::InCall,
            call: Some(bits),
        }
    }

    use Action::*;
    use PhaseKind::*;

    #[test]
    fn ringtone_and_ringback_follow_the_phase() {
        assert_eq!(
            actions(phase(Other), phase(Incoming), false),
            vec![Loop(Sound::Ringtone)]
        );
        // Declined or missed: ringing stops, no extra cue.
        assert_eq!(
            actions(phase(Incoming), phase(Other), false),
            vec![StopLoop]
        );
        // Accepted.
        assert_eq!(
            actions(phase(Incoming), in_call(CallBits::default()), false),
            vec![StopLoop, Play(Sound::Connected)]
        );

        let dialing = phase(Outgoing { ringing: false });
        let ringing = phase(Outgoing { ringing: true });
        assert_eq!(actions(phase(Other), dialing, false), vec![]);
        assert_eq!(
            actions(dialing, ringing, false),
            vec![Loop(Sound::Ringback)]
        );
        assert_eq!(
            actions(ringing, in_call(CallBits::default()), false),
            vec![StopLoop, Play(Sound::Connected)]
        );
        // Declined by the peer, cancelled by us, or failed before ringing.
        assert_eq!(
            actions(ringing, phase(Other), false),
            vec![StopLoop, Play(Sound::Ended)]
        );
        assert_eq!(
            actions(dialing, phase(Other), false),
            vec![Play(Sound::Ended)]
        );
    }

    #[test]
    fn call_edges() {
        let c = in_call(CallBits::default());
        let reconnecting = SoundDigest {
            phase: Reconnecting,
            call: Some(CallBits::default()),
        };
        assert_eq!(actions(c, phase(Other), false), vec![Play(Sound::Ended)]);
        assert_eq!(
            actions(c, reconnecting, false),
            vec![Play(Sound::ConnectionLost)]
        );
        assert_eq!(
            actions(reconnecting, c, false),
            vec![Play(Sound::Reconnected)]
        );
        assert_eq!(
            actions(reconnecting, phase(Other), false),
            vec![Play(Sound::Ended)]
        );
        // Ending a call plays even while deafened.
        let deaf = in_call(CallBits {
            deafened: true,
            muted: true,
            ..Default::default()
        });
        assert_eq!(actions(deaf, phase(Other), false), vec![Play(Sound::Ended)]);
        // Unrelated changes are silent.
        assert_eq!(actions(phase(Other), phase(Other), false), vec![]);
        assert_eq!(actions(c, c, false), vec![]);
    }

    #[test]
    fn shares_and_mute_in_call() {
        let idle = CallBits::default();
        let sharing = CallBits {
            sharing: true,
            ..idle
        };
        let remote = CallBits {
            remote_sharing: true,
            ..idle
        };
        let s = |b, a| actions(in_call(b), in_call(a), false);
        assert_eq!(s(idle, sharing), vec![Play(Sound::ShareStarted)]);
        assert_eq!(s(sharing, idle), vec![Play(Sound::ShareStopped)]);
        assert_eq!(s(idle, remote), vec![Play(Sound::RemoteShareStarted)]);
        assert_eq!(s(remote, idle), vec![Play(Sound::RemoteShareStopped)]);
        // Quiet while a resumed connection restarts its shares.
        assert_eq!(actions(in_call(idle), in_call(sharing), true), vec![]);
        assert_eq!(actions(in_call(remote), in_call(idle), true), vec![]);

        let muted = CallBits {
            muted: true,
            ..idle
        };
        let deaf = CallBits {
            muted: true,
            deafened: true,
            ..idle
        };
        assert_eq!(s(idle, muted), vec![Play(Sound::Muted)]);
        assert_eq!(s(muted, idle), vec![Play(Sound::Unmuted)]);
        // Deafen mutes too: one cue.
        assert_eq!(s(idle, deaf), vec![Play(Sound::Deafened)]);
        assert_eq!(s(deaf, idle), vec![Play(Sound::Undeafened)]);
        // While deafened, other in-call cues are skipped.
        let deaf_remote = CallBits {
            remote_sharing: true,
            ..deaf
        };
        assert_eq!(s(deaf, deaf_remote), vec![]);
        let deaf_reconnecting = SoundDigest {
            phase: Reconnecting,
            call: Some(deaf),
        };
        assert_eq!(actions(in_call(deaf), deaf_reconnecting, false), vec![]);
    }

    #[test]
    fn settings_route_sounds() {
        let mut cfg = Config {
            output_device: Some("Headset".into()),
            output_volume: 0.5,
            ..Default::default()
        };
        assert!(cfg.sounds_enabled && cfg.ringtone_enabled);
        let out = route(&cfg, Sound::Connected).unwrap();
        assert_eq!(out.device.as_deref(), Some("Headset"));
        assert_eq!(out.volume, 0.5);
        cfg.sounds_enabled = false;
        assert!(route(&cfg, Sound::ShareStopped).is_none());
        assert!(route(&cfg, Sound::Ringback).is_none());
        assert!(route(&cfg, Sound::Message).is_none());
        assert!(route(&cfg, Sound::Ringtone).is_some());
        cfg.ringtone_enabled = false;
        assert!(route(&cfg, Sound::Ringtone).is_none());
    }

    #[test]
    fn peer_join_and_leave_cues_in_group_calls() {
        let one = CallBits {
            connected_peers: 1,
            ..Default::default()
        };
        let two = CallBits {
            connected_peers: 2,
            ..Default::default()
        };
        assert_eq!(
            actions(in_call(one), in_call(two), false),
            vec![Play(Sound::PeerJoined)]
        );
        assert_eq!(
            actions(in_call(two), in_call(one), false),
            vec![Play(Sound::PeerLeft)]
        );
        // Suppressed while deafened.
        let deaf_one = CallBits {
            deafened: true,
            muted: true,
            ..one
        };
        let deaf_two = CallBits {
            deafened: true,
            muted: true,
            ..two
        };
        assert_eq!(actions(in_call(deaf_one), in_call(deaf_two), false), vec![]);
        assert_eq!(actions(in_call(deaf_two), in_call(deaf_one), false), vec![]);
        // Still plays even while share sounds are quieted.
        assert_eq!(
            actions(in_call(one), in_call(two), true),
            vec![Play(Sound::PeerJoined)]
        );
        // Incoming join request plays a gentle knock (suppressed while deafened).
        let knock = CallBits {
            incoming_joins: 1,
            ..one
        };
        assert_eq!(
            actions(in_call(one), in_call(knock), false),
            vec![Play(Sound::JoinRequest)]
        );
        assert_eq!(actions(in_call(knock), in_call(one), false), vec![]);
        let deaf_knock = CallBits {
            incoming_joins: 1,
            ..deaf_one
        };
        assert_eq!(actions(in_call(deaf_one), in_call(deaf_knock), false), vec![]);
    }

    #[test]
    fn digest_reads_the_ui_state() {
        let mut s = UiState {
            phase: Phase::Incoming {
                peer_name: "Bob".into(),
                peer_id: "id".into(),
                room_peers: vec![],
            },
            ..Default::default()
        };
        assert_eq!(SoundDigest::of(&s), phase(Incoming));
        let mut info = crate::call::CallInfo::new("Bob".into(), "id".into(), true);
        info.sharing = Some("Screen 1".into());
        s.call = Some(info);
        s.phase = Phase::InCall;
        assert_eq!(
            SoundDigest::of(&s),
            in_call(CallBits {
                muted: true,
                sharing: true,
                connected_peers: 1,
                ..Default::default()
            })
        );
    }
}
