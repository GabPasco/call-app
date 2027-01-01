# AGENTS.md — call-app

Read this file first before planning or editing code. Keep changes simple, fast, and aligned with the product vision.

## What this project is

**call-app** is a **performance-first** native Rust peer-to-peer voice, screen-sharing and chat desktop app.

- **Today (shipped):** 1:1 and **small-group** (up to 8 people, full P2P mesh) end-to-end encrypted voice calls + GPU-accelerated screen sharing (AV1 / HEVC / H.264 up to 4K / 60 fps, with software fallback; encode once with selective `WatchShare` fan-out, decode one watched screen at a time) and shared app/system audio on Windows; direct and group chat with images, videos, other files and replies, without a server (messages wait on the author's device until the recipient is online). Built on `iroh` (QUIC + BBRv3), `eframe`/`egui` (`wgpu`), and a single standalone `.exe` with GitHub Releases auto-update.
- **Vision (North Star):** **Multi-platform** support (Windows, Linux, macOS) with **low latency**, **minimal CPU/GPU overhead**, and clean, unobtrusive desktop UX (push-to-talk, global hotkeys, per-app audio, echo cancellation). No mandatory accounts, no heavy browser/Electron shell, no server bloat.

When making design choices, build cleanly for today's scope while keeping crate boundaries and abstractions ready for multiple OS backends. See [docs/VISION.md](docs/VISION.md).

## Non-negotiable invariants (Performance-First Rules)

1. **Keep system overhead near zero.** Avoid contending with other demanding apps or 3D workloads. On the hardware sending path, screen capture, scaling/color conversion, and encoding stay on the GPU's video engine (no CPU pixel loops, not the 3D render queue); keep the bounded `openh264` software fallback working. On the receiving side, decode to NV12 and convert to RGB in the `wgpu` shader.
2. **Real-time audio safety.** `cpal` audio callbacks must NEVER allocate, lock mutexes, block, or touch async code. Communicate only through lock-free ring buffers (`ringbuf`) and atomics.
3. **Voice always beats video.** Audio uses unreliable QUIC datagrams (20 ms Opus frames + PLC, never retransmitted). Video yields bandwidth to voice and shared audio (`SHARE_AUDIO_KBPS`).
4. **Drop stale video; never build lag.** Each video frame gets its own unidirectional QUIC stream, sent in order; frames that are late against the link's rate, or backlogged, are reset in flight rather than queued behind a slow link. Frames still on schedule are never reset (that costs a keyframe), and the share worker stops encoding while the link is backlogged.
5. **Keep heavy work off the UI and tokio threads.** Audio DSP/coding, video capture/encode, and video decode run on dedicated OS threads. `call_net::Call` methods must stay sync and non-blocking.
6. **Respect crate boundaries and `CONTRACT:` APIs.** `call-proto`, `call-net`, `call-audio`, and `call-video` expose small, explicit public APIs consumed by `call-app`. Keep OS-specific code isolated behind crate internals (`#[cfg(windows)]`, etc.) so Linux/macOS backends can plug in cleanly.
7. **Wire compatibility is explicit.** Any incompatible change to `crates/proto` MUST bump `PROTOCOL_VERSION` and update [docs/PROTOCOL.md](docs/PROTOCOL.md).
8. **Stay under the 1.5 Mbps per-connection cap.** Each peer connection sends at most `call_net::MAX_SEND_KBPS` (BBRv3's pacing rate is clamped, sized for the public relays). New traffic must fit the budget in `crates/app/src/config.rs` (voice + `SHARE_MAX_BITRATE_KBPS` + overhead); don't raise share ceilings or add >60 fps options without revisiting it.

## Workspace map

| Crate | Path | Responsibility |
|---|---|---|
| `call-proto` | `crates/proto` | Wire protocol (v4): `Control` messages (`Hello`, `Roster`, `WatchShare`, etc.), `RoomId`, `MAX_ROOM_SIZE`, `AudioPacket` (Voice/Share), `EncodedFrame`, `VideoCodec`, constants (`ALPN`, `PROTOCOL_VERSION`). Chat frames and limits in `chat.rs` (`CHAT_ALPN`, `CHAT_VERSION`, versioned apart from calls). |
| `call-net` | `crates/net` | `iroh` P2P endpoint, tickets, concurrent incoming handshakes, per-peer QUIC connection (BBRv3, control stream, audio datagrams, frame-per-stream video + stream reset), chat links and attachment transfers on their own ALPN (`chat.rs`). |
| `call-audio` | `crates/audio` | `cpal` mic/speaker I/O, `rubato` resampling to 48 kHz, `nnnoiseless` RNNoise, `opus` encode/decode, multi-peer `Mixer` (independent jitter buffers + PLC + per-peer volume + soft limiter), WASAPI process loopback (`ShareAudioCapture`). |
| `call-video` | `crates/video` | Screen/window capture (WGC), GPU pipeline (D3D11 Video Processor + Media Foundation NVENC/AMF/QSV + DXVA decode), CPU `openh264` fallback, `BitrateController`. |
| `call-app` | `crates/app` | Compact desktop GUI (`eframe`/`egui` + `wgpu` NV12 shader; speed-dial home, tile call board, settings and share sheets in `ui/`), call state machine (`call/`), chat service with its history and outbox on disk (`chat/`), persistent TOML config (`config.rs`), low-overhead JSONL call diagnostic logging (`call_log.rs`), CLI test modes (`cli.rs`), GitHub Releases updater (`update.rs`), Windows Firewall check + elevated fix for relayed calls (`firewall.rs`). |

## Documentation map (read only what your task needs)

- [docs/VISION.md](docs/VISION.md) — Product vision, Today vs Target matrix, UX roadmap, non-goals.
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — Crate boundaries, threading model, data pipelines, call lifecycle, chat service, UI rendering.
- [docs/PROTOCOL.md](docs/PROTOCOL.md) — Wire formats, codec negotiation, QUIC stream/datagram rules, congestion & bitrate adaptation, chat.
- [docs/PERFORMANCE.md](docs/PERFORMANCE.md) — Latency & low-overhead engineering rules, GPU/audio hot-path invariants, profiling & benchmarking.
- [docs/PR_GUIDE.md](docs/PR_GUIDE.md) — Conventional PR titles, size/risk labels, review-focus structure, and pre-PR checklist.
- [README.md](README.md) — End-user quick start, build prerequisites, and release instructions.

## Build, test, and local checks (Windows / PowerShell)

```powershell
# Run full test suite
cargo test --workspace

# Release build (produces target\release\call-app.exe)
cargo build --release

# Force software H.264 encoding in ScreenSharer / app / CLI runs (does not disable direct GPU unit tests or MF decoding)
$env:CALL_VIDEO_SOFTWARE = "1"; cargo run --release -p call-app -- --profile a host --share 0
Remove-Item Env:CALL_VIDEO_SOFTWARE

# Run two local instances on one PC (isolated identities & configs)
cargo run --release -p call-app -- --profile a --name Alice
cargo run --release -p call-app -- --profile b --name Bob

# Headless CLI call + screen share test
cargo run --release -p call-app -- sources
cargo run --release -p call-app -- --profile a host --share 0
cargo run --release -p call-app -- --profile b join <ticket>

# Inspect saved per-call JSONL diagnostic logs (audio, screen share, network stats)
cargo run --release -p call-app -- logs
cargo run --release -p call-app -- --profile a logs --latest
```

Build notes:
- `Cargo.toml` sets `opt-level = 3` on dependencies, `call-video`, and `call-audio` even in `dev` builds (unoptimized codecs/scaling are unusable). Do not remove those overrides.
- `.cargo/config.toml` points `CMAKE` at Visual Studio's bundled CMake for `libopus`. CI overrides `CMAKE=cmake`.
- Set `RUST_LOG=debug` for detailed diagnostics.
- `crates/net/tests/online.rs` and hardware video tests depend on network/GPU availability; check individual test expectations before assuming a failure is a regression.
- Changes to video pacing, rate control, encoder settings or call-net's video sending must be checked with the screen-share quality harness (`crates/video/src/quality/`, see [docs/PERFORMANCE.md](docs/PERFORMANCE.md)): its fast regression tests run with `cargo test -p call-video`; compare before/after with `cargo test -p call-video --release quality_matrix -- --ignored --nocapture`.

## Working rules for agents

- **Stay scoped.** Read only the docs and source files needed for your task. Don't refactor unrelated crates, and match the surrounding file's formatting instead of running `cargo fmt --all` across untouched files.
- **Keep the test harness continuously updated.** Whenever you add functionality, change behavior, or fix a bug, add or update the corresponding automated tests and harnesses (unit/integration tests across crates, pure logic tests in `crates/app/src/call/logic.rs`, chat scenarios with several in-memory services in `crates/app/src/chat/tests.rs`, and the screen-share quality harness in `crates/video/src/quality/` when touching video or transport) so the test harness continuously grows to cover all or most of the project's functionality.
- **Thoroughly test before opening a PR.** Every change must be properly tested *before* opening a PR: run `cargo test --workspace` (plus relevant `--release` tests, harnesses, or manual end-to-end checks for UI, audio, hardware video, or networking) and resolve regressions first. Any UI change **must** be visually tested before opening the PR by inspecting rendered screenshots or live views across affected screens/modals, themes, and viewport sizes (headless unit/layout tests alone are not enough). For docs-only changes, verify referenced file paths, symbols, links, and commands against the repo (see [docs/PR_GUIDE.md](docs/PR_GUIDE.md)).
- **Guard unsafe code.** Every `unsafe` block (Win32/COM/D3D11/MF/WASAPI) must have a clear `// SAFETY:` comment explaining why the invariants hold.
- **Keep docs truthful.** If your change alters wire protocol, crate APIs, threading, performance invariants, or shipped vs planned status, update the matching file in `docs/` (and `README.md` / `AGENTS.md` if top-level facts changed) in the same PR.
- **Follow the PR structure.** Before opening or updating a PR, read [docs/PR_GUIDE.md](docs/PR_GUIDE.md) and fill out [.github/PULL_REQUEST_TEMPLATE.md](.github/PULL_REQUEST_TEMPLATE.md) with a Conventional PR title, accurate size/risk labels, a concrete **Review Focus** section, and (for any UI change) screenshots showing what changed.
- **Clean up after opening a PR.** Once the PR is open and verified, run `cargo clean --workspace` and `cargo clean --workspace --release` in the checkout you used, so old builds don't pile up in `target/` (see [docs/PR_GUIDE.md](docs/PR_GUIDE.md), section 6).
- **Release rule.** `.github/workflows/release.yml` triggers on `v*` tags, requires the tag to match `[workspace.package].version` in `Cargo.toml`, runs `cargo test -p call-app --release` (not the full workspace — run `cargo test --workspace` locally before tagging), and publishes exact asset names `call-app-windows-x86_64.exe` + `.sha256`.
