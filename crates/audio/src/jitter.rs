//! Adaptive jitter buffer for 20 ms Opus packets.
//!
//! Packets are keyed by an "extended" sequence number (the wrapping u16 seq
//! unwrapped into an i64), so ordering survives wraparound. The playout side
//! pulls one frame per 20 ms with [`JitterBuffer::pop`] and gets either a
//! packet to decode, the next packet to recover the missing one from via FEC,
//! a request to conceal (PLC), or silence while (re)buffering.

use std::collections::BTreeMap;

use call_proto::{AudioPacket, FRAME_MS, SAMPLE_RATE};

pub const MIN_DELAY_MS: f64 = 40.0;
pub const MAX_DELAY_MS: f64 = 200.0;
pub const INITIAL_DELAY_MS: f64 = 60.0;
const FRAME_MS_F: f64 = FRAME_MS as f64;
/// Initial jitter estimate; chosen so the initial target is [`INITIAL_DELAY_MS`].
const INITIAL_JITTER_MS: f64 = (INITIAL_DELAY_MS - FRAME_MS_F) / JITTER_FACTOR;
const JITTER_FACTOR: f64 = 4.0;
/// A seq jump (either way) by more than this (5 s of audio) means the peer restarted.
const RESET_JUMP: i64 = 250;
/// This many late packets in a row also mean a restart (to a nearby lower seq).
const STALE_RUN_RESET: u32 = 8;
/// Concealed frames played while the buffer is empty before going back to buffering.
const MAX_EMPTY_CONCEAL: u32 = 3;
/// Hard cap on stored packets (2 s).
const MAX_PACKETS: usize = 100;
/// Delay above target that triggers gentle time compression.
const COMPRESS_MARGIN_MS: f64 = 40.0;
/// Delay above target that triggers dropping frames outright.
const DROP_MARGIN_MS: f64 = 200.0;
/// Jitter estimate bump on an underrun, so the target grows when we starve.
const UNDERRUN_BUMP_MS: f64 = 5.0;

/// What to play for the next 20 ms frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Playout {
    /// Decode this packet normally.
    Packet(Vec<u8>),
    /// The expected packet is lost; this is the *next* packet, decode it with FEC.
    Fec(Vec<u8>),
    /// Nothing usable; run Opus packet loss concealment.
    Conceal,
    /// Not playing (buffering); output silence.
    Silence,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitterStats {
    pub lost: u64,
    pub late: u64,
    /// Frames thrown away because the buffer was far too full (clock drift / bursts).
    pub dropped: u64,
    pub resets: u64,
}

pub struct JitterBuffer {
    packets: BTreeMap<i64, Vec<u8>>,
    /// Highest extended seq seen (also the unwrapping reference).
    highest: Option<i64>,
    /// Next extended seq to play.
    next: Option<i64>,
    playing: bool,
    empty_run: u32,
    stale_run: u32,
    jitter_ms: f64,
    prev_arrival: Option<(f64, u32)>,
    stats: JitterStats,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self {
            packets: BTreeMap::new(),
            highest: None,
            next: None,
            playing: false,
            empty_run: 0,
            stale_run: 0,
            jitter_ms: INITIAL_JITTER_MS,
            prev_arrival: None,
            stats: JitterStats::default(),
        }
    }
}

impl JitterBuffer {
    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    /// Current target playout delay, adapted from measured arrival jitter.
    pub fn target_ms(&self) -> f64 {
        (FRAME_MS_F + JITTER_FACTOR * self.jitter_ms).clamp(MIN_DELAY_MS, MAX_DELAY_MS)
    }

    fn target_frames(&self) -> i64 {
        (self.target_ms() / FRAME_MS_F).ceil() as i64
    }

    /// True once enough packets have arrived to start playing (until an underrun pauses it).
    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// Discard pre-buffered packets that never reached the start threshold while stopped.
    pub fn clear_pending(&mut self) {
        if !self.playing {
            self.packets.clear();
            self.highest = None;
            self.next = None;
            self.empty_run = 0;
            self.stale_run = 0;
            self.prev_arrival = None;
        }
    }

    /// Audio currently held, in ms.
    pub fn buffered_ms(&self) -> u32 {
        let frames = match (self.playing, self.next, self.highest) {
            (true, Some(n), Some(h)) if !self.packets.is_empty() => (h - n + 1).max(0) as usize,
            _ => self.packets.len(),
        };
        (frames as u32) * FRAME_MS
    }

