//! Manual end-to-end check: capture → encode → decode.
//!
//! ```text
//! cargo run -p call-video --example capture_test -- [--source <index>] [--secs <n>] [--fps <n>]
//!     [--codec h264|hevc|av1] [--kbps <n>] [--size <w>x<h>]
//! ```
//!
//! Lists the capture sources, shares the first monitor (or source `<index>` from
//! the list) for a few seconds with the default settings (or the flags), pipes every encoded
//! frame into a `VideoReceiver`, prints per-second stats and writes the last
//! decoded frame to `target/capture_test.ppm`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use call_video::{DecodedFrame, ScreenSharer, ShareSettings, SourceKind, VideoCodec, VideoReceiver, list_sources};

fn main() -> Result<()> {
    let mut source_index = None;
    let mut secs = 5u64;
    let mut settings = ShareSettings::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--source" => source_index = Some(args.next().context("--source needs an index")?.parse::<usize>()?),
            "--secs" => secs = args.next().context("--secs needs a number")?.parse()?,
            "--fps" => settings.fps = args.next().context("--fps needs a number")?.parse()?,
            "--kbps" => settings.bitrate_kbps = args.next().context("--kbps needs a number")?.parse()?,
            "--size" => {
                let v = args.next().context("--size needs <w>x<h>")?;
                let (w, h) = v.split_once('x').context("--size needs <w>x<h>")?;
                (settings.max_width, settings.max_height) = (w.parse()?, h.parse()?);
            }
            "--codec" => {
                settings.codec = match args.next().context("--codec needs a name")?.to_lowercase().as_str() {
                    "h264" => VideoCodec::H264,
                    "hevc" | "h265" => VideoCodec::Hevc,
                    "av1" => VideoCodec::Av1,
                    other => bail!("unknown codec {other:?}"),
                }
            }
            other => bail!(
                "unknown argument {other:?} (expected --source <index> / --secs <n> / --fps <n> / --codec <c> / --kbps <n> / --size <w>x<h>)"
            ),
        }
    }

    let sources = list_sources()?;
    println!("{} capture sources:", sources.len());
    for (i, s) in sources.iter().enumerate() {
        println!("  [{i:>2}] {:?} {:#x} {}", s.kind, s.id, s.name);
    }
    let source = match source_index {
        Some(i) => sources.get(i).with_context(|| format!("no source with index {i}"))?,
        None => sources.iter().find(|s| s.kind == SourceKind::Monitor).context("no monitor to capture")?,
    };

    let decoded = Arc::new(AtomicU64::new(0));
    let keyframe_requests = Arc::new(AtomicU64::new(0));
    let last: Arc<Mutex<Option<DecodedFrame>>> = Arc::default();
    let receiver = {
        let (decoded, last, kr) = (decoded.clone(), last.clone(), keyframe_requests.clone());
        Arc::new(VideoReceiver::start(
            Box::new(move |f| {
                decoded.fetch_add(1, Ordering::Relaxed);
                *last.lock().unwrap() = Some(f);
            }),
            Box::new(move || {
                kr.fetch_add(1, Ordering::Relaxed);
            }),
        ))
    };

    println!("\nsharing {:?} for {secs} s with {settings:?}", source.name);
    let rx = receiver.clone();
    let mut sharer = ScreenSharer::start(source, settings, Box::new(move |f| rx.push(f)))?;
    let (w, h) = sharer.resolution();
    println!("output {w}x{h}, {} via {}\n", sharer.codec().name(), sharer.encoder_name());
    println!("  t | captured fps | encoded fps | decoded fps |   kbps | keyframes");

    let start = Instant::now();
    let mut prev = sharer.stats();
    let mut prev_decoded = 0;
    for t in 1..=secs {
        std::thread::sleep((start + Duration::from_secs(t)).saturating_duration_since(Instant::now()));
        let s = sharer.stats();
        let d = decoded.load(Ordering::Relaxed);
        println!(
            "{t:>3} | {:>12} | {:>11} | {:>11} | {:>6} | {:>9}",
            s.captured_frames - prev.captured_frames,
            s.encoded_frames - prev.encoded_frames,
            d - prev_decoded,
            (s.encoded_bytes - prev.encoded_bytes) * 8 / 1000,
            s.keyframes - prev.keyframes,
        );
        if !s.capturing {
            println!("capture ended");
            break;
        }
        prev = s;
        prev_decoded = d;
    }
    let elapsed = start.elapsed().as_secs_f64();
    sharer.stop();
    let s = sharer.stats();
    // Let the decoder drain.
    std::thread::sleep(Duration::from_millis(200));
    println!(
        "\ntotal: {:.1} captured fps, {:.1} encoded fps, {:.1} decoded fps, avg {:.0} kbps, \
         {} keyframes, {} capture frames dropped by pacing, {} keyframe requests from the receiver",
        s.captured_frames as f64 / elapsed,
        s.encoded_frames as f64 / elapsed,
        decoded.load(Ordering::Relaxed) as f64 / elapsed,
        s.encoded_bytes as f64 * 8.0 / 1000.0 / elapsed,
        s.keyframes,
        s.dropped_frames,
        keyframe_requests.load(Ordering::Relaxed),
    );

    let frame = last.lock().unwrap().take().context("no frame was decoded")?;
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/capture_test.ppm");
    let mut ppm = format!("P6\n{} {}\n255\n", frame.width, frame.height).into_bytes();
    let rgba = frame.to_rgba();
    ppm.reserve(rgba.len() / 4 * 3);
    for px in rgba.as_chunks::<4>().0 {
        ppm.extend_from_slice(&px[..3]);
    }
    std::fs::write(path, ppm).with_context(|| format!("write {path}"))?;
    println!("last decoded frame ({}x{}) written to {path}", frame.width, frame.height);
    Ok(())
}
