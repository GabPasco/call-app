//! The controller task: a single async loop that owns the node and the call session.
//!
//! Everything that can take time (binding, dialing, fetching the ticket, accepting)
//! runs in spawned tasks that report back through an internal channel, so the loop
//! itself never blocks and commands are always handled promptly.

use std::collections::HashMap;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use call_net::{Call, Control, NetEvent, Node};
use call_proto::PROTOCOL_VERSION;
use call_video::CaptureSource;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::logic::{
    Activity, CloseAction, HELLO_TIMEOUT, IncomingCtx, IncomingDecision, RECONNECT_WINDOW,
    RING_TIMEOUT, deafen_transition, decide_incoming, on_close, short_id,
};
use super::media::{AudioCmd, Media, MediaParams, ShareRequest, VideoCmd};
use super::{CallInfo, Command, NoticeKind, Phase, Shared};
use crate::call_log::{
    AudioConfigSnapshot, CallLogSession, CallStartInfo, LogEvent, ShareConfigSnapshot, round3,
};

/// Time given to a final control message (Bye / Decline) to reach the peer before closing.
const FLUSH_DELAY: Duration = Duration::from_millis(400);
const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
const REDIAL_TIMEOUT: Duration = Duration::from_secs(10);
const REDIAL_BACKOFF: Duration = Duration::from_secs(2);
const TICKET_REFRESH: Duration = Duration::from_secs(60);

enum Internal {
    Bound(Result<Node>),
    Ticket(Result<String>),
    Incoming(Call),
    Net { key: u64, ev: NetEvent },
    Dialed { attempt: u64, result: Result<Call> },
}

#[derive(Debug, Clone)]
struct Peer {
    id: String,
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Caller,
    Callee,
}

enum Session {
    None,
    /// `dial` in progress.
    Dialing {
        attempt: u64,
        task: JoinHandle<()>,
        target: String,
        label: String,
        since: Instant,
    },
    /// Connected and sent our Hello; waiting for theirs (or a Decline).
    Ringing {
        key: u64,
        call: Call,
        target: String,
        label: String,
        since: Instant,
    },
    /// They called; waiting for the user to accept.
    Incoming {
        key: u64,
        call: Call,
        peer: Peer,
        since: Instant,
    },
    Active {
        key: u64,
        call: Call,
        peer: Peer,
        role: Role,
        media: Media,
        got_bye: bool,
        target: Option<String>,
    },
    Reconnecting {
        peer: Peer,
        role: Role,
        deadline: Instant,
        target: Option<String>,
        /// Caller side: the redial in flight.
        redial: Option<(u64, JoinHandle<()>)>,
        /// Caller side: a redialed connection waiting for the peer's Hello.
        call: Option<(u64, Call)>,
        attempts: u32,
    },
}

/// An incoming connection that hasn't sent its Hello yet.
struct Pending {
    call: Call,
    deadline: Instant,
}

pub(super) struct Controller {
    shared: Shared,
    cmd_rx: Option<mpsc::UnboundedReceiver<Command>>,
    tx: mpsc::UnboundedSender<Internal>,
    rx: Option<mpsc::UnboundedReceiver<Internal>>,
    node: Option<Node>,
    binding: bool,
    background: Vec<JoinHandle<()>>,
    session: Session,
    pending: HashMap<u64, Pending>,
    next_key: u64,
    next_attempt: u64,
    epoch: Instant,
    last_ping: Instant,
    muted: bool,
    deafened: bool,
    muted_before_deafen: bool,
    /// What we were sharing, so a reconnect can resume it.
    last_share: Option<CaptureSource>,
    /// Active JSONL diagnostic log for the current call (spans reconnects).
    call_log: Option<CallLogSession>,
}

