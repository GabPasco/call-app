//! Wire protocol for call-app.
//!
//! One QUIC connection per call carries three kinds of traffic:
//! * **Control**: one bidirectional stream of length-prefixed postcard [`Control`] messages.
//! * **Audio**: unreliable QUIC datagrams, one [`AudioPacket`] (one Opus frame) each.
//!   The first byte tells the [`AudioStream`]: the microphone, or the audio of a screen share.
//! * **Video**: one unidirectional QUIC stream per [`EncodedFrame`]; stale frames are reset.
//!   Each frame says which [`VideoCodec`] it is in; each side announces the codecs it can
//!   decode with [`Control::VideoDecoders`].

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// ALPN identifying this protocol on the iroh endpoint.
pub const ALPN: &[u8] = b"call-app/1";
/// Bumped on any incompatible wire change. Sent in [`Control::Hello`].
pub const PROTOCOL_VERSION: u16 = 3;

/// All audio runs at 48 kHz: voice is mono, shared audio is stereo.
pub const SAMPLE_RATE: u32 = 48_000;
/// 20 ms Opus frames.
pub const FRAME_MS: u32 = 20;
/// Samples per channel in one frame (960).
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE * FRAME_MS / 1000) as usize;

/// Largest control message accepted, to bound memory on a malicious peer.
pub const MAX_CONTROL_LEN: usize = 64 * 1024;
/// Largest encoded video frame accepted (a 4K keyframe fits comfortably).
pub const MAX_VIDEO_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Messages on the control stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Control {
    /// First message from each side. The caller sends it right after connecting;
    /// the callee replies with its own `Hello` to accept, or [`Control::Decline`].
    Hello { version: u16, display_name: String },
    /// The callee rejected the call (or the version is incompatible).
    Decline { reason: String },
    /// The sender started sharing its screen at this encoded resolution. With `audio`,
    /// the share's sound follows as [`AudioStream::Share`] datagrams (a new stream each
    /// time, so the receiver should reset its shared-audio playback).
    ScreenShareStarted { width: u32, height: u32, fps: u32, audio: bool },
    ScreenShareStopped,
    /// The receiver lost video frames and needs a keyframe to recover.
    RequestKeyframe,
    Muted(bool),
    /// Application-level RTT probe; reply with `Pong` carrying the same value.
    Ping(u64),
    Pong(u64),
    /// Polite hang-up before closing the connection.
    Bye,
    /// The video codecs the sender of this message can decode, best first. Sent by both
    /// sides once the call is established; until it arrives, assume only H.264.
    VideoDecoders(Vec<VideoCodec>),
}

/// A video compression format. Every receiver can decode H.264.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    /// Best compression first: the order a sender prefers.
    pub const PREFERENCE: [VideoCodec; 3] = [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264];

    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
            VideoCodec::Av1 => "AV1",
        }
    }

    fn to_bits(self) -> u8 {
        match self {
            VideoCodec::H264 => 0,
            VideoCodec::Hevc => 1,
            VideoCodec::Av1 => 2,
        }
    }

    fn from_bits(bits: u8) -> Result<Self> {
        Ok(match bits {
            0 => VideoCodec::H264,
            1 => VideoCodec::Hevc,
            2 => VideoCodec::Av1,
            other => bail!("unknown video codec {other}"),
        })
    }

    /// The best codec in `PREFERENCE` order that both `ours` (encoders) and `theirs`
    /// (the peer's decoders) have. H.264 when they share nothing better.
    pub fn best_common(ours: &[VideoCodec], theirs: &[VideoCodec]) -> VideoCodec {
        Self::PREFERENCE
            .into_iter()
            .find(|c| ours.contains(c) && theirs.contains(c))
            .unwrap_or(VideoCodec::H264)
    }
}

impl Control {
    /// Serialize with a 4-byte big-endian length prefix, ready to write to the stream.
    pub fn encode(&self) -> Vec<u8> {
        let body = postcard::to_stdvec(self).expect("Control always serializes");
        let mut out = Vec::with_capacity(4 + body.len());
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
        out
    }

    /// Parse the length prefix read from the stream. Rejects oversized messages.
    pub fn decode_len(prefix: [u8; 4]) -> Result<usize> {
        let len = u32::from_be_bytes(prefix) as usize;
        ensure!(len <= MAX_CONTROL_LEN, "control message too large: {len} bytes");
        Ok(len)
    }

