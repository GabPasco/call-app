# Performance & Latency Playbook

`call-app` is built **performance-first** to run cleanly alongside demanding CPU and GPU workloads. Every millisecond of latency and every wasted cycle degrades call responsiveness or steals headroom from foreground apps.

Treat the rules below as hard engineering constraints.

## 1. Latency & Resource Goals

- **Voice mouth-to-ear:** Keep total latency minimal (target well under 150 ms on a good direct path; 20 ms Opus frames, tight adaptive jitter buffer, zero retransmission stalls).
- **Screen-share encode/decode budget:** Keep hardware encode + decode in the single-digit millisecond range (historical `bench_1440p` component numbers on RTX 4070 Ti at 1440p release: ~2.5 ms encode submit→bitstream p50 after conversion, ~2.4 ms decode+readback p50; 200+ fps throughput — excludes WGC capture, QUIC transport, UI presentation, and concurrent system load).
- **Minimal CPU/GPU impact:** Design goal verified under heavy 3D/GPU load. On the hardware sender path, avoid CPU pixel readback/conversion and keep conversion/encoding off the 3D rendering queue; preserve the bounded `openh264` software fallback.
- **No lag accumulation:** Never let buffers grow unboundedly under packet loss or congestion; drop old frames and drain jitter smoothly.

## 2. Audio Hot-Path Rules (`crates/audio/`)

1. **Real-time callback purity (`cpal`):**
   - Inside `cpal` input/output callbacks: **no heap allocations (`Vec`, `String`, `Box`), no `Mutex`/`RwLock`, no blocking channels, no syscalls, no logging.**
   - Only read/write lock-free `ringbuf` queues, update atomics (`Ordering::Relaxed`), and unpark `audio-worker`.
2. **Fixed internal format:**
   - Resample all devices to **48 kHz** on `audio-worker` via `rubato` (avoids 44.1 vs 48 kHz distortion).
   - 20 ms frames (`960` samples). Voice = mono 32 kbps Opus; Shared audio = stereo 96 kbps Opus music mode.
3. **Bounded queues & latency drain:**
   - Capture backlog capped (`MAX_CAPTURE_BACKLOG = 10` frames); excess captured audio is dropped instead of adding permanent delay.
   - Incoming packet queue bounded (`INCOMING_QUEUE = 256`).
   - Adaptive jitter buffer targets `40–200 ms` (starts at `60 ms`): drains mild excess (`> target + 40 ms`) via gentle time-compression (`COMPRESSED_FRAME = 95%` length), and hard-skips frames on severe bursts (`> target + 200 ms`, capped at `100` packets / 2 s).
   - Voice enables Opus in-band FEC (recovered from the next packet when present) with PLC fallback; shared audio uses PLC. Never retransmit audio.
4. **Voice priority:**
   - Audio travels over unreliable QUIC datagrams independent of video streams.
   - Shared audio bitrate (`SHARE_AUDIO_KBPS`) is subtracted from video's target budget, never from voice.
   - Under the call's `1.5 Mbps` send cap, QUIC packs datagrams ahead of stream data, so voice still goes out first when the pacer is the bottleneck.

## 3. GPU Video Hot-Path Rules (`crates/video/src/win/`, `crates/app/src/ui/video.rs`)

### Sender (Zero-Copy GPU Pipeline)

```text
Windows.Graphics.Capture (free-threaded frame pool, BGRA D3D11 texture)
  → D3D11 Video Processor (dedicated GPU video engine — NOT the 3D queue!)
      scales, letterboxes, converts BGRA → NV12 (limited-range BT.601)
  → Async Media Foundation Hardware MFT (NVENC / AMF / Quick Sync)
      low-latency, CBR, 0 B-frames, IDR on demand, AV1 / HEVC / H.264, up to 4K / 60 fps
```

