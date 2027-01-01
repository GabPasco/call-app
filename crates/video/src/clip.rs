//! Video files (chat attachments): probe, poster frame, and decoding for playback.
//!
//! CONTRACT: used by `call-app`. Blocking; call from a worker thread, never from the
//! UI or tokio. Non-Windows platforms return errors for now.

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};

use crate::DecodedFrame;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipInfo {
    /// Display size (rotation applied).
    pub width: u32,
    pub height: u32,
    pub duration: Duration,
    pub has_audio: bool,
}

/// Read a video file's properties. Errors if it isn't a video this machine can play.
pub fn probe(_path: &Path) -> Result<ClipInfo> {
    bail!("video files are not supported on this platform yet")
}

/// A representative early frame scaled to fit `max_side`, as tightly packed RGBA.
pub fn poster(_path: &Path, _max_side: u32) -> Result<(u32, u32, Vec<u8>)> {
    bail!("video files are not supported on this platform yet")
}

/// One decoded piece of a clip, in presentation order per stream.
pub enum ClipSample {
    Video { at: Duration, frame: DecodedFrame },
    /// Interleaved stereo f32 at 48 kHz.
    Audio { at: Duration, pcm: Vec<f32> },
}

/// Pull decoder for one file.
pub struct ClipReader {}

impl ClipReader {
    pub fn open(_path: &Path, _max_side: u32) -> Result<Self> {
        bail!("video files are not supported on this platform yet")
    }

    /// Next sample of either stream; `None` at the end.
    pub fn next(&mut self) -> Result<Option<ClipSample>> {
        Ok(None)
    }

    pub fn seek(&mut self, _to: Duration) -> Result<()> {
        Ok(())
    }
}