    /// Deserialize a message body (without the length prefix).
    pub fn decode(body: &[u8]) -> Result<Self> {
        postcard::from_bytes(body).context("invalid control message")
    }
}

const AUDIO_KIND: u8 = 0x01;
const SHARE_AUDIO_KIND: u8 = 0x02;
const AUDIO_HEADER_LEN: usize = 1 + 2 + 4;

/// Which audio stream a datagram belongs to. Each has its own seq/timestamp space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioStream {
    /// The microphone: mono Opus, kind byte 1.
    Voice,
    /// The sound of a screen share: stereo Opus, kind byte 2.
    Share,
}

impl AudioStream {
    fn kind(self) -> u8 {
        match self {
            AudioStream::Voice => AUDIO_KIND,
            AudioStream::Share => SHARE_AUDIO_KIND,
        }
    }
}

/// One Opus frame sent as a datagram.
/// Wire layout: `[kind: u8][seq: u16 BE][timestamp: u32 BE][opus bytes…]`, where kind is
/// 1 for voice and 2 for shared audio (see [`AudioStream`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    /// Increments by one per frame; wraps.
    pub seq: u16,
    /// Capture time in samples at [`SAMPLE_RATE`]; increments by [`FRAME_SAMPLES`] per frame.
    pub timestamp: u32,
    /// Opus payload.
    pub data: Vec<u8>,
}

impl AudioPacket {
    /// Serialize as a voice datagram.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.to_datagram(AudioStream::Voice)
    }

    /// Serialize as a datagram of the given stream.
    pub fn to_datagram(&self, stream: AudioStream) -> Vec<u8> {
        let mut out = Vec::with_capacity(AUDIO_HEADER_LEN + self.data.len());
        out.push(stream.kind());
        out.extend_from_slice(&self.seq.to_be_bytes());
        out.extend_from_slice(&self.timestamp.to_be_bytes());
        out.extend_from_slice(&self.data);
        out
    }

    /// Parse a voice datagram; any other kind is an error.
    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        match Self::parse_datagram(b)? {
            (AudioStream::Voice, pkt) => Ok(pkt),
            (stream, _) => bail!("expected a voice datagram, got {stream:?}"),
        }
    }

    /// Parse a datagram of any audio stream.
    pub fn parse_datagram(b: &[u8]) -> Result<(AudioStream, Self)> {
        ensure!(b.len() >= AUDIO_HEADER_LEN, "audio datagram too short");
        let stream = match b[0] {
            AUDIO_KIND => AudioStream::Voice,
            SHARE_AUDIO_KIND => AudioStream::Share,
            other => bail!("unknown datagram kind {other}"),
        };
        let pkt = Self {
            seq: u16::from_be_bytes([b[1], b[2]]),
            timestamp: u32::from_be_bytes([b[3], b[4], b[5], b[6]]),
            data: b[AUDIO_HEADER_LEN..].to_vec(),
        };
        Ok((stream, pkt))
    }
}

const VIDEO_HEADER_LEN: usize = 4 + 4 + 1;
const FLAG_KEYFRAME: u8 = 0b1;
/// Flags bits 1-3 hold the codec.
const CODEC_SHIFT: u8 = 1;
const CODEC_MASK: u8 = 0b111;

/// One encoded access unit (H.264/HEVC Annex B, or AV1 OBUs), sent on its own
/// unidirectional stream.
/// Wire layout: `[frame_id: u32 BE][timestamp_ms: u32 BE][flags: u8][bitstream…]`, where
/// flags bit 0 is the keyframe flag and bits 1-3 the [`VideoCodec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    /// Increments by one per encoded frame; a gap means a frame was lost or dropped.
    pub frame_id: u32,
    /// Capture time in milliseconds since the share started.
    pub timestamp_ms: u32,
    /// True for IDR frames, which the decoder can start from.
    pub keyframe: bool,
    pub codec: VideoCodec,
    pub data: Vec<u8>,
}