    /// True while the buffer holds clearly more than the target: the caller should
    /// play the next frame slightly faster to drain the excess.
    pub fn should_compress(&self) -> bool {
        self.playing && f64::from(self.buffered_ms()) > self.target_ms() + COMPRESS_MARGIN_MS
    }

    /// Forget everything (peer restarted). Counters and the jitter estimate are kept.
    fn reset(&mut self) {
        self.packets.clear();
        self.highest = None;
        self.next = None;
        self.playing = false;
        self.empty_run = 0;
        self.stale_run = 0;
        self.prev_arrival = None;
        self.stats.resets += 1;
    }

    /// Insert a received packet. `arrival_ms` is the local receive time on any monotonic clock.
    pub fn push(&mut self, pkt: AudioPacket, arrival_ms: f64) {
        let ext = match self.highest {
            None => i64::from(pkt.seq),
            Some(h) => {
                let diff = i64::from(pkt.seq.wrapping_sub(h as u16) as i16);
                if diff.abs() > RESET_JUMP {
                    tracing::debug!("audio seq jumped by {diff}; resetting jitter buffer");
                    self.reset();
                    i64::from(pkt.seq)
                } else {
                    h + diff
                }
            }
        };

        self.update_jitter(pkt.timestamp, arrival_ms);

        // A late packet is dropped, unless a run of them means the peer restarted:
        // then `note_stale` resets and this packet starts the new stream.
        if self.next.is_some_and(|n| ext < n) && !self.note_stale() {
            return;
        }
        if self.packets.contains_key(&ext) {
            self.stats.late += 1;
            return;
        }
        self.stale_run = 0;
        self.highest = Some(self.highest.map_or(ext, |h| h.max(ext)));
        self.packets.insert(ext, pkt.data);

        while self.packets.len() > MAX_PACKETS {
            if let Some((k, _)) = self.packets.pop_first() {
                self.stats.dropped += 1;
                if let Some(n) = self.next.as_mut() {
                    *n = (*n).max(k + 1);
                }
            }
        }
    }

    /// Count a stale packet. Returns true if it triggered a reset (accept the packet).
    fn note_stale(&mut self) -> bool {
        self.stale_run += 1;
        if self.stale_run >= STALE_RUN_RESET {
            tracing::debug!("many stale audio packets in a row; resetting jitter buffer");
            self.reset();
            true
        } else {
            self.stats.late += 1;
            false
        }
    }

    /// RFC 3550-style interarrival jitter estimate.
    fn update_jitter(&mut self, timestamp: u32, arrival_ms: f64) {
        if let Some((prev_arrival, prev_ts)) = self.prev_arrival {
            let ts_diff_ms =
                f64::from(timestamp.wrapping_sub(prev_ts) as i32) * 1000.0 / f64::from(SAMPLE_RATE);
            let d = (arrival_ms - prev_arrival) - ts_diff_ms;
            // Ignore absurd values (e.g. a long pause with a stale timestamp).
            if d.abs() < 1000.0 {
                self.jitter_ms += (d.abs() - self.jitter_ms) / 16.0;
            }
        }
        self.prev_arrival = Some((arrival_ms, timestamp));
    }

    /// Get what to play for the next 20 ms.
    pub fn pop(&mut self) -> Playout {
        if !self.playing && !self.try_start() {
            return Playout::Silence;
        }
        let Some(mut n) = self.next else {
            return Playout::Silence;
        };

        // Far too much buffered (sender clock faster, or a burst after a stall): skip ahead.
        if let Some(h) = self.highest {
            let depth_ms = (h - n + 1) as f64 * FRAME_MS_F;
            if depth_ms > self.target_ms() + DROP_MARGIN_MS {
                let new_n = h + 1 - self.target_frames();
                let present = self.packets.range(n..new_n).count() as u64;
                self.stats.dropped += present;
                self.stats.lost += (new_n - n) as u64 - present;
                self.packets.retain(|&k, _| k >= new_n);
                n = new_n;
                self.next = Some(n);
            }
        }

        if let Some(data) = self.packets.remove(&n) {
            self.next = Some(n + 1);
            self.empty_run = 0;
            return Playout::Packet(data);
        }

        if self.packets.is_empty() {
            // Starving: nothing newer has arrived. Conceal briefly without consuming the
            // seq (it may just be late, or the sender paused), then rebuffer.
            self.empty_run += 1;
            if self.empty_run == 1 {
                self.jitter_ms = (self.jitter_ms + UNDERRUN_BUMP_MS).min(MAX_DELAY_MS);
            }
            if self.empty_run > MAX_EMPTY_CONCEAL {
                self.playing = false;
                return Playout::Silence;
            }
            return Playout::Conceal;
        }

        // A newer packet exists, so `n` is definitely missing.
        self.stats.lost += 1;
        self.next = Some(n + 1);
        self.empty_run = 0;
        match self.packets.get(&(n + 1)) {
            Some(d) => Playout::Fec(d.clone()),
            None => Playout::Conceal,
        }
    }