impl Controller {
    pub fn new(shared: Shared, cmd_rx: mpsc::UnboundedReceiver<Command>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            shared,
            cmd_rx: Some(cmd_rx),
            tx,
            rx: Some(rx),
            node: None,
            binding: false,
            background: Vec::new(),
            session: Session::None,
            pending: HashMap::new(),
            next_key: 1,
            next_attempt: 1,
            epoch: Instant::now(),
            last_ping: Instant::now(),
            muted: false,
            deafened: false,
            muted_before_deafen: false,
            last_share: None,
            call_log: None,
        }
    }

    pub async fn run(mut self) {
        let (Some(mut cmd_rx), Some(mut rx)) = (self.cmd_rx.take(), self.rx.take()) else {
            return;
        };
        self.start_bind();
        let mut ticker = tokio::time::interval(Duration::from_millis(250));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    Some(Command::Shutdown) | None => break,
                    Some(cmd) => self.on_command(cmd),
                },
                Some(msg) = rx.recv() => self.on_internal(msg),
                _ = ticker.tick() => self.on_tick(),
            }
        }
        self.shutdown().await;
    }

    // ------------------------------------------------------------ helpers

    fn record_log(&self, event: LogEvent) {
        if let Some(log) = &self.call_log {
            log.record(event);
        }
    }

    fn start_call_log(&mut self, role: Role, peer: &Peer) -> Option<PathBuf> {
        if let Some(mut old) = self.call_log.take() {
            old.finish("replaced");
        }
        let cfg = self.shared.config().clone();
        if !self.shared.log_config.enabled_for(cfg.call_logging) {
            return None;
        }
        let local_id = self.node.as_ref().map(Node::id);
        let start = CallStartInfo {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol_version: PROTOCOL_VERSION,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            profile: self.shared.log_config.profile.clone(),
            role: match role {
                Role::Caller => "caller".to_string(),
                Role::Callee => "callee".to_string(),
            },
            local_id,
            peer_id: peer.id.clone(),
            peer_name: peer.name.clone(),
            audio_config: AudioConfigSnapshot {
                input_device: cfg.input_device.clone(),
                output_device: cfg.output_device.clone(),
                denoise: cfg.denoise,
                output_volume: round3(cfg.output_volume),
                share_volume: round3(cfg.share_volume),
                muted: self.muted,
                deafened: self.deafened,
            },
            share_config: ShareConfigSnapshot {
                max_resolution: cfg.share_max_resolution.label().to_string(),
                fps: cfg.share_fps,
                share_audio: cfg.share_audio,
            },
            encodable_codecs: call_video::encodable_codecs()
                .into_iter()
                .map(|c| c.name().to_string())
                .collect(),
            decodable_codecs: call_video::decodable_codecs()
                .into_iter()
                .map(|c| c.name().to_string())
                .collect(),
            has_hardware_encoder: call_video::has_hardware_encoder(),
        };
        match CallLogSession::start(&self.shared.log_config.dir, start) {
            Ok(session) => {
                let path = session.path().to_path_buf();
                tracing::info!("call log: {}", path.display());
                self.call_log = Some(session);
                Some(path)
            }
            Err(e) => {
                tracing::warn!("could not start call log: {e:#}");
                None
            }
        }
    }

    fn set_phase(&self, phase: Phase) {
        self.shared.update(|s| s.phase = phase);
    }

    fn display_name(&self) -> String {
        self.shared.config().display_name.clone()
    }

    fn hello(&self) -> Control {
        Control::Hello {
            version: PROTOCOL_VERSION,
            display_name: self.display_name(),
        }
    }

    /// A contact's saved name wins over the name the peer announces.
    fn peer_name(&self, id: &str, announced: &str) -> String {
        if let Some(c) = self.shared.config().contact(id) {
            return c.name.clone();
        }
        let announced = announced.trim();
        if announced.is_empty() {
            short_id(id)
        } else {
            announced.chars().take(64).collect()
        }
    }

    fn new_key(&mut self) -> u64 {
        let k = self.next_key;
        self.next_key += 1;
        k
    }

    /// Forward a call's events into the controller loop, tagged with `key`.
    fn pump(&mut self, call: &Call) -> u64 {
        let key = self.new_key();
        let events = call.events();
        let tx = self.tx.clone();
        let watched = call.clone();
        let spawned = thread::Builder::new()
            .name(format!("call-events-{key}"))
            .spawn(move || {
                let mut closed_since: Option<Instant> = None;
                loop {
                    match events.recv_timeout(Duration::from_millis(500)) {
                        Ok(ev) => {
                            let last = matches!(ev, NetEvent::Closed { .. });
                            if tx.send(Internal::Net { key, ev }).is_err() || last {
                                return;
                            }
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                            let _ = tx.send(Internal::Net {
                                key,
                                ev: NetEvent::Closed {
                                    reason: "connection lost".into(),
                                },
                            });
                            return;
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                            if tx.is_closed() {
                                return;
                            }
                            // Safety net in case the Closed event never comes.
                            if watched.is_closed() {
                                let since = *closed_since.get_or_insert_with(Instant::now);
                                if since.elapsed() > Duration::from_secs(3) {
                                    let _ = tx.send(Internal::Net {
                                        key,
                                        ev: NetEvent::Closed {
                                            reason: "connection closed".into(),
                                        },
                                    });
                                    return;
                                }
                            }
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            tracing::error!("could not spawn event thread: {e}");
        }
        key
    }

    fn send(&self, call: &Call, msg: Control) {
        if let Err(e) = call.send_control(msg) {
            tracing::debug!("send_control failed: {e:#}");
        }
    }

    /// Send a final message, then close once it had time to go out.
    fn send_and_close(&self, call: Call, msg: Option<Control>, reason: &'static str) {
        if let Some(msg) = msg {
            self.send(&call, msg);
        }
        tokio::spawn(async move {
            tokio::time::sleep(FLUSH_DELAY).await;
            call.close(reason);
        });
    }

    fn activity(&self) -> Activity<'_> {
        if self.node.is_none() {
            return Activity::Unavailable;
        }
        match &self.session {
            Session::None => Activity::Idle,
            Session::Dialing { .. } | Session::Ringing { .. } | Session::Incoming { .. } => {
                Activity::Busy { peer_id: None }
            }
            Session::Active { peer, .. } => Activity::Busy {
                peer_id: Some(&peer.id),
            },
            Session::Reconnecting { peer, .. } => Activity::AwaitingReconnect { peer_id: &peer.id },
        }
    }

    // ------------------------------------------------------------ node lifecycle

    fn start_bind(&mut self) {
        if self.binding || self.node.is_some() {
            return;
        }
        self.binding = true;
        self.set_phase(Phase::Starting);
        let key = self.shared.config().secret_key_bytes();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let res = Node::bind(key).await;
            let _ = tx.send(Internal::Bound(res));
        });
    }

    fn on_bound(&mut self, node: Node) {
        self.binding = false;
        let key = node.secret_key();
        if self.shared.config().secret_key_bytes() != Some(key) {
            self.shared.edit_config(|c| c.set_secret_key(&key));
        }
        let id = node.id();
        tracing::info!("node online, id {id}");
        self.shared.update(|s| {
            s.my_id = Some(id);
            s.phase = Phase::Idle;
        });

        // Ticket: fetch now, then refresh in case our addresses change.
        let (n, tx) = (node.clone(), self.tx.clone());
        self.background.push(tokio::spawn(async move {
            loop {
                let res = n.ticket().await;
                let ok = res.is_ok();
                if tx.send(Internal::Ticket(res)).is_err() {
                    return;
                }
                tokio::time::sleep(if ok {
                    TICKET_REFRESH
                } else {
                    Duration::from_secs(5)
                })
                .await;
            }
        }));

        // Accept loop: runs for the node's whole life.
        let (n, tx) = (node.clone(), self.tx.clone());
        self.background.push(tokio::spawn(async move {
            loop {
                match n.accept().await {
                    Ok(Some(call)) => {
                        if tx.send(Internal::Incoming(call)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(e) => {
                        tracing::warn!("accept failed: {e:#}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }));
        self.node = Some(node);
    }

    async fn shutdown(&mut self) {
        // Closing the call below can take a couple of seconds; don't keep ringing.
        self.shared.silence_sounds();
        match std::mem::replace(&mut self.session, Session::None) {
            Session::Active { call, .. } => {
                self.send(&call, Control::Bye);
                tokio::time::sleep(FLUSH_DELAY).await;
                call.close("hung up");
            }
            Session::Incoming { call, .. } => {
                self.send(
                    &call,
                    Control::Decline {
                        reason: "app closed".into(),
                    },
                );
                tokio::time::sleep(FLUSH_DELAY).await;
                call.close("declined");
            }
            Session::Ringing { call, .. } => call.close("cancelled"),
            Session::Dialing { task, .. } => task.abort(),
            Session::Reconnecting { redial, call, .. } => {
                if let Some((_, t)) = redial {
                    t.abort();
                }
                if let Some((_, c)) = call {
                    c.close("hung up");
                }
            }
            Session::None => {}
        }
        for (_, p) in self.pending.drain() {
            p.call.close("shutting down");
        }
        for t in self.background.drain(..) {
            t.abort();
        }
        if let Some(mut log) = self.call_log.take()
            && let Some(done) = log.finish_and_flush("app shutdown")
        {
            let _ = tokio::time::timeout(Duration::from_secs(1), done).await;
        }
        if let Some(node) = self.node.take()
            && tokio::time::timeout(Duration::from_secs(2), node.shutdown())
                .await
                .is_err()
        {
            tracing::warn!("node shutdown timed out");
        }
        tracing::info!("controller stopped");
    }

    // ------------------------------------------------------------ commands

    fn on_command(&mut self, cmd: Command) {
        tracing::debug!(?cmd, "command");
        match cmd {
            Command::Dial { target, label } => self.dial(target, label),
            Command::Cancel => self.cancel(),
            Command::Accept => self.accept(),
            Command::Decline => {
                if let Session::Incoming { .. } = self.session
                    && let Session::Incoming { call, .. } =
                        std::mem::replace(&mut self.session, Session::None)
                {
                    self.send_and_close(
                        call,
                        Some(Control::Decline {
                            reason: "declined".into(),
                        }),
                        "declined",
                    );
                    self.set_phase(Phase::Idle);
                }
            }
            Command::HangUp => self.hang_up(),
            Command::SetMuted(m) => {
                let prev_deafened = self.deafened;
                self.muted = m;
                if !m && self.deafened {
                    self.deafened = false;
                    self.muted_before_deafen = false;
                }
                if let Session::Active { call, media, .. } = &self.session {
                    media.audio(AudioCmd::SetMuted(m));
                    if prev_deafened != self.deafened {
                        media.audio(AudioCmd::SetDeafened(self.deafened));
                    }
                    self.send(call, Control::Muted(m));
                }
                self.record_log(LogEvent::AudioSettingChanged {
                    source: "local".into(),
                    muted: Some(m),
                    deafened: (prev_deafened != self.deafened).then_some(self.deafened),
                    denoise: None,
                    output_volume: None,
                    share_volume: None,
                });
                let deafened = self.deafened;
                self.shared.update_call(|c| {
                    c.muted = m;
                    c.deafened = deafened;
                });
            }
            Command::SetDeafened(want) => {
                let (prev_d, prev_m) = (self.deafened, self.muted);
                let (d, m, before) =
                    deafen_transition(self.deafened, self.muted, self.muted_before_deafen, want);
                self.deafened = d;
                self.muted = m;
                self.muted_before_deafen = before;
                if let Session::Active { call, media, .. } = &self.session {
                    if d != prev_d {
                        media.audio(AudioCmd::SetDeafened(d));
                    }
                    if m != prev_m {
                        media.audio(AudioCmd::SetMuted(m));
                        self.send(call, Control::Muted(m));
                    }
                }
                if d != prev_d || m != prev_m {
                    self.record_log(LogEvent::AudioSettingChanged {
                        source: "local".into(),
                        muted: (m != prev_m).then_some(m),
                        deafened: (d != prev_d).then_some(d),
                        denoise: None,
                        output_volume: None,
                        share_volume: None,
                    });
                }
                self.shared.update_call(|c| {
                    c.deafened = d;
                    c.muted = m;
                });
            }
            Command::StartShare(src) => {
                if let Session::Active { media, .. } = &self.session {
                    let req = self.share_request(src.clone());
                    self.last_share = Some(src);
                    self.shared.update_call(|c| c.share_starting = true);
                    media.video(VideoCmd::StartShare(req));
                }
            }
            Command::StopShare => {
                self.last_share = None;
                if let Session::Active { media, .. } = &self.session {
                    media.video(VideoCmd::StopShare);
                }
            }
            Command::ApplyShareSettings => {
                if let Some(src) = self.last_share.clone()
                    && let Session::Active { media, .. } = &self.session
                {
                    let req = self.share_request(src);
                    media.video(VideoCmd::UpdateShareSettings(req));
                }
            }
            Command::RequestKeyframe => {
                if let Session::Active { call, .. } = &self.session {
                    self.record_log(LogEvent::KeyframeRequest {
                        direction: "sent".into(),
                    });
                    self.send(call, Control::RequestKeyframe);
                }
            }
            Command::ApplyAudioSettings => {
                if let Session::Active { media, .. } = &self.session {
                    let (denoise, volume, share_volume) = {
                        let c = self.shared.config();
                        (c.denoise, c.output_volume, c.share_volume)
                    };
                    media.audio(AudioCmd::SetDenoise(denoise));
                    media.audio(AudioCmd::SetVolume(volume));
                    media.audio(AudioCmd::SetShareVolume(share_volume));
                    self.record_log(LogEvent::AudioSettingChanged {
                        source: "local".into(),
                        muted: None,
                        deafened: None,
                        denoise: Some(denoise),
                        output_volume: Some(round3(volume)),
                        share_volume: Some(round3(share_volume)),
                    });
                }
            }
            Command::RestartAudio => {
                if let Session::Active { media, .. } = &self.session {
                    media.audio(AudioCmd::Restart(self.shared.config().audio_config()));
                }
            }
            Command::Retry => self.start_bind(),
            Command::Shutdown => {} // handled by the run loop
        }
    }

    fn dial(&mut self, target: String, label: String) {
        let Some(node) = self.node.clone() else {
            self.shared.notify(
                NoticeKind::Error,
                "Still connecting to the network, try again in a moment.",
            );
            return;
        };
        if !matches!(self.session, Session::None) {
            self.shared
                .notify(NoticeKind::Error, "Finish the current call first.");
            return;
        }
        let attempt = self.next_attempt;
        self.next_attempt += 1;
        let tx = self.tx.clone();
        let t = target.clone();
        let task = tokio::spawn(async move {
            let result = match tokio::time::timeout(DIAL_TIMEOUT, node.dial(&t)).await {
                Ok(r) => r,
                Err(_) => Err(anyhow::anyhow!("timed out")),
            };
            let _ = tx.send(Internal::Dialed { attempt, result });
        });
        let since = Instant::now();
        tracing::info!("dialing {label}");
        self.set_phase(Phase::Outgoing {
            peer_label: label.clone(),
            peer_id: target.clone(),
            ringing: false,
            since,
        });
        self.session = Session::Dialing {
            attempt,
            task,
            target,
            label,
            since,
        };
    }

    fn cancel(&mut self) {
        let label = match std::mem::replace(&mut self.session, Session::None) {
            Session::Dialing { task, label, .. } => {
                task.abort();
                label
            }
            Session::Ringing { call, label, .. } => {
                call.close("cancelled");
                label
            }
            other => {
                self.session = other;
                if matches!(self.session, Session::Reconnecting { .. }) {
                    self.hang_up();
                }
                return;
            }
        };
        self.set_phase(Phase::Idle);
        self.shared
            .notify(NoticeKind::Info, format!("Call to {label} cancelled"));
    }

    fn accept(&mut self) {
        if !matches!(self.session, Session::Incoming { .. }) {
            return;
        }
        let Session::Incoming {
            key, call, peer, ..
        } = std::mem::replace(&mut self.session, Session::None)
        else {
            return;
        };
        self.send(&call, self.hello());
        self.muted = false;
        self.deafened = false;
        self.muted_before_deafen = false;
        self.last_share = None;
        self.shared.frame.clear();
        let log_path = self.start_call_log(Role::Callee, &peer);
        let mut info = CallInfo::new(peer.name.clone(), peer.id.clone(), false);
        info.log_path = log_path;
        self.shared.update(|s| s.call = Some(info));
        self.activate(key, call, peer, Role::Callee, None);
    }

    fn hang_up(&mut self) {
        match std::mem::replace(&mut self.session, Session::None) {
            Session::Active { call, media, .. } => {
                drop(media);
                self.send_and_close(call, Some(Control::Bye), "hung up");
            }
            Session::Reconnecting { redial, call, .. } => {
                if let Some((_, t)) = redial {
                    t.abort();
                }
                if let Some((_, c)) = call {
                    self.send_and_close(c, Some(Control::Bye), "hung up");
                }
            }
            Session::Incoming { call, .. } => {
                self.send_and_close(
                    call,
                    Some(Control::Decline {
                        reason: "declined".into(),
                    }),
                    "declined",
                );
            }
            Session::Dialing { task, .. } => task.abort(),
            Session::Ringing { call, .. } => call.close("cancelled"),
            Session::None => return,
        }
        self.finish_with_reason(Some((NoticeKind::Info, "Call ended".to_string())), "hung up");
    }

    /// Back to idle after a call: clear call state and show `notice`.
    fn finish(&mut self, notice: Option<(NoticeKind, String)>) {
        self.finish_with_reason(notice, "call ended");
    }

    fn finish_with_reason(&mut self, notice: Option<(NoticeKind, String)>, reason: &str) {
        if let Some(mut log) = self.call_log.take() {
            log.finish(reason);
        }
        self.session = Session::None;
        self.muted = false;
        self.deafened = false;
        self.muted_before_deafen = false;
        self.last_share = None;
        self.shared.frame.clear();
        self.shared.update(|s| {
            s.call = None;
            s.phase = Phase::Idle;
        });
        if let Some((kind, text)) = notice {
            self.shared.notify(kind, text);
        }
    }

    /// Enter (or resume) the in-call state on `call` and start media.
    fn activate(
        &mut self,
        key: u64,
        call: Call,
        mut peer: Peer,
        role: Role,
        target: Option<String>,
    ) {
        // Refresh from contacts so an in-call rename survives caller-side reconnects.
        peer.name = self.peer_name(&peer.id, &peer.name);
        // Lets the peer pick the best codec for its shares (hardware AV1/HEVC).
        self.send(&call, Control::VideoDecoders(call_video::decodable_codecs()));
        if self.muted {
            self.send(&call, Control::Muted(true));
        }
        let (audio, volume, share_volume) = {
            let c = self.shared.config();
            (c.audio_config(), c.output_volume, c.share_volume)
        };
        let share = self.last_share.clone().map(|s| self.share_request(s));
        let resuming_share = share.is_some();
        let media = Media::start(MediaParams {
            call: call.clone(),
            shared: self.shared.clone(),
            audio,
            volume,
            share_volume,
            muted: self.muted,
            deafened: self.deafened,
            share,
            call_log: self.call_log.as_ref().and_then(CallLogSession::handle),
        });
        tracing::info!("in call with {} ({})", peer.name, peer.id);
        let name = peer.name.clone();
        self.shared.update(|s| {
            if let Some(c) = s.call.as_mut() {
                c.peer_name = name;
                c.muted = self.muted;
                c.deafened = self.deafened;
                c.share_starting = resuming_share;
            }
            s.phase = Phase::InCall;
        });
        self.last_ping = Instant::now() - Duration::from_secs(1);
        self.session = Session::Active {
            key,
            call,
            peer,
            role,
            media,
            got_bye: false,
            target,
        };
    }

    // ------------------------------------------------------------ internal events

    fn on_internal(&mut self, msg: Internal) {
        match msg {
            Internal::Bound(Ok(node)) => self.on_bound(node),
            Internal::Bound(Err(e)) => {
                self.binding = false;
                tracing::error!("could not start node: {e:#}");
                self.set_phase(Phase::Failed {
                    error: format!("{e:#}"),
                });
            }
            Internal::Ticket(Ok(t)) => self.shared.update(|s| {
                s.ticket = Some(t);
                s.ticket_error = None;
            }),
            Internal::Ticket(Err(e)) => {
                tracing::warn!("could not create ticket: {e:#}");
                self.shared
                    .update(|s| s.ticket_error = Some(format!("{e:#}")));
            }
            Internal::Incoming(call) => {
                let key = self.pump(&call);
                tracing::info!("incoming connection from {}", call.remote_id());
                self.pending.insert(
                    key,
                    Pending {
                        call,
                        deadline: Instant::now() + HELLO_TIMEOUT,
                    },
                );
            }
            Internal::Net { key, ev } => self.on_net(key, ev),
            Internal::Dialed { attempt, result } => self.on_dialed(attempt, result),
        }
    }

    fn on_dialed(&mut self, attempt: u64, result: Result<Call>) {
        let is_dial = matches!(self.session, Session::Dialing { attempt: a, .. } if a == attempt);
        let is_redial = matches!(&self.session, Session::Reconnecting { redial: Some((a, _)), .. } if *a == attempt);

        if is_dial {
            let Session::Dialing {
                target,
                label,
                since,
                ..
            } = std::mem::replace(&mut self.session, Session::None)
            else {
                return;
            };
            match result {
                Ok(call) => {
                    let key = self.pump(&call);
                    self.send(&call, self.hello());
                    tracing::info!("connected to {label}, ringing");
                    self.set_phase(Phase::Outgoing {
                        peer_label: label.clone(),
                        peer_id: target.clone(),
                        ringing: true,
                        since,
                    });
                    self.session = Session::Ringing {
                        key,
                        call,
                        target,
                        label,
                        since,
                    };
                }
                Err(e) => {
                    let detail = format!("{e:#}");
                    let text = if detail.contains("timed out") {
                        format!("Couldn't reach {label}. Their device didn't answer in time.")
                    } else {
                        format!(
                            "Couldn't reach {label}. They may be offline or have the app closed."
                        )
                    };
                    self.finish(None);
                    self.shared
                        .notify_detail(NoticeKind::Error, text, Some(detail));
                }
            }
        } else if is_redial {
            if let Session::Reconnecting { redial, .. } = &mut self.session {
                *redial = None;
            }
            match result {
                Ok(call) => {
                    let key = self.pump(&call);
                    self.send(&call, self.hello());
                    tracing::info!("redialed; waiting for the peer's hello");
                    if let Session::Reconnecting { call: slot, .. } = &mut self.session {
                        *slot = Some((key, call));
                    }
                }
                Err(e) => {
                    let attempts = match &self.session {
                        Session::Reconnecting { attempts, .. } => Some(*attempts),
                        _ => None,
                    };
                    tracing::info!("redial failed: {e:#}");
                    self.record_log(LogEvent::Reconnect {
                        phase: "redial_failed".into(),
                        reason: Some(format!("{e:#}")),
                        attempt: attempts,
                    });
                    self.schedule_redial(REDIAL_BACKOFF);
                }
            }
        } else if let Ok(call) = result {
            // Stale result (cancelled meanwhile).
            call.close("cancelled");
        }
    }

    fn schedule_redial(&mut self, delay: Duration) {
        let Some(node) = self.node.clone() else {
            return;
        };
        let attempt = self.next_attempt;
        self.next_attempt += 1;
        let Session::Reconnecting {
            peer,
            target,
            redial,
            attempts,
            deadline,
            ..
        } = &mut self.session
        else {
            return;
        };
        if Instant::now() + delay >= *deadline {
            return; // the tick will end the call at the deadline
        }
        // Alternate between the original ticket (has addresses) and the bare id (discovery).
        let t = match target {
            Some(t) if attempts.is_multiple_of(2) => t.clone(),
            _ => peer.id.clone(),
        };
        *attempts += 1;
        let tx = self.tx.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let result = match tokio::time::timeout(REDIAL_TIMEOUT, node.dial(&t)).await {
                Ok(r) => r,
                Err(_) => Err(anyhow::anyhow!("timed out")),
            };
            let _ = tx.send(Internal::Dialed { attempt, result });
        });
        *redial = Some((attempt, task));
    }

    fn on_net(&mut self, key: u64, ev: NetEvent) {
        if self.pending.contains_key(&key) {
            match ev {
                NetEvent::Control(Control::Hello {
                    version,
                    display_name,
                }) => {
                    if let Some(p) = self.pending.remove(&key) {
                        self.on_incoming_hello(key, p.call, version, &display_name);
                    }
                }
                NetEvent::Closed { reason } => {
                    tracing::debug!("pending incoming closed: {reason}");
                    self.pending.remove(&key);
                }
                NetEvent::Control(other) => tracing::debug!("ignoring {other:?} before hello"),
            }
            return;
        }

        match self.session {
            Session::Ringing { key: k, .. } if k == key => self.on_ringing_event(ev),
            Session::Incoming { key: k, .. } if k == key => {
                if let NetEvent::Closed { .. } | NetEvent::Control(Control::Bye) = ev
                    && let Session::Incoming { call, peer, .. } =
                        std::mem::replace(&mut self.session, Session::None)
                {
                    call.close("cancelled");
                    self.finish(Some((
                        NoticeKind::Info,
                        format!("Missed call from {}", peer.name),
                    )));
                }
            }
            Session::Active { key: k, .. } if k == key => self.on_active_event(ev),
            Session::Reconnecting {
                call: Some((k, _)), ..
            } if k == key => self.on_redialed_event(ev),
            _ => {} // stale connection
        }
    }

    fn on_incoming_hello(&mut self, key: u64, call: Call, version: u16, announced: &str) {
        let peer_id = call.remote_id();
        let name = self.peer_name(&peer_id, announced);
        let (only_contacts, is_contact) = {
            let c = self.shared.config();
            (c.only_contacts_can_call, c.is_contact(&peer_id))
        };
        let decision = decide_incoming(IncomingCtx {
            activity: self.activity(),
            peer_id: &peer_id,
            peer_version: version,
            our_version: PROTOCOL_VERSION,
            only_contacts,
            is_contact,
        });
        tracing::info!("incoming call from {name} ({peer_id}): {decision:?}");
        match decision {
            IncomingDecision::Ring => {
                self.shared.update(|s| {
                    s.phase = Phase::Incoming {
                        peer_name: name.clone(),
                        peer_id: peer_id.clone(),
                    }
                });
                // Bring the window back from the tray; the UI then asks for
                // attention. Non-blocking: it only queues viewport commands.
                crate::desktop::window::reveal_for_incoming_call();
                self.session = Session::Incoming {
                    key,
                    call,
                    peer: Peer { id: peer_id, name },
                    since: Instant::now(),
                };
            }
            IncomingDecision::Resume => {
                let target = match std::mem::replace(&mut self.session, Session::None) {
                    Session::Active {
                        call: old,
                        media,
                        target,
                        ..
                    } => {
                        drop(media);
                        old.close("replaced by a new connection");
                        target
                    }
                    Session::Reconnecting {
                        redial,
                        call: redialed,
                        target,
                        ..
                    } => {
                        if let Some((_, t)) = redial {
                            t.abort();
                        }
                        if let Some((_, c)) = redialed {
                            c.close("replaced by a new connection");
                        }
                        target
                    }
                    _ => None,
                };
                // They dialed this time, so from now on we are the side that waits.
                self.send(&call, self.hello());
                self.record_log(LogEvent::Reconnect {
                    phase: "resumed".into(),
                    reason: Some("peer redialed".into()),
                    attempt: None,
                });
                self.prepare_resume();
                self.activate(key, call, Peer { id: peer_id, name }, Role::Callee, target);
                self.shared.notify(NoticeKind::Info, "Reconnected");
            }
            IncomingDecision::Decline(reason) => {
                let notice = match self.activity() {
                    Activity::Idle => Some(format!("Blocked a call from {name}: {reason}")),
                    Activity::Busy { .. } | Activity::AwaitingReconnect { .. } => {
                        Some(format!("Missed a call from {name} ({reason})"))
                    }
                    Activity::Unavailable => None,
                };
                self.send_and_close(call, Some(Control::Decline { reason }), "declined");
                if let Some(n) = notice {
                    self.shared.notify(NoticeKind::Info, n);
                }
            }
        }
    }

    /// Sharing `source` with the configured settings.
    fn share_request(&self, source: CaptureSource) -> ShareRequest {
        let c = self.shared.config();
        ShareRequest {
            source,
            settings: c.share_settings(),
            codec_pref: c.share_codec.video_codec(),
            max_bitrate_kbps: c.share_max_bitrate_kbps,
            audio: c.share_audio,
        }
    }

    /// Reset per-connection call info before resuming on a new connection.
    fn prepare_resume(&self) {
        // The shares stop here and restart on the new connection: no share cues.
        self.shared.quiet_share_sounds();
        self.shared.frame.clear();
        self.shared.update_call(|c| {
            c.peer_muted = false;
            c.remote_share = None;
            c.remote_share_fps = 0;
            c.remote_share_audio = false;
            c.sharing = None;
            c.sharing_source = None;
            c.sharing_resolution = None;
            c.sharing_fps = 0;
            c.sharing_audio = false;
            c.stats = Default::default();
        });
    }

    fn on_ringing_event(&mut self, ev: NetEvent) {
        let Session::Ringing { label, .. } = &self.session else {
            return;
        };
        let label = label.clone();
        match ev {
            NetEvent::Control(Control::Hello {
                version,
                display_name,
            }) => {
                let Session::Ringing {
                    key, call, target, ..
                } = std::mem::replace(&mut self.session, Session::None)
                else {
                    return;
                };
                if version != PROTOCOL_VERSION {
                    call.close("incompatible version");
                    self.finish(Some((
                        NoticeKind::Error,
                        format!("{label} uses an incompatible app version (protocol v{version}, we use v{PROTOCOL_VERSION})"),
                    )));
                    return;
                }
                let id = call.remote_id();
                let name = self.peer_name(&id, &display_name);
                let peer = Peer {
                    id: id.clone(),
                    name: name.clone(),
                };
                self.muted = false;
                self.deafened = false;
                self.muted_before_deafen = false;
                self.last_share = None;
                self.shared.frame.clear();
                let log_path = self.start_call_log(Role::Caller, &peer);
                let mut info = CallInfo::new(name, id, false);
                info.log_path = log_path;
                self.shared.update(|s| s.call = Some(info));
                self.activate(key, call, peer, Role::Caller, Some(target));
            }
            NetEvent::Control(Control::Decline { reason }) => {
                if let Session::Ringing { call, .. } =
                    std::mem::replace(&mut self.session, Session::None)
                {
                    call.close("declined");
                }
                self.finish(Some((
                    NoticeKind::Info,
                    format!("{label} declined the call: {reason}"),
                )));
            }
            NetEvent::Closed { reason } => {
                self.session = Session::None;
                self.finish(None);
                self.shared.notify_detail(
                    NoticeKind::Error,
                    format!("Call to {label} didn't go through. The connection closed before they answered."),
                    Some(reason.to_string()),
                );
            }
            NetEvent::Control(_) => {}
        }
    }

    fn on_active_event(&mut self, ev: NetEvent) {
        let Session::Active {
            call,
            media,
            peer,
            got_bye,
            ..
        } = &mut self.session
        else {
            return;
        };
        match ev {
            NetEvent::Control(msg) => match msg {
                Control::ScreenShareStarted {
                    width,
                    height,
                    fps,
                    audio,
                } => {
                    tracing::info!(
                        "{} started sharing ({width}x{height}@{fps}, audio: {audio})",
                        peer.name
                    );
                    if let Some(log) = &self.call_log {
                        log.record(LogEvent::RemoteShareStart {
                            width,
                            height,
                            fps,
                            audio,
                        });
                    }
                    media.video(VideoCmd::ResetReceiver);
                    // A new share is a new audio stream: drop the old one's playback.
                    media.audio(AudioCmd::EndShareAudio);
                    self.shared.frame.clear();
                    self.shared.update_call(|c| {
                        c.remote_share = Some((width, height));
                        c.remote_share_fps = fps;
                        c.remote_share_audio = audio;
                    });
                }
                Control::ScreenShareStopped => {
                    if let Some(log) = &self.call_log {
                        log.record(LogEvent::RemoteShareStop);
                    }
                    media.video(VideoCmd::ResetReceiver);
                    media.audio(AudioCmd::EndShareAudio);
                    self.shared.frame.clear();
                    self.shared.update_call(|c| {
                        c.remote_share = None;
                        c.remote_share_fps = 0;
                        c.remote_share_audio = false;
                    });
                }
                Control::RequestKeyframe => {
                    if let Some(log) = &self.call_log {
                        log.record(LogEvent::KeyframeRequest {
                            direction: "received".into(),
                        });
                    }
                    media.video(VideoCmd::RequestKeyframe);
                }
                Control::VideoDecoders(codecs) => {
                    tracing::info!(?codecs, "{} can decode", peer.name);
                    if let Some(log) = &self.call_log {
                        log.record(LogEvent::PeerDecoders {
                            codecs: codecs.iter().map(|c| c.name().to_string()).collect(),
                        });
                    }
                    let mut list = codecs.clone();
                    if !list.contains(&call_video::VideoCodec::H264) {
                        list.push(call_video::VideoCodec::H264);
                    }
                    self.shared.update_call(|c| c.peer_decoders = list);
                    media.video(VideoCmd::PeerDecoders(codecs));
                }
                Control::Muted(m) => {
                    if let Some(log) = &self.call_log {
                        log.record(LogEvent::AudioSettingChanged {
                            source: "peer".into(),
                            muted: Some(m),
                            deafened: None,
                            denoise: None,
                            output_volume: None,
                            share_volume: None,
                        });
                    }
                    self.shared.update_call(|c| c.peer_muted = m);
                }
                Control::Ping(v) => {
                    let _ = call.send_control(Control::Pong(v));
                }
                Control::Pong(v) => {
                    let now = self.epoch.elapsed().as_millis() as u64;
                    let rtt = now.saturating_sub(v).min(u32::MAX as u64) as u32;
                    self.shared.update_call(|c| c.stats.ping_ms = Some(rtt));
                }
                Control::Bye => {
                    // The Closed event that follows ends the call cleanly.
                    *got_bye = true;
                    call.close("peer hung up");
                }
                Control::Hello { .. } | Control::Decline { .. } => {}
            },
            NetEvent::Closed { reason } => {
                let Session::Active {
                    media,
                    peer,
                    role,
                    got_bye,
                    target,
                    ..
                } = std::mem::replace(&mut self.session, Session::None)
                else {
                    return;
                };
                drop(media);
                let name = self.peer_name(&peer.id, &peer.name);
                tracing::info!("connection to {name} closed: {reason}");
                match on_close(got_bye, role == Role::Caller) {
                    CloseAction::End => self.finish_with_reason(
                        Some((NoticeKind::Info, format!("{name} hung up"))),
                        "peer hung up",
                    ),
                    action => {
                        self.record_log(LogEvent::Reconnect {
                            phase: "started".into(),
                            reason: Some(reason),
                            attempt: None,
                        });
                        let deadline = Instant::now() + RECONNECT_WINDOW;
                        self.prepare_resume();
                        self.set_phase(Phase::Reconnecting { deadline });
                        self.session = Session::Reconnecting {
                            peer,
                            role,
                            deadline,
                            target,
                            redial: None,
                            call: None,
                            attempts: 0,
                        };
                        if action == CloseAction::Redial {
                            self.schedule_redial(Duration::from_millis(500));
                        }
                    }
                }
            }
        }
    }

    /// Events on a connection we redialed during Reconnecting (waiting for Hello).
    fn on_redialed_event(&mut self, ev: NetEvent) {
        match ev {
            NetEvent::Control(Control::Hello { version, .. }) => {
                let Session::Reconnecting {
                    peer,
                    role,
                    target,
                    attempts,
                    call: Some((key, call)),
                    ..
                } = std::mem::replace(&mut self.session, Session::None)
                else {
                    return;
                };
                if version != PROTOCOL_VERSION {
                    call.close("incompatible version");
                    self.finish_with_reason(
                        Some((
                            NoticeKind::Error,
                            "The peer's app version changed; call ended".into(),
                        )),
                        "incompatible version on reconnect",
                    );
                    return;
                }
                self.record_log(LogEvent::Reconnect {
                    phase: "resumed".into(),
                    reason: None,
                    attempt: Some(attempts),
                });
                self.activate(key, call, peer, role, target);
                self.shared.notify(NoticeKind::Info, "Reconnected");
            }
            NetEvent::Control(Control::Decline { reason }) => {
                let name = match std::mem::replace(&mut self.session, Session::None) {
                    Session::Reconnecting {
                        peer,
                        call: Some((_, c)),
                        ..
                    } => {
                        c.close("declined");
                        self.peer_name(&peer.id, &peer.name)
                    }
                    _ => "The peer".into(),
                };
                self.finish_with_reason(
                    Some((
                        NoticeKind::Info,
                        format!("{name} ended the call ({reason})"),
                    )),
                    &format!("peer declined reconnect: {reason}"),
                );
            }
            NetEvent::Closed { reason } => {
                tracing::info!("redialed connection closed: {reason}");
                let attempts = match &mut self.session {
                    Session::Reconnecting { call, attempts, .. } => {
                        *call = None;
                        Some(*attempts)
                    }
                    _ => None,
                };
                self.record_log(LogEvent::Reconnect {
                    phase: "redial_failed".into(),
                    reason: Some(reason),
                    attempt: attempts,
                });
                self.schedule_redial(REDIAL_BACKOFF);
            }
            NetEvent::Control(_) => {}
        }
    }

    // ------------------------------------------------------------ timers

    fn on_tick(&mut self) {
        let now = Instant::now();

        let expired: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| now >= p.deadline)
            .map(|(k, _)| *k)
            .collect();
        for k in expired {
            if let Some(p) = self.pending.remove(&k) {
                tracing::info!(
                    "incoming connection from {} sent no hello; closing",
                    p.call.remote_id()
                );
                p.call.close("no hello");
            }
        }

        match &self.session {
            Session::Dialing { since, label, .. } | Session::Ringing { since, label, .. }
                if now - *since >= RING_TIMEOUT =>
            {
                let label = label.clone();
                match std::mem::replace(&mut self.session, Session::None) {
                    Session::Dialing { task, .. } => task.abort(),
                    Session::Ringing { call, .. } => call.close("no answer"),
                    _ => {}
                }
                self.finish(Some((NoticeKind::Info, format!("No answer from {label}"))));
            }
            Session::Incoming { since, .. } if now - *since >= RING_TIMEOUT => {
                if let Session::Incoming { call, peer, .. } =
                    std::mem::replace(&mut self.session, Session::None)
                {
                    self.send_and_close(
                        call,
                        Some(Control::Decline {
                            reason: "no answer".into(),
                        }),
                        "no answer",
                    );
                    self.finish(Some((
                        NoticeKind::Info,
                        format!("Missed call from {}", peer.name),
                    )));
                }
            }
            Session::Active { call, .. } if now - self.last_ping >= Duration::from_secs(1) => {
                self.last_ping = now;
                let stamp = self.epoch.elapsed().as_millis() as u64;
                let _ = call.send_control(Control::Ping(stamp));
            }
            Session::Reconnecting { deadline, .. } if now >= *deadline => {
                if let Session::Reconnecting {
                    redial,
                    call,
                    peer,
                    attempts,
                    ..
                } = std::mem::replace(&mut self.session, Session::None)
                {
                    if let Some((_, t)) = redial {
                        t.abort();
                    }
                    if let Some((_, c)) = call {
                        c.close("gave up");
                    }
                    let name = self.peer_name(&peer.id, &peer.name);
                    self.record_log(LogEvent::Reconnect {
                        phase: "gave_up".into(),
                        reason: Some("reconnect window expired".into()),
                        attempt: Some(attempts),
                    });
                    self.finish_with_reason(
                        Some((
                            NoticeKind::Error,
                            format!("Lost the connection to {name}"),
                        )),
                        "reconnect timed out",
                    );
                }
            }
            Session::Reconnecting {
                role: Role::Caller,
                redial: None,
                call: None,
                ..
            } => {
                // A redial attempt failed to get scheduled (e.g. right after a failure); keep trying.
                self.schedule_redial(REDIAL_BACKOFF);
            }
            _ => {}
        }
    }
}
