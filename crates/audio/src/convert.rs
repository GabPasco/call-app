//! Channel conversion, levels and small sample utilities.
//!
//! The downmix/upmix helpers are generic over the cpal sample type and do not
//! allocate, so they can run inside cpal callbacks.

use std::sync::atomic::{AtomicU32, Ordering};

use cpal::{FromSample, Sample};

/// Average every interleaved frame of `channels` samples into one mono f32 sample.
pub fn downmix<T>(interleaved: &[T], channels: usize, mut sink: impl FnMut(f32))
where
    T: Sample,
    f32: FromSample<T>,
{
    let channels = channels.max(1);
    let scale = 1.0 / channels as f32;
    for frame in interleaved.chunks_exact(channels) {
        let sum: f32 = frame.iter().map(|&s| f32::from_sample(s)).sum();
        sink(sum * scale);
    }
}

/// Fill interleaved `out` from a stereo source. Mono devices get the average of
/// both sides; on surround layouts only front left/right are used.
pub fn upmix<T>(out: &mut [T], channels: usize, mut source: impl FnMut() -> (f32, f32))
where
    T: Sample + FromSample<f32>,
{
    let channels = channels.max(1);
    for frame in out.chunks_exact_mut(channels) {
        let (l, r) = source();
        if channels == 1 {
            frame[0] = T::from_sample((l + r) * 0.5);
            continue;
        }
        for (i, o) in frame.iter_mut().enumerate() {
            *o = match i {
                0 => T::from_sample(l),
                1 => T::from_sample(r),
                _ => T::EQUILIBRIUM,
            };
        }
    }
}

/// Absolute peak of a block, clamped to 0..=1.
pub fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |m, s| m.max(s.abs())).min(1.0)
}

/// Shorten (time-compress) an interleaved block to `out_frames` frames by linear
/// interpolation. Used to drain excess playout delay a little at a time.
pub fn time_compress(input: &[f32], channels: usize, out_frames: usize, out: &mut Vec<f32>) {
    out.clear();
    let ch = channels.max(1);
    let in_frames = input.len() / ch;
    if in_frames == 0 || out_frames == 0 {
        return;
    }
    if out_frames == 1 || in_frames == 1 {
        for _ in 0..out_frames {
            out.extend_from_slice(&input[..ch]);
        }
        return;
    }
    let step = (in_frames - 1) as f64 / (out_frames - 1) as f64;
    for i in 0..out_frames {
        let pos = i as f64 * step;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let next = (idx + 1).min(in_frames - 1);
        for c in 0..ch {
            let a = input[idx * ch + c];
            let b = input[next * ch + c];
            out.push(a + (b - a) * frac);
        }
    }
}

/// An f32 stored as bits in an `AtomicU32`.
#[derive(Debug, Default)]
pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    pub fn new(v: f32) -> Self {
        Self(AtomicU32::new(v.to_bits()))
    }

    pub fn load(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }

    pub fn store(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
}

/// Per-20 ms-frame decay of the peak meters.
pub const LEVEL_DECAY: f32 = 0.85;

/// Peak-hold meter: jump up to a new peak, decay otherwise.
pub fn next_level(level: f32, frame_peak: f32) -> f32 {
    let next = frame_peak.max(level * LEVEL_DECAY);
    if next < 1e-4 { 0.0 } else { next.min(1.0) }
}

pub fn update_level(level: &AtomicF32, frame_peak: f32) {
    level.store(next_level(level.load(), frame_peak));
}

/// Samples up to this pass [`soft_limit`] unchanged.
pub const LIMIT_KNEE: f32 = 0.85;

