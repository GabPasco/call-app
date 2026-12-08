# Vision & Product Scope

## Mission

Build the fastest, lightest, lowest-latency peer-to-peer voice and screen-sharing app — native Rust, performance-first, direct P2P where possible, minimal CPU/GPU overhead, and zero bloated platform overhead.

## North Star vs. Today

Always distinguish between **what is shipped today** and **where the product is going**. Never invent premature complexity, but never hardcode assumptions that block the North Star.

| Dimension | Today (shipped) | North Star (target) |
|---|---|---|
| **Topology** | 1:1 direct P2P over `iroh` (QUIC + BBRv3) with n0 relay fallback | **Small groups** (friends/teams) keeping low latency and minimal infrastructure |
| **Platforms** | Windows-first (capture, GPU video, WASAPI share audio are Windows-only; voice & viewing compile cross-platform) | **Multi-platform** (Windows, Linux, macOS) with native hardware-accelerated capture/encode/decode on each OS |
| **Voice** | 48 kHz mono Opus (20 ms datagrams), adaptive jitter buffer + PLC, RNNoise, mute (`Ctrl+M`) | Low mouth-to-ear latency, **push-to-talk**, **global hotkeys**, **echo cancellation**, per-user volume |
| **Screen share** | GPU zero-copy pipeline on Windows (WGC → D3D11 VP → NVENC/AMF/QSV in AV1/HEVC/H.264 up to 4K / 60 fps; DXVA + wgpu NV12 shader), `openh264` fallback; both peers can share at once (each direction has its own 1.5 Mbps cap, so it still works over relays) | Smooth high-FPS / high-res screen sharing (1080p/1440p @ 60–120+ fps) across platforms with **minimal CPU/GPU overhead** |
| **Shared audio** | Per-window process tree or full-screen minus self (WASAPI process loopback, stereo 96 kbps Opus, Windows 11) | Cross-platform **per-app audio** capture & independent mixing |
| **Desktop UX** | Lightweight `egui` desktop UI, stats overlay, saved contacts, invite tickets, synthesized ringtone / ringback and sound cues (connect, hang up, screen share, mute; toggle in Settings), GitHub Releases auto-updater; on Windows: starts at sign-in hidden in the system tray, close-to-tray, single instance per profile (both settings on by default) | **Push-to-talk**, **global hotkeys**, quick device/audio controls, minimal idle RAM/CPU |

## Core Pillars (Non-Negotiable)

1. **Minimal system & GPU overhead**
   - Running a call and sharing a high-FPS screen should stay virtually invisible to foreground applications and heavy 3D/GPU workloads (verify under real load).
   - On the hardware path, keep video capture, scaling, color conversion, and encoding on dedicated GPU video hardware (no CPU pixel copies on the GPU hot path, avoiding contention with the 3D render queue), while keeping the bounded software fallback working when hardware encoding is unavailable.
   - Keep idle/in-call CPU and memory footprint small.
2. **Low latency & performance first**
   - Voice latency is king. Audio uses unreliable datagrams with no retransmission stalls and always takes bandwidth priority over video.
   - Video prioritizes freshness over completeness: drop stale frames instead of queueing lag.
   - Fast startup, snappy native UI, small single-binary distribution.
3. **Fast, unobtrusive UX**
   - Focus on practical call controls that stay out of the way: push-to-talk, global hotkeys, per-app audio sharing, and echo cancellation.
   - Clear live diagnostics (path Direct vs Relay, RTT/ping, loss, fps, bitrate, encoder) without clutter.
4. **Built for small groups & multi-platform from the boundaries up**
   - **Multi-platform readiness:** Keep OS APIs (`windows`, WinRT, WASAPI, D3D11, Media Foundation) strictly inside platform-gated modules in `call-audio` and `call-video` (and tiny OS helpers in `call-app`). Public crate traits/types must stay OS-agnostic so Linux (PipeWire / VA-API / Vulkan / PulseAudio) and macOS (ScreenCaptureKit / VideoToolbox / CoreAudio) backends can implement the same contracts.
   - **Small-group readiness:** Today `Controller` manages one `Session` and `AudioEngine` mixes one peer voice + one shared audio stream. When adding features to `call-proto`, `call-audio`, `call-video`, or `call-app`, prefer designs that identify peers/streams cleanly rather than spreading single-peer globals everywhere.

## Explicit Non-Goals

- **No mandatory accounts, cloud profiles, or chat-history servers.** Identity is cryptographic (public key); contacts live locally.
- **No Electron / Chromium / web-view bloat.** Keep the UI native (`egui`/`wgpu` or equivalent lightweight native stack).
- **No large-room / broadcast streaming architecture (100+ viewers).** We optimize for small, low-latency calls, not large-scale broadcasting.
- **No silent degradation of hot paths for convenience.** Never replace a zero-copy or lock-free path with a blocking/allocating shortcut.

## Planned Roadmap Areas (for context when designing)

- **Small-group architecture:** Evolve from single-peer `Session` to multi-peer rooms (full P2P mesh for small groups, per-peer audio mixing & mute/volume, multi-stream or active-sharer video handling, room invite/membership protocol).
- **Multi-platform backends:** Linux (PipeWire screen/audio capture, VA-API/NVENC hardware video) and macOS (ScreenCaptureKit capture + audio, VideoToolbox hardware video), plus cross-platform build/release pipelines.
- **Call UX features:**
  - Push-to-talk (PTT) & global hotkeys (mute, deafen, PTT, toggle share) that work while any fullscreen or background app has focus.
  - Echo cancellation (AEC) so speakers don't require headphones.
  - Per-app audio selection/mixing improvements.
  - Lightweight overlay (who is speaking, mute/share state).
