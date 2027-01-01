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

Everything a peer sends on one link shares a QUIC connection whose pacing rate is capped at `1.5 Mbps` (`call_net::MAX_SEND_KBPS`, `crates/net/src/rate_cap.rs`). Media is budgeted below the cap: voice (~52 kbps) + screen share video and sound (≤ 1.3 Mbps, `SHARE_MAX_BITRATE_KBPS`) + packet overhead. Shares run at up to 4K / 60 fps. In small-group calls (up to `MAX_ROOM_SIZE = 8` people in a full P2P mesh), each participant encodes voice once and fans out to all connected peers, encodes screen share + shared audio once and fans out **only** to peers watching (`Control::WatchShare(true)`), and decodes at most **one** watched remote screen at a time (1-click switching between sharers).

Under the cap a frame takes a while to send (a keyframe or a page of text ≈ 0.5 s), so video is paced end to end: the share worker (`sharer.rs` `Pacing`) holds encodes while more than 150 ms of video is waiting for the link and refines each new picture for a second; call-net sends frames whole and in order and resets only frames that are late against the path's rate, allowing for lost packets being resent and for relay stalls (see [PROTOCOL.md](PROTOCOL.md)). The quality harness in `crates/video/src/quality/` measures the result end to end (see [PERFORMANCE.md](PERFORMANCE.md)).

## Threading Model

Keeping latency low and the UI and foreground apps smooth depends on strict thread separation:

