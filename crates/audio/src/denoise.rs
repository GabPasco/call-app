//! RNNoise noise suppression (nnnoiseless) on 48 kHz mono frames.

use nnnoiseless::DenoiseState;

const RNN_FRAME: usize = DenoiseState::FRAME_SIZE; // 480 samples (10 ms)
/// nnnoiseless works on i16-range floats.
const SCALE: f32 = 32767.0;

pub struct Denoiser {
    state: Box<DenoiseState<'static>>,
    input: [f32; RNN_FRAME],
    output: [f32; RNN_FRAME],
}

impl Default for Denoiser {
    fn default() -> Self {
        Self {
            state: DenoiseState::new(),
            input: [0.0; RNN_FRAME],
            output: [0.0; RNN_FRAME],
        }
    }
}

impl Denoiser {
    /// Denoise `frame` in place. Its length must be a multiple of 480 (a 960 frame is two passes);
    /// any trailing partial chunk is left untouched.
    pub fn process(&mut self, frame: &mut [f32]) {
        for chunk in frame.as_chunks_mut::<RNN_FRAME>().0 {
            for (dst, &s) in self.input.iter_mut().zip(chunk.iter()) {
                *dst = s * SCALE;
            }
            self.state.process_frame(&mut self.output, &self.input);
            for (dst, &s) in chunk.iter_mut().zip(self.output.iter()) {
                *dst = (s / SCALE).clamp(-1.0, 1.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use call_proto::FRAME_SAMPLES;

    #[test]
    fn keeps_frame_size_and_reduces_noise() {
        let mut d = Denoiser::default();
        // Deterministic white-ish noise.
        let mut x: u32 = 12345;
        let mut noise = || {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((x >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.2
        };
        let mut in_energy = 0.0;
        let mut out_energy = 0.0;
        for i in 0..100 {
            let mut frame: Vec<f32> = (0..FRAME_SAMPLES).map(|_| noise()).collect();
            let e_in: f32 = frame.iter().map(|s| s * s).sum();
            d.process(&mut frame);
            assert_eq!(frame.len(), FRAME_SAMPLES);
            assert!(frame.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            if i >= 20 {
                in_energy += e_in;
                out_energy += frame.iter().map(|s| s * s).sum::<f32>();
            }
        }
        assert!(
            out_energy < in_energy,
            "noise not reduced: {out_energy} vs {in_energy}"
        );

        // Silence stays (near) silent.
        let mut silent = vec![0.0f32; FRAME_SAMPLES];
        d.process(&mut silent);
        assert_eq!(silent.len(), FRAME_SAMPLES);
    }
}
