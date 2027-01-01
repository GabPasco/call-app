//! What the others in the call sound like: one decoder and jitter buffer per peer, mixed
//! into one stereo stream together with the audio of the screen share being watched.
//!
//! Lives on the `audio-worker` thread (never in a cpal callback) and knows nothing about
//! devices, so it can be tested on its own.
//!
//! Peers have separate clocks and network paths, so each is buffered, concealed and
//! time-compressed on its own; samples a peer decoded beyond the current mix wait in its
//! `queued`. Peers that went quiet (muted: no packets at all) cost nothing.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use call_proto::{AudioPacket, FRAME_SAMPLES};

use crate::codec::{MAX_DECODED, OpusDecoder};
use crate::convert::{next_level, peak, soft_limit, time_compress};
use crate::jitter::{JitterBuffer, JitterStats, Playout};

/// The mix is interleaved stereo.
pub const OUT_CHANNELS: usize = 2;
/// Time-compressed frame length (5% faster) used to drain excess delay.
const COMPRESSED_FRAME: usize = FRAME_SAMPLES * 95 / 100;
/// A frame with a peak below this (-50 dB) is a pause, which can be shortened a lot without
/// anyone noticing.
const PAUSE_PEAK: f32 = 0.003;
const COMPRESSED_PAUSE: usize = FRAME_SAMPLES / 2;
/// Shared-audio playback is dropped after this long without a packet.
const SHARE_IDLE: Duration = Duration::from_secs(3);
/// A peer without packets for this long (and nothing buffered) is skipped when mixing.
const PEER_IDLE: Duration = Duration::from_secs(1);

/// How frames were produced, cumulative.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlayoutCounters {
    pub fec_recovered: u64,
    pub plc_frames: u64,
    pub silence_frames: u64,
    pub compressed_frames: u64,
}

/// Totals over one kind of stream (everyone's voice, or shared audio).
#[derive(Debug, Clone, Copy, Default)]
pub struct MixStats {
    /// Longest delay currently buffered by an active stream.
    pub buffered_ms: u32,
    pub target_ms: u32,
    /// Cumulative, streams that are gone included.
    pub jitter: JitterStats,
    pub counters: PlayoutCounters,
}

/// Playout of one Opus stream: a peer's voice (mono) or shared audio (stereo).
struct StreamPlayback {
    channels: usize,
    jitter: JitterBuffer,
    decoder: OpusDecoder,
    pcm: Vec<f32>,
    compressed: Vec<f32>,
    /// Decoded (interleaved) samples not mixed yet.
    queued: Vec<f32>,
    last_packet: Option<Instant>,
}

impl StreamPlayback {
    fn new(channels: usize, last_packet: Option<Instant>) -> Result<Self> {
        Ok(Self {
            channels,
            jitter: JitterBuffer::default(),
            decoder: OpusDecoder::with_channels(channels)?,
            pcm: vec![0.0; MAX_DECODED * channels],
            compressed: Vec::with_capacity(FRAME_SAMPLES * channels),
            queued: Vec::with_capacity(FRAME_SAMPLES * channels * 2),
            last_packet,
        })
    }

    fn queued_frames(&self) -> usize {
        self.queued.len() / self.channels
    }

    /// Decode until at least `frames` frames (samples per channel) are queued.
    fn fill(&mut self, frames: usize, counters: &mut PlayoutCounters) {
        while self.queued_frames() < frames {
            self.decode_next(counters);
        }
    }

    /// Queue the next 20 ms.
    fn decode_next(&mut self, counters: &mut PlayoutCounters) {
        let compress = self.jitter.should_compress();
        let decoded = match self.jitter.pop() {
            Playout::Packet(data) => self.decoder.decode(&data, &mut self.pcm),
            Playout::Fec(next) => {
                counters.fec_recovered += 1;
                self.decoder.decode_fec(&next, &mut self.pcm)
            }
            Playout::Conceal => {
                counters.plc_frames += 1;
                self.decoder.conceal(&mut self.pcm)
            }
            Playout::Silence => {
                counters.silence_frames += 1;
                // Only top up to a whole frame, so leftovers don't turn into lasting delay.
                let frames = match FRAME_SAMPLES.saturating_sub(self.queued_frames()) {
                    0 => FRAME_SAMPLES,
                    n => n,
                };
                self.queued.resize(self.queued.len() + frames * self.channels, 0.0);
                return;
            }
        };
        let n = match decoded {
            Ok(n) if n > 0 => n.min(MAX_DECODED),
            other => {
                if let Err(e) = other {
                    tracing::debug!("{e:#}");
                }
                self.pcm[..FRAME_SAMPLES * self.channels].fill(0.0);
                FRAME_SAMPLES
            }
        };
        let frame = &self.pcm[..n * self.channels];
        if compress && n == FRAME_SAMPLES {
            counters.compressed_frames += 1;
            let len = if peak(frame) < PAUSE_PEAK { COMPRESSED_PAUSE } else { COMPRESSED_FRAME };
            time_compress(frame, self.channels, len, &mut self.compressed);
            self.queued.extend_from_slice(&self.compressed);
        } else {
            self.queued.extend_from_slice(frame);
        }
    }
}

