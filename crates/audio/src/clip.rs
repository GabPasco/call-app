//! Plays the sound of a video file (chat attachment) on its own shared-mode output
//! stream, next to (never inside) a call's audio engine.
//!
//! CONTRACT: used by `call-app`. All methods are non-blocking and any-thread.

use std::time::Duration;

use anyhow::{Result, bail};

pub struct ClipOutput {}

impl ClipOutput {
    /// Open `device` (`None` = system default). Starts paused.
    pub fn open(_device: Option<&str>) -> Result<Self> {
        bail!("not implemented")
    }

    /// Queue interleaved stereo 48 kHz samples; returns how many were taken (0 when full).
    pub fn push(&self, _pcm: &[f32]) -> usize {
        0
    }

    pub fn set_playing(&self, _playing: bool) {}

    /// Gain, 0.0 to 1.0.
    pub fn set_volume(&self, _volume: f32) {}

    /// Drop everything queued (after a seek) and restart `played` from zero.
    pub fn flush(&self) {}

    /// Sound actually played since opening or the last flush: the clip's master clock.
    pub fn played(&self) -> Duration {
        Duration::ZERO
    }
}
