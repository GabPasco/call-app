//! Video files (chat attachments): probe, poster frame, and decoding for playback.
//!
//! CONTRACT: used by `call-app`. Blocking; call from a worker thread, never from the
//! UI or tokio. Non-Windows platforms return errors for now.
//!
//! Files come from other people, so only known containers ever reach the platform's
//! parsers (never playlists or other formats that point somewhere else).

use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};

use crate::DecodedFrame;

/// Largest width or height played (8K).
pub const MAX_VIDEO_SIDE: u32 = 8192;
/// Bytes [`Container::of`] needs from the start of a file.
pub const SNIFF_LEN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipInfo {
    /// Display size (rotation applied).
    pub width: u32,
    pub height: u32,
    pub duration: Duration,
    pub has_audio: bool,
}

/// Video file formats, recognized by content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mp4,
    QuickTime,
    Matroska,
    WebM,
    Avi,
    Asf,
}

impl Container {
    /// Recognize the format from the first [`SNIFF_LEN`] bytes of a file.
    pub fn of(head: &[u8]) -> Option<Self> {
        const ASF: [u8; 16] =
            [0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C];
        if head.starts_with(&ASF) {
            return Some(Self::Asf);
        }
        if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"AVI ") {
            return Some(Self::Avi);
        }
        if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            let webm = head.windows(4).any(|w| w == b"webm");
            return Some(if webm { Self::WebM } else { Self::Matroska });
        }
        match head.get(4..8)? {
            b"ftyp" => match head.get(8..12)? {
                b"qt  " => Some(Self::QuickTime),
                // Still images in the same container.
                b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"avif" | b"avis" => {
                    None
                }
                _ => Some(Self::Mp4),
            },
            // QuickTime files from before `ftyp` existed.
            b"moov" | b"mdat" | b"wide" => Some(Self::QuickTime),
            _ => None,
        }
    }

    /// Usual file extension.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::QuickTime => "mov",
            Self::Matroska => "mkv",
            Self::WebM => "webm",
            Self::Avi => "avi",
            Self::Asf => "wmv",
        }
    }

    fn of_file(path: &Path) -> Result<Self> {
        let mut head = Vec::with_capacity(SNIFF_LEN);
        std::fs::File::open(path)
            .and_then(|f| f.take(SNIFF_LEN as u64).read_to_end(&mut head))
            .context("The video file can't be opened")?;
        match Self::of(&head) {
            Some(c) => Ok(c),
            None => bail!("This isn't a video call-app can play"),
        }
    }
}

/// Read a video file's properties. Errors if it isn't a video this machine can play.
pub fn probe(path: &Path) -> Result<ClipInfo> {
    // Setting the reader up finds the decoder too; the GPU isn't needed for that.
    Ok(ClipReader::open_with(path, 320, false)?.info())
}

/// A representative early frame scaled to fit `max_side`, as tightly packed RGBA.
pub fn poster(path: &Path, max_side: u32) -> Result<(u32, u32, Vec<u8>)> {
    let mut reader = ClipReader::open(path, max_side)?;
    let start = (reader.info().duration / 10).min(Duration::from_secs(1));
    let mut frame = Ok(None);
    if !start.is_zero() {
        frame = reader.seek(start).and_then(|()| bright_frame(&mut reader));
    }
    if !matches!(frame, Ok(Some(_))) {
        // Nothing readable there: take the start.
        frame = ClipReader::open(path, max_side).and_then(|mut r| bright_frame(&mut r));
    }
    let frame = frame?.context("This video has no pictures")?;
    Ok((frame.width, frame.height, frame.to_rgba()))
}

/// The next picture that isn't black, or the very next if they all are for a while.
fn bright_frame(reader: &mut ClipReader) -> Result<Option<DecodedFrame>> {
    /// Frames looked at to get past a fade from black.
    const LOOK_AT: usize = 30;
    /// Mean luma under which a frame counts as black (black itself is 16).
    const DARK: u64 = 28;
    let mut first = None;
    let mut seen = 0;
    while seen < LOOK_AT {
        match reader.read_video()? {
            ClipRead::Sample(ClipSample::Video { frame, .. }) => {
                seen += 1;
                let luma = frame.y.iter().map(|&y| u64::from(y)).sum::<u64>() / frame.y.len().max(1) as u64;
                if luma > DARK {
                    return Ok(Some(frame));
                }
                first.get_or_insert(frame);
            }
            ClipRead::Sample(_) | ClipRead::Skipped => {}
            ClipRead::End => break,
        }
    }
    Ok(first)
}

