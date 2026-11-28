//! Capture shared audio (WASAPI process loopback) for a few seconds and report what
//! came out: packets per second, bitrate and the decoded level. With `--play`, the
//! packets are also played back through an `AudioEngine`, as the peer would hear them.
//!
//! ```text
//! cargo run -p call-audio --example share_audio -- [--pid <id> | --exclude <id>] [--secs <n>] [--play]
//! ```
//!
//! By default it records everything except this process (like sharing a screen);
//! `--pid` records only that process tree (like sharing one of its windows) and
//! `--exclude` everything except that process tree.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use call_audio::{AudioConfig, AudioEngine, AudioPacket, ShareAudioCapture, ShareAudioTarget};

#[derive(Default)]
struct Window {
    packets: u64,
    bytes: u64,
    peak: f32,
    first_seq: Option<u16>,
    last: Option<(u16, u32)>,
    gaps: u64,
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut target = ShareAudioTarget::AllExcept(std::process::id());
    let mut secs = 5u64;
    let mut play = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--pid" => {
                target =
                    ShareAudioTarget::Process(args.next().context("--pid needs an id")?.parse()?)
            }
            "--exclude" => {
                target = ShareAudioTarget::AllExcept(
                    args.next().context("--exclude needs an id")?.parse()?,
                )
            }
            "--secs" => secs = args.next().context("--secs needs a number")?.parse()?,
            "--play" => play = true,
            other => bail!(
                "unknown argument {other:?} (expected --pid <id> / --exclude <id> / --secs <n> / --play)"
            ),
        }
    }

    let engine = if play {
        Some(Arc::new(AudioEngine::start(
            AudioConfig::default(),
            Box::new(|_| {}),
        )?))
    } else {
        None
    };
    let window = Arc::new(Mutex::new(Window::default()));
    let mut decoder = opus::Decoder::new(48_000, opus::Channels::Stereo)?;
    let mut pcm = vec![0f32; 5760 * 2];
    let (w, eng) = (window.clone(), engine.clone());
    let started = Instant::now();
    let mut capture = ShareAudioCapture::start(
        target,
        Box::new(move |pkt: AudioPacket| {
            let n = decoder
                .decode_float(&pkt.data, &mut pcm, false)
                .unwrap_or(0);
            let peak = pcm[..n * 2].iter().fold(0f32, |m, s| m.max(s.abs()));
            let mut w = w.lock().unwrap();
            w.packets += 1;
            w.bytes += pkt.data.len() as u64;
            w.peak = w.peak.max(peak);
            w.first_seq.get_or_insert(pkt.seq);
            if let Some((seq, ts)) = w.last
                && (pkt.seq != seq.wrapping_add(1) || pkt.timestamp != ts.wrapping_add(960))
            {
                w.gaps += 1;
            }
            w.last = Some((pkt.seq, pkt.timestamp));
            drop(w);
            if let Some(e) = &eng {
                e.push_share_audio(pkt);
            }
        }),
    )?;
    println!(
        "capturing {target:?} for {secs} s (started in {:?})",
        started.elapsed()
    );

    let mut total = (0u64, 0u64);
    for s in 1..=secs {
        std::thread::sleep(Duration::from_secs(1));
        let w = std::mem::take(&mut *window.lock().unwrap());
        let last = w.last;
        total = (total.0 + w.packets, total.1 + w.gaps);
        let played = match &engine {
            Some(e) => format!(
                "  playback level {:.3}  jitter {} ms",
                e.output_level(),
                e.stats().jitter_buffer_ms
            ),
            None => String::new(),
        };
        println!(
            "{s:>3}s  {:>3} packets  {:>4} kbps  peak {:.3}  discontinuities {}{played}",
            w.packets,
            w.bytes * 8 / 1000,
            w.peak,
            w.gaps
        );
        window.lock().unwrap().last = last;
    }
    capture.stop();
    println!(
        "total {} packets ({:.1}/s), {} discontinuities",
        total.0,
        total.0 as f64 / secs as f64,
        total.1
    );
    Ok(())
}
