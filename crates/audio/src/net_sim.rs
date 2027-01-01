//! Plays voice through the real encoder, jitter buffer, decoder and mixer over simulated
//! bad links, on a virtual clock, and measures what the listener would notice: gaps,
//! speech thrown away and added delay. Deterministic: same trace, same numbers.
//!
//! The stall links are modelled on diagnostic logs of real calls with friends on poor
//! networks. Their calls ran over a relay (TCP), which loses nothing: a bad moment holds
//! every packet back and then delivers all of them at once, typically ~300 ms late,
//! every few seconds.
//!
//! `cargo test -p call-audio --release voice_link_matrix -- --ignored --nocapture`
//! prints the whole table.

use std::time::{Duration, Instant};

use call_proto::{AudioPacket, FRAME_SAMPLES, SAMPLE_RATE};

use crate::codec::OpusEncoder;
use crate::mixer::{Mixer, OUT_CHANNELS};

/// xorshift64*: enough randomness for a packet trace, same on every machine.
struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Exponentially distributed with this mean.
    fn exp(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.unit()).ln()
    }
}

/// What the network does to packets sent every 20 ms.
#[derive(Clone, Copy, Default)]
struct Link {
    /// Mean of an exponential delay on top of the fixed one.
    jitter_ms: f64,
    /// Chance that a packet starts a loss burst, and the mean length of one in packets.
    loss: f64,
    burst: f64,
    /// Time between stalls (mean; 0 = none) and how long one holds everything back.
    stall_every_ms: f64,
    stall_ms: (f64, f64),
    /// A copy of the packet sent this many before rides along with each packet (0 = none).
    copy_back: usize,
}

impl Link {
    /// Arrival time of each of `packets`, `None` if it is lost.
    fn trace(&self, packets: usize, seed: u64) -> Vec<Option<f64>> {
        let mut rng = Rng(seed);
        let mut stall_at = if self.stall_every_ms > 0.0 {
            rng.exp(self.stall_every_ms)
        } else {
            f64::INFINITY
        };
        let mut stall_end = 0.0;
        let mut losing = 0u32;
        (0..packets)
            .map(|i| {
                let t = i as f64 * 20.0 + 50.0 + rng.exp(self.jitter_ms);
                while t >= stall_at {
                    let (lo, hi) = self.stall_ms;
                    stall_end = stall_at + lo + (hi - lo) * rng.unit();
                    stall_at = stall_end + rng.exp(self.stall_every_ms);
                }
                if losing > 0 {
                    losing -= 1;
                    return None;
                }
                if rng.unit() < self.loss {
                    losing = if self.burst > 1.0 { rng.exp(self.burst - 1.0).round() as u32 } else { 0 };
                    return None;
                }
                Some(t.max(stall_end))
            })
            .collect()
    }
}

/// What the listener got.
#[derive(Debug, Default)]
struct Heard {
    /// Time without their voice where some was sent: concealed or silent, in % of the call.
    gap_pct: f64,
    /// Stretches of more than 60 ms of it, per minute: what is heard as a cut.
    cuts_per_min: f64,
    /// Voice that arrived and was thrown away, in % of the call.
    thrown_pct: f64,
    recovered: u64,
    /// Time spent in the jitter buffer.
    mean_delay_ms: f64,
    p95_delay_ms: u32,
}

