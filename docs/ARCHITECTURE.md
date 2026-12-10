# Architecture

This document describes the **current shipped architecture** of `call-app` and the contracts that keep the crates decoupled and fast.

## Crate Dependency Graph

```text
                ┌──────────────┐
                │   call-app   │  GUI (egui/wgpu), CLI, call state machine, config, auto-updater
                └──────┬───────┘
          ┌────────────┼────────────┬────────────┐
          ▼            ▼            ▼            ▼
    ┌──────────┐ ┌──────────┐ ┌──────────┐       │
    │ call-net │ │call-audio│ │call-video│       │
    └────┬─────┘ └────┬─────┘ └────┬─────┘       │
         └────────────┴────────────┴─────────────┘
                           ▼
                    ┌────────────┐
                    │ call-proto │  Wire types & constants (no I/O, no platform deps)
                    └────────────┘
```

### Crate Contracts

The transport and media crate headers mark their public API with `CONTRACT:` (and `call-proto` defines the shared wire contract):
- **`call-proto`** (`crates/proto/src/lib.rs`): Pure data types, serialization, and constants (`ALPN`, `PROTOCOL_VERSION`, `SAMPLE_RATE = 48_000`, `FRAME_MS = 20`, `FRAME_SAMPLES = 960`). Zero OS or networking dependencies.
- **`call-net`** (`crates/net/src/lib.rs`): `Node` is async (requires Tokio); `Call` is `Clone + Send + Sync` and **all methods on `Call` are sync and non-blocking**, bridging to background Tokio tasks via channels.
- **`call-audio`** (`crates/audio/src/lib.rs`): `AudioEngine` and `ShareAudioCapture` are `Send`. `cpal` streams live on a dedicated OS thread (`audio-io`) because they are not `Send` on all platforms. All `cpal` callbacks are strictly real-time safe (stream error callbacks only set an atomic `device_lost` flag). Every `cpal` user in the crate gets its host through `devices::host()`, which first waits for the `audio-devices` watcher's initial scan; device hot-plug is published via `audio_devices()` / `audio_devices_generation()` / `on_audio_devices_changed()`, and `AudioEngine::needs_restart()` tells the owner when to restart onto the current devices. `SoundPlayer` (ringtone, ringback, UI cues) is `Clone + Send + Sync`; its methods only send on a channel.
- **`call-video`** (`crates/video/src/lib.rs`): OS capture & hardware video live under `#[cfg(windows)]` (`capture.rs`, `win/`). Encoding and decoding run on dedicated OS threads, never on the caller's thread. Decoded output is tightly packed NV12 (`DecodedFrame`).
- **`call-app`** (`crates/app/src/`): Wires everything together. Never does heavy media work on the UI thread or the Tokio runtime.

## End-to-End Data Flow

```text
┌─────────────────────────────────────── Peer A ───────────────────────────────────────┐
│                                                                                      │
│  [Mic] ─cpal─▶ lock-free ring ─▶ resample(48k) ─▶ RNNoise ─▶ Opus(mono) ─┐           │
│  [App/System] ─WASAPI loopback─▶ resample(48k) ─▶ Opus(stereo) ──────────┼─▶ QUIC    │
│                                                                          │ datagrams │
│  [Speaker] ◀─cpal─ lock-free ring ◀─ mix ◀─ Opus dec(PLC) ◀─ jitter bufs ◀───────────┼──┐
│                                                                                      │  │
│  [Screen/Win] ─WGC(D3D11)─▶ D3D11 VideoProc(NV12) ─▶ MF HW Enc(AV1/HEVC/H264)        │  │ iroh
│        (CPU fallback: WGC readback ─▶ resize ─▶ I420 ─▶ openh264)                    │  │ (QUIC
│                                                    └─▶ QUIC uni stream / frame ──────┼──┤  BBRv3,
│  [egui/wgpu] ◀─ NV12→RGB shader ◀─ FrameSlot ◀─ MF DXVA / openh264 dec ◀─────────────┼──┘  direct
│                                                                                      │   or relay)
│  [UI (eframe)] ◀──Shared/Command──▶ [Controller (tokio)] ◀──▶ QUIC bidi (Control) ───┼──▶ Peer B
└──────────────────────────────────────────────────────────────────────────────────────┘
```

Everything a call sends shares one QUIC connection whose pacing rate is capped at `1.5 Mbps` (`call_net::MAX_SEND_KBPS`, `crates/net/src/rate_cap.rs`). Media is budgeted below the cap: voice (~52 kbps) + screen share video and sound (≤ 1.3 Mbps, `SHARE_MAX_BITRATE_KBPS`) + packet overhead. Shares run at up to 4K / 60 fps. Both peers can share at the same time: the send and receive halves above are independent (the cap is per sender), so each direction carries one share within its own budget.

