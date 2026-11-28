//! Mic -> Opus -> (simulated network) -> jitter buffer -> speaker, on one machine.
//!
//! Use headphones: there is no echo cancellation.
//!
//! ```text
//! cargo run -p call-audio --example loopback -- [--loss <pct>] [--jitter <ms>] [--secs <n>] [--denoise]
//!     [--input <device name>] [--output <device name>]
//! ```

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use call_audio::{AudioConfig, AudioEngine, AudioPacket, input_devices, output_devices};

struct Args {
    loss_pct: f64,
    jitter_ms: f64,
    secs: u64,
    denoise: bool,
    input: Option<String>,
    output: Option<String>,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        loss_pct: 0.0,
        jitter_ms: 0.0,
        secs: 5,
        denoise: false,
        input: None,
        output: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().with_context(|| format!("{name} needs a value"));
        match a.as_str() {
            "--loss" => args.loss_pct = value("--loss")?.parse().context("--loss <pct>")?,
            "--jitter" => args.jitter_ms = value("--jitter")?.parse().context("--jitter <ms>")?,
            "--secs" => args.secs = value("--secs")?.parse().context("--secs <n>")?,
            "--denoise" => args.denoise = true,
            "--input" => args.input = Some(value("--input")?),
            "--output" => args.output = Some(value("--output")?),
            other => {
                bail!(
                    "unknown argument {other:?} (expected --loss, --jitter, --secs, --denoise, --input, --output)"
                )
            }
        }
    }
    Ok(args)
}

/// Tiny deterministic PRNG (xorshift), so runs are repeatable.
struct Rng(u64);
impl Rng {
    fn next_f64(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// A packet waiting in the simulated network, ordered by release time.
struct InFlight(Instant, u64, AudioPacket);
impl PartialEq for InFlight {
    fn eq(&self, o: &Self) -> bool {
        (self.0, self.1) == (o.0, o.1)
    }
}
impl Eq for InFlight {}
impl PartialOrd for InFlight {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for InFlight {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.0, self.1).cmp(&(o.0, o.1))
    }
}

fn main() -> Result<()> {
    tracing_subscriber_init();
    let args = parse_args()?;
    println!("input devices:  {:?}", input_devices());
    println!("output devices: {:?}", output_devices());
    println!(
        "simulating {:.0}% loss, up to {:.0} ms jitter, for {} s",
        args.loss_pct, args.jitter_ms, args.secs
    );

    let (tx, rx) = crossbeam_channel::unbounded::<AudioPacket>();
    let config = AudioConfig {
        input_device: args.input.clone(),
        output_device: args.output.clone(),
        denoise: args.denoise,
    };
    let engine = AudioEngine::start(
        config,
        Box::new(move |p| {
            let _ = tx.send(p);
        }),
    )?;
    println!("engine started; has_input = {}", engine.has_input());

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut net: BinaryHeap<Reverse<InFlight>> = BinaryHeap::new();
    let (mut sent, mut dropped, mut order) = (0u64, 0u64, 0u64);
    let start = Instant::now();
    let mut next_report = start + Duration::from_secs(1);
    let deadline = start + Duration::from_secs(args.secs);
    while next_report <= deadline {
        let now = Instant::now();
        while let Ok(p) = rx.try_recv() {
            sent += 1;
            if rng.next_f64() * 100.0 < args.loss_pct {
                dropped += 1;
                continue;
            }
            let delay = Duration::from_secs_f64(rng.next_f64() * args.jitter_ms / 1000.0);
            order += 1;
            net.push(Reverse(InFlight(now + delay, order, p)));
        }
        while net.peek().is_some_and(|Reverse(f)| f.0 <= now) {
            let Reverse(InFlight(_, _, p)) = net.pop().unwrap();
            engine.push_incoming(p);
        }
        if now >= next_report {
            next_report += Duration::from_secs(1);
            let s = engine.stats();
            println!(
                "t={:>2}s  in={:.3}  out={:.3}  sent={sent:>3} net_dropped={dropped:>3}  jitter_buffer={:>3} ms  lost={}  late={}",
                start.elapsed().as_secs(),
                engine.input_level(),
                engine.output_level(),
                s.jitter_buffer_ms,
                s.packets_lost,
                s.packets_late,
            );
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(engine);
    println!("engine stopped cleanly");
    Ok(())
}

/// Print warnings from the engine (e.g. "no microphone") without pulling in a subscriber crate.
fn tracing_subscriber_init() {
    struct Stderr;
    impl tracing::Subscriber for Stderr {
        fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
            *m.level() <= tracing::Level::INFO
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, e: &tracing::Event<'_>) {
            struct V(String);
            impl tracing::field::Visit for V {
                fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                    if f.name() == "message" {
                        self.0 = format!("{v:?}");
                    }
                }
            }
            let mut v = V(String::new());
            e.record(&mut v);
            eprintln!("[{}] {}", e.metadata().level(), v.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }
    let _ = tracing::subscriber::set_global_default(Stderr);
}
