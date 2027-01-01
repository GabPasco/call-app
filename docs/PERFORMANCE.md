# Performance & Latency Playbook

`call-app` is built **performance-first** to run cleanly alongside demanding CPU and GPU workloads. Every millisecond of latency and every wasted cycle degrades call responsiveness or steals headroom from foreground apps.

Treat the rules below as hard engineering constraints.

## 1. Latency & Resource Goals

- **Voice mouth-to-ear:** Keep total latency minimal (target well under 150 ms on a good direct path; 20 ms Opus frames, tight adaptive jitter buffer, zero retransmission stalls). A link that keeps stalling gets extra delay to stay intelligible, up to a 240 ms jitter buffer, and loses it again about half a minute after the stalls stop.
- **Screen-share encode/decode budget:** Keep hardware encode + decode in the single-digit millisecond range (historical `bench_1440p` component numbers on RTX 4070 Ti at 1440p release: ~2.5 ms encode submit→bitstream p50 after conversion, ~2.4 ms decode+readback p50; 200+ fps throughput — excludes WGC capture, QUIC transport, UI presentation, and concurrent system load).
- **Minimal CPU/GPU impact:** Design goal verified under heavy 3D/GPU load. On the hardware sender path, avoid CPU pixel readback/conversion and keep conversion/encoding off the 3D rendering queue; preserve the bounded `openh264` software fallback.
- **No lag accumulation:** Never let buffers grow unboundedly under packet loss or congestion; drop old frames and drain jitter smoothly.

## 2. Audio Hot-Path Rules (`crates/audio/`)

1. **Real-time callback purity (`cpal`):**
   - Inside `cpal` input/output callbacks: **no heap allocations (`Vec`, `String`, `Box`), no `Mutex`/`RwLock`, no blocking channels, no syscalls, no logging.**
   - Only read/write lock-free `ringbuf` queues, update atomics (`Ordering::Relaxed`), and unpark `audio-worker`.
   - The sound-effects stream (`sounds.rs`: ringtone, cues) follows the same rules: its callback pops commands from a `ringbuf` and mixes precomputed buffers that the `sound-fx` thread keeps cached, so a finished sound is never freed in the callback. The stream is open only while a sound plays (closed after 2 s of silence), so it costs nothing between sounds.
   - The sound of a played video file (`clip.rs`, `ClipOutput`) has an output stream of its own, so it can't disturb the call's engine. The player thread resamples and fills a 0.5 s `ringbuf`; the callback drains it, ramps the gain and packs "frames given to the device" and "when the last one is heard" into a single `AtomicU64`, from which `played()` gets the time on the speakers. Flushing (a seek) moves a mark that the callback skips to; neither side waits for the other.
2. **Fixed internal format:**
   - Resample all devices to **48 kHz** on `audio-worker` via `rubato` (avoids 44.1 vs 48 kHz distortion).
   - 20 ms frames (`960` samples). Voice = mono 32 kbps Opus; Shared audio = stereo 96 kbps Opus music mode.
