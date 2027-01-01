//! Wire protocol for call-app.
//!
//! One QUIC connection per pair of people in a call carries three kinds of traffic (a
//! group call is a full mesh: everyone has one connection to everyone else):
//! * **Control**: one bidirectional stream of length-prefixed postcard [`Control`] messages.
//! * **Audio**: unreliable QUIC datagrams, one [`AudioPacket`] (one Opus frame) each.
//!   The first byte tells the [`AudioStream`]: the microphone, or the audio of a screen share.
//! * **Video**: one unidirectional QUIC stream per [`EncodedFrame`]; stale frames are reset.
//!   Each frame says which [`VideoCodec`] it is in; each side announces the codecs it can
//!   decode with [`Control::VideoDecoders`].

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub mod chat;

/// ALPN identifying this protocol on the iroh endpoint.
pub const ALPN: &[u8] = b"call-app/1";
/// Bumped on any incompatible wire change. Sent in [`Control::Hello`].
pub const PROTOCOL_VERSION: u16 = 4;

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

/// Identifies one call ("room"). Random, made by whoever answers the first call; knowing
/// it is what lets a peer join the mesh without being asked for again.
pub type RoomId = [u8; 16];

/// Most people in one call, ourselves included.
pub const MAX_ROOM_SIZE: usize = 8;
/// Most members a [`Control::Roster`] may list; receivers ignore the rest.
pub const MAX_ROSTER_MEMBERS: usize = MAX_ROOM_SIZE;

/// One person in a call, as listed in a [`Control::Roster`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerMember {
    /// The peer's endpoint id.
    pub id: String,
    /// A ticket to reach them with, when the sender knows one.
    pub ticket: Option<String>,
    pub display_name: String,
}

/// Messages on the control stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Control {
    /// First message from each side. The caller sends it right after connecting;
    /// the callee replies with its own `Hello` to accept, or [`Control::Decline`].
    /// `version` and `display_name` stay first, so every version can read them and
    /// decline an incompatible peer politely.
    Hello {
        version: u16,
        display_name: String,
        /// The call the sender is in. `None` when calling from outside any call; the
        /// callee's reply then names the room both are in from now on.
        room_id: Option<RoomId>,
        /// The sender's own ticket, so others in the room can be told how to reach it.
        ticket: Option<String>,
        /// The sender takes the receiver to be in this room already: it is connecting a
        /// newcomer to the mesh, or restoring a dropped connection. Someone who left the
        /// room since then declines instead of ringing.
        rejoin: bool,
        /// Names of the other people already in the sender's room, to show on the
        /// incoming-call screen.
        room_peers: Vec<String>,
    },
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
    /// Everyone the sender has in the room, itself included. The receiver connects to
    /// whoever it doesn't know yet.
    Roster { room_id: RoomId, members: Vec<PeerMember> },
    /// Whether the sender of this message wants the receiver's screen share. Video and
    /// shared audio go only to peers that asked for them.
    WatchShare(bool),
}

/// [`Control::Hello`] as sent before protocol 4, which had only these fields.
#[derive(Deserialize)]
enum LegacyControl {
    Hello { version: u16, display_name: String },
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