    /// While buffering: start playing once enough audio has been received.
    fn try_start(&mut self) -> bool {
        let (Some(&first), Some(h)) = (self.packets.keys().next(), self.highest) else {
            return false;
        };
        if ((h - first + 1) as f64) * FRAME_MS_F < self.target_ms() {
            return false;
        }
        if let Some(n) = self.next
            && first > n
        {
            // These never arrived while we were rebuffering.
            self.stats.lost += (first - n) as u64;
        }
        self.next = Some(first);
        self.playing = true;
        self.empty_run = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use call_proto::FRAME_SAMPLES;

    fn pkt(seq: u16) -> AudioPacket {
        AudioPacket {
            seq,
            timestamp: u32::from(seq).wrapping_mul(FRAME_SAMPLES as u32),
            data: seq.to_be_bytes().to_vec(),
        }
    }

    fn seq_of(p: &Playout) -> Option<u16> {
        match p {
            Playout::Packet(d) | Playout::Fec(d) => Some(u16::from_be_bytes([d[0], d[1]])),
            _ => None,
        }
    }

    /// Push packets in the given order with perfect 20 ms spacing per seq.
    fn push_all(jb: &mut JitterBuffer, seqs: &[u16]) {
        for &s in seqs {
            jb.push(pkt(s), f64::from(s) * 20.0);
        }
    }

    #[test]
    fn buffers_until_target_then_plays_in_order() {
        let mut jb = JitterBuffer::default();
        assert_eq!(jb.target_ms(), INITIAL_DELAY_MS);
        jb.push(pkt(10), 0.0);
        assert_eq!(jb.pop(), Playout::Silence);
        jb.push(pkt(11), 20.0);
        assert_eq!(jb.pop(), Playout::Silence);
        jb.push(pkt(12), 40.0);
        assert_eq!(seq_of(&jb.pop()), Some(10));
        assert_eq!(seq_of(&jb.pop()), Some(11));
        assert_eq!(seq_of(&jb.pop()), Some(12));
    }

    #[test]
    fn reorders_packets() {
        let mut jb = JitterBuffer::default();
        push_all(&mut jb, &[3, 1, 2, 5, 4, 6]);
        let played: Vec<_> = (0..6).map(|_| seq_of(&jb.pop()).unwrap()).collect();
        assert_eq!(played, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(jb.stats().lost, 0);
        assert_eq!(jb.stats().late, 0);
    }

    #[test]
    fn loss_uses_fec_or_plc_and_is_counted() {
        let mut jb = JitterBuffer::default();
        // 2 missing (3 present -> FEC), 5 and 6 missing (6 -> PLC, 7 -> FEC).
        push_all(&mut jb, &[0, 1, 3, 4, 7, 8]);
        let mut out = Vec::new();
        for _ in 0..9 {
            out.push(jb.pop());
        }
        assert_eq!(seq_of(&out[0]), Some(0));
        assert_eq!(seq_of(&out[1]), Some(1));
        assert_eq!(out[2], Playout::Fec(3u16.to_be_bytes().to_vec()));
        assert_eq!(seq_of(&out[3]), Some(3));
        assert_eq!(seq_of(&out[4]), Some(4));
        assert_eq!(out[5], Playout::Conceal);
        assert_eq!(out[6], Playout::Fec(7u16.to_be_bytes().to_vec()));
        assert_eq!(seq_of(&out[7]), Some(7));
        assert_eq!(seq_of(&out[8]), Some(8));
        assert_eq!(jb.stats().lost, 3);
    }

    #[test]
    fn late_and_duplicate_are_discarded() {
        let mut jb = JitterBuffer::default();
        push_all(&mut jb, &[0, 1, 3, 4]);
        jb.pop(); // 0
        jb.pop(); // 1
        jb.pop(); // 2 lost -> FEC from 3
        jb.push(pkt(2), 100.0); // arrives after its slot: late
        jb.push(pkt(4), 100.0); // duplicate
        jb.push(pkt(0), 100.0); // very late
        assert_eq!(jb.stats().late, 3);
        assert_eq!(seq_of(&jb.pop()), Some(3));
        assert_eq!(seq_of(&jb.pop()), Some(4));
        assert_eq!(jb.stats().lost, 1);
    }

    #[test]
    fn starving_conceals_then_rebuffers_without_counting_loss() {
        let mut jb = JitterBuffer::default();
        push_all(&mut jb, &[0, 1, 2]);
        for _ in 0..3 {
            assert!(seq_of(&jb.pop()).is_some());
        }
        // Sender paused (e.g. muted): a few concealed frames, then silence.
        for _ in 0..MAX_EMPTY_CONCEAL {
            assert_eq!(jb.pop(), Playout::Conceal);
        }
        assert_eq!(jb.pop(), Playout::Silence);
        assert_eq!(jb.stats().lost, 0);
        // Stream resumes with contiguous seqs; nothing is late or lost.
        push_all(&mut jb, &[3, 4, 5, 6]);
        assert_eq!(seq_of(&jb.pop()), Some(3));
        assert_eq!(jb.stats().lost, 0);
        assert_eq!(jb.stats().late, 0);
    }

    #[test]
    fn handles_seq_wraparound() {
        let mut jb = JitterBuffer::default();
        push_all(&mut jb, &[65534, 0, 65535, 1, 2]);
        let played: Vec<_> = (0..5).map(|_| seq_of(&jb.pop()).unwrap()).collect();
        assert_eq!(played, vec![65534, 65535, 0, 1, 2]);
        assert_eq!(jb.stats().lost, 0);
        assert_eq!(jb.stats().late, 0);
    }

    #[test]
    fn big_seq_jump_resets() {
        let mut jb = JitterBuffer::default();
        push_all(&mut jb, &[100, 101, 102, 103]);
        assert_eq!(seq_of(&jb.pop()), Some(100));
        // Peer restarted with a new random seq.
        push_all(&mut jb, &[40_000, 40_001, 40_002]);
        assert_eq!(jb.stats().resets, 1);
        assert_eq!(seq_of(&jb.pop()), Some(40_000));
        assert_eq!(seq_of(&jb.pop()), Some(40_001));
        assert_eq!(jb.stats().lost, 0);
    }

    #[test]
    fn restart_with_lower_seq_resets_after_a_few_stale_packets() {
        let mut jb = JitterBuffer::default();
        push_all(&mut jb, &[200, 201, 202, 203]);
        for _ in 0..4 {
            jb.pop();
        }
        // Peer restarted at seq 0 (only 200 behind, so not a "big jump").
        let new: Vec<u16> = (0..12).collect();
        push_all(&mut jb, &new);
        assert_eq!(jb.stats().resets, 1);
        let first = seq_of(&jb.pop()).unwrap();
        assert_eq!(first, STALE_RUN_RESET as u16 - 1);
    }

    #[test]
    fn target_adapts_to_jitter() {
        let mut calm = JitterBuffer::default();
        for s in 0..200u16 {
            calm.push(pkt(s), f64::from(s) * 20.0);
        }
        assert_eq!(calm.target_ms(), MIN_DELAY_MS);

        let mut rough = JitterBuffer::default();
        for s in 0..200u16 {
            let jitter = if s % 2 == 0 { 0.0 } else { 45.0 };
            rough.push(pkt(s), f64::from(s) * 20.0 + jitter);
        }
        assert!(rough.target_ms() > 120.0, "target {}", rough.target_ms());
        assert!(rough.target_ms() <= MAX_DELAY_MS);
    }

    #[test]
    fn excess_delay_compresses_then_drops() {
        let mut jb = JitterBuffer::default();
        let seqs: Vec<u16> = (0..10).collect();
        push_all(&mut jb, &seqs);
        jb.pop();
        // 9 frames (180 ms) held vs a ~40-60 ms target.
        assert!(jb.should_compress());

        let mut jb = JitterBuffer::default();
        let seqs: Vec<u16> = (0..40).collect();
        push_all(&mut jb, &seqs);
        let first = seq_of(&jb.pop()).unwrap();
        assert!(first > 30, "should skip ahead, played {first}");
        assert!(jb.stats().dropped > 0);
        assert!(f64::from(jb.buffered_ms()) <= jb.target_ms() + FRAME_MS_F);
    }
}