/// One person's voice.
struct PeerPlayback {
    voice: StreamPlayback,
    /// Gain set for this peer, 0.0 to 2.0.
    volume: f32,
    /// Smoothed peak of what they send, before `volume`: it shows who talks, not how loud
    /// they are turned up.
    level: f32,
}

impl PeerPlayback {
    /// Nothing to play and nothing on its way.
    fn idle(&self, now: Instant) -> bool {
        self.voice
            .last_packet
            .is_none_or(|t| now.saturating_duration_since(t) > PEER_IDLE)
            && (!self.voice.jitter.is_playing() || self.voice.jitter.buffered_ms() == 0)
    }
}

#[derive(Default)]
pub struct Mixer {
    peers: HashMap<u64, PeerPlayback>,
    /// The shared audio of the screen being watched, created when its first packet arrives.
    share: Option<StreamPlayback>,
    /// Jitter counters of peers that are gone.
    voice_base: JitterStats,
    voice_counters: PlayoutCounters,
    /// Jitter counters of earlier shares.
    share_base: JitterStats,
    share_counters: PlayoutCounters,
}

impl Mixer {
    fn peer(&mut self, peer: u64, last_packet: Option<Instant>) -> Option<&mut PeerPlayback> {
        use std::collections::hash_map::Entry;
        match self.peers.entry(peer) {
            Entry::Occupied(e) => Some(e.into_mut()),
            Entry::Vacant(e) => match StreamPlayback::new(1, last_packet) {
                Ok(voice) => Some(e.insert(PeerPlayback { voice, volume: 1.0, level: 0.0 })),
                Err(e) => {
                    tracing::warn!("voice playback: {e:#}");
                    None
                }
            },
        }
    }

    /// A voice packet that arrived `at` (`arrival_ms` on the engine's clock).
    pub fn push_voice(&mut self, peer: u64, pkt: AudioPacket, at: Instant, arrival_ms: f64) {
        if let Some(p) = self.peer(peer, Some(at)) {
            p.voice.last_packet = Some(at);
            p.voice.jitter.push(pkt, arrival_ms);
        }
    }

    pub fn push_share(&mut self, pkt: AudioPacket, at: Instant, arrival_ms: f64) {
        if self.share.is_none() {
            match StreamPlayback::new(OUT_CHANNELS, Some(at)) {
                Ok(s) => self.share = Some(s),
                Err(e) => {
                    tracing::warn!("shared audio playback: {e:#}");
                    return;
                }
            }
        }
        if let Some(share) = self.share.as_mut() {
            share.last_packet = Some(at);
            share.jitter.push(pkt, arrival_ms);
        }
    }

    pub fn set_volume(&mut self, peer: u64, volume: f32) {
        if let Some(p) = self.peer(peer, None) {
            p.volume = volume;
        }
    }

    pub fn remove_peer(&mut self, peer: u64) {
        if let Some(p) = self.peers.remove(&peer) {
            add(&mut self.voice_base, p.voice.jitter.stats());
        }
    }

    pub fn end_share(&mut self) {
        if let Some(s) = self.share.take() {
            add(&mut self.share_base, s.jitter.stats());
        }
    }

    /// Drop the shared audio's state if it stopped arriving.
    pub fn expire_share(&mut self, now: Instant) {
        let idle = |s: &StreamPlayback| {
            s.last_packet
                .is_none_or(|t| now.saturating_duration_since(t) > SHARE_IDLE)
        };
        if self.share.as_ref().is_some_and(idle) {
            self.end_share();
        }
    }

