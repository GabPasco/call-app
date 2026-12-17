# call-app

Performance-first peer-to-peer voice calls and GPU-accelerated screen sharing, written in Rust — built for low latency and minimal CPU/GPU overhead.

- **Direct P2P (1:1 and small groups up to 8)** over QUIC (BBRv3) using [iroh](https://iroh.computer): full mesh with NAT hole punching and automatic fallback to a relay server when a direct path isn't possible
- **End-to-end encrypted** (TLS 1.3). Peers are identified by public key; relays only see encrypted packets.
- **Voice**: Opus at 48 kHz (20 ms datagrams), independent per-peer jitter buffers and volume controls (`0–200%`), packet-loss concealment, RNNoise noise suppression
- **Screen share**: a monitor or a single window up to 4K / 60 fps via the GPU video engine (AV1, HEVC, or H.264 on NVENC / AMF / Quick Sync; DXVA decode + wgpu shader), with automatic software H.264 (`openh264`) fallback, optionally with its sound (stereo Opus, Windows 11). Multiple people can share at once (encoded once, streamed only to people watching) with 1-click switching between screens.
- **No server to run, no accounts.** Send an invite code to your friend, or save each other as contacts.

See [docs/VISION.md](docs/VISION.md) and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the vision and design (and [AGENTS.md](AGENTS.md) if you are a coding agent working on this repo).

## Building

Requirements (Windows):
- Rust (stable), MSVC toolchain
- Visual Studio Build Tools / Community with the **C++ workload** (C compiler for OpenH264, CMake for libopus)

libopus is built with CMake. `.cargo/config.toml` points to the CMake bundled with Visual Studio 2026 Community. If yours is elsewhere, or CMake is on your `PATH`, edit or delete that line.

```powershell
cargo build --release
```

The app is `target\release\call-app.exe`. It's a single file you can send to your friend.

## Using it

1. Start `call-app.exe` and click your name to set it.
2. **Invite**: click the **Your code** tile to copy your invite code and send it to your friend (Discord, WhatsApp…).
3. Your friend pastes it in the box at the top and clicks **Call** (or presses Enter). You get an Answer / Decline screen (Enter / Esc).
4. In the call, the floating bar has mute (`Ctrl+M`), deafen (`Ctrl+Shift+D`), **Share** (`Ctrl+Shift+E`: pick a monitor or window and set resolution, FPS, bitrate, codec and sound, or switch what you share live), **Add people** (invite contacts or paste a code to grow into a group call of up to 8 people) and **Leave** (`Ctrl+Shift+H`). Click or right-click someone's tile for their volume, to watch their screen, or to save them as a contact; right-click the mic or headphones button to switch microphone or speaker. The header has pin-on-top (also next to Settings on the home screen), connection details (`Ctrl+I`) and **Settings** (`Ctrl+,`). Hovering a shared screen shows its sound volume, refresh, stop watching and full screen (also `F11` or a double-click).
5. Save someone as a contact to call them later from their tile on the home screen, without a new code. Right-click a contact's tile to rename them, copy their ID or remove them.

The interface follows your system's light or dark mode; pick **Light** or **Dark** instead under **Settings → General → Theme**.

Incoming calls ring, and short sounds mark a call connecting or ending, peers joining or leaving, screen shares starting or stopping, mute and deafen. They play on your speaker at the call volume; turn the ringtone or the sound effects off under **Settings → Audio → Sounds**.

**Use headphones.** There's no echo cancellation yet, so without them your friend hears themself.

## Updates

The app updates itself from this repo's [GitHub Releases](../../releases). A few seconds after launch, and then every 6 hours, it checks the latest release. If the release is newer, it downloads the update, checks it against the published SHA-256 and swaps it in. The new version runs the next time you start the app, or right away if you click **Restart now**. Automatic updates wait until a call ends before starting a download, and debug builds never check on their own.

- Choose **Stable** (default) or **Beta** under **Settings → About → Updates → Update channel**. Beta includes pre-releases (`vX.Y.Z-beta.1`, etc.) as well as newer stable releases.
- Turn automatic installs off under **Settings → About → Updates → Install updates automatically**. **Check for updates** still works.
- From a terminal: `call-app update` installs the latest release for your configured channel (`--channel stable|beta` overrides it for one run, and `--check` only reports it).
- Builds check `GabPasco/call-app`. A fork can point elsewhere at build time: `$env:CALL_APP_UPDATE_REPO = "you/call-app"; cargo build --release`.

### Publishing a release

1. Bump `version` under `[workspace.package]` in `Cargo.toml` (for example to `0.2.0` for stable, or `0.3.0-beta.1` for a beta pre-release) and commit.
2. Tag and push: `git tag v0.2.0; git push origin v0.2.0` (or `v0.3.0-beta.1`).

The `release` workflow (`.github/workflows/release.yml`) triggers on `v*` tags, checks that the tag matches the version, runs `cargo test -p call-app --release`, builds, and publishes `call-app-windows-x86_64.exe` plus `call-app-windows-x86_64.exe.sha256`. Tags with a pre-release suffix (such as `-beta.1`) are automatically marked as GitHub pre-releases: only users on the **Beta** update channel receive them, while users on **Stable** only install stable semver (`vX.Y.Z`) releases (drafts are always ignored).

## Testing on one PC

`--profile` gives each instance its own identity and settings:

```powershell
cargo run --release -p call-app -- --profile a --name Alice
```

```powershell
cargo run --release -p call-app -- --profile b --name Bob
```

Terminal modes (no GUI). These are useful for checking the connection with your friend. `host` prints a ticket and auto-accepts; `join` dials it. In the call, type `m` + Enter to mute; Enter or Ctrl+C hangs up. `--share <n>` also shares screen source `n` (or the first source whose name contains `<n>`; window order can change between listings, so a name is more reliable for windows) and prints video stats on both sides:

```powershell
cargo run --release -p call-app -- sources
```

```powershell
cargo run --release -p call-app -- --profile a host --share 0
```

```powershell
cargo run --release -p call-app -- --profile b join <ticket>
```

If both instances run on one PC without headphones they'll feed back through your speakers. Set `output_volume = 0.0` in that profile's config (`%APPDATA%\call-app\config\config-<profile>.toml`) for local tests.

Connectivity-only test (no audio), milestone M0:

```powershell
cargo run -p call-net --example chat -- host
```

Other component checks:

```powershell
cargo run --release -p call-audio --example loopback
```

```powershell
cargo run --release -p call-audio --example share_audio -- --pid <process id> --play
```

```powershell
cargo run --release -p call-video --example capture_test
```

Run the tests:

```powershell
cargo test --workspace
```

Set `RUST_LOG=debug` for detailed logs.

## Layout

| Crate | What it does |
|---|---|
| `crates/proto` | Wire protocol: control messages, audio and video packet formats |
| `crates/net` | iroh endpoint, tickets, concurrent incoming handshakes, per-peer QUIC connections (control stream, audio datagrams, one stream per video frame) |
| `crates/audio` | Mic/speaker (cpal), resampling, noise suppression, Opus, jitter buffer; shared-audio capture (WASAPI process loopback) and playback |
| `crates/video` | Screen capture (Windows.Graphics.Capture), GPU video pipeline (D3D11 VP + Media Foundation AV1/HEVC/H.264 + DXVA), software `openh264` fallback, bitrate controller |
| `crates/app` | The desktop app (`egui`/`wgpu`), call state machine, config, CLI, auto-updater |

## Known limitations (current release)

- Small-group calls use a full P2P mesh of up to 8 people (each sharer uploads once per active watcher, capped at 1.5 Mbps per link)
- No echo cancellation yet (use headphones)
- Screen capture and GPU encoding are Windows-only today (multi-platform support is on the roadmap). Receiving and viewing a share works on any OS the app builds on.
- Without a hardware video encoder (or with `CALL_VIDEO_SOFTWARE=1`), sharing falls back to software H.264 (`openh264`, capped at 60 fps). Installing [NASM](https://www.nasm.us) before building lets OpenH264 use its faster assembly paths.
- Window sharing includes the title bar; minimized windows can't be shared
- While you share a whole screen and your friend's screen is showing, call-app's own window is hidden from screen capture (yours and other recorders such as OBS), so their screen isn't mirrored back to them. Sharing a window instead doesn't hide it, and you can turn it off with "Hide call-app from my screen share" under **Settings → Sharing**.
- A peer that vanishes (crash, Wi-Fi drop) is detected after about 10 s, then the lower-ID peer retries for up to 30 s (in a group call, everyone else stays connected)
- If you both call each other at the same moment, both calls are declined as busy. One of you should call again.
- Uses the public n0 relay servers for discovery and fallback. You can self-host [`iroh-relay`](https://github.com/n0-computer/iroh) instead.
- Calls are capped at 1.5 Mbps so they work over relays, but relayed calls still add latency and can suffer relay contention. If a call stays relayed for 20 s and Windows Firewall blocks (or has no rule for) call-app, the call screen offers **Allow**: one administrator prompt adds an inbound UDP allow rule for this exe only and disables (doesn't delete) any rule that blocks its UDP, so you can undo it in Windows Firewall's settings. It can't help when the other side's network (CGNAT, symmetric NAT, VPN) prevents a direct path.
- Sharing a screen's or window's sound needs Windows 11 (WASAPI process loopback, build 20348+). Otherwise the share goes on without sound and a notice says so.
- A window's sound is the sound of its app (its process and child processes). Sharing one browser window sends the sound of all of that browser's tabs. Sharing a whole screen sends every app's sound except call-app's own, so the call doesn't echo back.
