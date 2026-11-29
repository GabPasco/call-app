# Changelog

All notable changes to `call-app` are documented in this file.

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