/// One decoded piece of a clip, in presentation order per stream.
pub enum ClipSample {
    Video { at: Duration, frame: DecodedFrame },
    /// Interleaved stereo f32 at 48 kHz.
    Audio { at: Duration, pcm: Vec<f32> },
}

/// What one read step of a [`ClipReader`] gave. A step decodes at most one picture or
/// block of sound, so the caller can check for a seek or stop in between.
pub enum ClipRead {
    Sample(ClipSample),
    /// Nothing to show yet (getting from a keyframe to the position seeked to).
    Skipped,
    /// No more of this stream.
    End,
}

/// Pull decoder for one file. Use it on one thread.
pub struct ClipReader {
    #[cfg(windows)]
    pub(crate) inner: crate::win::clip::Reader,
}

impl ClipReader {
    /// Frames are scaled down to fit `max_side`, keeping the aspect ratio, with even
    /// dimensions. Decodes on the GPU when possible.
    pub fn open(path: &Path, max_side: u32) -> Result<Self> {
        Self::open_with(path, max_side, true)
    }

    pub(crate) fn open_with(path: &Path, max_side: u32, gpu: bool) -> Result<Self> {
        let container = Container::of_file(path)?;
        #[cfg(windows)]
        {
            Ok(Self { inner: crate::win::clip::Reader::open(path, container, max_side, gpu)? })
        }
        #[cfg(not(windows))]
        {
            let _ = (container, max_side, gpu);
            bail!("Videos can't be played on this platform yet")
        }
    }

    pub fn info(&self) -> ClipInfo {
        #[cfg(windows)]
        {
            self.inner.info()
        }
        #[cfg(not(windows))]
        unreachable!("no reader exists on this platform")
    }

    /// Next sample of either stream; `None` at the end. Takes the stream that is
    /// behind, so samples come out roughly in order of time.
    pub fn next(&mut self) -> Result<Option<ClipSample>> {
        #[cfg(windows)]
        loop {
            let read = match self.inner.behind() {
                Some(crate::win::clip::Track::Video) => self.inner.read_video()?,
                Some(crate::win::clip::Track::Audio) => self.inner.read_audio()?,
                None => return Ok(None),
            };
            if let ClipRead::Sample(s) = read {
                return Ok(Some(s));
            }
        }
        #[cfg(not(windows))]
        Ok(None)
    }

    /// Next picture, regardless of how far the sound is.
    pub fn read_video(&mut self) -> Result<ClipRead> {
        #[cfg(windows)]
        {
            self.inner.read_video()
        }
        #[cfg(not(windows))]
        Ok(ClipRead::End)
    }

    /// Next block of sound, regardless of how far the pictures are.
    pub fn read_audio(&mut self) -> Result<ClipRead> {
        #[cfg(windows)]
        {
            self.inner.read_audio()
        }
        #[cfg(not(windows))]
        Ok(ClipRead::End)
    }

    /// Continue from `to`: the next picture is the one on screen at that time, and sound
    /// starts right there.
    pub fn seek(&mut self, to: Duration) -> Result<()> {
        #[cfg(windows)]
        {
            self.inner.seek(to)
        }
        #[cfg(not(windows))]
        {
            let _ = to;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containers_are_recognized_by_content() {
        let ftyp = |brand: &[u8; 4]| [&[0, 0, 0, 0x20], b"ftyp".as_slice(), brand, &[0; 20]].concat();
        assert_eq!(Container::of(&ftyp(b"isom")), Some(Container::Mp4));
        assert_eq!(Container::of(&ftyp(b"qt  ")), Some(Container::QuickTime));
        assert_eq!(Container::of(&ftyp(b"heic")), None);
        assert_eq!(Container::of(&ftyp(b"avif")), None);
        assert_eq!(Container::of(b"RIFF\x10\0\0\0AVI LIST"), Some(Container::Avi));
        assert_eq!(Container::of(b"RIFF\x10\0\0\0WAVEfmt "), None);
        assert_eq!(Container::of(b"\x1A\x45\xDF\xA3\x9F\x42\x82\x84webm"), Some(Container::WebM));
        assert_eq!(Container::of(b"\x1A\x45\xDF\xA3\x9F\x42\x82\x88matroska"), Some(Container::Matroska));
        // Playlists, text and nothing at all.
        for bad in [b"#EXTM3U\nhttp://example.com/".as_slice(), b"<asx version=\"3.0\">", b"", b"ftyp", b"MZ"] {
            assert_eq!(Container::of(bad), None, "{bad:?}");
        }
    }
}
