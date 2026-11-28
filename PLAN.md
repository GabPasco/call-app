# call-app: P2P voice + screen share in Rust

A desktop app for 1:1 calls with a friend: voice chat plus screen sharing, connected directly peer-to-peer with no server you have to host.

---

## 1. Goals and non-goals

**Goals (v1)**
- 1:1 voice call with low latency (under 150 ms mouth-to-ear on a good connection)
- Share a whole monitor or a single window at up to 1080p and 30 fps
- Direct P2P connection with automatic NAT hole punching, plus a relay fallback when that fails
- End-to-end encrypted
- Join with a code: one person clicks **Host**, sends the code over Discord/WhatsApp, the friend pastes it
- Single `.exe` for Windows

**Non-goals (for now)**
- Group calls (3+ people need a mesh or an SFU, which is a different architecture)
- Webcam video (easy to add later: it uses the same video pipeline as screen share)
- Mobile or browser clients
- Accounts, friend lists stored on a server, chat history

---

## 2. Key decision: the P2P networking layer

Getting two home computers to reach each other through routers (NAT traversal) is the hardest part of P2P. I don't recommend writing it yourself. There are two realistic options:

| | **A. iroh (recommended)** | **B. WebRTC (`str0m` or `webrtc-rs`)** |
|---|---|---|
| What it is | Rust P2P library over QUIC. You dial a peer by its public key. | The browser real-time-media standard, as a Rust implementation |
| NAT traversal | Built in (hole punching + relay fallback) | Built in (ICE/STUN/TURN) |
| Servers you must run | **None to start.** The public relays from n0 (iroh's maintainers) do discovery and fallback. You can self-host `iroh-relay` later. | **A signaling server** to swap SDP offers, plus a TURN server for strict NATs |
| Encryption | QUIC/TLS 1.3, keyed to the peer's public key | DTLS-SRTP |
| Media features | None built in. You build packetizing, jitter buffer and bitrate adaptation. | RTP/RTCP, NACK and congestion control (GCC/TWCC) included |
| Complexity | Small, idiomatic async Rust API | Big API, lots of concepts (SDP, ICE, transceivers) |
| Browser interop | No | Yes (could add a web client later) |

**Recommendation: iroh.** For a 2-person app the missing media features are manageable (see §4). Not running a signaling server is a big win for a hobby project, and the code stays pure Rust and simple. If you later need browser clients or group calls, WebRTC becomes the better choice.

---

## 3. Tech stack

| Concern | Crate / tech | Notes |
|---|---|---|
| Async runtime | `tokio` | iroh requires it |
| P2P transport | `iroh` | QUIC connection with datagrams and streams |
| Audio I/O | `cpal` | Cross-platform mic and speaker access (WASAPI on Windows) |
| Audio codec | `opus` (libopus) | 48 kHz, 20 ms frames, about 32 kbps. Building it needs CMake. |
| Noise suppression | `nnnoiseless` | Pure-Rust port of RNNoise |
| Echo cancellation | `webrtc-audio-processing` (later) | Hard to build on Windows. **For the MVP, use headphones.** |
| Resampling | `rubato` | Mic/speaker devices may not run at 48 kHz |
| Screen capture | `windows-capture` (Windows-only) or `scap` (cross-platform) | Both use the Windows.Graphics.Capture API |
| Video codec | `openh264` | Software H.264. Builds from source with only a C compiler, no FFmpeg. |
| Color conversion | `yuv` / `dcv-color-primitives` | BGRA ↔ I420 |
| UI | `eframe` / `egui` | Simple immediate-mode UI. Drawing a decoded frame is a texture upload. |
| Serialization | `serde` + `postcard` | Compact binary control messages |
| Config | `directories` + `toml` | Saves your secret key, contacts and device settings |
| Logging | `tracing` + `tracing-subscriber` | |

---

## 4. Architecture

```
┌──────────────────────────── Peer A ────────────────────────────┐
│                                                                 │
│  Mic ─cpal─▶ resample ─▶ denoise ─▶ Opus enc ─┐                 │
│  App sound ─loopback─▶ stereo Opus enc ───────┼─▶ QUIC datagrams ──┐
│  Speaker ◀─cpal─ mix ◀─ Opus dec ◀─ jitter buf ◀─ (voice + share)  │
│                                                                 │  │
│  Screen ─capture─▶ BGRA→I420 ─▶ H.264 enc ─▶ QUIC uni stream/frame ─┤  iroh
│  egui texture ◀─ I420→RGBA ◀─ H.264 dec ◀─ (video)                │  (direct or
│                                                                 │   relayed)
│  UI (egui) ◀──▶ Call controller ◀──▶ QUIC bidi stream (control) ───┤
└─────────────────────────────────────────────────────────────────┘  │
                                                         Peer B ◀────┘
```

### Threading model
- **cpal callbacks** run on real-time audio threads. They only push and pull samples through lock-free ring buffers (`ringbuf` crate): no allocation, no locks, no async.
- **Audio worker thread** handles encode/decode, the jitter buffers (voice and shared audio) and denoising.
- **Shared-audio capture thread** (only while sharing with sound) drains the WASAPI process-loopback stream and encodes it.
- **Video capture/encode thread**: encoding is CPU-heavy, so it stays off the tokio runtime.
- **Video decode thread**
- **tokio runtime** owns the iroh endpoint and all network I/O.
- **UI thread** (eframe). It gets state over channels and asks for a repaint when a new frame arrives.

Communication between threads goes through `crossbeam-channel` / `tokio::sync::mpsc`.

### Wire protocol (one QUIC connection per call)

ALPN: `call-app/1`. Protocol version 3: `Hello` carries it, and peers with different versions decline each other's calls.

1. **Control: one bidirectional stream**, length-prefixed `postcard` messages:
   ```rust
   enum Control {
       Hello { version: u16, display_name: String },
       ScreenShareStarted { width: u32, height: u32, fps: u32, audio: bool },
       ScreenShareStopped,
       RequestKeyframe,
       Muted(bool),
       Ping(u64), Pong(u64),
       Bye,
       VideoDecoders(Vec<VideoCodec>), // what this side can decode; sent once per connection
   }
   ```
2. **Audio: unreliable QUIC datagrams**, each holding one 20 ms Opus frame:
   `[kind: u8][seq: u16][timestamp: u32][opus bytes…]`
   `kind` 0x01 is voice (mono, 32 kbps). `kind` 0x02 is the sound of a screen share (stereo, 128 kbps, music mode), with its own sequence numbers and its own jitter buffer on the receiver, mixed with the voice. A lost audio packet should be skipped, never resent. Opus PLC hides the gaps.
   Shared audio is captured with WASAPI process loopback (Windows 11). A window share captures its app's process tree; a monitor share captures everything except call-app. Loopback delivers nothing while the app is silent, so the sender pads silence to keep the stream continuous. Each `ScreenShareStarted` (and `ScreenShareStopped`) makes the receiver drop the previous share's audio state.
3. **Video: one unidirectional QUIC stream per encoded frame**:
   `[frame_id: u32][timestamp: u32][flags: u8][bitstream…]`, flags bit 0 = keyframe, bits 1-3 = codec (0 H.264, 1 HEVC, 2 AV1).
   The sender picks the best codec in AV1 → HEVC → H.264 order that it can encode in hardware and the peer announced in `VideoDecoders` (H.264 until that arrives). The receiver creates its decoder from the codec of each keyframe.
   Each frame is reliable on its own, but frames don't block each other. If frame N is still in flight when a newer frame is ready and N is late (unacknowledged for longer than an RTT plus ~50 ms) or the link is backlogged (more unacknowledged video than the congestion window), the sender **resets** N's stream, so a slow link drops frames instead of building lag. Being unacknowledged alone isn't enough: at 60 fps every frame is still unacknowledged when the next one is ready once the RTT exceeds 17 ms. When the receiver detects a gap it decodes until it errors, then sends `RequestKeyframe`. This is the same idea as Media-over-QUIC.

### Video pipeline (Windows, hardware encoder present)
Everything stays on the GPU until the encoded bitstream:
1. **Capture**: Windows.Graphics.Capture, free-threaded frame pool, BGRA D3D11 textures.
2. **Convert**: the D3D11 video processor (the GPU's video engine, not the 3D queue a game uses) scales, letterboxes and converts to NV12, limited-range BT.601.
3. **Encode**: the vendor's async Media Foundation encoder (NVENC / AMF / Quick Sync) takes the NV12 texture directly: low-latency, CBR, no B-frames, keyframes on request. Up to 240 fps.

The receiver decodes with the Media Foundation decoders (DXVA), copies the NV12 surface back through its own staging texture (MF's own copy stalls under GPU load), and the UI uploads the two planes as R8/RG8 textures and converts to RGB in a wgpu shader. Without a hardware encoder the old path is used (CPU capture copy, openh264, at most 60 fps); `CALL_VIDEO_SOFTWARE=1` forces it.

Measured on an RTX 4070 Ti at 2560×1440 (release build): encoder throughput 276 fps (AV1), 256 (H.264), 208 (HEVC); submit → bitstream p50 about 2.5 ms; decode with readback p50 2.4 ms.

### Connecting
1. On first launch, generate an iroh `SecretKey` and save it. Your public key is your identity.
2. **Host**: create an iroh endpoint and show a **ticket** (your NodeId + relay URL + direct addresses, encoded as a string). Copy button.
3. **Join**: paste the ticket, then dial. iroh first tries a direct UDP path and falls back to the relay.
4. Both sides send `Hello`, which checks the version. The UI shows a "direct" or "relayed" indicator.
5. Optional: save the friend's NodeId as a **contact**, so later you can call them by name with no ticket (iroh discovery finds them by key).

### Bitrate adaptation (simple version)
- Every second, read the connection stats: RTT, lost packets, congestion window.
- Video target starts at 2.5 Mbps. On loss or rising RTT, multiply it by 0.8. When the link is clean for 5 s, raise it by 10%. Keep it between 300 kbps and 6 Mbps.
- Hardware shares start at what the size, fps and codec need (about 0.05-0.08 bits per pixel, at most 10 Mbps to start), ramp up faster (×1.15 every 2 clean seconds) and may go up to 1.5× that need, at most 50 Mbps. The QUIC connection uses BBRv3, which keeps queues short at these rates.
- Lower the fps (30 → 15 → 10) before lowering the resolution. For text on a screen, resolution matters more than fps.
- Audio always has priority: it's tiny and sent as datagrams. When a share sends sound, the video gets the target minus ~150 kbps for it (but never less than half the target).

---

## 5. Project layout

Start with one crate. Split it into a workspace only if it grows a lot.

```
call-app/
├── Cargo.toml
└── src/
    ├── main.rs            # starts tokio + eframe
    ├── app.rs             # egui UI and screens (Home / In call)
    ├── call.rs            # call controller: state machine, ties everything together
    ├── net/
    │   ├── mod.rs         # iroh endpoint, ticket create/parse, accept/dial
    │   └── protocol.rs    # Control enum, packet headers, framing
    ├── audio/
    │   ├── mod.rs         # cpal device setup, ring buffers
    │   ├── codec.rs       # opus encode/decode
    │   └── jitter.rs      # jitter buffer
    ├── video/
    │   ├── capture.rs     # screen/window capture
    │   ├── codec.rs       # openh264 encode/decode + color conversion
    │   └── sender.rs      # frame-per-stream sending, dropping, keyframe requests
    └── config.rs          # key, contacts, device prefs
```

---

## 6. Milestones

Each milestone ends with something you can test with your friend. The order puts the biggest risk (can our two PCs even connect?) first.

| # | Milestone | Done when | Size |
|---|---|---|---|
| **M0** | **Connectivity spike** (CLI) | `call-app host` prints a ticket. `call-app join <ticket>` connects from your friend's house, both sides exchange text, and the log says direct or relayed. | S |
| **M1** | **Voice MVP** (CLI) | You can talk both ways with headphones. Mute works. Includes the jitter buffer and Opus PLC. | M |
| **M2** | **GUI** | egui window with Host/Join, copy-ticket button, mute, mic/speaker selection, input level meter, connection status and ping. | M |
| **M3** | **Screen share** | Pick a monitor or window and the friend sees it live. Includes keyframe requests and frame dropping. Fixed 1080p30 bitrate at first. | L |
| **M4** | **Quality** | Noise suppression, adaptive bitrate/fps, reconnect when the network changes, call stats overlay. | M |
| **M5** | **Polish** | Saved contacts (call without a ticket), settings persistence, app icon, release build/installer, optional echo cancellation, optional system-audio sharing. | M |

Sizes: S = a weekend, M = 1–2 weeks of evenings, L = 2–4 weeks of evenings. These are rough guesses for someone learning as they go.

---

## 7. Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Both peers are behind strict/symmetric NAT | No direct path | iroh falls back to the relay automatically. Self-host `iroh-relay` if the public one is slow. |
| Echo (your friend hears themself) | Annoying without headphones | Headphones for the MVP. Add the WebRTC APM echo canceller in M5. |
| Software H.264 uses a lot of CPU at 1080p | Lag and fan noise | Capture only on change, use 15 fps for static content, cap the resolution. Hardware encode (Media Foundation/NVENC) is a later upgrade. |
| Video lag builds up on a slow link | Screen share falls seconds behind | Frame-per-stream with stream resets (§4) plus bitrate adaptation |
| Native build deps on Windows (libopus needs CMake) | Setup friction | Document it in the README: install CMake and MSVC Build Tools. openh264 needs only the C compiler. |
| Audio device sample rates differ (44.1 vs 48 kHz) | Distorted audio | Always resample to 48 kHz internally with `rubato` |
| Crate APIs change quickly (iroh is pre-1.0) | Upgrades break code | Pin versions in `Cargo.lock`, upgrade on purpose |

---

## 8. Security and privacy

- All traffic is encrypted by QUIC/TLS 1.3, and the peer is authenticated by its public key. Relays forward encrypted packets and can't read them.
- A ticket lets anyone call you while your app is listening, so treat it like an invite link. Later: only accept calls from saved contacts, with an "incoming call: accept / decline" prompt.
- Screen share always starts with an explicit choice (picker) and shows a visible "You are sharing" banner with a Stop button.

---

## 9. Open questions for you

1. **What OS does your friend use?** If it's also Windows, we can use `windows-capture` and skip cross-platform work. If it's macOS or Linux, use `scap` and test there early.
2. **Do you both use headphones?** If not, echo cancellation moves up in priority.
3. **Is relying on n0's public relays OK**, or do you want to self-host from the start? (Self-hosting needs a small VPS.)
4. ~~**Should the shared screen include system audio**?~~ Done: WASAPI process loopback, as a second datagram stream (see §4). "Share audio" is in the picker and in settings.
5. **Is 1:1 enough**, or do you expect group calls soon? Group calls would push the decision toward WebRTC + SFU.

---

## 10. Suggested first step

Build **M0** in an evening: `cargo new`, add `iroh` + `tokio`, and write host/join commands that exchange a "hello" over the internet with your friend. If that works from both houses, the rest of the plan is standard media engineering. If it doesn't, we learn that before writing any audio or video code.