impl EncodedFrame {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(VIDEO_HEADER_LEN + self.data.len());
        out.extend_from_slice(&self.frame_id.to_be_bytes());
        out.extend_from_slice(&self.timestamp_ms.to_be_bytes());
        let keyframe = if self.keyframe { FLAG_KEYFRAME } else { 0 };
        out.push(keyframe | (self.codec.to_bits() << CODEC_SHIFT));
        out.extend_from_slice(&self.data);
        out
    }

    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        ensure!(b.len() >= VIDEO_HEADER_LEN, "video frame too short");
        ensure!(b.len() <= MAX_VIDEO_FRAME_LEN, "video frame too large");
        Ok(Self {
            frame_id: u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
            timestamp_ms: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
            keyframe: b[8] & FLAG_KEYFRAME != 0,
            codec: VideoCodec::from_bits((b[8] >> CODEC_SHIFT) & CODEC_MASK)?,
            data: b[VIDEO_HEADER_LEN..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_roundtrip() {
        let msgs = [
            Control::Hello { version: PROTOCOL_VERSION, display_name: "Gabriel".into() },
            Control::Decline { reason: "busy".into() },
            Control::ScreenShareStarted { width: 1920, height: 1080, fps: 30, audio: true },
            Control::ScreenShareStopped,
            Control::RequestKeyframe,
            Control::Muted(true),
            Control::Ping(42),
            Control::Pong(42),
            Control::Bye,
            Control::VideoDecoders(vec![VideoCodec::Av1, VideoCodec::H264]),
        ];
        for m in msgs {
            let enc = m.encode();
            let len = Control::decode_len(enc[..4].try_into().unwrap()).unwrap();
            assert_eq!(len, enc.len() - 4);
            assert_eq!(Control::decode(&enc[4..]).unwrap(), m);
        }
    }

    #[test]
    fn control_rejects_oversized() {
        assert!(Control::decode_len((MAX_CONTROL_LEN as u32 + 1).to_be_bytes()).is_err());
    }

    #[test]
    fn audio_roundtrip() {
        let p = AudioPacket { seq: 65535, timestamp: 123_456, data: vec![1, 2, 3] };
        assert_eq!(AudioPacket::from_bytes(&p.to_bytes()).unwrap(), p);
        assert!(AudioPacket::from_bytes(&[1, 0]).is_err());
        assert!(AudioPacket::from_bytes(&[9, 0, 0, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn audio_streams_are_told_apart() {
        let p = AudioPacket { seq: 7, timestamp: 960, data: vec![4, 5] };
        for stream in [AudioStream::Voice, AudioStream::Share] {
            assert_eq!(AudioPacket::parse_datagram(&p.to_datagram(stream)).unwrap(), (stream, p.clone()));
        }
        assert_eq!(p.to_bytes(), p.to_datagram(AudioStream::Voice));
        // A voice-only parser never mistakes shared audio for the microphone.
        assert!(AudioPacket::from_bytes(&p.to_datagram(AudioStream::Share)).is_err());
        assert!(AudioPacket::parse_datagram(&[3, 0, 0, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn video_roundtrip() {
        for keyframe in [true, false] {
            for codec in VideoCodec::PREFERENCE {
                let f = EncodedFrame { frame_id: 7, timestamp_ms: 99, keyframe, codec, data: vec![0, 0, 0, 1, 0x65] };
                assert_eq!(EncodedFrame::from_bytes(&f.to_bytes()).unwrap(), f);
            }
        }
        // Frames from before codecs were signalled (flags 0 or 1) are H.264.
        assert_eq!(EncodedFrame::from_bytes(&[0, 0, 0, 1, 0, 0, 0, 0, 1]).unwrap().codec, VideoCodec::H264);
        assert!(EncodedFrame::from_bytes(&[0, 0, 0, 1, 0, 0, 0, 0, 0b1110]).is_err());
        assert!(EncodedFrame::from_bytes(&[0; 3]).is_err());
    }

    #[test]
    fn codec_choice() {
        use VideoCodec::*;
        assert_eq!(VideoCodec::best_common(&[H264, Hevc, Av1], &[H264, Hevc]), Hevc);
        assert_eq!(VideoCodec::best_common(&[H264, Av1], &[Av1, H264]), Av1);
        assert_eq!(VideoCodec::best_common(&[H264], &[Av1]), H264);
        assert_eq!(VideoCodec::best_common(&[], &[]), H264);
    }

    #[test]
    fn frame_constants() {
        assert_eq!(FRAME_SAMPLES, 960);
    }
}
