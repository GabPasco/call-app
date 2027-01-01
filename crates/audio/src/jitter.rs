//! Adaptive jitter buffer for 20 ms Opus packets.
//!
//! Packets are keyed by an "extended" sequence number (the wrapping u16 seq
//! unwrapped into an i64), so ordering survives wraparound. The playout side
//! pulls one frame per 20 ms with [`JitterBuffer::pop`] and gets either a
//! packet to decode, the next packet to recover the missing one from via FEC,
//! a request to conceal (PLC), or silence while (re)buffering.
//!
//! How much is held back follows how late packets have been arriving, see [`Lateness`].

use std::collections::{BTreeMap, VecDeque};

use call_proto::{AudioPacket, FRAME_MS, SAMPLE_RATE};

pub const MIN_DELAY_MS: f64 = 40.0;
/// Rides out most of the ~300 ms stalls of a poor relayed link. More would cover a little
/// more, on calls whose round trip is long already. Only links that keep stalling get near it.
pub const MAX_DELAY_MS: f64 = 240.0;
pub const INITIAL_DELAY_MS: f64 = 60.0;
const FRAME_MS_F: f64 = FRAME_MS as f64;
/// Lateness is judged per second of packets, over the last half a minute of them.
const BLOCK_PACKETS: u32 = 50;
const BLOCKS: usize = 30;
/// This many seconds in the window may have been worse than the target covers: a link that
/// hiccups now and then keeps its low delay, one that does it again and again does not.
const TOLERATED_BLOCKS: usize = 2;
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
/// Delay above target that triggers dropping frames outright. Less than this is a stall
/// whose voice is still worth hearing: compression works the delay off in a few seconds.
const DROP_MARGIN_MS: f64 = 400.0;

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

/// How late packets arrive, compared to the fastest ones around them.
///
/// Works with the worst lateness of each second rather than an average: a bad link is
/// mostly fine and then holds everything back for 300 ms, which an average forgets before
/// the next time.
#[derive(Default)]
struct Lateness {
    /// Worst lateness of each finished second, newest last.
    worst: VecDeque<f64>,
    /// Fastest transit of the last finished second. Transit is arrival minus send time, on
    /// two unrelated clocks: only differences mean something. Going back further would make
    /// a path that got longer look late for more seconds than are tolerated.
    fastest: Option<f64>,
    /// The second being collected: packets, fastest and slowest transit.
    block: Option<(u32, f64, f64)>,
}

impl Lateness {
    fn observe(&mut self, transit_ms: f64) {
        let (n, min, max) = self.block.unwrap_or((0, transit_ms, transit_ms));
        let (n, min, max) = (n + 1, min.min(transit_ms), max.max(transit_ms));
        self.block = Some((n, min, max));
        if n >= BLOCK_PACKETS {
            self.worst.push_back(self.block_worst());
            if self.worst.len() > BLOCKS {
                self.worst.pop_front();
            }
            self.fastest = Some(min);
            self.block = None;
        }
    }

    /// Worst lateness in the second being collected.
    fn block_worst(&self) -> f64 {
        let Some((_, min, max)) = self.block else {
            return 0.0;
        };
        max - self.fastest.map_or(min, |f| f.min(min))
    }

    /// The lateness to be ready for.
    fn expected_ms(&self) -> f64 {
        // The largest few, in descending order.
        let mut top = [0.0f64; TOLERATED_BLOCKS + 1];
        for mut w in self.worst.iter().copied().chain([self.block_worst()]) {
            for t in &mut top {
                if w > *t {
                    std::mem::swap(t, &mut w);
                }
            }
        }
        top[TOLERATED_BLOCKS]
    }

    /// The sender's clock changed (they restarted): what is known about the link stays.
    fn restart(&mut self) {
        self.fastest = None;
        self.block = None;
    }
}

pub struct JitterBuffer {
    packets: BTreeMap<i64, Vec<u8>>,
    /// Highest extended seq seen (also the unwrapping reference).
    highest: Option<i64>,
    /// Which of the 64 packets up to `highest` arrived (bit 0 = `highest`).
    arrived: u64,
    /// Next extended seq to play.
    next: Option<i64>,
    playing: bool,
    empty_run: u32,
    stale_run: u32,
    lateness: Lateness,
    target_ms: f64,
    /// Unwraps the 32-bit timestamps: the last one, and the sent samples it stands for.
    clock: Option<(u32, i64)>,
    stats: JitterStats,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self {
            packets: BTreeMap::new(),
            highest: None,
            arrived: 0,
            next: None,
            playing: false,
            empty_run: 0,
            stale_run: 0,
            lateness: Lateness::default(),
            target_ms: INITIAL_DELAY_MS,
            clock: None,
            stats: JitterStats::default(),
        }
    }
}