| Thread / Runtime | Owner | Work done | Must NOT do |
|---|---|---|---|
| **UI thread (`eframe`)** | `crates/app/src/ui/` | Renders `egui`, uploads latest `DecodedFrame` from `FrameSlot` to `wgpu` NV12 textures, sends `Command`s | Block on I/O, encode/decode video, hold locks across slow work |
| **Tokio runtime (`call-rt`)** | `crates/app/src/call/controller.rs`, `crates/net/src/tasks.rs` | `Controller` async loop, `iroh` endpoint, control reader/writer, audio datagram receiver, video uni-stream sender/receiver, updater HTTP | CPU-heavy encoding/decoding, blocking OS calls |
| **Codec probe thread (`codec-probe`)** | `crates/app/src/main.rs` | One-shot startup probe of hardware encoders/decoders (~100 ms) so first call connects fast | — |
| **Audio call thread (`call-audio`)** | `crates/app/src/call/media.rs` | One per room: owns `AudioEngine`, drains all peers' voice + share audio channels via dynamic `crossbeam_channel::Select` (forwarding share audio only from the watched peer), updates per-peer levels/stats | Block UI or Tokio |
| **`audio-io` + cpal RT callbacks** | `crates/audio/src/engine.rs` | Owns `cpal` streams; callbacks only push/pull `ringbuf` and unpark worker | **NEVER allocate, lock, block, or log heavily** |
| **`audio-worker`** | `crates/audio/src/engine.rs`, `mixer.rs` | Resample, RNNoise denoise, encode mic once, decode per-peer jitter buffers + watched share audio in `Mixer`, apply per-peer volume & soft limiter, time-compression drain | Block cpal callbacks |
| **Audio device watcher (`audio-devices`)** | `crates/audio/src/watch.rs` | One process-lifetime thread: joins the COM MTA (Windows) before any `cpal` call so cpal's cached device enumerator lives there and sees hot-plugged devices; rescans on `IMMNotificationClient` add/remove/default-change events (250 ms debounce, 10 s fallback poll; 3 s poll elsewhere) and publishes an `Arc<AudioDevices>` snapshot + generation counter. The UI reads the snapshot (one atomic load per frame); the call audio thread restarts the engine when a stream reports its device lost or the snapshot shows the configured/default device changed (throttled to one restart per 1.5 s) | Enumerate on the UI thread; block notification callbacks |
| **Sound effects thread (`sound-fx`)** | `crates/audio/src/sounds.rs` (driven by `crates/app/src/sounds.rs`) | Synthesizes the ringtone, ringback and short cues (soft bell notes, cached per device rate, no asset files), asks the app's router (settings: toggles, output device, volume) whether each sound plays, and owns a separate shared-mode output stream that is opened on the first sound and closed after 2 s of silence (asleep in `recv` while closed). Its cpal callback only pops commands from a `ringbuf` and mixes up to 4 precomputed `Arc<[f32]>` buffers; the thread keeps every buffer cached, so the callback never frees memory. During a call this stream sits next to the engine's, which is untouched | Touch the voice pipeline; allocate or lock in the callback |
| **Share audio capture thread** | `crates/audio/src/share.rs` | Drains WASAPI process loopback (Windows 11), pads silence during app silence, encodes stereo Opus | — |
| **Video call thread (`call-video`)** | `crates/app/src/call/media.rs` | One per room: owns `ScreenSharer`, `ShareAudioCapture`, single `VideoReceiver`, `BitrateController`; drains all peers' video channels via dynamic `Select` (decoding only `watched_peer`), fans out share only to `WatchShare(true)` watchers, polls per-peer `ConnStats` (~1 Hz) | Block audio or Tokio |
| **Video capture / encode / MF event threads** | `crates/video/src/sharer.rs`, `win/wgc.rs`, `win/encoder.rs` | WGC free-threaded frame pool → D3D11 VP convert → async MF encoder event loop (or CPU `openh264` worker) | Stall capture callback |
| **Video decode thread** | `crates/video/src/decoder.rs` | Holds frames that arrive ahead of a missing one (at most 2 s), skips until keyframe, decodes via MF DXVA / CPU fallback, writes latest frame into `FrameSlot`. A decoder call that never returns can't be interrupted, so `VideoReceiver::push` (on the video call thread) watches for it, abandons the thread and starts another (`watchdog.rs`). While that one decodes on the CPU, a second thread now and then tries the GPU on the same frames, and takes over if it works | Block network receiver; hold the callbacks lock or any other shared lock during a decoder call |
| **Firewall check / fix threads** | `crates/app/src/firewall.rs` (started by `ui/call_view.rs` via `Loader`) | One-shot COM read of Windows Firewall rules for the exe when a call stays relayed (~10 ms); on "Allow", waits on the elevated `call-app firewall-allow` copy (UAC prompt; same COM API disables the exe's UDP block rules and adds its own allow rule, no external tools) | Run on the UI thread; run the GUI elevated |
| **Instance activation thread (`instance-activate`)** | `crates/app/src/desktop/single_instance.rs` | Blocks on the named activation event; when a second launch signals it, calls `desktop::window::show_main_window`. Lives for the process lifetime (idle in the kernel) | Any other work |
| **Call log writer thread (`call-log`)** | `crates/app/src/call_log.rs` | Drains bounded non-blocking channel, serializes JSONL diagnostic events/1 Hz telemetry into buffered file, prunes old logs | Never called synchronously from UI/Tokio/media hot paths |

Note on fault isolation (`crates/app/src/call/media.rs`): the `call-audio` and `call-video` supervisory threads are spawned with `catch_unwind` (`spawn_guarded`) so panics on those threads surface as an error notice instead of disappearing silently. Internal worker threads spawned inside `call-audio` / `call-video` (`audio-io`, `audio-worker`, `video-decode`, capture/encode workers) are separate OS threads and are not covered by that guard. `video-decode` has its own: panics reset the decoder, and a thread stuck in a decoder call is replaced.

## Call Lifecycle & State Machine

Defined in `crates/app/src/call/mod.rs`, `controller.rs`, and `logic.rs`:

- **Phases (`Phase`)**: `Starting` → `Idle` (or `Failed`) ↔ `Outgoing` / `Incoming` → `InCall` ↔ `Reconnecting` → `Idle`.
- **Single-controller rule**: `Controller` runs as one Tokio task managing `Session::Room(RoomSession)` for active calls. Slow work (binding `Node`, fetching tickets, dialing, accepting) runs in spawned tasks that feed results back via `Internal` messages so UI `Command`s are never blocked.
- **Mesh & per-peer lifecycle**: Each peer in `RoomSession` has its own connection state (`Inviting`, `Ringing`, `MeshConnecting`, `Connected`, `Reconnecting`). Room-scoped `Media` stays alive across peer joins, leaves, and reconnects without restarting audio or screen sharing. QUIC idle timeout is `10 s` (`call_net::IDLE_TIMEOUT`); unexpected drops trigger symmetric per-peer reconnect (`my_id < peer_id` redials with `rejoin: true` for `RECONNECT_WINDOW = 60 s`). Each redial round starts up to 4 dials 2.5 s apart, alternating the ticket and the bare ID, and keeps the first that connects (`dial_staggered`): a single dial resends its first packet ever more rarely, so it could miss a link that came back by several seconds. The room stays in `Phase::InCall` while any peer remains connected, and ends automatically when 0 peers remain. Cleanly removed peers get a 30 s `left_peers` tombstone so stale `Roster` broadcasts do not redial them.
- **Call sounds**: `Shared::update` takes a small `SoundDigest` of the state before and after every change and passes both (still under the state lock, so cues keep the order of changes) to `crates/app/src/sounds.rs`, which maps them to sounds: ringtone loop while `Incoming`, ringback loop while `Outgoing { ringing: true }`, cues for connected / ended / connection lost / reconnected, peer joined / peer left in active calls, our share started / stopped, remote share started / stopped, mute and deafen. In-call cues are skipped while deafened (the deafen cues themselves, connect and end always play); share cues stay quiet for 8 s after a full-room reconnect. The headless CLI runs without sounds.
- **Pure logic tests**: Decision rules (incoming call policy, mesh dialing/glare, roster reconciliation/sanitization, watched-share stickiness, room phase, worst-link aggregation, outage and loss detection, voice copies, staggered redials, group codec selection, close/reconnect transitions, stats math) live in `crates/app/src/call/logic.rs` so they can be unit-tested without network or GUI.

## UI & Video Rendering (`crates/app/src/ui/`)

- `mod.rs`, `home.rs`, `call_view.rs`, `settings.rs`, `sheets.rs`, `update_view.rs`, `kit/`, `widgets.rs`: Immediate-mode `egui` UI. Reads `Shared::snapshot()` and sends `Command`s; background threads call `Shared::repaint()` when state or a new video frame arrives. One compact window (468×620, `kit::WINDOW_SIZE`): `home.rs` is a speed-dial board (dial box, a tile per contact, the invite-code tile), `call_view.rs` the ringing cards, the in-call board with its floating control pill, the shared-screen stage and full screen, `settings.rs` the settings sheet (opens over any screen; General, Audio, Sharing and About tabs, with explanations in tooltips), `sheets.rs` the share picker, add-people and rename sheets and the toast, and `kit/` the light and dark palettes, styled widgets, popup menus, and unified modal `Sheet` component. Both egui styles are built once at startup (`kit::apply`); the **Theme** setting (System / Light / Dark, `Config::theme`) only flips egui's theme preference when it changes (`kit::sync_theme`), and under System egui switches styles itself when winit reports an OS theme change. Screens read the palette in effect with `kit::palette(ctx)`; video overlays (stream tag, waiting stage, full-screen backdrop) stay dark in both themes. The watched screen is drawn as a rounded textured rect (`RectShape::with_texture`), square only in full screen.
- `CallInfo` tracks our share (`sharing*`, `share_watchers`) separately from per-peer state (`peers: Vec<PeerInfo>`, `watched_share`, `incoming_joins`). Everyone in the call is a tile (speaking glow, mute badge, connection status); clicking or right-clicking a peer's tile opens their volume / local mute, watch, Save contact or Rename, and Copy ID. Watching a share shows sharer chips above the video when several people share, and a compact strip of tiles below. The control pill includes **Add people** (invite sheet with saved contacts, ticket/ID input, copyable invite code, and `N / 8` capacity), and join requests show as strips (**Let in** / **Decline**). `self_capture.rs` hides our window from capture (`WDA_EXCLUDEFROMCAPTURE`) while we share a monitor and any watched remote screen is on display (on by default; `hide_self_from_share` turns it off).
- `chrome.rs` (Windows): the window has no OS decorations (`with_decorations(false)`); the app draws its own title bar (`chrome::BAR_H` tall, added to the window size so content keeps its room) with the status title, minimize and close. Close sends the same close request as the OS button, so close to tray is unchanged. Pressing the bar hands the move to the OS (`ViewportCommand::StartDrag`, Aero Snap included), double-click maximizes/restores, and invisible handles on the edges and L-shaped corners start an OS resize (`BeginResize`). The bar and the handles live in `Order::Tooltip` areas so they stay usable over a modal sheet; sheets are centered in the room below the bar (`kit::sheet_bounds`, `chrome::top_inset`). `desktop::window::style_frameless` asks DWM for Windows 11 rounded corners and the drop shadow. Other platforms keep native decorations (`chrome::CUSTOM_TITLE_BAR`).
- `layout_tests.rs` draws the real in-call screen and its sheets headlessly at the window sizes people use and fails when any text runs off the sides. Add new in-call states or sheets there.
- `video.rs` (`RemoteVideo` / `Nv12Renderer`):
  - `FrameSlot` holds only the **single newest** `DecodedFrame` (overwrite-on-put, take-on-render) so UI rendering never falls behind.
  - With `wgpu` (default), uploads Y (`R8Unorm`) and UV (`Rg8Unorm`) planes (1.5 bytes/px) and converts limited-range BT.601 NV12 → RGBA8 in a fullscreen triangle fragment shader directly into a texture registered with `egui`.
  - Falls back to CPU `DecodedFrame::to_rgba()` only if `wgpu` `RenderState` is unavailable.
- Graphics API (`crates/app/src/desktop/gpu.rs`): on Windows the window renders through DX12, with Vulkan and GL as fallbacks. wgpu's own order puts Vulkan first, and on NVIDIA a resize while our monitor is being captured could leave the window showing a stale frame for good (presents succeed but never reach the screen). `pick` ranks adapters by GPU class first, then DX12 > Vulkan > GL; `WGPU_BACKEND` still overrides.

## Config, CLI & Auto-Updater

- **Config (`crates/app/src/config.rs`)**: TOML in the platform config directory (`%APPDATA%\call-app\config\config.toml` on Windows, or `config-<profile>.toml` with `--profile`). Stores 32-byte hex `secret_key`, contacts, device prefs, share settings, `auto_update`, `update_channel` (`stable` | `beta`), `call_logging`, `launch_at_startup`, `close_to_tray`, the sound toggles `ringtone_enabled` / `sounds_enabled`, and `hide_self_from_share` (all default on; missing keys in older files take the defaults). Atomic writes (`.toml.tmp` → rename); corrupt files are backed up to `.toml.corrupt`.
- **Call diagnostic logging (`crates/app/src/call_log.rs`)**: Lightweight per-call JSONL files (`call-<YYYYMMDD-HHMMSSmmm>-<seq>-<pid>.jsonl`) under the platform local data dir (`%LOCALAPPDATA%\call-app\data\logs` on Windows, or `logs-<profile>`, overridable via `--log-dir` / `CALL_APP_LOG_DIR`, disableable via `--no-call-log` or Settings). Captures `call_start` (with `room_id`), `peer_joined` / `peer_left` / `watched_share_changed`, audio device/settings/error events, screen-share start/stop/bitrate/keyframe events, voice copies turned on or off (`voice_copies`), reconnects, forwarded `WARN`/`ERROR` logs from `call_*` crates, 1 Hz unified `sample` telemetry (aggregate + per-peer network stats, voice audio, shared audio, video TX/RX), and `call_end` summary. Bounded retention (25 files / 50 MiB of retained previous logs, 10 MiB per call) and non-blocking `try_send` so media/UI/Tokio threads never stall.
- **CLI (`crates/app/src/cli.rs`, `main.rs`)**: `host [--share <idx|name>]` (auto-accepts incoming calls and additional joiners up to `MAX_ROOM_SIZE`, exiting once the last peer leaves), `join <ticket> [--share <idx|name>]`, `sources`, `logs [--latest] [--dir] [--limit N]`, `update [--check] [--channel stable|beta]`. Release builds use `windows_subsystem = "windows"` and call `AttachConsole` when invoked with a subcommand. The hidden global `--background` flag (used by the sign-in entry) starts the GUI hidden in the tray.
- **Updater (`crates/app/src/update.rs`)**: Checks GitHub Releases (`GabPasco/call-app`, overridable at build time via `CALL_APP_UPDATE_REPO`) — `/releases/latest` on `Stable`, or paginated `/releases?per_page=100` (including pre-releases) on `Beta` — verifies SHA-256 against `call-app-windows-x86_64.exe.sha256`, and swaps the executable in place immediately so the new version runs on next start. "Restart now" drops the single-instance guard, then relaunches with the same arguments minus `--background`. Automatic updates wait until no call is active/ringing before starting a download (manual install starts immediately); debug builds never auto-check.
- **Desktop shell (`crates/app/src/desktop/`)**: OS integration for the GUI only (terminal subcommands never touch it), Windows code behind `#[cfg(windows)]` with no-op fallbacks elsewhere.
  - `single_instance.rs`: one GUI per profile. A named mutex (`Local\call-app.instance[.<profile>]`) marks the running instance; a second launch signals a named auto-reset event (`Local\call-app.activate[.<profile>]`) so the first shows its window, then exits before any heavy startup work.
  - `autostart.rs`: launch at sign-in via the `call-app` value in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (`"<exe>" --background`), synced with `launch_at_startup` at startup and when the setting changes. Task Manager's toggle (`...\Explorer\StartupApproved\Run`) is only read, never overwritten; Settings shows it as turned off there. Debug builds and `--profile` runs never register.
  - `tray.rs` / `window.rs`: system tray icon and menu, close-to-tray (`close_to_tray`), and thread-safe show/focus of the main window (`show_main_window`) even while it is hidden.
  - `taskbar.rs`: the window (taskbar, Alt+Tab) and tray icons follow the app's theme setting (`kit::resolve_theme`; with System, the OS theme for apps), not the color of the taskbar. `App::logic` swaps both when it changes, also while the window is hidden in the tray. The window icons are set with `WM_SETICON` at the exact sizes of the monitor's scale, so on Windows eframe is given none.
  - **App icon**: drawn in code by `crates/app/src/ui/icon.rs` at any pixel size (a simpler drawing up to 32 px), in a dark and a light version. `crates/app/build.rs` compiles the same file to embed the dark version in the `.exe`, which can hold only one.

## Designing for Multi-Platform

- **Multi-platform:** Add new OS modules side-by-side (e.g., `crates/video/src/linux/`, `crates/video/src/macos/`, `crates/audio/src/linux/`) behind the existing `call-video` and `call-audio` public APIs rather than leaking OS handles into `call-app`.
- **Small groups:** Implemented as a full P2P mesh up to `MAX_ROOM_SIZE = 8` with room-scoped media (`Media`, `Mixer`) and selective single-viewer video decode; keep per-peer state cleanly separated and avoid introducing singleton peer assumptions.