3. **Bounded queues, multi-peer mixing & latency drain:**
   - Capture backlog capped (`MAX_CAPTURE_BACKLOG = 10` frames); excess captured audio is dropped instead of adding permanent delay. The microphone is encoded once and broadcast to connected peers via an `Arc<Vec<Call>>` snapshot (lock dropped before sending).
   - Incoming packet queue bounded (`INCOMING_QUEUE = 512`, over a second even with a full 8-person room).
   - Each remote peer has its own independent Opus decoder, adaptive jitter buffer (`40–240 ms`, starting at `60 ms`), per-peer gain (`0–200%`), and peak meter in `crates/audio/src/mixer.rs`; peers sending nothing cost zero decode work, and mixed voices + watched share audio pass through a soft limiter rather than hard clipping.
   - The jitter buffer's target covers the worst lateness of each second of packets over the last ~30 s, except the two worst seconds (`crates/audio/src/jitter.rs`): a relay that stalls every few seconds raises it after the third stall, a rare hiccup doesn't, and a steady link stays at the minimum. Excess delay drains by `95%` time-compression, or by halving frames while the voice pauses, and is thrown away only beyond `400 ms` over the target. Shared audio uses the same buffer while video is shown as it arrives, so on a link that keeps stalling a share's sound can lag its picture by up to the `240 ms` target, and for a few seconds after a stall by up to `640 ms`.
   - Voice enables Opus in-band FEC (recovered from the next packet when present) with PLC fallback; shared audio uses PLC. Never retransmit audio on request: it would come too late. A peer whose link loses `5%` of the packets or more for 5 s while its RTT isn't rising gets every voice packet a second time, two packets later (about +52 kbps, until loss falls below `2%`), which covers bursts FEC can't (`LossWatch` in `crates/app/src/call/logic.rs`). If the loss then climbs clearly above what it was, our own packets are overfilling the uplink and everyone's copies stop for a minute; if the RTT rises, that peer's do. Each failure in a row doubles the wait, up to 8 minutes, until copies have lasted a minute. Seconds in which nothing arrives from a peer, and the two after, are an outage and don't count. Duplicates are dropped by sequence number. Versions up to 0.4.0 drop them too, but take each for a late packet, which raises their playout delay (from about 80 to 170 ms in simulation).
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
- **Freshness, pacing & static screens (`sharer.rs`, `capture.rs`):** Capture overwrites a single latest-frame slot (never queues stale frames). The worker paces on a frame grid (bounded catch-up, no burst overshoot), waits for encoder readiness, raises Windows timer resolution (`timeBeginPeriod(1)` so 60+ fps waits don't quantize to 15.6 ms ticks; it also opts out of Windows 11 ignoring that for covered or minimized apps, without which QUIC's pacer can't send more than ~750 kbps), and repeats static frames every `1 s` (or immediately on keyframe request).
- **Encoder pacing under the call cap (`sharer.rs` `Pacing`):** the worker models the link as a leaky bucket draining at the target bitrate and holds the next encode while more than `MAX_BACKLOG = 150 ms` of encoded bytes are waiting (WebRTC's frame dropper does the same), so a big frame (a page of text, a keyframe) is followed by fewer frames instead of a queue that call-net then resets. Each new picture is then re-encoded at the frame rate for `REFINE = 1 s` (counted in frames, so time held by the gate doesn't count): a static screen sharpens to near-lossless within a second instead of keeping the first, bitrate-starved encode. Keyframe requests that arrive while the last keyframe is still draining are ignored (see `docs/PROTOCOL.md`). openh264 runs in timestamp rate control (`RC_TIMESTAMP_MODE`) because frames don't come at a fixed rate; encoder timestamps are strictly increasing.
- **Win32/COM traps (`win/mod.rs`, `win/decoder.rs`):** `Agile<T>` is only sound for the multithread-protected D3D11 objects and free-threaded MF transforms it wraps — never generalize it to arbitrary COM interfaces. Mapped NV12 decode surfaces have driver row pitch, coded padding, and visible cropping; always pack through `copy_planes`.
- **Probe by opening (`probe_encoders`):** Always probe hardware encoders by actually opening them on the D3D11 device (done once on the `codec-probe` startup thread and cached in `OnceLock`), because registered MFTs can still refuse the GPU.
- **CPU fallback (`openh264`):** Only when no hardware encoder exists or `CALL_VIDEO_SOFTWARE=1` is set. Capped at `SOFTWARE_MAX_FPS` (60 fps). Keep it working and tested!

### Receiver & Display

- **Hardware decode (DXVA):** Media Foundation decoders run with DXVA on D3D11 when supported, falling back to CPU MF or `openh264` (H.264) both at open time and at runtime (per codec, until the GPU works again: see *Back to the GPU* below) if DXVA panics, or repeatedly fails or stops producing pictures — trading higher CPU usage on broken drivers to prevent permanent video freezes. If the CPU decoder then returns no pictures at all, the codec goes back to the GPU and stays there until the share ends or the viewer switches to another one: Windows' CPU HEVC decoder does that in 4K, without reporting an error. Decoders are also dropped immediately on share stop/reset so idle DXVA surfaces don't linger.
- **Decoder watchdog (`watchdog.rs`):** GPU drivers can block a Media Foundation or D3D11 call forever, and nothing running on that thread can recover from it. Every call into a decoder goes through `Watch::run`, which notes when it started (a few atomic operations per call); `VideoReceiver::push` checks it and, once the call has been running for 3 s (5 s while opening a decoder, 1 s while closing one), abandons the thread, starts a new one and asks for a keyframe. Each stall is logged with the step it was stuck in and counted as `decoder_stalls` in the call log.
  - *GPU or CPU next:* the first time a hardware decoder hangs, the new thread opens another one, which costs far less CPU. In the call logs behind this rule, new hardware decoders after a freeze worked for minutes. If the GPU hangs again with that codec, or a decoder can't even be opened in time, the codec moves to the CPU. A slow close isn't held against the GPU unless another thread is stuck too: on a test PC with every core busy, closing a decoder that worked fine took up to 7 s.
  - *Back to the GPU:* while a codec is decoded on the CPU, for whatever reason, the GPU is tried again after 1 min, then 2, 4 and so on up to every 16 min (`try_gpu`). A second thread decodes the same frames on the GPU without showing them, and takes over once it has caught up and decoded 30 pictures in a row. A GPU that is slower than the stream fails the try when its queue is full (`TRIAL_QUEUE_LEN`). A try that hangs or fails is therefore invisible; it is logged, but not counted in `decoder_stalls`, and costs one keyframe and, until it ends, a second decoder. On an RTX 4070 Ti at 720p60 the longest gap between pictures across the change was under 30 ms. No try starts if hanging would use up the last of the threads below.
  - *Abandoned threads* keep their stack and decoder, so with 5 of them stuck at once (`MAX_STUCK_THREADS`) video stops until one returns.
  - *Limit:* in that test the new thread only began to run once the slow close returned (probably Windows holding up thread starts while the driver's DLLs unload), so a share that starts right then still waits for it.
- **Custom staging readback:** Copy decoded NV12 textures back through our own `D3D11_USAGE_STAGING` texture rather than relying on Media Foundation's built-in CPU copy (which stalls under GPU load).
- **GPU color conversion in UI:** `DecodedFrame` stays tightly packed NV12 (`y` + interleaved `uv`, 1.5 bytes/pixel vs 4 bytes/pixel RGBA). `RemoteVideo` uploads `R8Unorm` + `Rg8Unorm` textures and converts NV12 → RGB in a `wgpu` fragment shader (`crates/app/src/ui/video.rs`). At 1440p120, CPU NV12→RGBA would burn an entire core.
- **Latest-frame-only slot:** `FrameSlot` holds at most 1 decoded frame so UI rendering always displays the freshest picture.
- **Idle while in the tray:** With the window hidden (close-to-tray / `--background`), `App::ui` draws nothing, the call view's repaint timers and texture uploads stop, and decoded video doesn't wake the UI; only controller state changes (~1/s in a call) wake it, each running a couple of empty passes throttled to ≥100 ms.
- **Multiple sharers & small-group fan-out:** A room runs at most one hardware encoder (`ScreenSharer`) and one DXVA decoder (`VideoReceiver`) per client regardless of group size (while decoding on the CPU, *Back to the GPU* above opens a second decoder now and then). Outgoing video and shared audio are encoded once and sent **only** to peers that sent `WatchShare(true)` (moving `EncodedFrame` without cloning when there is a single watcher; forcing an immediate keyframe via `force_keyframe()` when a new watcher joins). Incoming frames from non-watched peers are discarded without decoding, and switching sharers is 1-click. There is no local self-preview: it would need a second decode or a readback of captured frames, so the "You're sharing" banner stands in for it. While we share a whole monitor and a watched remote screen is on display, `ui/self_capture.rs` sets `WDA_EXCLUDEFROMCAPTURE` on our window so it isn't captured (unless the user turned off "Hide call-app from my screen share"). Per-connection bandwidth: see [PROTOCOL.md](PROTOCOL.md).

### Chat attachments (`crates/video/src/clip.rs`, `crates/video/src/win/clip.rs`, `crates/app/src/attach/`)

Files come from other people and may be opened in the middle of a call or a game, so sizes are checked before anything is allocated, and nothing runs for what isn't on screen.

- **Video files:** a Media Foundation Source Reader decodes on a D3D11 device of its own (DXVA, GPU thread priority 0, below none of the call's work), and starts over on the CPU if the GPU fails. Pictures are scaled by the D3D11 Video Processor, read back through our staging texture and shown through the same NV12 shader as shares. They are at most 1920 pixels on a side, however large the file's are (up to `MAX_VIDEO_SIDE`).
  - *Don't let the reader convert:* its video processor (`MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING`) ignores the YUV matrix asked for, and its colors change with the GPU and the picture size. We take the decoder's own NV12 or P010, scale within the same color space, and convert BT.709, BT.2020 and full range to BT.601 limited on the CPU, on the already small picture (`convert::recolor`). Only formats that decode to neither (RGB, MJPEG) go through it, as RGB32. HDR isn't tone-mapped and interlaced video isn't deinterlaced.
  - *Files without an index* (browser recordings, interrupted ones): Windows refuses any seek in them, so a seek opens the file again and decodes up to the position, without reading back what it passes. It takes longer the further in it is.
- **Player (`attach/player.rs`):** one thread per open video, keeping 4 pictures and 300 ms of sound ahead. Time is the sound heard (`ClipOutput::played`), or the wall clock when there is none. It asks for a repaint only when a picture is due, and not again until the UI picked that one up, so a hidden window isn't woken. Paused or ended, it waits on a condition variable without a timeout. If decoding falls more than 300 ms behind, the sound waits for it. Dropping the player never joins the thread. If the output device is lost, the pictures go on by the wall clock and an output is opened again at once, then every 2 s. One that works is never closed before its replacement is open and better: right after an unplug the device watcher's list is still old and would send us back.
- **Images (`attach/store.rs`):** one `chat-images` thread decodes, newest request first, and drops requests for images already scrolled past. Textures have a 128 MB budget; the least recently drawn go first, and those on screen always stay. Animations (GIF, WebP) are decoded one frame ahead, only while drawn: off screen they cost no CPU and no repaints. Their decoder keeps a whole canvas, which counts in the budget, and goes over all of it for each frame, so a tiny file can be expensive: above 2048×2048 pixels only the first frame is shown, frames last at least twice as long as they take to decode, and they take turns with loading other images. A file may have up to 16384 pixels on a side and 80 megapixels; previews inside messages up to 1024 on a side (`attach/picture.rs`).

## 4. Network & Build Performance Rules

- **QUIC BBRv3:** Keep `Bbr3Config` enabled on `call_net`'s transport config. Do not revert to Cubic (Cubic fills router buffers and causes latency spikes on screen shares). Loss without a queue is kept from it unless it exceeds 20% (`LossFilter` in `crates/net/src/rate_cap.rs`), or random loss shrinks its rate to a fraction of the link. A queue means a smoothed RTT more than `max(12.5%, 7 ms)` above its recent minimum. Lower takes jitter for a queue; higher hides more of the loss of shallow router buffers from BBR, which a group share fills easily. Check both kinds of link when changing it.
- **`1.5 Mbps` per-connection send cap:** Each peer QUIC connection is capped at `call_net::MAX_SEND_KBPS` by clamping BBRv3's pacing rate (`crates/net/src/rate_cap.rs`). Keep media budgets (`VOICE_KBPS` + `SHARE_MAX_BITRATE_KBPS` + ~8% overhead) under it so encoders, not the pacer, decide what is dropped; a compile-time assert in `crates/app/src/config.rs` enforces this.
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
3. **Run the screen-share quality harness (`crates/video/src/quality/`)** after changing pacing, rate control, encoder settings or call-net's video sending. It shares synthetic desktop content (code editor and document page flips, typing, scrolling, a video in a window) end to end on a simulated clock, through the real openh264 encoder, `Pacing`, bitrate controller and decoder over a link with the call's 1.5 Mbps budget and call-net's reset and ordering rules, and scores every displayed picture against what was captured (PSNR and SSIM on luma, plus the 1st-percentile SSIM window that catches blurred text), with settle time after changes, capture-to-display latency and the share of pictures shown. Fast regression tests run with the normal suite; the matrix compares variants (`legacy` = before the harness, `default` = shipped, plus knobs such as `gate100`, `refine500`, `rcbr`, `cxmed`, `rtt90`, `loss10` for 1% packet loss, `loss30+burst3` for 3% in bursts of 3, `stall250` for 250 ms relay stalls every 5 s, `streams16` for at most 16 frames on their way at a time, or `v04` for the 0.4 stream limit, reset and decoder-wait rules; see `quality::variant`):
   ```powershell
   cargo test -p call-video --release quality_matrix -- --ignored --nocapture
   $env:QUALITY_SCENES = "video,scroll"; $env:QUALITY_SIZES = "1920x1080"; $env:QUALITY_FPS = "30"
   $env:QUALITY_VARIANTS = "legacy,default,gate100"
   cargo test -p call-video --release quality_matrix -- --ignored --nocapture
   # One run with a per-frame trace (encodes, resets, arrivals, controller)
   $env:QUALITY_TRACE = "1"; cargo test -p call-video --release quality_trace -- --ignored --nocapture
   ```
   On Windows, `hardware_share_quality` (`crates/video/src/win/tests.rs`) runs the same scenes through the GPU converter, hardware encoder and Media Foundation decoder. Keep this harness continuously updated (adding scenes, variants, or regression assertions when video or transport behavior changes) so it stays representative of the full screen-share pipeline.
4. **Run the voice link simulation (`crates/audio/src/net_sim.rs`)** after changing the jitter buffer, mixer draining, FEC or voice copies. It sends synthetic speech through the real encoder, jitter buffer and mixer over simulated links (jitter, relay stalls, outages, random and bursty loss) and reports how much of the talk was missing, how often it cut out, how much was thrown away and the added delay. Regression tests run with the normal suite; the full table is:
   ```powershell
   cargo test -p call-audio --release voice_link_matrix -- --ignored --nocapture
   ```
5. **Use built-in component checks & stats overlay:**
   ```powershell
   cargo run --release -p call-audio --example loopback
   cargo run --release -p call-audio --example share_audio -- --pid <pid> --play
   cargo run --release -p call-video --example capture_test
   ```
6. **Watch live call stats & inspect JSONL call logs** (in-call stats overlay, CLI `--share` stats, or `call-app logs`):
   - Path (`direct` vs `relay`), RTT / ping, packet loss %, cwnd
   - Audio jitter buffer (buffered/target/ring ms), lost/late/dropped packets, FEC/PLC/silence/compressed frames, voice copies turned on or off per peer (`voice_copies` events in the log), cpal input overruns & output underruns, shared audio TX/RX health
   - Video encoder (`AV1 / HEVC / H.264` hardware vs `openh264`), send/recv fps, target vs actual kbps, capture/queue/in-flight dropped frames, decoder errors & keyframe requests
   - Inspect saved per-call JSONL logs via `call-app logs` (or `call-app logs --latest`) — logging runs on a dedicated `call-log` thread fed by a bounded non-blocking `try_send` channel (zero allocations/locks on `cpal` callbacks and zero disk I/O on media/UI/Tokio threads).
7. **Check GPU/CPU impact alongside a heavy 3D workload** whenever changing capture, D3D11/MF, or `wgpu` shader code.