/// 20 ms of someone talking: voiced syllables, with pauses between sentences that are
/// silent, as noise suppression leaves them.
fn speech(frame: usize) -> Vec<f32> {
    (0..FRAME_SAMPLES)
        .map(|i| {
            let t = (frame * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
            if t % 2.5 > 1.8 {
                return 0.0;
            }
            let pitch = 2.0 * std::f32::consts::PI * (130.0 + 20.0 * (t * 3.0).sin()) * t;
            let voiced: f32 = (1..12).map(|h| (pitch * h as f32).sin() / h as f32).sum();
            voiced * 0.15 * (0.55 + 0.45 * (2.0 * std::f32::consts::PI * 4.0 * t).sin())
        })
        .collect()
}

/// `seconds` of speech, encoded.
fn talk(seconds: usize) -> Vec<AudioPacket> {
    let mut enc = OpusEncoder::new().unwrap();
    (0..seconds * 50)
        .map(|i| AudioPacket {
            seq: i as u16,
            timestamp: (i * FRAME_SAMPLES) as u32,
            data: enc.encode(&speech(i)).unwrap(),
        })
        .collect()
}

fn listen(link: Link, sent: &[AudioPacket], seed: u64) -> Heard {
    let packets = sent.len();
    let mut arrivals: Vec<(f64, AudioPacket)> = Vec::new();
    for (i, at) in link.trace(packets, seed).into_iter().enumerate() {
        let Some(at) = at else { continue };
        if link.copy_back > 0 && i >= link.copy_back {
            arrivals.push((at, sent[i - link.copy_back].clone()));
        }
        arrivals.push((at, sent[i].clone()));
    }
    arrivals.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut mixer = Mixer::default();
    let epoch = Instant::now();
    let mut out = Vec::new();
    let mut arrivals = arrivals.into_iter().peekable();
    let (mut now, mut delays, mut run, mut cuts) = (0.0, Vec::new(), 0, 0);
    let mut prev = mixer.voice_stats(epoch).counters;
    while now < packets as f64 * 20.0 {
        let at = |ms: f64| epoch + Duration::from_secs_f64(ms / 1000.0);
        while let Some((ms, pkt)) = arrivals.next_if(|(ms, _)| *ms <= now) {
            mixer.push_voice(1, pkt, at(ms), ms);
        }
        delays.push(mixer.voice_stats(at(now)).buffered_ms);
        mixer.mix(at(now), 1.0, 1.0, &mut out);
        now += (out.len() / OUT_CHANNELS) as f64 * 1000.0 / f64::from(SAMPLE_RATE);
        let c = mixer.voice_stats(at(now)).counters;
        let missing = c.plc_frames + c.silence_frames > prev.plc_frames + prev.silence_frames;
        run = if missing { run + 1 } else { 0 };
        cuts += u32::from(run == 4);
        prev = c;
    }
    let st = mixer.voice_stats(epoch);
    let pct = |frames: u64| frames as f64 * 100.0 / packets as f64;
    let mean_delay_ms = delays.iter().map(|&d| f64::from(d)).sum::<f64>() / delays.len() as f64;
    delays.sort_unstable();
    Heard {
        gap_pct: pct(st.counters.plc_frames + st.counters.silence_frames),
        cuts_per_min: f64::from(cuts) * 3_000.0 / packets as f64,
        thrown_pct: pct(st.jitter.dropped + st.jitter.late),
        recovered: st.counters.fec_recovered,
        mean_delay_ms,
        p95_delay_ms: delays[delays.len() * 95 / 100],
    }
}

fn links() -> Vec<(&'static str, Link)> {
    let clean = Link { jitter_ms: 1.0, ..Default::default() };
    let stalls = |every: f64, lo: f64, hi: f64| Link {
        jitter_ms: 4.0,
        stall_every_ms: every,
        stall_ms: (lo, hi),
        ..Default::default()
    };
    vec![
        ("clean", clean),
        ("jitter 10 ms", Link { jitter_ms: 10.0, ..clean }),
        ("jitter 30 ms", Link { jitter_ms: 30.0, ..clean }),
        ("stall 260-340 ms / 7 s (logs)", stalls(7_000.0, 260.0, 340.0)),
        ("stall 100-250 ms / 2 s", stalls(2_000.0, 100.0, 250.0)),
        ("stall 300-800 ms / 10 s", stalls(10_000.0, 300.0, 800.0)),
        ("one-off 400 ms / 60 s", stalls(60_000.0, 400.0, 400.0)),
        ("outage 2 s / 60 s", stalls(60_000.0, 2_000.0, 2_000.0)),
        ("loss 5%", Link { loss: 0.05, burst: 1.0, ..clean }),
        ("loss 15%", Link { loss: 0.15, burst: 1.0, ..clean }),
        ("loss ~10% bursts of 3", Link { loss: 0.035, burst: 3.0, ..clean }),
        ("loss 10%, jitter 20 ms", Link { loss: 0.1, burst: 1.0, jitter_ms: 20.0, ..clean }),
        ("  same, with copies", Link { loss: 0.1, burst: 1.0, jitter_ms: 20.0, copy_back: 2, ..clean }),
        ("loss 15%, with copies", Link { loss: 0.15, burst: 1.0, copy_back: 2, ..clean }),
        ("bursts of 3, with copies", Link { loss: 0.035, burst: 3.0, copy_back: 2, ..clean }),
    ]
}

#[test]
fn a_good_link_keeps_its_low_delay() {
    let h = listen(Link { jitter_ms: 1.0, ..Default::default() }, &talk(60), 7);
    // Only the 40 ms before it starts.
    assert!(h.gap_pct < 0.1 && h.cuts_per_min == 0.0 && h.thrown_pct == 0.0, "{h:?}");
    assert!(h.mean_delay_ms <= 60.0, "{h:?}");
}

/// The link from the logs. The buffer as it was: 7 cuts a minute and 2.3% of the voice
/// thrown away, for as long as the call lasted.
#[test]
fn repeated_stalls_are_learned_and_covered() {
    let link = Link {
        jitter_ms: 4.0,
        stall_every_ms: 7_000.0,
        stall_ms: (260.0, 340.0),
        ..Default::default()
    };
    let h = listen(link, &talk(200), 7);
    assert!(h.cuts_per_min < 3.0, "{h:?}");
    assert!(h.gap_pct < 1.3, "{h:?}");
    assert!(h.thrown_pct < 0.2, "{h:?}");
    assert!(h.mean_delay_ms < 260.0, "{h:?}");
}

/// A stall is not worth a higher delay if it doesn't happen again.
#[test]
fn rare_stalls_do_not_raise_the_delay_for_long() {
    let link = Link {
        jitter_ms: 1.0,
        stall_every_ms: 60_000.0,
        stall_ms: (400.0, 400.0),
        ..Default::default()
    };
    let h = listen(link, &talk(200), 7);
    assert!(h.thrown_pct < 0.2, "what was held back is still played: {h:?}");
    assert!(h.mean_delay_ms < 120.0, "{h:?}");
}

/// A copy of each packet two later, which the app sends on lossy links.
#[test]
fn copies_hide_loss_that_fec_cannot() {
    let sent = talk(120);
    for (loss, burst) in [(0.15, 1.0), (0.05, 2.0)] {
        let link = Link { jitter_ms: 3.0, loss, burst, ..Default::default() };
        let fec_only = listen(link, &sent, 7);
        let copies = listen(Link { copy_back: 2, ..link }, &sent, 7);
        assert!(copies.gap_pct < fec_only.gap_pct / 2.5, "{fec_only:?} -> {copies:?}");
        assert!(copies.mean_delay_ms < fec_only.mean_delay_ms + 60.0, "{copies:?}");
    }
}

#[test]
#[ignore = "a table to read, not a check"]
fn voice_link_matrix() {
    println!("link                            gap%  cuts/min  thrown%  fec    delay mean/p95");
    let sent = talk(600);
    for (name, link) in links() {
        let h = listen(link, &sent, 7);
        println!(
            "{name:<30} {:>5.1} {:>8.1} {:>8.1} {:>6} {:>7.0} / {}",
            h.gap_pct, h.cuts_per_min, h.thrown_pct, h.recovered, h.mean_delay_ms, h.p95_delay_ms
        );
    }
}
