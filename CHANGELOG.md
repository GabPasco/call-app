# Changelog

All notable changes to `call-app` are documented in this file.

## [v0.5.0-beta.1] - 2027-01-02

Calls work with `v0.4.0`: the call protocol didn't change. Chat needs this version on both sides.

### Added
- **Chat:** direct and group conversations (up to 32 people) with replies, photos, videos and files of any kind (up to 200 MB each), during a call or without one. Everything goes straight between devices, with no server: messages wait on your device until the other person is online. File transfers slow down during a call and pause while a screen is shared or watched. (#27)

### Changed
- **Screen sharing on bad networks:** people with packet loss or a very high ping get far more of the picture. In simulation, a viewer with a 300 ms ping and 3% loss went from 9 to 28 frames per second. For the full effect the viewer needs this version too. On slow or lossy links the picture can run a little further behind. (#28)
- **Steadier voice:** the app learns from recent stalls how much voice to keep in reserve, and repeats voice for people who lose many packets. On connections that stall, voice can arrive up to about a quarter of a second later; good connections stay as they were. (#28)
- **Faster reconnects:** after a dropped connection the app keeps trying for a minute instead of 30 seconds, and gets back sooner once the network returns. (#28)

### Fixed
- **Share quality stuck low after an outage:** a short outage no longer counts as a slow connection, so the picture recovers sooner. (#28)
- **Slow sending while the app is covered or minimized:** Windows 11 could hold a call to about half its bandwidth while you shared a game or another full-screen window. (#28)
- **Ping during an outage:** it now rises instead of staying at the last good value. (#28)
- **Call log:** warnings that came from several threads at once are no longer lost. (#27)

**Full Changelog**: https://github.com/GabPasco/call-app/compare/v0.4.0...v0.5.0-beta.1

## [v0.4.0] - 2026-12-19

### Breaking / Protocol
- Bumped wire `PROTOCOL_VERSION` from `3` to `4` for group calls. Everyone in a call must update to `v0.4.0`: calls with older versions (`v0.3.0`, `v0.4.0-beta.1`, `v0.4.0-beta.2`) are declined with an incompatible-version message. (#17)

### Added
- **Small-group calls (up to 8 people):** invite contacts or share invite codes, accept or decline joiners, control each person's volume and mute, and switch between several shared screens while decoding only the one you watch. (#17)
- **Redesigned UI with light and dark themes:** theme-aware window, taskbar/tray icons and custom title bar on Windows, compact contact and call tiles, and new settings, sharing and invite sheets. (#20, #23)
- **Two-way screen sharing and sound cues:** both peers can share at once, your own window is hidden from capture while sharing a screen you are viewing, and synthesized ringtone, ringback, connect/end and share cues have independent toggles. (#13)
- **Windows desktop integration:** launch at sign-in, close to tray, and single-instance focus. (#16)
- **Connection diagnostics and firewall helper:** direct vs relay path indicator and one-click Windows Firewall allow after a relayed call. (#9, #10)

### Changed
- **Calls stay under 1.5 Mbps:** per-connection cap with screen shares budgeted up to 1.3 Mbps at 60/30/15/10 fps, manual bitrate choices Auto/500 kbps/750 kbps/1 Mbps/1.3 Mbps, 96 kbps stereo shared audio, and frame rates above 60 fps removed. (#11)
- **Smoother screen sharing on constrained links:** tighter pacing, backlog handling and keyframe rules under the cap. (#11)
- **Modal sheets fit their content:** Settings, Share Picker, Invite and Rename shrink to their controls instead of stretching to nearly the full window. (#23)
- On Windows the window is drawn with DirectX 12 when available, then Vulkan or OpenGL. (#20)

### Fixed
- **Decoder hangs and freezes:** GPU decoder watchdog with replacement and CPU fallback, 4K HEVC fallback recovery, and late packets no longer stalling the frames behind them. (#14, #18)
- **Audio device hot-plug:** plugging or unplugging microphones and speakers updates device lists and active calls without restarting the app. (#13)
- **Window, firewall and updater glitches:** fixed a stale picture after resizing a shared screen, relay time left over from earlier calls, and the update restart notice after clicking **Later**. (#20)
- **UI polish:** aligned text fields, buttons and connection-details labels, opaque toast background, and modal sheet footers that no longer shift on the first frame. (#23)

**Full Changelog**: https://github.com/GabPasco/call-app/compare/v0.3.0...v0.4.0

## [v0.4.0-beta.4] - 2026-12-17

Calls work with `v0.4.0-beta.3`: the wire protocol didn't change.

### Added
- **Light and dark themes:** the app follows your system by default. Pick **Light** or **Dark** under **Settings → General → Theme**. (#20)
- **New app icon:** the taskbar and tray icons follow the app's theme. The `.exe` file itself always shows the dark version. (#20)

### Changed
- **Redesigned app:** a compact window with a tile for each contact on the home screen, a tile for each person in a call, and new settings, sharing and invite panels. Keyboard shortcuts are the same. (#20)
- **New title bar (Windows):** the app draws its own, in the colors of the theme. Dragging, snapping and resizing still work as in other windows. (#20)
- On Windows the window is now drawn with DirectX 12 when available, then Vulkan or OpenGL. (#20)

### Fixed
- **Window frozen on an old picture after a resize:** this could happen on NVIDIA cards while sharing the screen the app was on. (#20)
- The offer to allow call-app in Windows Firewall no longer counts relay time left over from an earlier call. (#20)
- Installing an update from Settings after clicking **Later** shows the restart notice on the home screen again. (#20)

**Full Changelog**: https://github.com/GabPasco/call-app/compare/v0.4.0-beta.3...v0.4.0-beta.4

## [v0.4.0-beta.3] - 2026-12-10

### Breaking / Protocol
- Bumped wire `PROTOCOL_VERSION` from `3` to `4` for group calls. Everyone in a call must update to `v0.4.0-beta.3`: calls with older versions (`v0.4.0-beta.2`, `v0.3.0`) are declined with an incompatible-version message. (#17)

### Added
- **Small-group calls (up to 8 people):** with **+ Add** in a call, invite a saved contact, paste someone's invite code or share yours, and accept or decline those who ask to join. Everyone has their own end-to-end encrypted connection to everyone else, so the others stay connected when one person drops. (#17)
- **Per-person controls:** group calls show who is speaking, muted or sharing, with a volume slider and local mute for each person. (#17)
- **Several screens in one call:** switch between the people sharing with one click. Only the screen you are watching is decoded, and your own share is sent only to those watching it. (#17)

### Fixed
- **Shared screens that froze for good:** when a GPU driver never returns from a decoder call, the viewer notices within a few seconds, replaces the decode thread and tries the GPU again, instead of staying frozen until the call ends. If the GPU hangs a second time in the same call, that codec continues on the CPU decoder, and the GPU is tried again in the background every now and then until it works. The call log records which step hung and counts these as `decoder_stalls`. (#18)
- **No picture in 4K HEVC shares after falling back to the CPU:** Windows' CPU decoder accepts them without ever returning a picture, so the viewer now goes back to the GPU. (#18)
- **Shared screens stuttering on links with packet loss:** one late packet no longer throws away the frames behind it. The viewer holds them until the late frame arrives instead of giving up after 2 frames and waiting for a new keyframe. In the quality harness (video in a window, 60 fps, 90 ms RTT, 1% loss), 67% → 93% of frames are shown and keyframe requests drop from 4 to 0. (#18)

**Full Changelog**: https://github.com/GabPasco/call-app/compare/v0.4.0-beta.2...v0.4.0-beta.3

## [v0.4.0-beta.2] - 2026-12-08

### Added
- **Launch at sign-in, system tray, and single instance (Windows):** `call-app` can now start hidden in the system tray at Windows sign-in (`launch_at_startup`, respecting Task Manager's Startup apps toggle), minimize to the tray on window close while keeping calls active (`close_to_tray`, with Open / Mute / Hang up / Quit tray actions and automatic reveal on incoming calls), and focus the existing window instead of opening a second instance per profile. Both settings default to on. (#16)
- **Two-way screen sharing:** Both peers can now share their screens at the same time (each direction stays within its own 1.5 Mbps cap). While sharing a monitor and viewing the peer's share, `call-app` excludes its own window from capture (`hide_self_from_share`, default on) to avoid mirror loops, and the stats overlay splits into **Your share** and **Their share**. (#13)
- **Synthesized ringtone, ringback, and sound cues:** Built-in procedural audio cues (no asset files) for incoming calls, outgoing ringing, connect/end, connection lost/restored, local/remote screen share start/stop, mute, and deafen, with independent `ringtone_enabled` and `sounds_enabled` toggles in Settings. (#13)

### Fixed
- **Audio device hot-plug:** Plugging or unplugging microphones and output devices now updates device lists without restarting the app, and active calls automatically switch/restart onto the configured or new default device. (#13)
- **Screen-share freezes and ProbeRTT reset storms:** Fixed permanent DXVA decoder stalls in `call-video` (bounded MFT drain loops, proper post-flush stream start, single fresh-decoder keyframe retry, per-codec DXVA→CPU runtime fallback, stream restart resync, and immediate decoder release on remote share stop) and prevented BBRv3 ProbeRTT `cwnd` dips from triggering video reset storms in `call-net` (`cwnd`-aware drain rate, bounded throttling extension, ACK-delay-aware `stale_after`, and per-reason reset counters in call logs). (#14)

**Full Changelog**: https://github.com/GabPasco/call-app/compare/v0.4.0-beta.1...v0.4.0-beta.2

## [v0.4.0-beta.1] - 2026-12-06

### Changed
- **Calls are capped at 1.5 Mbps** so they keep working over the bandwidth-limited iroh relays. The QUIC connection's BBRv3 pacing rate is clamped to `call_net::MAX_SEND_KBPS = 1500`, so nothing a call sends (voice, shared audio, video, retransmissions) can exceed it, at any RTT. (#11)
- **Screen sharing is budgeted under the cap:** a share (video and its sound) gets up to 1.3 Mbps next to voice. It starts at that ceiling on a direct path (1 Mbps on a relay), and the frame-rate ladder is retuned so 60 fps holds from 1 Mbps, stepping to 30 / 15 / 10 fps as the link degrades. Manual bitrate choices are now Auto, 500 kbps, 750 kbps, 1 Mbps and 1.3 Mbps. (#11)
- **Frame rates above 60 fps were removed** (90 / 120 / 144 / 240). 4K / 60 fps is the highest share setting. Saved settings above the new limits are clamped on load. (#11)
- Shared audio is encoded at 96 kbps stereo Opus (was 128 kbps), leaving more of the budget for video. (#11)
- **Screen sharing holds up under the cap.** A new quality harness (below) showed that at 1.3 Mbps a video or a scroll stalled: keyframes took ~0.5 s to send, later frames overtook them, the viewer asked for a new keyframe, and that one reset the keyframe already on its way, over and over. Fixes, measured with the harness (software encoder, 1080p30, before → after): (#11)
  - call-net sends frames whole and in order (each frame's stream gets a lower priority than the one before) and judges in-flight frames by when they should have been sent at the path's rate (bounded by remaining in-flight bytes), not by age alone, so frames on schedule are no longer reset.
  - The share worker holds encodes while more than 150 ms of video is waiting for the link (a leaky bucket at the target bitrate), so a big frame is followed by fewer frames, not a queue that gets reset.
  - Keyframe requests that arrive while the last keyframe is still on its way are ignored.
  - A new picture (or recovery keyframe) is re-encoded at the frame rate for 1 s, so a still screen sharpens to near-lossless instead of keeping its first, bitrate-starved encode. openh264 now uses timestamp rate control (frames no longer come at a fixed rate).
  - A video in a window: 3% → 76% of frames shown, 31.8 → 34.0 dB, 464 → 86 ms latency, 11 → 0 keyframe requests. Typing: 30% → 96% of keystrokes shown, 38.0 → 47.1 dB. Code and documents settle at 51.6 / 37.8 dB (was 34.9 / 30.5 dB, never sharpening).
  - Trade-off: with the software encoder, a page flip at 1080p now takes ~1 s to appear (was ~0.2 s, but blurred for good), because it comes out sharp in one large frame. The hardware encoders' rate control caps a frame at ~250 ms of the link.

### Added
- **Direct vs relay path indicator:** Shows whether the active call is using a direct P2P path or a relay in the call pill and stats overlay. (#10)
- **One-click Windows Firewall allow:** When a call stays relayed for 20 s and Windows Firewall blocks (or has no rule for) `call-app`, the call screen offers **Allow in firewall** to add an inbound UDP allow rule for this executable. (#9)
- **Screen-share quality harness** (`crates/video/src/quality/`): synthetic desktop content (code editor and document page flips, typing, scrolling, a video in a window) shared end to end on a simulated clock through the real encoder, pacing, bitrate controller and decoder over a link with the call's budget and call-net's reset and ordering rules. Every displayed picture is scored against what was captured (PSNR, SSIM and its 1st-percentile window for blurred text), with settle times, latency and the share of pictures shown. Fast regression tests run with the normal suite; `quality_matrix` compares configurations, and `hardware_share_quality` runs the scenes through the Windows GPU encoders and decoders. (#11)

### Fixed
- Stabilized screen-share bitrate adaptation, hardware VBV sizing, and QUIC reset behavior under constrained links. (#8)

**Full Changelog**: https://github.com/GabPasco/call-app/compare/v0.3.0...v0.4.0-beta.1

## [v0.3.0] - 2026-11-29

### Breaking / Protocol
- Bumped wire `PROTOCOL_VERSION` from `2` to `3` to support video codec negotiation (`Control::VideoDecoders`) and per-frame codec signaling (`AV1`, `HEVC`, `H.264`). Both peers must update to `v0.3.0` to connect. (#1)

### Added
- **GPU-accelerated screen sharing (Windows):** Added hardware-accelerated screen/window sharing up to 4K / 240 fps using the D3D11 Video Processor and Media Foundation hardware encoders (AV1, HEVC, H.264 on NVENC / AMF / Quick Sync) plus DXVA hardware decoding and `wgpu` NV12→RGB shader rendering, with automatic Media Foundation CPU / `openh264` software fallback. (#1)
- **In-call screen share configuration & call controls:** Added live in-call reconfiguration for screen-share resolution, frame rate, manual bitrate cap, preferred video codec, and shared audio toggle; added deafen (`Ctrl+Shift+D`), in-call audio/share settings drawer, manual keyframe request, window always-on-top pin, persistent stats overlay toggle, and contact renaming. (#3)
- **Beta update channel:** Added **Stable** vs **Beta** update channel selection in Settings and `call-app update --channel stable|beta`, enabling opt-in installation of GitHub pre-releases (`vX.Y.Z-beta.N`) alongside stable releases. (#4)
- **Low-overhead per-call JSONL diagnostic logging:** Added a dedicated background `call-log` writer capturing call lifecycle, audio device/mute/deafen/settings events, screen-share start/stop/bitrate/keyframe events, reconnects, forwarded `WARN`/`ERROR` logs, 1 Hz unified telemetry snapshots (QUIC transport, voice audio, shared audio, video TX/RX), and reconnect/restart-safe `call_end` summaries; added `call_logging` config, Settings Diagnostics card, `--log-dir` / `--no-call-log` flags, and `call-app logs [--latest] [--dir] [--limit N]`. (#6)
- **Project documentation & PR workflow:** Added `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, `docs/PROTOCOL.md`, `docs/PERFORMANCE.md`, `docs/PR_GUIDE.md`, and `.github/PULL_REQUEST_TEMPLATE.md`. (#2, #5)

### Fixed
- Fixed Media Foundation CPU decoder fallback and gracefully skipped missing hardware decoders in video tests. (#1)

**Full Changelog**: https://github.com/GabPasco/call-app/compare/v0.2.0...v0.3.0

## [v0.2.0] - 2026-11-28

- Added shared audio capture and playback for screen/window shares on Windows 11 (WASAPI process loopback, stereo Opus).
- Fixed 60 fps screen sharing pacing.

**Full Changelog**: https://github.com/GabPasco/call-app/compare/v0.1.0...v0.2.0

## [v0.1.0] - 2026-11-28

- Initial release: 1:1 end-to-end encrypted P2P voice calls, screen sharing, desktop UI, and GitHub Releases auto-updater.
