# Wire Protocol & Transport

Source of truth: `crates/proto/src/lib.rs` and `crates/net/src/`.

## Transport Foundation

- **Library:** `iroh` (QUIC over UDP, TLS 1.3 end-to-end encryption, peer identity = 32-byte Ed25519 public key).
- **ALPN:** `b"call-app/1"` (`call_proto::ALPN`).
- **Protocol Version:** `4` (`call_proto::PROTOCOL_VERSION`). Exchanged in `Control::Hello` (`version` and `display_name` remain first so older protocol peers can still be decoded via `LegacyControl` and declined politely).
- **Topology:** Full P2P mesh of 2 to `MAX_ROOM_SIZE = 8` participants (one QUIC connection per pair of peers).
- **NAT traversal:** Direct UDP hole punching with automatic fallback to `iroh` relays (public n0 relays by default). Relays only see encrypted QUIC packets.
- **Congestion control:** **BBRv3** (`noq_proto::congestion::Bbr3Config`) instead of Cubic. BBR paces at measured bottleneck bandwidth and keeps router queues short, avoiding bufferbloat spikes during screen shares.
- **Hard send cap: `1.5 Mbps` per connection** (`call_net::MAX_SEND_KBPS = 1500`), sized for the public iroh relays. `crates/net/src/rate_cap.rs` wraps BBRv3 and clamps the pacing rate it reports to `187 500 B/s`; the QUIC pacer follows that rate, so each connection never sends faster than the cap on average (bursts stay within the pacer's ~10 ms budget) at any RTT, including keyframe bursts, encoder overshoot and retransmissions. It counts QUIC packet bytes (UDP payload). The app budgets its media below it (see *Bandwidth budget* below), so the pacer is a safety net rather than the thing that decides what gets dropped. `Node::bind_local` (tests only) is left uncapped.
- **Idle timeout:** `10 s` (`call_net::IDLE_TIMEOUT`).
- **Chat** uses the same endpoint under its own ALPN, on connections of its own: see *Chat* below. Nothing about calls depends on it.
- **Connection target:** Either an `EndpointTicket` (NodeId + relay + direct addresses) or a bare `EndpointId` (saved contacts resolved via iroh discovery).

## Multiplexing on One QUIC Connection

Each peer-to-peer link in a call (one in 1:1, full mesh in small groups) uses one QUIC connection carrying three traffic classes:

### 1. Control Stream (1 Bidirectional QUIC Stream)

- Priority: `CONTROL_PRIORITY = 10` (ahead of video at `0`).
- **Handshake preamble:** Dialer opens the bidi stream and immediately writes the 4-byte ASCII preamble `b"CALL"` (`CONTROL_PREAMBLE`) so the acceptor's `accept_bi()` unblocks. Acceptor runs incoming handshakes concurrently (bounded by `MAX_PENDING_HANDSHAKES = 32`) with `PREAMBLE_TIMEOUT = 10 s`, so a stalled peer cannot block other peers joining a group simultaneously.
- **Framing:** `[len: u32 BE][postcard body…]`, bounded by `MAX_CONTROL_LEN = 64 KiB`.
- **Messages (`call_proto::Control`):**
  - `Hello { version: u16, display_name: String, room_id: Option<RoomId>, ticket: Option<String>, rejoin: bool, room_peers: Vec<String> }` — first message from both sides; callee replies with `Hello` to accept or `Decline`. `room_id` (`[u8; 16]`) is created by whoever answers a fresh 1:1 call; knowing `room_id` lets a newcomer join the mesh without ringing every member. `rejoin: true` distinguishes mesh/reconnect dials from fresh invites so a peer who already left declines with `"the call is over"` instead of ringing. `room_peers` lists other members already in the room for the incoming-call prompt.
  - `Decline { reason: String }`
  - `ScreenShareStarted { width: u32, height: u32, fps: u32, audio: bool }` — notifies peers that the sender is sharing (and resets receiver/share-audio state if already watching them). Peers reply with `WatchShare(true)` to receive video and shared audio.
  - `ScreenShareStopped` — stops remote share view and resets shared-audio state.
  - `RequestKeyframe` — receiver requests an IDR keyframe to recover from decode errors or frame gaps (sent only to the currently watched sharer).
  - `Muted(bool)` — peer mic mute indicator.
  - `Ping(u64)` / `Pong(u64)` — application-level RTT probe.
  - `Bye` — polite hang-up before closing (removes only that peer from a group room).
  - `VideoDecoders(Vec<VideoCodec>)` — codecs this peer can decode, best-first. Sent once per connection after call establishment; until received, assume `[H264]`.
  - `Roster { room_id: RoomId, members: Vec<PeerMember> }` — full list of connected members (`id`, optional `ticket`, `display_name`), capped on receipt at `MAX_ROSTER_MEMBERS = MAX_ROOM_SIZE` with names/tickets sanitized. Sent whenever a member connects so all peers form a full mesh.
  - `WatchShare(bool)` — tells a sharer whether we want their screen share. Video streams and shared-audio datagrams are sent **only** to peers that sent `WatchShare(true)`.

### Mesh Formation, Glare & Per-Peer Reconnect

- **Deterministic mesh dialing:** When a peer learns about an unknown member via `Roster`, the side with the lower endpoint ID (`my_id < peer_id`) dials immediately (`delay = 0`); the higher ID waits `MESH_FALLBACK = 5 s` before dialing in case the lower ID couldn't reach it.
- **Glare resolution (`keep_own_dial`):** If both sides connect at once, the lower ID keeps its outgoing connection once `Hello` has been sent and closes the duplicate incoming connection; the higher ID accepts the lower ID's connection, so exactly one link survives.
- **Ghost-redial prevention:** Cleanly leaving or timed-out peers are recorded in a `LEFT_PEER_TTL = 30 s` tombstone set so stale `Roster` broadcasts do not redial them.
- **Per-peer reconnect:** Unexpected disconnects enter `Reconnecting` for `RECONNECT_WINDOW = 30 s` per peer (`my_id < peer_id` redials with `rejoin: true`, alternating ticket and bare ID). The room stays in `Phase::InCall` as long as at least one peer remains connected.

### 2. Audio (Unreliable QUIC Datagrams)

Never retransmitted. Voice enables Opus in-band FEC (recovered when the next packet arrives) and falls back to PLC; shared audio uses PLC.

- **Wire layout:** `[kind: u8][seq: u16 BE][timestamp: u32 BE][opus bytes…]`
  - `kind = 0x01` (`AudioStream::Voice`): Microphone, 48 kHz mono Opus, 20 ms frames (`960` samples), ~32 kbps.
  - `kind = 0x02` (`AudioStream::Share`): Screen-share audio, 48 kHz stereo Opus (music mode), 20 ms frames, ~96 kbps (`SHARE_AUDIO_KBPS = 116` including packet overhead).
- Voice and Share each have independent `seq` and `timestamp` spaces and independent jitter buffers on the receiver.
- **Silence continuity:** WASAPI loopback emits nothing during silence, so `ShareAudioCapture` pads silence as tiny Opus frames to keep the stream continuous.
- Oversized datagrams (exceeding `conn.max_datagram_size()`) or send failures are dropped immediately; `send_audio` / `send_share_audio` never block.

### 3. Video (One Unidirectional QUIC Stream per Frame)

Media-over-QUIC style: each encoded access unit gets its own uni stream so frames never head-of-line block each other.

- **Wire layout:** `[frame_id: u32 BE][timestamp_ms: u32 BE][flags: u8][bitstream…]`
  - `flags` bit `0`: `1` = IDR keyframe, `0` = delta frame.
  - `flags` bits `1..=3`: `VideoCodec` (`0 = H264`, `1 = Hevc`, `2 = Av1`).
  - Payload: H.264/HEVC Annex B or AV1 OBUs. Bounded by `MAX_VIDEO_FRAME_LEN = 16 MiB`. Recoverable keyframes must carry in-band codec configuration (SPS / VPS+SPS / AV1 sequence header OBU; `win/encoder.rs` prepends `MF_MT_MPEG_SEQUENCE_HEADER` when a hardware encoder omits it).
- **Codec negotiation:** Sender chooses `VideoCodec::best_common_all(our_hw_encoders, connected_peer_decoders)` in preference order **`AV1 → HEVC → H.264`** (falling back to H.264 if any peer lacks hardware decode for a newer codec). Receiver selects/recreates its decoder based on each keyframe's `codec` field.
- **Stale-frame dropping (sender, `crates/net/src/tasks.rs`):**
  - Queued batch coalescing: if multiple frames queue before dispatch, keep only the newest frame (plus the newest keyframe if the newest frame isn't one).
  - In-flight stream reset (`VIDEO_RESET_CODE = 0x10`): if an earlier non-keyframe stream is still unacknowledged when a newer frame arrives, reset it when either:
    1. it is still in flight `RTT + clamp(RTT / 2, 50 ms, 150 ms) + 25 ms` past when it should have been fully sent (covering peer ACK return, QUIC's 25 ms max ACK delay, and bounded RTT jitter / `ProbeBW_DOWN` pacing slack), OR
    2. not-yet-sent delta-frame bytes exceed `max(2 × cwnd, 64 KiB)` *and* the frame has been in flight for at least `clamp(RTT, 30 ms, 150 ms)` (shedding oldest deltas first until back within budget, so transient BBRv3 ProbeRTT `cwnd` dips or an in-flight keyframe don't starve the link).
  - *When a frame should be fully sent* models the link draining frames in order at `min(0.8 × bandwidth_estimate, 0.8 × cwnd / RTT)` (`VIDEO_RATE_SHARE`; the rest is voice and shared sound): after the frame ahead of it, then its own bytes, upper-bounded by the time to drain the frames still in flight from `now` (so `done_at` never drifts ahead when sending slightly faster than `80%`, recovers as soon as BBR converges, and drops phantom delay from reset frames). While `cwnd / RTT` throttles sending below the bandwidth estimate (e.g. during BBRv3 ProbeRTT), in-flight `done_at` shifts later by the throttled fraction of `dt` (clamped to `100 ms` per step and `350 ms` cumulative per frame so idle gaps don't over-credit and persistently collapsed windows still shed stale frames). Without a bandwidth estimate, `done_at` is when the frame was handed over and every byte counts as unsent.
  - Keyframes are allowed to finish unless superseded by a newer keyframe. Healthy in-flight frames superseded by a new keyframe are counted in `video_tx_inflight_reset_keyframe` (and total `video_tx_inflight_reset`), but excluded from `video_frames_dropped` so recovery keyframes don't trigger false congestion cuts in `BitrateController`.
  - *Why not reset immediately on next frame?* At 30–60 fps, every frame is still in flight when the next frame arrives whenever RTT > 17–33 ms; resetting prematurely would destroy the decode chain.
- **In-order sending (stream priorities):** each frame's stream gets a priority one lower than the frame before it (starting at `0`, back to `0` whenever nothing is in flight), so frames go out whole and in order. noq round-robins streams of equal priority: later deltas overtook a keyframe still being sent, the receiver gave up waiting for it, and the keyframe it asked for reset the one already on the way. Control (`10`) stays ahead of all video.
- **Keyframe requests (sender, `crates/video/src/sharer.rs`):** `RequestKeyframe` is ignored while the sender's last keyframe is still on its way over the link or finished less than `200 ms` ago (`KEYFRAME_REQUEST_SLACK`): the request was sent before the viewer could have that keyframe, and a new one would reset it in flight. The receiver asks again (every ~500 ms) if it still needs one. When a new viewer starts watching (`WatchShare(true)`), `ScreenSharer::force_keyframe()` emits an IDR immediately without waiting for `KEYFRAME_REQUEST_SLACK`, because that viewer was never sent the previous keyframe.
- **Gap recovery (receiver, `crates/video/src/decoder.rs`):**
  - Drops stale/duplicate frames at or before the last decoded `frame_id`, except when a stream restart is detected (a `frame_id == 0` keyframe well behind `expected`, or 30 consecutive stale frames without forward progress), in which case stream tracking resets and requests a keyframe if needed.
  - Newer keyframes decode immediately (preserving a same-codec decoder when in order, flushing reference state on discontinuity/recovery, immediately retrying once on a fresh decoder if a reused decoder rejects a keyframe, and recreating the decoder on codec changes, decode errors, or silent output stalls after 16 consecutive empty decodes).
  - Resets receiver generation and drops the decoder on `ScreenShareStarted` and `ScreenShareStopped`, and when the viewer switches to another peer's share (`VideoReceiver::reset`), so queued frames from an older share, and a picture being decoded at that moment, are discarded and GPU resources are released immediately. If a hardware (DXVA) decoder panics, or repeatedly fails or stops producing pictures, the receiver decodes that codec on the CPU, unless the CPU decoder returns no pictures, and tries the GPU again now and then (which takes a keyframe request each time). One that never returns is handled by the decoder watchdog (below).
  - Holds delta frames it can't decode yet, whether they are ahead of a gap or overtook the keyframe they follow, and decodes them all as soon as the missing frame arrives. A lost packet costs its frame about 9/8 RTT while the frames behind it keep arriving, so the limit is the time a frame is missing, never how many frames are ahead of it. At most 60 frames are held (`MAX_PENDING`; the oldest go first), each for at most 2 s (`PENDING_EXPIRY`).
  - Frames don't say which share they belong to, so a late one from the share before can be held too. A keyframe therefore keeps only the held deltas of its own codec that are 1 to 60 ids ahead of it, and a newer frame replaces a held one with the same id.
  - Calls `RequestKeyframe` (rate-limited to at most once every ~500 ms) when a frame has been missing for `150 ms` (`REORDER_WAIT`) or on a decode error. The missing frame is still accepted until the keyframe arrives.
  - Replaces the decode thread when a call into the decoder doesn't return (see *Decoder watchdog* in [PERFORMANCE.md](PERFORMANCE.md)); the new one starts by asking for a keyframe.

## Bitrate & FPS Adaptation (`crates/video/src/bitrate.rs`)

Polled ~1× per second using `LinkSample { rtt_ms, lost_delta, sent_delta, dropped_frames_delta }` aggregated across active watchers (`aggregate_link_sample` takes worst RTT, worst loss ratio, and worst dropped frames; adaptation pauses when 0 peers are watching):

- **Bandwidth budget (`1.5 Mbps` total, `crates/app/src/config.rs`):** voice `VOICE_KBPS = 52` (32 kbps Opus + packet overhead) + screen share (video and its sound) up to `SHARE_MAX_BITRATE_KBPS = 1300` + ~8% QUIC packet overhead ≈ `1.45 Mbps`, under the transport cap. A compile-time assert keeps the share ceiling, voice and overhead within `MAX_SEND_KBPS`.
- **Audio budget first:** When sharing audio, video bitrate is reduced by `SHARE_AUDIO_KBPS` (~116 kbps), clamped to at least half the target; at the top of the budget video gets ~1184 kbps.
- **Ceiling (`share_bitrate_bounds`):** a manual cap (`500 kbps` / `750 kbps` / `1 Mbps` / `1.3 Mbps`) is clamped to `300–1300 kbps`. *Auto* uses `1.5× suggested_bitrate_kbps(w, h, fps, codec)` (~`0.05` bpp AV1, `0.06` HEVC, `0.08` H.264; software always H.264) clamped to `800–1300 kbps`, so small, slow shares don't spend bandwidth they can't use.
- **Start:** at the ceiling on a direct path; at `min(ceiling, 1000 kbps)` on a relayed path so frame 0 doesn't fill the relay's buffers, then ramp.
- **AIMD:** On congestion (`loss > 2%`, `RTT > 1.5× baseline` and `> 20 ms` above baseline, or `dropped_frames > max(fps / 10, 2)`), multiply bitrate by `0.8`. Any non-zero frame drop holds the bitrate steady instead of ramping. After `5` clean seconds, raise by `+10%`, never below `300 kbps` or above the ceiling. (Ceilings above `6 Mbps` would ramp faster, `+15%` every `2` clean seconds until congestion; no share ceiling reaches that under the cap.)
- **Both peers sharing at once (no wire change, same ceilings):** the two directions are independent end to end. Each peer runs its own `ScreenSharer` + `BitrateController` and its own `VideoReceiver`; frames travel on uni streams opened by their sender; `ScreenShareStarted` / `ScreenShareStopped` describe the sender's own share and `RequestKeyframe` always targets the peer's (only) share, so no message is ambiguous. `MAX_SEND_KBPS` caps each *sender's* pacer, so a peer sends at most voice `52` + share `1300` + ~`45` kbps of packet headers whether or not the other one shares, and receives at most the same; each relay client uploads only its own direction. The only extra our side sends is acknowledgements for the peer's share: at the cap that is ~156 packets/s, one ~60-byte ACK per two, so ≤ ~`37` kbps worst case and usually less, since ACKs ride on our own outgoing packets. That still fits (`1352 + 45 + 37 ≈ 1434 ≤ 1500` kbps, checked by `both_sharing_fits_each_direction` in `crates/app/src/config.rs`). Each access link then carries ≤ 1.5 Mbps up and ≤ 1.5 Mbps down, the same per-direction load one-way sharing already needs (sharer up, viewer down), so the share ceilings are **not** lowered while both share: that would cost quality on every link that carries both directions without relieving any bottleneck the cap leaves. Caveat: `rtt_ms` is a round trip, so a queue the peer's share builds on its own (weak, < 1.5 Mbps) uplink also delays our ACKs and can read as congestion on our share; both controllers may then step down together. That errs toward low latency, and the loss and frame-drop signals stay per direction (`lost_packets` and `video_frames_dropped` count only our own sends).
- **FPS before resolution:** Shares run at up to `60 fps` (`HARDWARE_MAX_FPS`; the software fallback also tops out at 60). Under congestion, step down FPS (`→ 30` below `800 kbps`, `→ 15` below `450 kbps`, `→ 10` below `330 kbps`; recover with hysteresis at `≥ 380` / `≥ 550` / `≥ 1000 kbps`) before sacrificing resolution. The full rate runs from `1 Mbps`, so a `60 fps` share holds 60 at the top of the budget.

## Chat (`crates/proto/src/chat.rs`, `crates/net/src/chat.rs`)

Text, groups and attachments travel on a separate QUIC connection with the ALPN `b"call-app-chat/1"` (`CHAT_ALPN`), whether or not there is a call. `PROTOCOL_VERSION` doesn't cover it; `CHAT_VERSION = 1` is sent in `ChatFrame::Hello`. A version of the app without chat rejects the ALPN in the TLS handshake, which `Node::dial_chat` reports as `ChatUnsupported`.

- **Accepting (`crates/net/src/router.rs`):** one task runs all incoming handshakes and hands them out by ALPN, calls to `Node::accept` and chat links to `Node::accept_chat`. The ALPN is read ahead from the client's first packet, because chat uses other QUIC settings than calls, and from there on each kind has its own limits, so neither can hold up the other: `32` handshakes at once, `96` more connections waiting to start theirs (further ones are refused), and `32` finished ones waiting for the app to take them (further ones are closed with `"busy"`).
- **QUIC settings:** the same BBRv3 and `1.5 Mbps` send cap per connection as a call; idle timeout `15 s` with iroh's 5 s keepalives; no unidirectional streams or datagrams; receive window `128 KiB` per stream and `1 MiB` per connection, small so that reading an attachment slowly soon slows its sender.
- **Who is speaking:** always the endpoint id verified by QUIC (`ChatLink::remote_id`). Messages have no author field.

### Frame Stream (1 Bidirectional Stream, Priority `10`)

- The dialer opens it and writes `b"CHAT"` (`CHAT_PREAMBLE`), within `PREAMBLE_TIMEOUT`. Then both directions carry `[len: u32 BE][postcard ChatFrame…]`, at most `MAX_CHAT_FRAME_LEN = 256 KiB`. A larger length closes the connection.
- **Frames (`ChatFrame`):** `Hello { version, display_name, ticket }` first from each side; `Message(WireMessage)`; `Received(Vec<MessageId>)`; `Group(GroupInfo)` (a group's full state); `GroupReceived { id, revision }`; `Extension { kind, data }`.
- **Attachment kinds (`AttachmentKind`):** `Image` (0), `Video` (1) and `File` (2), for anything else. The sender decides by content, and what it can't show itself goes as `File`. An image or video carries its display size, a small JPEG thumbnail and, for videos, a duration. A file has none of these: whatever its sender puts there is set to zero, and its name is all there is to show.
- **Extensions:** receivers ignore kinds they don't know. Kind `1` is the sender's clock (Unix ms, `i64` little-endian), sent right after `Hello`: the receiver works out how far apart the two clocks are, which keeps messages in order when a PC's clock is wrong.
- **Checks:** `ChatFrame::decode` and `encode` both apply `ChatFrame::checked`, so the app only sees frames within bounds. Labels (names, file names, excerpts) are shortened on character boundaries, and names lose control characters and invisible direction overrides; times and durations are clamped; oversized tickets are dropped. Frames with too much text (`16 KiB`), too many attachments (`10`) or members (`32`), sizes out of range (attachment `1 B–200 MiB`, thumbnail `16 KiB`, `1–32768 px` per side of an image or video), ids that aren't 64 lowercase hex digits, or a revision above `u64::MAX / 2` are rejected.
- **Frames that can't be read or are rejected are skipped**, and bytes after a frame's last field are ignored. New frame variants and fields at the very end of a frame are therefore compatible additions.
- **Memory:** the reader stops after 8 frames the app hasn't taken (flow control then holds the peer back). The sender queues at most `8 MiB` (`MAX_QUEUED_BYTES`), then `send` fails with `ChatQueueFull`.
- **Closing:** the sender finishes the stream, waits up to `1 s` for the peer to acknowledge everything queued, then closes the connection. Acknowledged by QUIC isn't stored by the app: that is what `Received` is for.

### Attachments (1 Bidirectional Stream per Request, Priority `0`)

| Direction | Bytes |
|---|---|
| Request | `[0x01][sha256: 32 bytes][offset: u64 BE]`, then end of stream |
| Reply | `[total size: u64 BE]`, then chunks `[len: u16 BE][bytes…]` from `offset` to the end, then end of stream |

- **Refusal** is a stream reset instead of a reply: `0x20` not available (or not for this peer), `0x21` too many requests, `0x22` failed on the way. Other request kinds than `0x01` are answered with `0x20`.
- **Empty chunks** (`len = 0`) say "held back, still here". The sender writes one every `8 s` while its transfer limit makes it wait, so the receiver's stall timeout (`30 s` of silence) never fires during a pause. A receiver that pauses stops reading and doesn't count that time, but still notices when the connection ends. The sender has no timeout of its own: a peer that doesn't read may be paused, and a dead one ends the connection.
- **Limits:** the receiver runs at most `4` downloads per link (`MAX_FETCHES`), the sender takes at most `8` requests per link (`MAX_REQUESTS`).
- **Integrity:** the reply's total must equal the size in the message, a chunk may not go past it, and the SHA-256 of the whole file on disk is checked at the end, including bytes from earlier attempts. On a mismatch the partial file is deleted.
- **Transfer limit (`Node::set_chat_transfer_limit`, `crates/net/src/limiter.rs`):** one token bucket per direction for all links together, first come, first served, in pieces worth `50 ms`. Waiting for a turn never depends on another transfer's peer. It applies to sending and to reading, so either side can make room for its own call; `0` pauses. Up to one stream window per download may still arrive after the receiver pauses. Frames are never limited.

## Rules for Changing the Protocol

1. **Non-breaking vs breaking:** `postcard` encodes enum variants by discriminant order and structs positionally. Reordering variants, changing field types/order, or changing datagram/video header layouts is **breaking**.
2. **Bump `PROTOCOL_VERSION`** in `crates/proto/src/lib.rs` on any incompatible wire change (including adding new `Control` variants that peers might receive without negotiation).
3. **Add round-trip tests** in `crates/proto/src/lib.rs` covering every new message, flag bit, and error/bounds case (`MAX_CONTROL_LEN`, `MAX_VIDEO_FRAME_LEN`).
4. **Chat is versioned apart from calls:** compatible additions are listed under *Frame Stream* above; anything else (reordered variants, changed fields, another stream layout) needs a new ALPN (`call-app-chat/2`), not a new `PROTOCOL_VERSION`. Add its tests in `crates/proto/src/chat.rs` and `crates/net/tests/chat.rs`.
5. **Update this document** in the same commit/PR.