Critical invariants:
- **Use the high-performance GPU** (`DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE`) with `D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT` and `ID3D11Multithread::SetMultithreadProtected(true)` because WGC callbacks, the worker thread, and MF share the device.
- **Stay on the D3D11 Video Processor**, not 3D compute/pixel shaders, so we don't contend with foreground apps on the 3D queue.
- **Async MFT credit flow:** Hardware MFTs are asynchronous (`METransformNeedInput` / `METransformHaveOutput`). Cycle through a small texture pool (`POOL = 6`, `MAX_IN_FLIGHT = 4`) so we never overwrite a surface still being read by the hardware encoder.
- **Freshness, pacing & static screens (`sharer.rs`, `capture.rs`):** Capture overwrites a single latest-frame slot (never queues stale frames). The worker paces on a frame grid (bounded catch-up, no burst overshoot), waits for encoder readiness, raises Windows timer resolution (`timeBeginPeriod(1)` so 60+ fps waits don't quantize to 15.6 ms ticks), and repeats static frames every `1 s` (or immediately on keyframe request).
- **Win32/COM traps (`win/mod.rs`, `win/decoder.rs`):** `Agile<T>` is only sound for the multithread-protected D3D11 objects and free-threaded MF transforms it wraps — never generalize it to arbitrary COM interfaces. Mapped NV12 decode surfaces have driver row pitch, coded padding, and visible cropping; always pack through `copy_planes`.
- **Probe by opening (`probe_encoders`):** Always probe hardware encoders by actually opening them on the D3D11 device (done once on the `codec-probe` startup thread and cached in `OnceLock`), because registered MFTs can still refuse the GPU.
- **CPU fallback (`openh264`):** Only when no hardware encoder exists or `CALL_VIDEO_SOFTWARE=1` is set. Capped at `SOFTWARE_MAX_FPS` (60 fps). Keep it working and tested!

### Receiver & Display

- **Hardware decode (DXVA):** Media Foundation decoders run with DXVA on D3D11 when supported, falling back to CPU MF or `openh264` (H.264).
- **Custom staging readback:** Copy decoded NV12 textures back through our own `D3D11_USAGE_STAGING` texture rather than relying on Media Foundation's built-in CPU copy (which stalls under GPU load).
- **GPU color conversion in UI:** `DecodedFrame` stays tightly packed NV12 (`y` + interleaved `uv`, 1.5 bytes/pixel vs 4 bytes/pixel RGBA). `RemoteVideo` uploads `R8Unorm` + `Rg8Unorm` textures and converts NV12 → RGB in a `wgpu` fragment shader (`crates/app/src/ui/video.rs`). At 1440p120, CPU NV12→RGBA would burn an entire core.
- **Latest-frame-only slot:** `FrameSlot` holds at most 1 decoded frame so UI rendering always displays the freshest picture.

## 4. Network & Build Performance Rules

- **QUIC BBRv3:** Keep `Bbr3Config` enabled on `call_net`'s transport config. Do not revert to Cubic (Cubic fills router buffers and causes latency spikes on screen shares).
- **`1.5 Mbps` send cap:** Every call is capped at `call_net::MAX_SEND_KBPS` by clamping BBRv3's pacing rate (`crates/net/src/rate_cap.rs`). Keep media budgets (`VOICE_KBPS` + `SHARE_MAX_BITRATE_KBPS` + ~8% overhead) under it so encoders, not the pacer, decide what is dropped; a compile-time assert in `crates/app/src/config.rs` enforces this.
- **Keep `noq-proto` version aligned with `iroh`** in `crates/net/Cargo.toml` so `ControllerFactory` matches.
- **Dev profile optimization (`Cargo.toml`):** `[profile.dev.package."*"]`, `call-video`, and `call-audio` MUST remain `opt-level = 3`. Without this, software scaling/codecs take hundreds of milliseconds per frame in debug builds.
- **Release LTO:** `[profile.release]` uses `lto = "thin"` for fast binaries without slow full-LTO compile times.

## 5. Verifying Performance & Regressions

Before shipping changes to audio, video, or networking hot paths:

1. **Always measure in `--release`** (debug builds still leave `call-app` / `call-net` unoptimized).
2. **Run video tests & hardware component benchmark:**
   ```powershell
   # Unit + GPU roundtrip tests (hardware tests skip if no compatible GPU/MFT is present)
   cargo test -p call-video --release

   # Reproducible 1440p hardware encode + decode/readback benchmark (component-only)
   cargo test -p call-video --release bench_1440p -- --ignored --nocapture

   # Force software H.264 encoding in ScreenSharer / app / CLI runs (does not disable direct GPU unit tests or MF decoding)
   $env:CALL_VIDEO_SOFTWARE = "1"; cargo run --release -p call-app -- --profile a host --share 0
   Remove-Item Env:CALL_VIDEO_SOFTWARE
   ```
3. **Use built-in component checks & stats overlay:**
   ```powershell
   cargo run --release -p call-audio --example loopback
   cargo run --release -p call-audio --example share_audio -- --pid <pid> --play
   cargo run --release -p call-video --example capture_test
   ```
4. **Watch live call stats & inspect JSONL call logs** (in-call stats overlay, CLI `--share` stats, or `call-app logs`):
   - Path (`direct` vs `relay`), RTT / ping, packet loss %, cwnd
   - Audio jitter buffer (buffered/target/ring ms), lost/late/dropped packets, FEC/PLC/silence/compressed frames, cpal input overruns & output underruns, shared audio TX/RX health
   - Video encoder (`AV1 / HEVC / H.264` hardware vs `openh264`), send/recv fps, target vs actual kbps, capture/queue/in-flight dropped frames, decoder errors & keyframe requests
   - Inspect saved per-call JSONL logs via `call-app logs` (or `call-app logs --latest`) — logging runs on a dedicated `call-log` thread fed by a bounded non-blocking `try_send` channel (zero allocations/locks on `cpal` callbacks and zero disk I/O on media/UI/Tokio threads).
5. **Check GPU/CPU impact alongside a heavy 3D workload** whenever changing capture, D3D11/MF, or `wgpu` shader code.
