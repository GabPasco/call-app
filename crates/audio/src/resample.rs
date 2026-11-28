//! Streaming mono resampler built on rubato's synchronous FFT resampler.

use anyhow::{Context, Result};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};

/// Converts a continuous mono stream from one fixed rate to another.
/// Input of any length can be fed; output appears in chunks of about 10 ms.
/// When both rates are equal it is a pass-through.
pub struct StreamResampler {
    inner: Option<Fft<f32>>,
    pending: Vec<f32>,
    out_buf: Vec<f32>,
}

impl StreamResampler {
    pub fn new(rate_in: u32, rate_out: u32) -> Result<Self> {
        if rate_in == rate_out {
            return Ok(Self {
                inner: None,
                pending: Vec::new(),
                out_buf: Vec::new(),
            });
        }
        let chunk = (rate_in as usize / 100).max(1);
        let fft = Fft::<f32>::new(
            rate_in as usize,
            rate_out as usize,
            chunk,
            1,
            FixedSync::Input,
        )
        .with_context(|| format!("creating resampler {rate_in} Hz -> {rate_out} Hz"))?;
        let out_buf = vec![0.0; fft.output_frames_max()];
        let pending = Vec::with_capacity(fft.input_frames_max() * 4);
        Ok(Self {
            inner: Some(fft),
            pending,
            out_buf,
        })
    }

    /// True when the rates differ and real resampling happens.
    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    /// Feed `input` and append every completed output sample to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let Some(fft) = self.inner.as_mut() else {
            out.extend_from_slice(input);
            return;
        };
        self.pending.extend_from_slice(input);
        let mut pos = 0;
        loop {
            let need = fft.input_frames_next();
            if self.pending.len() - pos < need {
                break;
            }
            let chunk = &self.pending[pos..pos + need];
            let produced = InterleavedSlice::new(chunk, 1, need).ok().and_then(|inp| {
                let frames = self.out_buf.len();
                let mut outp = InterleavedSlice::new_mut(&mut self.out_buf[..], 1, frames).ok()?;
                fft.process_into_buffer(&inp, &mut outp, None).ok()
            });
            match produced {
                Some((used, written)) => {
                    out.extend_from_slice(&self.out_buf[..written]);
                    pos += used.max(1);
                }
                None => {
                    // Should not happen with correctly sized buffers; drop the chunk.
                    tracing::warn!("resampler failed to process a chunk");
                    pos += need;
                }
            }
        }
        self.pending.drain(..pos);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f32, secs: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 0.5)
            .collect()
    }

    #[test]
    fn passthrough_at_same_rate() {
        let mut r = StreamResampler::new(48_000, 48_000).unwrap();
        assert!(!r.is_active());
        let mut out = Vec::new();
        r.process(&[0.1, 0.2, 0.3], &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3]);
    }

    #[test]
    fn converts_44k1_to_48k_with_right_length_and_level() {
        let mut r = StreamResampler::new(44_100, 48_000).unwrap();
        assert!(r.is_active());
        let input = sine(44_100, 440.0, 1.0);
        let mut out = Vec::new();
        // Feed in irregular pieces like a device callback would.
        for piece in input.chunks(333) {
            r.process(piece, &mut out);
        }
        // Within one 10 ms chunk of the ideal length.
        assert!(
            (out.len() as i64 - 48_000).abs() <= 480,
            "got {}",
            out.len()
        );
        // After the startup delay the sine keeps its amplitude.
        let tail = &out[4800..];
        let pk = tail.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((pk - 0.5).abs() < 0.05, "peak {pk}");
    }

    #[test]
    fn converts_48k_to_16k_and_back() {
        let mut down = StreamResampler::new(48_000, 16_000).unwrap();
        let mut up = StreamResampler::new(16_000, 48_000).unwrap();
        let input = sine(48_000, 300.0, 0.5);
        let mut mid = Vec::new();
        down.process(&input, &mut mid);
        assert!((mid.len() as i64 - 8_000).abs() <= 160);
        let mut out = Vec::new();
        up.process(&mid, &mut out);
        assert!((out.len() as i64 - 24_000).abs() <= 960);
        let pk = out[4800..].iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((pk - 0.5).abs() < 0.05, "peak {pk}");
    }
}