impl JitterBuffer {
    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    /// Current target playout delay, adapted to how late packets have been arriving.
    pub fn target_ms(&self) -> f64 {
        self.target_ms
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
            self.arrived = 0;
            self.next = None;
            self.empty_run = 0;
            self.stale_run = 0;
            self.forget_clock();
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

    /// Forget everything (peer restarted). Counters and the target delay are kept.
    fn reset(&mut self) {
        self.packets.clear();
        self.highest = None;
        self.arrived = 0;
        self.next = None;
        self.playing = false;
        self.empty_run = 0;
        self.stale_run = 0;
        self.forget_clock();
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

        // Senders repeat packets on lossy links: a copy of one we had says nothing about
        // the link's delay and doesn't count as late.
        let fresh = self.note_arrival(ext);
        if fresh {
            self.observe_arrival(pkt.timestamp, arrival_ms);
        }

        // A late packet or a copy is dropped, unless a run of them means the peer restarted:
        // then `note_stale` resets and this packet starts the new stream.
        if (!fresh || self.next.is_some_and(|n| ext < n)) && !self.note_stale(fresh) {
            return;
        }
        self.stale_run = 0;
        if self.highest.is_none() {
            self.arrived = 1;
        }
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

    /// Count a packet that is late (`fresh`) or a copy. Returns true if it triggered a reset
    /// (accept the packet).
    fn note_stale(&mut self, fresh: bool) -> bool {
        self.stale_run += 1;
        if self.stale_run >= STALE_RUN_RESET {
            tracing::debug!("many stale audio packets in a row; resetting jitter buffer");
            self.reset();
            true
        } else {
            self.stats.late += u64::from(fresh);
            false
        }
    }

    /// Record that `ext` arrived. False if it had before.
    fn note_arrival(&mut self, ext: i64) -> bool {
        let ahead = ext - self.highest.unwrap_or(ext);
        if ahead > 0 {
            self.arrived = self.arrived.checked_shl(ahead as u32).unwrap_or(0) | 1;
            return true;
        }
        let bit = 1u64.checked_shl(-ahead as u32).unwrap_or(0);
        let new = self.arrived & bit == 0;
        self.arrived |= bit;
        new
    }

    /// Feed the delay estimate.
    fn observe_arrival(&mut self, timestamp: u32, arrival_ms: f64) {
        let sent = match self.clock {
            Some((prev, sent)) => sent + i64::from(timestamp.wrapping_sub(prev) as i32),
            None => 0,
        };
        self.clock = Some((timestamp, sent));
        let sent_ms = sent as f64 * 1000.0 / f64::from(SAMPLE_RATE);
        self.lateness.observe(arrival_ms - sent_ms);
        // Nothing below the initial delay until a full second of this link has been seen.
        let min = if self.lateness.worst.is_empty() { INITIAL_DELAY_MS } else { MIN_DELAY_MS };
        self.target_ms = (FRAME_MS_F + self.lateness.expected_ms()).clamp(min, MAX_DELAY_MS);
    }

    fn forget_clock(&mut self) {
        self.clock = None;
        self.lateness.restart();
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
        jb.push(pkt(4), 100.0); // duplicate of a waiting one
        jb.push(pkt(0), 100.0); // duplicate of a played one
        jb.push(pkt(2), 100.0); // duplicate of the late one
        assert_eq!(jb.stats().late, 1);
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

    /// Push `n` packets from `first`, each `late(seq)` ms after its time.
    fn push_late(jb: &mut JitterBuffer, first: u16, n: u16, late: impl Fn(u16) -> f64) {
        for s in first..first + n {
            jb.push(pkt(s), f64::from(s) * 20.0 + late(s));
        }
    }

    #[test]
    fn target_covers_steady_jitter_and_no_more() {
        let mut calm = JitterBuffer::default();
        push_late(&mut calm, 0, 49, |_| 0.0);
        assert_eq!(calm.target_ms(), INITIAL_DELAY_MS, "not seen enough to go lower");
        push_late(&mut calm, 49, 151, |_| 0.0);
        assert_eq!(calm.target_ms(), MIN_DELAY_MS);

        let mut rough = JitterBuffer::default();
        push_late(&mut rough, 0, 200, |s| if s % 2 == 0 { 0.0 } else { 45.0 });
        assert_eq!(rough.target_ms(), 45.0 + FRAME_MS_F);
        push_late(&mut rough, 200, 200, |s| if s % 2 == 0 { 0.0 } else { 900.0 });
        assert_eq!(rough.target_ms(), MAX_DELAY_MS);
    }

    /// Everything that arrives in the first 200 ms of every `every` packets comes at once.
    fn stalls(every: u16) -> impl Fn(u16) -> f64 {
        move |s| match s % every {
            r @ 0..10 if s >= every => 200.0 - f64::from(r) * 20.0,
            _ => 0.0,
        }
    }

    #[test]
    fn target_learns_repeated_stalls_ignores_rare_ones_and_recovers() {
        // Every 20 s: at most two in the window.
        let mut rare = JitterBuffer::default();
        push_late(&mut rare, 0, 5000, stalls(1000));
        assert_eq!(rare.target_ms(), MIN_DELAY_MS);

        // Every 5 s: covered from the third one on, for as long as they go on.
        let mut often = JitterBuffer::default();
        push_late(&mut often, 0, 740, stalls(250));
        assert_eq!(often.target_ms(), MIN_DELAY_MS, "two so far");
        push_late(&mut often, 740, 260, stalls(250));
        assert_eq!(often.target_ms(), 200.0 + FRAME_MS_F);
        // Half a minute without them and the delay is gone again.
        push_late(&mut often, 1000, 1550, |_| 0.0);
        assert_eq!(often.target_ms(), MIN_DELAY_MS);
    }

    #[test]
    fn a_longer_path_or_a_restarted_sender_is_not_lateness() {
        // The route got 100 ms longer for good, at any point of a second: the two seconds
        // that are late compared to what came before are tolerated.
        let mut jb = JitterBuffer::default();
        for change in [200, 201, 225, 249] {
            jb = JitterBuffer::default();
            push_late(&mut jb, 0, change, |_| 0.0);
            for s in change..600 {
                push_late(&mut jb, s, 1, |_| 100.0);
                assert_eq!(jb.target_ms(), MIN_DELAY_MS, "changed at {change}, now {s}");
            }
        }
        // Their app restarted: new seqs, clock back at zero.
        for s in 0..200u16 {
            let p = AudioPacket { seq: 40_000 + s, ..pkt(s) };
            jb.push(p, 12_000.0 + f64::from(s) * 20.0);
        }
        assert_eq!(jb.stats().resets, 1);
        assert_eq!(jb.target_ms(), MIN_DELAY_MS);
    }

    #[test]
    fn talking_again_after_too_little_to_play_loses_nothing() {
        let mut jb = JitterBuffer::default();
        // Unmuted for a moment: never enough to start.
        push_all(&mut jb, &[0, 1]);
        assert_eq!(jb.pop(), Playout::Silence);
        jb.clear_pending();
        push_all(&mut jb, &[2, 3, 4, 5]);
        assert_eq!(seq_of(&jb.pop()), Some(2));
        assert_eq!(jb.stats(), JitterStats::default());
    }

    #[test]
    fn copies_fill_losses_without_looking_late() {
        // Each packet carries a copy of the one two before; 5, 6, 20 and 21 never arrive.
        let mut jb = JitterBuffer::default();
        let mut out = Vec::new();
        for s in 0..500u16 {
            if ![5, 6, 20, 21].contains(&s) {
                let at = f64::from(s) * 20.0;
                if s >= 2 {
                    jb.push(pkt(s - 2), at);
                }
                jb.push(pkt(s), at);
            }
            if s >= 2 {
                out.push(jb.pop());
            }
        }
        assert_eq!(jb.stats(), JitterStats::default(), "nothing lost, late, dropped or reset");
        // The only copies that said something about the link are the four that were needed.
        assert_eq!(jb.target_ms(), MIN_DELAY_MS);
        let played: Vec<u16> = out.iter().filter_map(seq_of).collect();
        assert_eq!(played, (0..played.len() as u16).collect::<Vec<_>>());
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
