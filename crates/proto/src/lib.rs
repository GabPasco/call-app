//! Wire protocol for call-app.
//!
//! One QUIC connection per call carries three kinds of traffic:
//! * **Control**: one bidirectional stream of length-prefixed postcard [`Control`] messages.
//! * **Audio**: unreliable QUIC datagrams, one [`AudioPacket`] (one Opus frame) each.
//! * **Video**: one unidirectional QUIC stream per [`EncodedFrame`]; stale frames are reset.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// ALPN identifying this protocol on the iroh endpoint.
pub const ALPN: &[u8] = b"call-app/1";
/// Bumped on any incompatible wire change. Sent in [`Control::Hello`].
pub const PROTOCOL_VERSION: u16 = 1;

/// Audio is always mono 48 kHz internally.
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
    /// The sender started sharing its screen at this encoded resolution.
    ScreenShareStarted { width: u32, height: u32, fps: u32 },
    ScreenShareStopped,
    /// The receiver lost video frames and needs a keyframe to recover.
    RequestKeyframe,
    Muted(bool),
    /// Application-level RTT probe; reply with `Pong` carrying the same value.
    Ping(u64),
    Pong(u64),
    /// Polite hang-up before closing the connection.
    Bye,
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
const AUDIO_HEADER_LEN: usize = 1 + 2 + 4;

/// One Opus frame sent as a datagram.
/// Wire layout: `[kind: u8 = 1][seq: u16 BE][timestamp: u32 BE][opus bytes…]`.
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
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(AUDIO_HEADER_LEN + self.data.len());
        out.push(AUDIO_KIND);
        out.extend_from_slice(&self.seq.to_be_bytes());
        out.extend_from_slice(&self.timestamp.to_be_bytes());
        out.extend_from_slice(&self.data);
        out
    }

    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        ensure!(b.len() >= AUDIO_HEADER_LEN, "audio datagram too short");
        if b[0] != AUDIO_KIND {
            bail!("unknown datagram kind {}", b[0]);
        }
        Ok(Self {
            seq: u16::from_be_bytes([b[1], b[2]]),
            timestamp: u32::from_be_bytes([b[3], b[4], b[5], b[6]]),
            data: b[AUDIO_HEADER_LEN..].to_vec(),
        })
    }
}

const VIDEO_HEADER_LEN: usize = 4 + 4 + 1;
const FLAG_KEYFRAME: u8 = 0b1;

/// One encoded H.264 access unit (Annex B), sent on its own unidirectional stream.
/// Wire layout: `[frame_id: u32 BE][timestamp_ms: u32 BE][flags: u8][h264 bytes…]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    /// Increments by one per encoded frame; a gap means a frame was lost or dropped.
    pub frame_id: u32,
    /// Capture time in milliseconds since the share started.
    pub timestamp_ms: u32,
    /// True for IDR frames, which the decoder can start from.
    pub keyframe: bool,
    pub data: Vec<u8>,
}

impl EncodedFrame {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(VIDEO_HEADER_LEN + self.data.len());
        out.extend_from_slice(&self.frame_id.to_be_bytes());
        out.extend_from_slice(&self.timestamp_ms.to_be_bytes());
        out.push(if self.keyframe { FLAG_KEYFRAME } else { 0 });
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
            Control::ScreenShareStarted { width: 1920, height: 1080, fps: 30 },
            Control::ScreenShareStopped,
            Control::RequestKeyframe,
            Control::Muted(true),
            Control::Ping(42),
            Control::Pong(42),
            Control::Bye,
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
    fn video_roundtrip() {
        for keyframe in [true, false] {
            let f = EncodedFrame { frame_id: 7, timestamp_ms: 99, keyframe, data: vec![0, 0, 0, 1, 0x65] };
            assert_eq!(EncodedFrame::from_bytes(&f.to_bytes()).unwrap(), f);
        }
        assert!(EncodedFrame::from_bytes(&[0; 3]).is_err());
    }

    #[test]
    fn frame_constants() {
        assert_eq!(FRAME_SAMPLES, 960);
    }
}