    /// Write the next stretch of stereo playback (about 20 ms) to `out`.
    pub fn mix(&mut self, now: Instant, volume: f32, share_volume: f32, out: &mut Vec<f32>) {
        // Purge any pre-buffered packets stranded below the start threshold after a peer
        // goes silent, so they never keep the peer "active" or replay minutes later.
        for p in self.peers.values_mut() {
            if p.idle(now) && p.voice.jitter.buffered_ms() > 0 {
                p.voice.jitter.clear_pending();
            }
        }
        // With one person talking, the mix follows their frames, so time compression takes
        // effect at once and nothing waits in `queued`. Several are cut to a common length.
        let active = self.peers.values().filter(|p| !p.idle(now)).count();
        let mut frames = FRAME_SAMPLES;
        for p in self.peers.values_mut().filter(|p| !p.idle(now)) {
            let need = if active == 1 { 1 } else { FRAME_SAMPLES };
            p.voice.fill(need, &mut self.voice_counters);
            if active == 1 {
                frames = p.voice.queued_frames();
            }
        }

        out.clear();
        out.resize(frames * OUT_CHANNELS, 0.0);
        for p in self.peers.values_mut() {
            // Only active peers were filled; an idle one has at most a cut-off leftover.
            if p.voice.queued_frames() < frames {
                p.voice.queued.clear();
                p.level = next_level(p.level, 0.0);
                continue;
            }
            let voice = &p.voice.queued[..frames];
            p.level = next_level(p.level, peak(voice));
            let gain = p.volume * volume;
            if gain > 0.0 {
                for (o, s) in out.as_chunks_mut::<OUT_CHANNELS>().0.iter_mut().zip(voice) {
                    let v = s * gain;
                    o[0] += v;
                    o[1] += v;
                }
            }
            p.voice.queued.drain(..frames);
        }
        if let Some(share) = self.share.as_mut() {
            share.fill(frames, &mut self.share_counters);
            let gain = share_volume * volume;
            for (o, s) in out.iter_mut().zip(share.queued.drain(..frames * OUT_CHANNELS)) {
                *o += s * gain;
            }
        }
        for s in out.iter_mut() {
            *s = soft_limit(*s);
        }
    }

    /// Everyone's current level, ordered by peer.
    pub fn levels(&self, out: &mut Vec<(u64, f32)>) {
        out.clear();
        out.extend(self.peers.iter().map(|(&id, p)| (id, p.level)));
        out.sort_unstable_by_key(|(id, _)| *id);
    }

    pub fn voice_stats(&self, now: Instant) -> MixStats {
        let mut st = MixStats {
            jitter: self.voice_base,
            counters: self.voice_counters,
            ..Default::default()
        };
        for p in self.peers.values() {
            add(&mut st.jitter, p.voice.jitter.stats());
            if !p.idle(now) {
                st.buffered_ms = st.buffered_ms.max(p.voice.jitter.buffered_ms());
                st.target_ms = st.target_ms.max(p.voice.jitter.target_ms().round() as u32);
            }
        }
        st
    }

    /// Stats of the shared audio, and whether it is playing.
    pub fn share_stats(&self) -> (bool, MixStats) {
        let mut st = MixStats {
            jitter: self.share_base,
            counters: self.share_counters,
            ..Default::default()
        };
        if let Some(s) = &self.share {
            add(&mut st.jitter, s.jitter.stats());
            st.buffered_ms = s.jitter.buffered_ms();
            st.target_ms = s.jitter.target_ms().round() as u32;
        }
        (self.share.is_some(), st)
    }
}