Under the cap a frame takes a while to send (a keyframe or a page of text ≈ 0.5 s), so video is paced end to end: the share worker (`sharer.rs` `Pacing`) holds encodes while more than 150 ms of video is waiting for the link and refines each new picture for a second; call-net sends frames whole and in order and resets only frames that are late against the path's rate (see [PROTOCOL.md](PROTOCOL.md)). The quality harness in `crates/video/src/quality/` measures the result end to end (see [PERFORMANCE.md](PERFORMANCE.md)).

## Threading Model

Keeping latency low and the UI and foreground apps smooth depends on strict thread separation:

| Thread / Runtime | Owner | Work done | Must NOT do |
|---|---|---|---|
| **UI thread (`eframe`)** | `crates/app/src/ui/` | Renders `egui`, uploads latest `DecodedFrame` from `FrameSlot` to `wgpu` NV12 textures, sends `Command`s | Block on I/O, encode/decode video, hold locks across slow work |
| **Tokio runtime (`call-rt`)** | `crates/app/src/call/controller.rs`, `crates/net/src/tasks.rs` | `Controller` async loop, `iroh` endpoint, control reader/writer, audio datagram receiver, video uni-stream sender/receiver, updater HTTP | CPU-heavy encoding/decoding, blocking OS calls |
| **Codec probe thread (`codec-probe`)** | `crates/app/src/main.rs` | One-shot startup probe of hardware encoders/decoders (~100 ms) so first call connects fast | — |
| **Audio call thread (`call-audio`)** | `crates/app/src/call/media.rs` | Owns `AudioEngine`, drains incoming voice/share audio channels, updates UI levels/stats | Block UI or Tokio |
| **`audio-io` + cpal RT callbacks** | `crates/audio/src/engine.rs` | Owns `cpal` streams; callbacks only push/pull `ringbuf` and unpark worker | **NEVER allocate, lock, block, or log heavily** |
| **`audio-worker`** | `crates/audio/src/engine.rs` | Resample, RNNoise denoise, Opus encode/decode, dual jitter buffers (voice + share), stereo mixing, time-compression drain | Block cpal callbacks |
| **Audio device watcher (`audio-devices`)** | `crates/audio/src/watch.rs` | One process-lifetime thread: joins the COM MTA (Windows) before any `cpal` call so cpal's cached device enumerator lives there and sees hot-plugged devices; rescans on `IMMNotificationClient` add/remove/default-change events (250 ms debounce, 10 s fallback poll; 3 s poll elsewhere) and publishes an `Arc<AudioDevices>` snapshot + generation counter. The UI reads the snapshot (one atomic load per frame); the call audio thread restarts the engine when a stream reports its device lost or the snapshot shows the configured/default device changed (throttled to one restart per 1.5 s) | Enumerate on the UI thread; block notification callbacks |
| **Sound effects thread (`sound-fx`)** | `crates/audio/src/sounds.rs` (driven by `crates/app/src/sounds.rs`) | Synthesizes the ringtone, ringback and short cues (soft bell notes, cached per device rate, no asset files), asks the app's router (settings: toggles, output device, volume) whether each sound plays, and owns a separate shared-mode output stream that is opened on the first sound and closed after 2 s of silence (asleep in `recv` while closed). Its cpal callback only pops commands from a `ringbuf` and mixes up to 4 precomputed `Arc<[f32]>` buffers; the thread keeps every buffer cached, so the callback never frees memory. During a call this stream sits next to the engine's, which is untouched | Touch the voice pipeline; allocate or lock in the callback |
| **Share audio capture thread** | `crates/audio/src/share.rs` | Drains WASAPI process loopback (Windows 11), pads silence during app silence, encodes stereo Opus | — |
| **Video call thread (`call-video`)** | `crates/app/src/call/media.rs` | Owns `ScreenSharer`, `ShareAudioCapture`, `VideoReceiver`, `BitrateController`; polls `ConnStats` (~1 Hz); sends `RequestKeyframe` | Block audio or Tokio |
| **Video capture / encode / MF event threads** | `crates/video/src/sharer.rs`, `win/wgc.rs`, `win/encoder.rs` | WGC free-threaded frame pool → D3D11 VP convert → async MF encoder event loop (or CPU `openh264` worker) | Stall capture callback |
| **Video decode thread** | `crates/video/src/decoder.rs` | Holds frames that arrive ahead of a missing one (at most 2 s), skips until keyframe, decodes via MF DXVA / CPU fallback, writes latest frame into `FrameSlot`. A decoder call that never returns can't be interrupted, so `VideoReceiver::push` (on the video call thread) watches for it, abandons the thread and starts another (`watchdog.rs`). While that one decodes on the CPU, a second thread now and then tries the GPU on the same frames, and takes over if it works | Block network receiver; hold the callbacks lock or any other shared lock during a decoder call |
| **Firewall check / fix threads** | `crates/app/src/firewall.rs` (started by `ui/call_view.rs` via `Loader`) | One-shot COM read of Windows Firewall rules for the exe when a call stays relayed (~10 ms); on "Allow in firewall", waits on the elevated `call-app firewall-allow` copy (UAC prompt; same COM API disables the exe's UDP block rules and adds its own allow rule, no external tools) | Run on the UI thread; run the GUI elevated |
| **Instance activation thread (`instance-activate`)** | `crates/app/src/desktop/single_instance.rs` | Blocks on the named activation event; when a second launch signals it, calls `desktop::window::show_main_window`. Lives for the process lifetime (idle in the kernel) | Any other work |
| **Call log writer thread (`call-log`)** | `crates/app/src/call_log.rs` | Drains bounded non-blocking channel, serializes JSONL diagnostic events/1 Hz telemetry into buffered file, prunes old logs | Never called synchronously from UI/Tokio/media hot paths |

Note on fault isolation (`crates/app/src/call/media.rs`): the `call-audio` and `call-video` supervisory threads are spawned with `catch_unwind` (`spawn_guarded`) so panics on those threads surface as an error notice instead of disappearing silently. Internal worker threads spawned inside `call-audio` / `call-video` (`audio-io`, `audio-worker`, `video-decode`, capture/encode workers) are separate OS threads and are not covered by that guard. `video-decode` has its own: panics reset the decoder, and a thread stuck in a decoder call is replaced.

## Call Lifecycle & State Machine

Defined in `crates/app/src/call/mod.rs`, `controller.rs`, and `logic.rs`:

- **Phases (`Phase`)**: `Starting` → `Idle` (or `Failed`) ↔ `Outgoing` / `Incoming` → `InCall` ↔ `Reconnecting` → `Idle`.
- **Single-controller rule**: `Controller` runs as one Tokio task. Slow work (binding `Node`, fetching tickets, dialing, accepting) runs in spawned tasks that feed results back via `Internal` messages so UI `Command`s are never blocked.
- **Disconnect & reconnect**: QUIC idle timeout is `10 s` (`call_net::IDLE_TIMEOUT`). Unexpected drops enter `Reconnecting` for up to `RECONNECT_WINDOW` (30 s); the caller redials and resumes active screen sharing automatically if restored.
- **Call sounds**: `Shared::update` takes a small `SoundDigest` of the state before and after every change and passes both (still under the state lock, so cues keep the order of changes) to `crates/app/src/sounds.rs`, which maps them to sounds: ringtone loop while `Incoming`, ringback loop while `Outgoing { ringing: true }`, cues for connected / ended (hung up, declined, cancelled, dial failed) / connection lost / reconnected, our share started / stopped (including a share that fails to restart or crashes), the peer's share started / stopped, mute and deafen. In-call cues are skipped while deafened (the deafen cues themselves, connect and end always play); share cues stay quiet for 8 s after a resumed connection (`prepare_resume`) because the shares restart on their own. The headless CLI runs without sounds.
- **Pure logic tests**: Decision rules (incoming call policy, glare/busy handling, version check, close/reconnect transitions, stats math) live in `crates/app/src/call/logic.rs` so they can be unit-tested without network or GUI.

## UI & Video Rendering (`crates/app/src/ui/`)

- `mod.rs`, `home.rs`, `call_view.rs`, `widgets.rs`, `theme.rs`, `update_view.rs`: Immediate-mode `egui` UI. Reads `Shared::snapshot()` and sends `Command`s; background threads call `Shared::repaint()` when state or a new video frame arrives.
- Our share and theirs are tracked separately in `CallInfo` (`sharing*` vs `remote_share*`). The peer's screen is always the main view; our own share shows as the "You're sharing …" banner (a floating status pill in full screen), and the stats overlay lists "Your share" and "Their share" separately. `self_capture.rs` hides our window from capture (`WDA_EXCLUDEFROMCAPTURE`) while we share a monitor and theirs is on display, so it isn't mirrored back to them (on by default; `hide_self_from_share` / "Hide call-app from my screen share" turns it off).
- `video.rs` (`RemoteVideo` / `Nv12Renderer`):
  - `FrameSlot` holds only the **single newest** `DecodedFrame` (overwrite-on-put, take-on-render) so UI rendering never falls behind.
  - With `wgpu` (default), uploads Y (`R8Unorm`) and UV (`Rg8Unorm`) planes (1.5 bytes/px) and converts limited-range BT.601 NV12 → RGBA8 in a fullscreen triangle fragment shader directly into a texture registered with `egui`.
  - Falls back to CPU `DecodedFrame::to_rgba()` only if `wgpu` `RenderState` is unavailable.

## Config, CLI & Auto-Updater

- **Config (`crates/app/src/config.rs`)**: TOML in the platform config directory (`%APPDATA%\call-app\config\config.toml` on Windows, or `config-<profile>.toml` with `--profile`). Stores 32-byte hex `secret_key`, contacts, device prefs, share settings, `auto_update`, `update_channel` (`stable` | `beta`), `call_logging`, `launch_at_startup`, `close_to_tray`, the sound toggles `ringtone_enabled` / `sounds_enabled`, and `hide_self_from_share` (all default on; missing keys in older files take the defaults). Atomic writes (`.toml.tmp` → rename); corrupt files are backed up to `.toml.corrupt`.
- **Call diagnostic logging (`crates/app/src/call_log.rs`)**: Lightweight per-call JSONL files (`call-<YYYYMMDD-HHMMSSmmm>-<seq>-<pid>.jsonl`) under the platform local data dir (`%LOCALAPPDATA%\call-app\data\logs` on Windows, or `logs-<profile>`, overridable via `--log-dir` / `CALL_APP_LOG_DIR`, disableable via `--no-call-log` or Settings). Captures `call_start`, audio device/settings/error events, screen-share start/stop/bitrate/keyframe events, reconnects, forwarded `WARN`/`ERROR` logs from `call_*` crates, 1 Hz unified `sample` telemetry (network, voice audio, shared audio, video TX/RX), and `call_end` summary. Bounded retention (25 files / 50 MiB of retained previous logs, 10 MiB per call) and non-blocking `try_send` so media/UI/Tokio threads never stall.
- **CLI (`crates/app/src/cli.rs`, `main.rs`)**: `host [--share <idx|name>]`, `join <ticket> [--share <idx|name>]`, `sources`, `logs [--latest] [--dir] [--limit N]`, `update [--check] [--channel stable|beta]`. Release builds use `windows_subsystem = "windows"` and call `AttachConsole` when invoked with a subcommand. The hidden global `--background` flag (used by the sign-in entry) starts the GUI hidden in the tray.
- **Updater (`crates/app/src/update.rs`)**: Checks GitHub Releases (`GabPasco/call-app`, overridable at build time via `CALL_APP_UPDATE_REPO`) — `/releases/latest` on `Stable`, or paginated `/releases?per_page=100` (including pre-releases) on `Beta` — verifies SHA-256 against `call-app-windows-x86_64.exe.sha256`, and swaps the executable in place immediately so the new version runs on next start. "Restart now" drops the single-instance guard, then relaunches with the same arguments minus `--background`. Automatic updates wait until no call is active/ringing before starting a download (manual install starts immediately); debug builds never auto-check.
- **Desktop shell (`crates/app/src/desktop/`)**: OS integration for the GUI only (terminal subcommands never touch it), Windows code behind `#[cfg(windows)]` with no-op fallbacks elsewhere.
  - `single_instance.rs`: one GUI per profile. A named mutex (`Local\call-app.instance[.<profile>]`) marks the running instance; a second launch signals a named auto-reset event (`Local\call-app.activate[.<profile>]`) so the first shows its window, then exits before any heavy startup work.
  - `autostart.rs`: launch at sign-in via the `call-app` value in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (`"<exe>" --background`), synced with `launch_at_startup` at startup and when the setting changes. Task Manager's toggle (`...\Explorer\StartupApproved\Run`) is only read, never overwritten; Settings shows it as turned off there. Debug builds and `--profile` runs never register.
  - `tray.rs` / `window.rs`: system tray icon and menu, close-to-tray (`close_to_tray`), and thread-safe show/focus of the main window (`show_main_window`) even while it is hidden.

## Designing for Future Small Groups & Multi-Platform

- **Multi-platform:** Add new OS modules side-by-side (e.g., `crates/video/src/linux/`, `crates/video/src/macos/`, `crates/audio/src/linux/`) behind the existing `call-video` and `call-audio` public APIs rather than leaking OS handles into `call-app`.
- **Small groups:** Keep per-peer state cleanly separable (e.g., peer IDs, per-peer `Call` / `VideoReceiver` / audio mixer inputs) and avoid introducing new singleton assumptions in `call-proto`, `call-audio`, or `call-video`.
