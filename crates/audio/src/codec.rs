//! Opus encoder/decoder wrappers tuned for voice.

use anyhow::{Context, Result};
use call_proto::{FRAME_SAMPLES, SAMPLE_RATE};
use opus::{Application, Bitrate, Channels};

/// Target bitrate for voice.
pub const BITRATE: i32 = 32_000;
/// Loss rate the encoder plans its in-band FEC for.
pub const EXPECTED_LOSS_PERC: i32 = 10;
/// Largest Opus packet we produce (libopus recommends 4000 bytes).
const MAX_PACKET: usize = 4000;
/// Longest Opus frame a peer could send (120 ms).
pub const MAX_DECODED: usize = SAMPLE_RATE as usize * 120 / 1000;

/// 48 kHz mono, VOIP application, ~32 kbps, in-band FEC, no DTX.
pub struct OpusEncoder {
    enc: opus::Encoder,
    buf: Vec<u8>,
}

impl OpusEncoder {
    pub fn new() -> Result<Self> {
        let mut enc = opus::Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip)
            .context("creating Opus encoder")?;
        enc.set_bitrate(Bitrate::Bits(BITRATE))?;
        enc.set_inband_fec(true)?;
        enc.set_packet_loss_perc(EXPECTED_LOSS_PERC)?;
        enc.set_dtx(false)?;
        Ok(Self {
            enc,
            buf: vec![0; MAX_PACKET],
        })
    }

    /// Encode one 20 ms frame (960 samples).
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>> {
        debug_assert_eq!(pcm.len(), FRAME_SAMPLES);
        let n = self
            .enc
            .encode_float(pcm, &mut self.buf)
            .context("Opus encode")?;
        Ok(self.buf[..n].to_vec())
    }
}

/// 48 kHz mono decoder with FEC and packet loss concealment.
pub struct OpusDecoder {
    dec: opus::Decoder,
}

impl OpusDecoder {
    pub fn new() -> Result<Self> {
        let dec =
            opus::Decoder::new(SAMPLE_RATE, Channels::Mono).context("creating Opus decoder")?;
        Ok(Self { dec })
    }

    /// Decode a received packet into `out` (at least [`MAX_DECODED`] long). Returns samples written.
    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> Result<usize> {
        self.dec
            .decode_float(packet, out, false)
            .context("Opus decode")
    }

    /// Recover the frame *before* `next_packet` from its in-band FEC data.
    /// Writes exactly one frame (960 samples) into `out`.
    pub fn decode_fec(&mut self, next_packet: &[u8], out: &mut [f32]) -> Result<usize> {
        self.dec
            .decode_float(next_packet, &mut out[..FRAME_SAMPLES], true)
            .context("Opus FEC decode")
    }

    /// Packet loss concealment for one missing frame (960 samples).
    pub fn conceal(&mut self, out: &mut [f32]) -> Result<usize> {
        self.dec
            .decode_float(&[], &mut out[..FRAME_SAMPLES], false)
            .context("Opus PLC")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn energy(s: &[f32]) -> f32 {
        s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32
    }

    fn sine_frames(n: usize) -> Vec<Vec<f32>> {
        (0..n)
            .map(|f| {
                (0..FRAME_SAMPLES)
                    .map(|i| {
                        let t = (f * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                        (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.5
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn roundtrip_sine_keeps_energy() {
        let mut enc = OpusEncoder::new().unwrap();
        let mut dec = OpusDecoder::new().unwrap();
        let mut out = vec![0.0; MAX_DECODED];
        let mut total_in = 0.0;
        let mut total_out = 0.0;
        for (i, frame) in sine_frames(50).iter().enumerate() {
            let pkt = enc.encode(frame).unwrap();
            assert!(
                !pkt.is_empty() && pkt.len() < 400,
                "packet {} bytes",
                pkt.len()
            );
            let n = dec.decode(&pkt, &mut out).unwrap();
            assert_eq!(n, FRAME_SAMPLES);
            if i >= 10 {
                total_in += energy(frame);
                total_out += energy(&out[..n]);
            }
        }
        let ratio = total_out / total_in;
        assert!((0.5..1.5).contains(&ratio), "energy ratio {ratio}");
    }

    #[test]
    fn fec_and_plc_produce_a_frame() {
        let mut enc = OpusEncoder::new().unwrap();
        let mut dec = OpusDecoder::new().unwrap();
        let mut out = vec![0.0; MAX_DECODED];
        let pkts: Vec<_> = sine_frames(20)
            .iter()
            .map(|f| enc.encode(f).unwrap())
            .collect();
        for p in &pkts[..10] {
            dec.decode(p, &mut out).unwrap();
        }
        // Packet 10 lost: recover from 11's FEC, then decode 11.
        assert_eq!(dec.decode_fec(&pkts[11], &mut out).unwrap(), FRAME_SAMPLES);
        assert!(energy(&out[..FRAME_SAMPLES]) > 0.01);
        dec.decode(&pkts[11], &mut out).unwrap();
        // Packet 12 lost without FEC available: conceal.
        assert_eq!(dec.conceal(&mut out).unwrap(), FRAME_SAMPLES);
        assert!(energy(&out[..FRAME_SAMPLES]) > 0.001);
    }
}