fn add(total: &mut JitterStats, st: JitterStats) {
    total.lost += st.lost;
    total.late += st.late;
    total.dropped += st.dropped;
    total.resets += st.resets;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::OpusEncoder;
    use call_proto::SAMPLE_RATE;

    const FRAME: Duration = Duration::from_millis(20);

    /// Someone sending a steady tone, 20 ms a packet.
    struct Talker {
        enc: OpusEncoder,
        seq: u16,
        freq: f32,
        amp: f32,
    }

    impl Talker {
        fn new(freq: f32, amp: f32) -> Self {
            Self { enc: OpusEncoder::new().unwrap(), seq: 0, freq, amp }
        }

        fn packet(&mut self) -> AudioPacket {
            let start = usize::from(self.seq) * FRAME_SAMPLES;
            let pcm: Vec<f32> = (0..FRAME_SAMPLES)
                .map(|i| tone(self.freq, start + i) * self.amp)
                .collect();
            let pkt = AudioPacket {
                seq: self.seq,
                timestamp: start as u32,
                data: self.enc.encode(&pcm).unwrap(),
            };
            self.seq += 1;
            pkt
        }
    }

    fn tone(freq: f32, sample: usize) -> f32 {
        (2.0 * std::f32::consts::PI * freq * sample as f32 / SAMPLE_RATE as f32).sin()
    }

    /// How much of `freq` is in the left channel of `pcm`: about the tone's amplitude.
    fn amplitude(pcm: &[f32], freq: f32) -> f32 {
        let n = pcm.len() / OUT_CHANNELS;
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (i, f) in pcm.as_chunks::<OUT_CHANNELS>().0.iter().enumerate() {
            let w = 2.0 * std::f64::consts::PI * f64::from(freq) * i as f64 / f64::from(SAMPLE_RATE);
            re += f64::from(f[0]) * w.cos();
            im += f64::from(f[0]) * w.sin();
        }
        (2.0 * (re * re + im * im).sqrt() / n as f64) as f32
    }

    struct Sim {
        mixer: Mixer,
        epoch: Instant,
        now: Instant,
        out: Vec<f32>,
    }

    impl Sim {
        fn new() -> Self {
            let now = Instant::now();
            Self { mixer: Mixer::default(), epoch: now, now, out: Vec::new() }
        }

        fn push(&mut self, peer: u64, pkt: AudioPacket) {
            let ms = (self.now - self.epoch).as_secs_f64() * 1000.0;
            self.mixer.push_voice(peer, pkt, self.now, ms);
        }

        /// Mix once and let 20 ms pass.
        fn mix(&mut self) -> Vec<f32> {
            self.mixer.mix(self.now, 1.0, 1.0, &mut self.out);
            self.now += FRAME;
            self.out.clone()
        }

        /// `frames` rounds of everyone in `talkers` sending a packet; returns the last
        /// half of what was heard.
        fn talk(&mut self, talkers: &mut [(u64, Talker)], frames: usize) -> Vec<f32> {
            let mut heard = Vec::new();
            for i in 0..frames {
                for (peer, t) in talkers.iter_mut() {
                    let pkt = t.packet();
                    self.push(*peer, pkt);
                }
                let pcm = self.mix();
                if i >= frames / 2 {
                    heard.extend(pcm);
                }
            }
            heard
        }

        fn level(&self, peer: u64) -> Option<f32> {
            let mut levels = Vec::new();
            self.mixer.levels(&mut levels);
            levels.iter().find(|(p, _)| *p == peer).map(|(_, l)| *l)
        }
    }

    #[test]
    fn several_people_are_heard_at_once() {
        let mut sim = Sim::new();
        let mut talkers =
            [(7, Talker::new(400.0, 0.2)), (8, Talker::new(900.0, 0.2)), (9, Talker::new(1500.0, 0.2))];
        let pcm = sim.talk(&mut talkers, 100);
        for (_, t) in &talkers {
            let a = amplitude(&pcm, t.freq);
            assert!((0.12..0.3).contains(&a), "{} Hz at {a}", t.freq);
        }
        assert!(amplitude(&pcm, 600.0) < 0.02, "nobody makes this sound");
        // Both ears hear the same.
        assert!(pcm.as_chunks::<2>().0.iter().all(|f| f[0] == f[1]));
        for p in [7, 8, 9] {
            assert!((0.1..0.4).contains(&sim.level(p).unwrap()));
        }
        assert_eq!(sim.level(1), None);
        let st = sim.mixer.voice_stats(sim.now);
        assert_eq!((st.jitter.lost, st.jitter.late), (0, 0));
        assert!(st.buffered_ms >= 20 && st.target_ms >= 40);
    }

    #[test]
    fn each_peer_has_its_own_volume() {
        let mut sim = Sim::new();
        sim.mixer.set_volume(1, 0.0);
        sim.mixer.set_volume(2, 2.0);
        let mut talkers = [(1, Talker::new(400.0, 0.3)), (2, Talker::new(900.0, 0.2))];
        let pcm = sim.talk(&mut talkers, 100);
        assert!(amplitude(&pcm, 400.0) < 0.01, "muted locally");
        let loud = amplitude(&pcm, 900.0);
        assert!((0.3..0.5).contains(&loud), "doubled: {loud}");
        // The meter still shows who is talking.
        assert!(sim.level(1).unwrap() > 0.2);
    }

    #[test]
    fn peers_lose_packets_and_catch_up_independently() {
        let mut sim = Sim::new();
        let (mut steady, mut bursty) = (Talker::new(400.0, 0.2), Talker::new(900.0, 0.2));
        for i in 0..100 {
            let pkt = steady.packet();
            sim.push(1, pkt);
            let pkt = bursty.packet();
            // One in ten of the second peer's packets is lost.
            if i % 10 != 5 {
                sim.push(2, pkt);
            }
            sim.mix();
        }
        let steady_stats = sim.mixer.peers[&1].voice.jitter.stats();
        let bursty_stats = sim.mixer.peers[&2].voice.jitter.stats();
        assert_eq!(steady_stats.lost, 0);
        assert!(bursty_stats.lost >= 8, "{bursty_stats:?}");
        assert!(sim.mixer.voice_counters.fec_recovered >= 8);

        // Extra packets pile up for the second peer only: it alone plays faster, until its
        // delay is back near its target, while the first one's timing doesn't move.
        let steady_before = sim.mixer.peers[&1].voice.jitter.buffered_ms();
        for _ in 0..6 {
            let pkt = bursty.packet();
            sim.push(2, pkt);
        }
        let high = sim.mixer.peers[&2].voice.jitter.buffered_ms();
        let compressed = sim.mixer.voice_counters.compressed_frames;
        for _ in 0..150 {
            let pkt = steady.packet();
            sim.push(1, pkt);
            let pkt = bursty.packet();
            sim.push(2, pkt);
            let pcm = sim.mix();
            assert_eq!(pcm.len(), FRAME_SAMPLES * OUT_CHANNELS, "a common length for everyone");
            assert!(sim.mixer.peers[&2].voice.queued_frames() < FRAME_SAMPLES);
        }
        assert!(sim.mixer.voice_counters.compressed_frames > compressed);
        let low = sim.mixer.peers[&2].voice.jitter.buffered_ms();
        assert!(low + 20 <= high, "{high} ms -> {low} ms");
        let steady_after = sim.mixer.peers[&1].voice.jitter.buffered_ms();
        assert!(steady_after.abs_diff(steady_before) <= 20, "{steady_before} -> {steady_after}");
        assert_eq!(sim.mixer.peers[&1].voice.queued_frames(), 0);
    }

    #[test]
    fn a_lone_talker_is_compressed_without_queueing() {
        let mut sim = Sim::new();
        let mut t = Talker::new(400.0, 0.2);
        for _ in 0..8 {
            let pkt = t.packet();
            sim.push(0, pkt);
        }
        let mut shorter = 0;
        for _ in 0..50 {
            let pkt = t.packet();
            sim.push(0, pkt);
            shorter += usize::from(sim.mix().len() == COMPRESSED_FRAME * OUT_CHANNELS);
            assert_eq!(sim.mixer.peers[&0].voice.queued_frames(), 0);
        }
        assert!(shorter > 10, "{shorter}");
    }

    #[test]
    fn quiet_peers_cost_nothing_and_come_back() {
        let mut sim = Sim::new();
        let mut talkers = [(1, Talker::new(400.0, 0.2)), (2, Talker::new(900.0, 0.2))];
        sim.talk(&mut talkers, 50);
        // The second one mutes: no packets at all.
        let [first, second] = talkers;
        let mut first = [first];
        sim.talk(&mut first, 100);
        assert!(sim.mixer.peers[&2].idle(sim.now));
        assert_eq!(sim.level(2), Some(0.0));
        let silent = sim.mixer.voice_counters.silence_frames;
        sim.talk(&mut first, 50);
        assert_eq!(sim.mixer.voice_counters.silence_frames, silent, "nothing is played for them");
        // Their buffer doesn't count towards the delay of the call.
        assert!(sim.mixer.voice_stats(sim.now).target_ms > 0);

        let mut both = [first.into_iter().next().unwrap(), second];
        let pcm = sim.talk(&mut both, 50);
        assert!(amplitude(&pcm, 900.0) > 0.12);
        assert_eq!(sim.mixer.voice_stats(sim.now).jitter.lost, 0);
    }

    #[test]
    fn removed_peers_fall_silent_but_stay_counted() {
        let mut sim = Sim::new();
        let mut talkers = [(1, Talker::new(400.0, 0.2)), (2, Talker::new(900.0, 0.2))];
        sim.talk(&mut talkers, 30);
        talkers[1].1.packet(); // lost
        sim.talk(&mut talkers, 30);
        assert_eq!(sim.mixer.voice_stats(sim.now).jitter.lost, 1);

        sim.mixer.remove_peer(2);
        sim.mixer.remove_peer(99);
        assert_eq!(sim.level(2), None);
        let [first, _] = talkers;
        let pcm = sim.talk(&mut [first], 30);
        assert!(amplitude(&pcm, 900.0) < 0.01);
        assert!(amplitude(&pcm, 400.0) > 0.12);
        assert_eq!(sim.mixer.voice_stats(sim.now).jitter.lost, 1, "the total never goes down");
    }

    #[test]
    fn nobody_talking_is_silence_of_a_full_frame() {
        let mut sim = Sim::new();
        assert_eq!(sim.mix(), vec![0.0; FRAME_SAMPLES * OUT_CHANNELS]);
        sim.mixer.set_volume(3, 0.5);
        sim.now += PEER_IDLE * 2;
        assert_eq!(sim.mix(), vec![0.0; FRAME_SAMPLES * OUT_CHANNELS]);
        assert_eq!(sim.mixer.peers[&3].volume, 0.5);
    }

    #[test]
    fn a_crowd_is_limited_smoothly() {
        let mut sim = Sim::new();
        // Seven people at nearly full volume, all in phase: far too loud to just add up.
        let mut talkers: Vec<_> = (0..7).map(|p| (p, Talker::new(400.0, 0.9))).collect();
        let pcm = sim.talk(&mut talkers, 60);
        let top = pcm.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(top > 0.95 && top <= 1.0, "{top}");
    }

    #[test]
    fn shared_audio_plays_along_and_ends() {
        let mut sim = Sim::new();
        let mut enc = OpusEncoder::music().unwrap();
        let mut talker = [(1, Talker::new(400.0, 0.2))];
        let mut heard = Vec::new();
        for i in 0..80usize {
            // A tone on the left only.
            let pcm: Vec<f32> = (0..FRAME_SAMPLES)
                .flat_map(|s| [tone(1000.0, i * FRAME_SAMPLES + s) * 0.3, 0.0])
                .collect();
            let pkt = AudioPacket {
                seq: i as u16,
                timestamp: (i * FRAME_SAMPLES) as u32,
                data: enc.encode(&pcm).unwrap(),
            };
            let ms = (sim.now - sim.epoch).as_secs_f64() * 1000.0;
            sim.mixer.push_share(pkt, sim.now, ms);
            let voice = talker[0].1.packet();
            sim.push(1, voice);
            let out = sim.mix();
            if i >= 40 {
                heard.extend(out);
            }
        }
        assert!(amplitude(&heard, 1000.0) > 0.2 && amplitude(&heard, 400.0) > 0.12);
        let right: Vec<f32> = heard.as_chunks::<2>().0.iter().flat_map(|f| [f[1], f[0]]).collect();
        assert!(amplitude(&right, 1000.0) < 0.05 && amplitude(&right, 400.0) > 0.12);
        assert!(sim.mixer.share_stats().0);
        sim.mixer.expire_share(sim.now + SHARE_IDLE * 2);
        assert!(!sim.mixer.share_stats().0);
    }

    #[test]
    fn set_volume_keeps_quiet_peer_idle() {
        let mut sim = Sim::new();
        sim.mixer.set_volume(99, 0.5);
        for _ in 0..5 {
            let out = sim.mix();
            assert!(out.iter().all(|&s| s == 0.0));
        }
        let st = sim.mixer.voice_stats(sim.now);
        assert_eq!(st.counters.silence_frames, 0);
        assert_eq!(st.counters.plc_frames, 0);
    }

    #[test]
    fn peer_with_stranded_prebuffer_packets_becomes_idle_and_clears() {
        let mut sim = Sim::new();
        let mut talker = Talker::new(500.0, 0.5);
        // Send only 1 packet (20 ms < 60 ms start threshold), then go silent.
        let pkt = talker.packet();
        sim.push(1, pkt);
        let _ = sim.mix();
        assert_eq!(sim.mixer.voice_stats(sim.now).buffered_ms, 20);

        // Once PEER_IDLE elapses without reaching playback, the peer is idle and its
        // stranded pre-buffer packet is cleared instead of spinning Silence forever.
        sim.now += PEER_IDLE + Duration::from_millis(20);
        let st_before = sim.mixer.voice_stats(sim.now);
        assert_eq!(st_before.buffered_ms, 0);
        let silence_before = st_before.counters.silence_frames;
        for _ in 0..5 {
            let out = sim.mix();
            assert!(out.iter().all(|&s| s == 0.0));
        }
        let st_after = sim.mixer.voice_stats(sim.now);
        assert_eq!(st_after.counters.silence_frames, silence_before);
        assert_eq!(sim.mixer.peers[&1].voice.jitter.buffered_ms(), 0);
    }
}