    /// The best codec in `PREFERENCE` order that `ours` (encoders) and every one of
    /// `peers` (their decoders) have. H.264 when there is nothing better; with no peers,
    /// our best encoder.
    pub fn best_common_all(ours: &[VideoCodec], peers: &[&[VideoCodec]]) -> VideoCodec {
        Self::PREFERENCE
            .into_iter()
            .find(|c| ours.contains(c) && peers.iter().all(|p| p.contains(c)))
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

    /// Deserialize a message body (without the length prefix). The shorter `Hello` of
    /// other versions is understood too, so they can be told they are incompatible.
    pub fn decode(body: &[u8]) -> Result<Self> {
        match postcard::from_bytes(body) {
            Ok(msg) => Ok(msg),
            Err(e) => match postcard::from_bytes(body) {
                Ok(LegacyControl::Hello { version, display_name }) if version != PROTOCOL_VERSION => {
                    Ok(Control::hello(version, display_name))
                }
                _ => Err(e).context("invalid control message"),
            },
        }
    }

    /// A `Hello` from outside any room.
    pub fn hello(version: u16, display_name: String) -> Self {
        Control::Hello {
            version,
            display_name,
            room_id: None,
            ticket: None,
            rejoin: false,
            room_peers: Vec::new(),
        }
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
            Control::hello(PROTOCOL_VERSION, "Gabriel".into()),
            Control::Hello {
                version: PROTOCOL_VERSION,
                display_name: "Gabriel".into(),
                room_id: Some([7; 16]),
                ticket: Some("endpointabc".into()),
                rejoin: true,
                room_peers: vec!["Bob".into(), "Carol".into()],
            },
            Control::Decline { reason: "busy".into() },
            Control::ScreenShareStarted { width: 1920, height: 1080, fps: 30, audio: true },
            Control::ScreenShareStopped,
            Control::RequestKeyframe,
            Control::Muted(true),
            Control::Ping(42),
            Control::Pong(42),
            Control::Bye,
            Control::VideoDecoders(vec![VideoCodec::Av1, VideoCodec::H264]),
            Control::Roster {
                room_id: [0xab; 16],
                members: vec![
                    PeerMember { id: "id1".into(), ticket: None, display_name: "Bob".into() },
                    PeerMember { id: "id2".into(), ticket: Some("t2".into()), display_name: "Zoë".into() },
                ],
            },
            Control::Roster { room_id: [0; 16], members: vec![] },
            Control::WatchShare(true),
            Control::WatchShare(false),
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
    fn a_full_roster_fits_in_one_control_message() {
        let member = PeerMember {
            id: "f".repeat(64),
            ticket: Some("t".repeat(2048)),
            display_name: "\u{1F600}".repeat(64),
        };
        let msg = Control::Roster { room_id: [1; 16], members: vec![member; MAX_ROSTER_MEMBERS] };
        let enc = msg.encode();
        assert!(Control::decode_len(enc[..4].try_into().unwrap()).is_ok());
        assert_eq!(Control::decode(&enc[4..]).unwrap(), msg);
    }

    #[test]
    fn hello_is_readable_across_versions() {
        /// The whole control enum a protocol 3 peer knows starts like this.
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        enum V3 {
            Hello { version: u16, display_name: String },
            Decline { reason: String },
        }
        // Their `Hello` reads as one from outside any room, with their version.
        let old = postcard::to_stdvec(&V3::Hello { version: 3, display_name: "Old".into() }).unwrap();
        assert_eq!(Control::decode(&old).unwrap(), Control::hello(3, "Old".into()));
        // They can read ours (the added fields trail) and our `Decline`.
        let ours = Control::Hello {
            version: PROTOCOL_VERSION,
            display_name: "New".into(),
            room_id: Some([9; 16]),
            ticket: Some("t".into()),
            rejoin: false,
            room_peers: vec!["Bob".into()],
        };
        assert_eq!(
            postcard::from_bytes::<V3>(&ours.encode()[4..]).unwrap(),
            V3::Hello { version: PROTOCOL_VERSION, display_name: "New".into() }
        );
        let no = Control::Decline { reason: "update".into() };
        assert_eq!(
            postcard::from_bytes::<V3>(&no.encode()[4..]).unwrap(),
            V3::Decline { reason: "update".into() }
        );
        // A cut-off `Hello` claiming the current version is not an old one: it's garbage.
        let cut = postcard::to_stdvec(&V3::Hello { version: PROTOCOL_VERSION, display_name: "X".into() }).unwrap();
        assert!(Control::decode(&cut).is_err());
        // A future version whose `Hello` changes fields after `display_name` still decodes
        // its version and name so we can decline it politely.
        #[derive(Serialize)]
        enum V5 {
            Hello { version: u16, display_name: String, extra: u64 },
        }
        let future = postcard::to_stdvec(&V5::Hello {
            version: PROTOCOL_VERSION + 1,
            display_name: "Future".into(),
            extra: 42,
        })
        .unwrap();
        assert_eq!(
            Control::decode(&future).unwrap(),
            Control::hello(PROTOCOL_VERSION + 1, "Future".into()),
        );
    }

    #[test]
    fn control_rejects_garbage() {
        assert!(Control::decode(&[]).is_err());
        assert!(Control::decode(&[0xff, 0xff]).is_err());
        let roster = Control::Roster {
            room_id: [1; 16],
            members: vec![PeerMember { id: "a".into(), ticket: None, display_name: "A".into() }],
        }
        .encode();
        for cut in 5..roster.len() {
            assert!(Control::decode(&roster[4..cut]).is_err(), "cut at {cut}");
        }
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
    fn codec_choice_for_a_group() {
        use VideoCodec::*;
        let all = |ours: &[VideoCodec], peers: &[&[VideoCodec]]| VideoCodec::best_common_all(ours, peers);
        // Everyone can decode it, in preference order whatever the lists' order.
        assert_eq!(all(&[H264, Hevc, Av1], &[&[H264, Av1, Hevc], &[Av1, H264]]), Av1);
        assert_eq!(all(&[H264, Hevc, Av1], &[&[Av1, Hevc, H264], &[Hevc, H264]]), Hevc);
        // One H.264-only viewer brings the share down to H.264.
        assert_eq!(all(&[H264, Hevc, Av1], &[&[Av1, Hevc, H264], &[H264]]), H264);
        assert_eq!(all(&[H264, Hevc, Av1], &[&[Av1], &[Hevc]]), H264);
        // Our own encoders limit it too.
        assert_eq!(all(&[H264, Hevc], &[&[Av1, Hevc, H264]]), Hevc);
        // Alone, the best we can encode; nothing known still means H.264.
        assert_eq!(all(&[H264, Hevc], &[]), Hevc);
        assert_eq!(all(&[], &[]), H264);
        assert_eq!(all(&[Av1, H264], &[&[]]), H264);
        // Matches the two-person choice.
        for peer in [&[H264][..], &[Hevc, H264], &[Av1, H264]] {
            assert_eq!(all(&[Av1, Hevc, H264], &[peer]), VideoCodec::best_common(&[Av1, Hevc, H264], peer));
        }
    }

    #[test]
    fn frame_constants() {
        assert_eq!(FRAME_SAMPLES, 960);
    }
}
