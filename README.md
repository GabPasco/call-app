<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/hero-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/hero-light.svg">
    <img src="docs/assets/hero-light.svg" width="960" alt="call-app: Performance-first peer-to-peer voice calls and GPU screen sharing, written in Rust">
  </picture>

  <p>
    <a href="../../releases"><strong>Download Latest Release</strong></a>
    &nbsp;·&nbsp;
    <a href="#screenshots">Screenshots</a>
    &nbsp;·&nbsp;
    <a href="#using-it">Using it</a>
    &nbsp;·&nbsp;
    <a href="#building">Building</a>
    &nbsp;·&nbsp;
    <a href="docs/ARCHITECTURE.md">Architecture</a>
    &nbsp;·&nbsp;
    <a href="CHANGELOG.md">Changelog</a>
  </p>
</div>

Performance-first peer-to-peer voice calls and GPU-accelerated screen sharing, written in Rust — built for low latency and minimal CPU/GPU overhead. No servers to host, no accounts, no browser shell: just a single standalone executable.

- **Direct P2P (1:1 and small groups up to 8)** over QUIC (BBRv3) using [iroh](https://iroh.computer): full mesh with NAT hole punching and automatic fallback to a relay server when a direct path isn't possible.
- **End-to-end encrypted** (TLS 1.3). Peers are identified by public key; relays only see encrypted packets.
- **Voice that always wins**: 48 kHz Opus (20 ms unreliable datagrams, never retransmitted), independent per-peer jitter buffers and volume controls (`0–200%`), packet-loss concealment, and RNNoise noise suppression.
- **GPU screen sharing**: share a monitor or a single window up to 4K / 60 fps on the GPU's video engine (AV1, HEVC, or H.264 via NVENC / AMF / Quick Sync; DXVA decode + `wgpu` NV12 shader), with automatic software H.264 (`openh264`) fallback and optional stereo shared audio (Windows 11). Multiple people can share at once — encoded once, streamed only to active watchers — with 1-click switching.
- **Chat with replies, photos, videos, files of any kind and groups (up to 32 people)**: messages and files go straight between devices, encrypted like calls, and work during a call or without one. No server stores them: a message waits on your device until the other person is online, and the history stays on your PC.
- **Zero-friction setup**: send an invite code to a friend, or save each other as contacts for one-click speed dial.

See [docs/VISION.md](docs/VISION.md), [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/PROTOCOL.md](docs/PROTOCOL.md), and [docs/PERFORMANCE.md](docs/PERFORMANCE.md) for the vision and design (and [AGENTS.md](AGENTS.md) if you are a coding agent working on this repo).

---

## Screenshots

The interface automatically follows your system theme (warm paper in light mode, warm charcoal in dark mode), or you can pick **Light** or **Dark** manually under **Settings → General → Theme**. *(The screenshots below adapt to your GitHub theme.)*

<table>
  <tr>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshot-home-dark.png">
        <source media="(prefers-color-scheme: light)" srcset="docs/assets/screenshot-home-light.png">
        <img src="docs/assets/screenshot-home-light.png" alt="call-app home screen with invite code tile and saved contacts" width="420">
      </picture>
      <br>
      <sub><strong>Speed-dial home</strong> — copy your invite code in one click, paste a friend's code, or click any saved contact tile to call.</sub>
    </td>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshot-call-dark.png">
        <source media="(prefers-color-scheme: light)" srcset="docs/assets/screenshot-call-light.png">
        <img src="docs/assets/screenshot-call-light.png" alt="call-app small-group call board showing active speaker, muted peer, and screen share banner" width="420">
      </picture>
      <br>
      <sub><strong>Group call board (up to 8 peers)</strong> — live speaking rings, mute/share badges, Direct P2P latency indicator, and floating controls.</sub>
    </td>
  </tr>
</table>

<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshot-share-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/screenshot-share-light.png">
    <img src="docs/assets/screenshot-share-light.png" alt="Watching a shared screen inside call-app with multi-sharer chips and compact people strip" width="760">
  </picture>
  <br>
  <sub><strong>Watching a shared screen</strong> — NV12→RGB GPU shader stage, 1-click multi-sharer switching (<code>Watching: Mira | Theo</code>), and a compact people strip underneath.</sub>
</div>

<br>

<table>
  <tr>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshot-chat-dark.png">
        <source media="(prefers-color-scheme: light)" srcset="docs/assets/screenshot-chat-light.png">
        <img src="docs/assets/screenshot-chat-light.png" alt="call-app chat with one person, showing a link, a reply and a video" width="420">
      </picture>
      <br>
      <sub><strong>Chat</strong> — messages, replies, photos, videos and files, with a call one click away.</sub>
    </td>
    <td align="center" width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshot-chat-group-dark.png">
        <source media="(prefers-color-scheme: light)" srcset="docs/assets/screenshot-chat-group-light.png">
        <img src="docs/assets/screenshot-chat-group-light.png" alt="call-app group chat with an album of photos and a reply" width="420">
      </picture>
      <br>
      <sub><strong>Group chats (up to 32 people)</strong> — photos sent together become an album; click one to see it over the whole window.</sub>
    </td>
  </tr>
</table>

<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshot-chat-files-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/screenshot-chat-files-light.png">
    <img src="docs/assets/screenshot-chat-files-light.png" alt="call-app chat with a photo and documents, each showing its name and size" width="420">
  </picture>
  <br>
  <sub><strong>Files of any kind</strong> — the full extension always shows, and call-app never opens what you receive.</sub>
</div>

<table>
  <tr>
    <td align="center" width="52%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshot-picker-dark.png">
        <source media="(prefers-color-scheme: light)" srcset="docs/assets/screenshot-picker-light.png">
        <img src="docs/assets/screenshot-picker-light.png" alt="call-app screen share picker with monitor/window selection, 1440p/4K resolution, 60 fps, codec, and share sound controls" width="420">
      </picture>
    </td>
    <td valign="middle" width="48%">
      <h3>Live screen-share controls</h3>
      <p>Pick any monitor or visible window and tune quality on the fly without restarting the call:</p>
      <ul>
        <li><strong>Resolution:</strong> <code>720p</code>, <code>1080p</code>, <code>1440p</code>, or <code>4K</code></li>
        <li><strong>Frame rate:</strong> <code>15</code>, <code>30</code>, or <code>60 fps</code></li>
        <li><strong>Codec negotiation:</strong> <code>Auto</code> (prefers AV1 → HEVC → H.264 based on both peers' hardware)</li>
        <li><strong>Adaptive bitrate:</strong> stays cleanly under the 1.5 Mbps per-link cap, dropping stale frames rather than building lag</li>
        <li><strong>Shared audio:</strong> stereo 96 kbps Opus via WASAPI process loopback (Windows 11) — app sound for a window, or all system sound minus <code>call-app</code> for a whole monitor</li>
      </ul>
    </td>
  </tr>
</table>

<details>
  <summary><strong>Preview both Light (warm paper) and Dark (warm charcoal) themes side by side</strong></summary>
  <br>
  <table>
    <tr>
      <td align="center" width="50%">
        <img src="docs/assets/screenshot-home-light.png" alt="call-app light theme home screen" width="400">
        <br>
        <sub><strong>Warm Paper (Light)</strong> — <code>#f5f0e8</code> ground, <code>#d94f38</code> coral accent</sub>
      </td>
      <td align="center" width="50%">
        <img src="docs/assets/screenshot-home-dark.png" alt="call-app dark theme home screen" width="400">
        <br>
        <sub><strong>Warm Charcoal (Dark)</strong> — <code>#1c1916</code> ground, <code>#e05a43</code> coral accent</sub>
      </td>
    </tr>
  </table>
</details>

---

## Using it

1. Start `call-app.exe` and click your name to set it.
2. **Invite:** click the coral **Your code** tile to copy your invite code and send it to your friend (Discord, WhatsApp, email…).
3. Your friend pastes it in the box at the top and clicks **Call** (or presses `Enter`). You get an Answer / Decline screen (`Enter` / `Esc`).
4. In the call, the floating bar has mute (`Ctrl+M`), deafen (`Ctrl+Shift+D`), **Share** (`Ctrl+Shift+E`: pick a monitor or window and set resolution, FPS, bitrate, codec, and sound, or switch what you share live), **Add people** (invite contacts or paste a code to grow into a group call of up to 8 people), and **Leave** (`Ctrl+Shift+H`).
   - Click or right-click someone's tile for their volume (`0–200%`), to watch their screen, or to save them as a contact.
   - Right-click the mic or headphones button to switch microphone or speaker without opening Settings.
   - The header has connection details (`Ctrl+I`), pin-on-top (also next to Settings on the home screen), and **Settings** (`Ctrl+,`).
   - Hovering a shared screen shows its stream resolution/FPS, sound volume, refresh, stop watching, and full screen (`F11` or double-click).
5. Save someone as a contact to call them later straight from their tile on the home screen, without a new code. Right-click a contact's tile to message or rename them, copy their ID, or remove them.
6. **Chat:** click **Chats** on the home screen (or press `Ctrl+T`) for your conversations, and start a new chat or a group from there.
   - Add photos, videos and any other files with the paperclip, by dropping them on the conversation, or by pasting them: up to 10 per message, 200 MB each (send a folder as a ZIP). Files up to 32 MB from your contacts download by themselves (up to 512 MB a day); click the others to get them.
   - Photos and videos open in the app. Click any other file to save it, or right-click it to copy it. call-app never opens those itself, and marks what you save as coming from the internet, so Windows checks programs before running them. Only open files you expected from people you trust.
   - Right-click a message to reply to it or copy it. Click a quoted message to jump to the original.
   - Messages to someone who is offline wait on your device and go out when you're both online.
   - With **Only contacts can call me** on, messages from people who aren't your contacts aren't accepted either, except in groups you're in or in answer to you.
   - In a call, the chat button in the floating bar opens your chats next to the call, or over the board in a small window. The call controls stay in reach.

Incoming calls ring, and subtle built-in synthesized sounds (no audio asset files) mark a call connecting or ending, peers joining or leaving, screen shares starting or stopping, mute, deafen, and new messages. They play on your speaker at the call volume; turn the ringtone or sound effects off under **Settings → Audio → Sounds**.

> **Use headphones.** There's no echo cancellation yet, so without them your friend hears themself.

### Keyboard shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+M` | Mute / unmute microphone |
| `Ctrl+Shift+D` | Deafen / undeafen |
| `Ctrl+Shift+E` | Start / stop screen share |
| `Ctrl+Shift+H` | Leave call |
| `Ctrl+T` | Open / close the chats |
| `Ctrl+I` | Toggle connection details overlay |
| `Ctrl+,` | Open / close Settings |
| `F11` | Toggle full screen while watching a share (`Esc` exits) |
| `Enter` / `Esc` | Answer / decline an incoming call |
| `Enter` / `Shift+Enter` | Send the message / start a new line, in a chat |

---

## Building

Requirements (Windows):
- Rust (stable), MSVC toolchain
- Visual Studio Build Tools / Community with the **C++ workload** (C compiler for OpenH264, CMake for libopus)

libopus is built with CMake. [`.cargo/config.toml`](.cargo/config.toml) points to the CMake bundled with Visual Studio 2026 Community. If yours is elsewhere, or CMake is on your `PATH`, edit or delete that line.

```powershell
cargo build --release
```

The app is `target\release\call-app.exe` — a single file you can send straight to your friend.

---

## Updates

The app updates itself from this repo's [GitHub Releases](../../releases). A few seconds after launch, and then every 6 hours, it checks the latest release. If the release is newer, it downloads the update, verifies it against the published SHA-256, and swaps it in. The new version runs the next time you start the app, or right away if you click **Restart**. Automatic updates wait until a call ends before starting a download, and debug builds never check on their own.

- Choose **Stable** (default) or **Beta** under **Settings → About → Updates → Update channel**. Beta includes pre-releases (`vX.Y.Z-beta.1`, etc.) as well as newer stable releases.
- Turn automatic installs off under **Settings → About → Updates → Install updates automatically**. **Check for updates** still works.
- From a terminal: `call-app update` installs the latest release for your configured channel (`--channel stable|beta` overrides it for one run, and `--check` only reports it).
- Builds check `GabPasco/call-app`. A fork can point elsewhere at build time: `$env:CALL_APP_UPDATE_REPO = "you/call-app"; cargo build --release`.

### Publishing a release

1. Bump `version` under `[workspace.package]` in [`Cargo.toml`](Cargo.toml) (for example to `0.4.0` for stable, or `0.4.0-beta.5` for a beta pre-release) and commit.
2. Tag and push: `git tag v0.4.0; git push origin v0.4.0` (or `v0.4.0-beta.5`).

The `release` workflow ([`.github/workflows/release.yml`](.github/workflows/release.yml)) triggers on `v*` tags, checks that the tag matches the version, runs `cargo test -p call-app --release`, builds, and publishes `call-app-windows-x86_64.exe` plus `call-app-windows-x86_64.exe.sha256`. Tags with a pre-release suffix (such as `-beta.1`) are automatically marked as GitHub pre-releases: only users on the **Beta** update channel receive them, while users on **Stable** only install stable semver (`vX.Y.Z`) releases (drafts are always ignored).

---

## Testing & CLI modes

`--profile` gives each instance its own identity and settings so you can run two copies on one PC:

```powershell
cargo run --release -p call-app -- --profile a --name Alice
cargo run --release -p call-app -- --profile b --name Bob
```

Terminal modes (no GUI) are useful for checking connections and video stats. `host` prints a ticket and auto-accepts; `join` dials it. In the call, type `m` + `Enter` to mute; `Enter` or `Ctrl+C` hangs up. `--share <n>` shares screen source `n` (or the first source whose name contains `<n>` — window order can change between listings, so a name is more reliable for windows):

```powershell
cargo run --release -p call-app -- sources
cargo run --release -p call-app -- --profile a host --share 0
cargo run --release -p call-app -- --profile b join <ticket>
```

Inspect saved per-call JSONL diagnostic logs (audio, screen share, network telemetry):

```powershell
cargo run --release -p call-app -- logs
cargo run --release -p call-app -- --profile a logs --latest
```

If both instances run on one PC without headphones they'll feed back through your speakers. Set `output_volume = 0.0` in that profile's config (`%APPDATA%\call-app\config\config-<profile>.toml`) for local tests.

Component examples and full test suite:

```powershell
cargo run -p call-net --example chat -- host
cargo run --release -p call-audio --example loopback
cargo run --release -p call-audio --example share_audio -- --pid <process id> --play
cargo run --release -p call-video --example capture_test
cargo test --workspace
```

Set `RUST_LOG=debug` for detailed logs.

---

## Layout

| Crate | What it does |
|---|---|
| [`crates/proto`](crates/proto) | Wire protocol (v4): control messages, room membership, audio and video packet formats |
| [`crates/net`](crates/net) | `iroh` endpoint, tickets, concurrent incoming handshakes, per-peer QUIC connections (BBRv3, control stream, audio datagrams, one stream per video frame with stale-frame reset) |
| [`crates/audio`](crates/audio) | Mic/speaker (`cpal`), resampling (`rubato`), RNNoise (`nnnoiseless`), Opus, multi-peer jitter buffer & mixer; shared-audio capture (WASAPI process loopback) and playback |
| [`crates/video`](crates/video) | Screen capture (`Windows.Graphics.Capture`), GPU video pipeline (D3D11 VP + Media Foundation AV1/HEVC/H.264 + DXVA), software `openh264` fallback, adaptive bitrate controller, quality harness |
| [`crates/app`](crates/app) | Desktop app (`eframe`/`egui` + `wgpu` NV12 shader), code-drawn app icon, call state machine, config, call diagnostics, CLI, auto-updater, Windows Firewall helper |

---

## Known limitations (current release)

- Small-group calls use a full P2P mesh of up to 8 people (each sharer uploads once per active watcher, capped at 1.5 Mbps per link).
- No echo cancellation yet (use headphones).
- Screen capture and GPU encoding are Windows-only today (multi-platform support is on the roadmap). Receiving and viewing a share works on any OS the app builds on.
- Without a hardware video encoder (or with `CALL_VIDEO_SOFTWARE=1`), sharing falls back to software H.264 (`openh264`, capped at 60 fps). Installing [NASM](https://www.nasm.us) before building lets OpenH264 use its faster assembly paths.
- Window sharing includes the title bar; minimized windows can't be shared.
- While you share a whole screen and your friend's screen is showing, `call-app`'s own window is hidden from screen capture (yours and other recorders such as OBS), so their screen isn't mirrored back to them. Sharing a window instead doesn't hide it, and you can turn it off with "Hide call-app from my screen share" under **Settings → Sharing**.
- A peer that vanishes (crash, Wi-Fi drop) is detected after about 10 s, then the lower-ID peer retries for up to a minute (in a group call, everyone else stays connected).
- If you both call each other at the same moment, both calls are declined as busy. One of you should call again.
- Uses the public n0 relay servers for discovery and fallback. You can self-host [`iroh-relay`](https://github.com/n0-computer/iroh) instead.
- Calls are capped at 1.5 Mbps so they work over relays, but relayed calls still add latency and can suffer relay contention. If a call stays relayed for 20 s and Windows Firewall blocks (or has no rule for) `call-app`, the call screen offers **Allow**: one administrator prompt adds an inbound UDP allow rule for this exe only and disables (doesn't delete) any rule that blocks its UDP, so you can undo it in Windows Firewall's settings. It can't help when the other side's network (CGNAT, symmetric NAT, VPN) prevents a direct path.
- Sharing a screen's or window's sound needs Windows 11 (WASAPI process loopback, build 20348+). Otherwise the share goes on without sound and a notice says so.
- A window's sound is the sound of its app (its process and child processes). Sharing one browser window sends the sound of all of that browser's tabs. Sharing a whole screen sends every app's sound except `call-app`'s own, so the call doesn't echo back.