/// Keep a mixed sample within -1..=1 without the harshness of cutting it off: unchanged
/// up to [`LIMIT_KNEE`], then bending smoothly towards full scale.
pub fn soft_limit(x: f32) -> f32 {
    if x.is_nan() {
        return 0.0;
    }
    let a = x.abs();
    if a <= LIMIT_KNEE {
        return x;
    }
    let room = 1.0 - LIMIT_KNEE;
    (LIMIT_KNEE + room * ((a - LIMIT_KNEE) / room).tanh()).min(1.0).copysign(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_limit_is_transparent_then_smooth_and_bounded() {
        for x in [0.0, 0.3, -0.6, 0.85, -0.85] {
            assert_eq!(soft_limit(x), x);
        }
        let mut prev = -1.0;
        for i in -400..=400 {
            let x = i as f32 / 100.0;
            let y = soft_limit(x);
            assert!((-1.0..=1.0).contains(&y), "{x} -> {y}");
            assert_eq!(y, -soft_limit(-x));
            // Never jumps, never folds back.
            assert!(y >= prev && y - prev <= 0.0101, "{x}: {prev} -> {y}");
            prev = y;
        }
        assert!(soft_limit(1.0) < 1.0 && soft_limit(1.0) > 0.9);
        assert_eq!(soft_limit(f32::INFINITY), 1.0);
        assert_eq!(soft_limit(f32::NEG_INFINITY), -1.0);
        assert_eq!(soft_limit(f32::NAN), 0.0);
    }

    #[test]
    fn downmix_stereo_f32() {
        let data = [1.0f32, 0.0, 0.5, 0.5, -1.0, -0.5];
        let mut out = Vec::new();
        downmix(&data, 2, |s| out.push(s));
        assert_eq!(out, vec![0.5, 0.5, -0.75]);
    }

    #[test]
    fn downmix_i16_and_u16() {
        let data = [i16::MAX, i16::MAX, 0, 0];
        let mut out = Vec::new();
        downmix(&data, 2, |s| out.push(s));
        assert!((out[0] - 1.0).abs() < 1e-3);
        assert_eq!(out[1], 0.0);

        let data = [32768u16, 65535u16];
        let mut out = Vec::new();
        downmix(&data, 1, |s| out.push(s));
        assert!(out[0].abs() < 1e-3);
        assert!((out[1] - 1.0).abs() < 1e-3);
    }

    #[test]
    fn upmix_channels_and_formats() {
        let mut out = [0.0f32; 6];
        let mut src = [(0.25f32, 0.25), (-0.5, 0.5), (1.0, 0.0)].into_iter();
        upmix(&mut out, 2, || src.next().unwrap());
        assert_eq!(out, [0.25, 0.25, -0.5, 0.5, 1.0, 0.0]);

        // 5.1: only front L/R carry sound.
        let mut out = [1.0f32; 6];
        upmix(&mut out, 6, || (0.5, -0.5));
        assert_eq!(out, [0.5, -0.5, 0.0, 0.0, 0.0, 0.0]);

        // Mono devices get the average of both sides.
        let mut out = [0u16; 2];
        upmix(&mut out, 1, || (0.5, -0.5));
        assert_eq!(out, [32768, 32768]);

        let mut out = [0i16; 1];
        upmix(&mut out, 1, || (1.0, 1.0));
        assert_eq!(out[0], i16::MAX);
    }

    #[test]
    fn time_compress_keeps_shape() {
        let input: Vec<f32> = (0..960).map(|i| i as f32).collect();
        let mut out = Vec::new();
        time_compress(&input, 1, 912, &mut out);
        assert_eq!(out.len(), 912);
        assert_eq!(out[0], 0.0);
        assert!((out[911] - 959.0).abs() < 1e-3);
        assert!(out.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn time_compress_stereo_keeps_channels_apart() {
        let input: Vec<f32> = (0..960).flat_map(|i| [i as f32, -1.0]).collect();
        let mut out = Vec::new();
        time_compress(&input, 2, 912, &mut out);
        assert_eq!(out.len(), 912 * 2);
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        assert!((left[911] - 959.0).abs() < 1e-3);
        assert!(left.windows(2).all(|w| w[1] > w[0]));
        assert!(out[1..].iter().step_by(2).all(|&r| r == -1.0));
    }

    #[test]
    fn level_peak_and_decay() {
        let level = AtomicF32::new(0.0);
        update_level(&level, peak(&[0.1, -0.8, 0.3]));
        assert!((level.load() - 0.8).abs() < 1e-6);
        update_level(&level, 0.0);
        assert!((level.load() - 0.8 * LEVEL_DECAY).abs() < 1e-6);
        for _ in 0..200 {
            update_level(&level, 0.0);
        }
        assert_eq!(level.load(), 0.0);
        update_level(&level, 3.0);
        assert_eq!(level.load(), 1.0);
    }
}
