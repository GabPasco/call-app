//! Streaming resampler for interleaved audio, built on rubato's synchronous FFT resampler.

use anyhow::{Context, Result};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};

/// Converts a continuous interleaved stream from one fixed rate to another.
/// Input of any length (whole frames) can be fed; output appears in chunks of about
/// 10 ms. When both rates are equal it is a pass-through.
pub struct StreamResampler {
    inner: Option<Fft<f32>>,
    channels: usize,
    pending: Vec<f32>,
    out_buf: Vec<f32>,
}

impl StreamResampler {
    /// A mono resampler.
    pub fn new(rate_in: u32, rate_out: u32) -> Result<Self> {
        Self::with_channels(rate_in, rate_out, 1)
    }

    pub fn with_channels(rate_in: u32, rate_out: u32, channels: usize) -> Result<Self> {
        let channels = channels.max(1);
        if rate_in == rate_out {
            return Ok(Self {
                inner: None,
                channels,
                pending: Vec::new(),
                out_buf: Vec::new(),
            });
        }
        let chunk = (rate_in as usize / 100).max(1);
        let fft = Fft::<f32>::new(
            rate_in as usize,
            rate_out as usize,
            chunk,
            channels,
            FixedSync::Input,
        )
        .with_context(|| format!("creating resampler {rate_in} Hz -> {rate_out} Hz"))?;
        let out_buf = vec![0.0; fft.output_frames_max() * channels];
        let pending = Vec::with_capacity(fft.input_frames_max() * channels * 4);
        Ok(Self {
            inner: Some(fft),
            channels,
            pending,
            out_buf,
        })
    }

    /// True when the rates differ and real resampling happens.
    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    /// Forget the sound so far: what comes next doesn't continue it.
    pub fn reset(&mut self) {
        self.pending.clear();
        if let Some(fft) = self.inner.as_mut() {
            fft.reset();
        }
    }

    /// Feed `input` and append every completed output sample to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let Some(fft) = self.inner.as_mut() else {
            out.extend_from_slice(input);
            return;
        };
        let ch = self.channels;
        self.pending.extend_from_slice(input);
        let mut pos = 0;
        loop {
            let need = fft.input_frames_next();
            if self.pending.len() - pos < need * ch {
                break;
            }
            let chunk = &self.pending[pos..pos + need * ch];
            let produced = InterleavedSlice::new(chunk, ch, need).ok().and_then(|inp| {
                let frames = self.out_buf.len() / ch;
                let mut outp = InterleavedSlice::new_mut(&mut self.out_buf[..], ch, frames).ok()?;
                fft.process_into_buffer(&inp, &mut outp, None).ok()
            });
            match produced {
                Some((used, written)) => {
                    out.extend_from_slice(&self.out_buf[..written * ch]);
                    pos += used.max(1) * ch;
                }
                None => {
                    // Should not happen with correctly sized buffers; drop the chunk.
                    tracing::warn!("resampler failed to process a chunk");
                    pos += need * ch;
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
    fn stereo_keeps_channels_apart() {
        let mut r = StreamResampler::with_channels(48_000, 44_100, 2).unwrap();
        let left = sine(48_000, 440.0, 0.5);
        let input: Vec<f32> = left.iter().flat_map(|&s| [s, 0.0]).collect();
        let mut out = Vec::new();
        for piece in input.chunks(2 * 317) {
            r.process(piece, &mut out);
        }
        assert_eq!(out.len() % 2, 0);
        assert!(
            (out.len() as i64 / 2 - 22_050).abs() <= 441,
            "got {}",
            out.len() / 2
        );
        let tail = &out[8820..];
        let pk_l = tail.iter().step_by(2).fold(0.0f32, |m, s| m.max(s.abs()));
        let pk_r = tail[1..]
            .iter()
            .step_by(2)
            .fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((pk_l - 0.5).abs() < 0.05, "left peak {pk_l}");
        assert!(pk_r < 0.01, "right peak {pk_r}");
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
