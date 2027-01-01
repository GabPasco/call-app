//! Audio pipeline: mic → resample to 48 kHz mono → (denoise) → Opus → packets,
//! and packets → jitter buffer → Opus decode (PLC on loss) → resample → speaker.
//!
//! In a group call every peer is decoded and buffered on its own and mixed for playback
//! ([`AudioEngine::push_peer_audio`]); the microphone is encoded once for everyone.
//!
//! Shared audio (the sound of a screen share) is a second, stereo stream:
//! [`ShareAudioCapture`] records it with WASAPI process loopback and encodes it, and
//! [`AudioEngine::push_share_audio`] plays the peer's, mixed with their voice.
//!
//! CONTRACT: the public API below is used by `call-app`. Keep every signature;
//! adding new items is fine.
//!
//! `AudioEngine` must be `Send` (the app stores it in a struct shared across
//! threads). cpal streams are not `Send` on every platform, so the engine should
//! own them on a dedicated thread and talk to it through channels/atomics.
//! cpal callbacks must stay real-time safe: no allocation, locks, or blocking.

use std::sync::atomic::Ordering;

use anyhow::Result;
pub use call_proto::AudioPacket;

pub mod clip;
mod codec;
mod convert;
mod denoise;
mod devices;
mod engine;
mod jitter;
#[cfg(windows)]
mod loopback;
mod mixer;
#[cfg(test)]
mod net_sim;
mod resample;
mod share;
mod sounds;
mod watch;

/// Ringtone, ringback and short UI cues (synthesized, no asset files), played on a
/// dedicated thread that opens an output stream only while something plays. See
/// [`SoundPlayer`].
pub use sounds::{Sound, SoundOutput, SoundPlayer, SoundRouter};

/// Bandwidth a running [`ShareAudioCapture`] uses on the wire, kbps: the Opus target
/// plus packet overhead (50 datagrams a second). Budget it out of the video bitrate.
pub const SHARE_AUDIO_KBPS: u32 = codec::SHARE_BITRATE as u32 / 1000 + 20;

/// Bandwidth voice uses on the wire while unmuted, kbps: the Opus target plus packet
/// overhead (50 datagrams a second). The app budgets screen sharing around it.
pub const VOICE_KBPS: u32 = codec::BITRATE as u32 / 1000 + 20;

/// Which devices to use. `None` means the system default.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioConfig {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// RNNoise noise suppression on the microphone.
    pub denoise: bool,
}

/// Live pipeline health, for the stats overlay.
#[derive(Debug, Clone, Default)]
pub struct AudioStats {
    /// Current playout delay held in the jitter buffer.
    pub jitter_buffer_ms: u32,
    /// Packets never received (concealed with Opus PLC).
    pub packets_lost: u64,
    /// Packets that arrived too late to play and were discarded.
    pub packets_late: u64,
}

/// Hardware format chosen when opening an audio device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: String,
    pub buffer_size: String,
}

/// Opened audio devices for a running [`AudioEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioEngineInfo {
    pub input: Option<AudioDeviceInfo>,
    pub output: AudioDeviceInfo,
}

/// Diagnostic counters for the peer's shared-audio playback stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShareAudioPlaybackStats {
    pub active: bool,
    pub jitter_buffered_ms: u32,
    pub jitter_target_ms: u32,
    pub packets_received: u64,
    pub bytes_received: u64,
    pub packets_lost: u64,
    pub packets_late: u64,
    pub packets_dropped: u64,
    pub resets: u64,
    pub fec_recovered: u64,
    pub plc_frames: u64,
    pub silence_frames: u64,
    pub compressed_frames: u64,
}

/// Extended audio pipeline diagnostics for call logging (all counters cumulative per engine).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioDiagnostics {
    /// Total playout delay (jitter buffer + speaker output ring), ms.
    pub jitter_buffer_ms: u32,
    /// Audio currently held in the voice jitter buffer, ms.
    pub jitter_buffered_ms: u32,
    /// Adaptive target delay of the voice jitter buffer, ms.
    pub jitter_target_ms: u32,
    /// Audio queued in the speaker output ring, ms.
    pub output_ring_ms: u32,
    /// Recent speaker callback period size, in frames.
    pub output_callback_frames: u32,
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub packets_received: u64,
    pub bytes_received: u64,
    pub packets_lost: u64,
    pub packets_late: u64,
    pub packets_dropped: u64,
    pub jitter_resets: u64,
    pub fec_recovered: u64,
    pub plc_frames: u64,
    pub silence_frames: u64,
    pub compressed_frames: u64,
    /// Input cpal callbacks that dropped samples because the capture ring was full.
    pub input_overruns: u64,
    /// Output cpal callbacks that filled silence because the playback ring ran dry.
    pub output_underruns: u64,
    /// Capture frames dropped when the worker fell behind `MAX_CAPTURE_BACKLOG`.
    pub capture_backlog_drops: u64,
    /// Incoming packets dropped because the worker's channel was full.
    pub incoming_queue_drops: u64,
    pub share: ShareAudioPlaybackStats,
}

/// Cumulative counters of a running [`ShareAudioCapture`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShareAudioStats {
    pub packets_sent: u64,
    pub bytes_sent: u64,
    /// Frames of synthetic silence padded during app silence.
    pub silence_padded_frames: u64,
    /// Frames dropped when the capture backlog exceeded its cap.
    pub backlog_drops: u64,
    /// Number of times the OS loopback stream had to be reopened after an error.
    pub reopens: u64,
}

/// Names of available input devices.
pub fn input_devices() -> Vec<String> {
    devices::list(true)
}

/// Names of available output devices.
pub fn output_devices() -> Vec<String> {
    devices::list(false)
}

/// The audio devices present, as last seen by the device watcher.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioDevices {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    /// Current system default devices (`None` if there is none).
    pub default_input: Option<String>,
    pub default_output: Option<String>,
}

/// Start watching for audio devices being plugged in, unplugged or made the system
/// default. Idempotent and non-blocking; the other device functions start it too.
///
/// A long-lived `audio-devices` thread rescans on OS change notifications (Windows) or
/// every few seconds, and publishes a new snapshot only when something changed.
pub fn watch_audio_devices() {
    watch::start();
}

/// Latest device snapshot (cheap: an `Arc` clone, no enumeration). Empty until the first
/// scan finishes, i.e. while [`audio_devices_generation`] is 0.
pub fn audio_devices() -> std::sync::Arc<AudioDevices> {
    watch::snapshot()
}

/// 0 until the first scan finishes, then incremented whenever the device snapshot
/// changes. A single atomic load: fine to poll every frame.
pub fn audio_devices_generation() -> u64 {
    watch::generation()
}

/// Ask the watcher to rescan now (non-blocking), e.g. from a "Refresh" button.
pub fn refresh_audio_devices() {
    watch::refresh();
}

/// Call `f` (from the watcher thread) whenever the device snapshot changes, e.g. to
/// request a UI repaint. `f` must be cheap and must not block.
pub fn on_audio_devices_changed(f: impl Fn() + Send + Sync + 'static) {
    watch::subscribe(Box::new(f));
}

/// Whether an engine running with `configured` (`None` = system default) on `opened`
/// (`None` = could not open one) should be restarted to match the devices now present:
/// the configured device came back, the system default moved, or a missing device appeared.
fn device_mismatch(
    configured: Option<&str>,
    opened: Option<&str>,
    present: &[String],
    default: Option<&str>,
) -> bool {
    match configured {
        Some(want) => opened != Some(want) && present.iter().any(|d| d == want),
        None => default.is_some() && opened != default,
    }
}

/// A running two-way audio pipeline. Dropping it stops capture and playback.
pub struct AudioEngine {
    inner: engine::Running,
}

impl AudioEngine {
    /// Open the devices and start. `on_packet` is called from a worker thread
    /// (not the cpal callback) for every encoded 20 ms frame; the app forwards it
    /// to the network. While muted, no packets are produced.
    ///
    /// Fails if the output device can't be opened. If the input device fails, the
    /// engine runs playback-only (see [`AudioEngine::has_input`]).
    pub fn start(
        config: AudioConfig,
        on_packet: Box<dyn FnMut(AudioPacket) + Send>,
    ) -> Result<Self> {
        Ok(Self {
            inner: engine::start(config, on_packet)?,
        })
    }

    /// Feed a packet received from the network, in a call with one peer (peer 0 of
    /// [`AudioEngine::push_peer_audio`]). Non-blocking; any thread.
    pub fn push_incoming(&self, pkt: AudioPacket) {
        self.push_peer_audio(0, pkt);
    }

    /// Feed a voice packet from `peer`, any id the caller keeps for that person. Peers are
    /// buffered and decoded separately and mixed for playback; a new one starts playing
    /// with its first packet. Non-blocking; any thread.
    pub fn push_peer_audio(&self, peer: u64, pkt: AudioPacket) {
        self.inner.push_peer(peer, pkt);
    }

    /// `peer` left: forget its playback state and volume. Its losses stay counted.
    pub fn remove_peer(&self, peer: u64) {
        self.inner.remove_peer(peer);
    }

    /// Playback gain of one peer, 0.0 (muted for us) to 2.0, on top of the output volume.
    /// May be set before their first packet.
    pub fn set_peer_volume(&self, peer: u64, volume: f32) {
        let v = if volume.is_finite() {
            volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.inner.set_peer_volume(peer, v);
    }

    /// Recent peak level of each peer's voice, 0.0 to 1.0, ordered by peer. Measured before
    /// their volume is applied, so it shows who is talking even when turned down.
    pub fn peer_levels(&self) -> Vec<(u64, f32)> {
        self.inner.peer_levels()
    }

    pub fn set_muted(&self, muted: bool) {
        self.inner.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_denoise(&self, on: bool) {
        self.inner.shared.denoise.store(on, Ordering::Relaxed);
    }

    /// Playback gain, 0.0 to 2.0 (1.0 = unchanged).
    pub fn set_output_volume(&self, volume: f32) {
        let v = if volume.is_finite() {
            volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.inner.shared.volume.store(v);
    }

    /// Recent microphone peak level, 0.0 to 1.0 (shown even while muted so the user can test their mic).
    pub fn input_level(&self) -> f32 {
        self.inner.shared.input_level.load()
    }

    /// Recent playback peak level, 0.0 to 1.0.
    pub fn output_level(&self) -> f32 {
        self.inner.shared.output_level.load()
    }

    pub fn stats(&self) -> AudioStats {
        let s = &self.inner.shared;
        AudioStats {
            jitter_buffer_ms: s.jitter_ms.load(Ordering::Relaxed),
            packets_lost: s.lost.load(Ordering::Relaxed),
            packets_late: s.late.load(Ordering::Relaxed),
        }
    }

    /// Detailed pipeline counters for call diagnostic logging.
    pub fn diagnostics(&self) -> AudioDiagnostics {
        self.inner.diagnostics()
    }

    /// Opened input/output device names and negotiated stream parameters.
    pub fn device_info(&self) -> &AudioEngineInfo {
        &self.inner.info
    }

    /// False if the microphone could not be opened and the engine is playback-only.
    pub fn has_input(&self) -> bool {
        self.inner.has_input
    }

    /// True once a stream reported its device gone or invalidated (unplugged, the system
    /// default switched, the audio service restarted). The engine stays broken or bound to
    /// the old device until restarted. One atomic load.
    pub fn device_lost(&self) -> bool {
        self.inner.shared.device_lost.load(Ordering::Acquire)
    }

    /// True if the engine should be restarted (same [`AudioConfig`]) to follow the
    /// devices: a stream reported its device gone or invalidated (unplugged, or the
    /// system default switched), or `devices` shows that the configured device is back,
    /// the system default moved, or a microphone appeared for a playback-only engine.
    /// Cheap; the owner calls it on a timer and when the device generation changes.
    pub fn needs_restart(&self, devices: &AudioDevices) -> bool {
        if self.device_lost() {
            return true;
        }
        let cfg = &self.inner.devices;
        let info = &self.inner.info;
        // An empty snapshot means "not scanned yet", not "everything unplugged".
        let out = !devices.outputs.is_empty()
            && device_mismatch(
                cfg.output_device.as_deref(),
                Some(info.output.name.as_str()),
                &devices.outputs,
                devices.default_output.as_deref(),
            );
        let inp = !devices.inputs.is_empty()
            && device_mismatch(
                cfg.input_device.as_deref(),
                info.input.as_ref().map(|i| i.name.as_str()),
                &devices.inputs,
                devices.default_input.as_deref(),
            );
        out || inp
    }

    /// Feed a packet of the peer's shared audio (from [`ShareAudioCapture`] on their
    /// side). It is mixed into playback with its own jitter buffer. Non-blocking; any thread.
    pub fn push_share_audio(&self, pkt: AudioPacket) {
        self.inner.push_share(pkt);
    }

    /// The peer's shared audio stopped, or a new share starts: drop its playback state.
    /// (Playback also winds down on its own a few seconds after the last packet.)
    pub fn end_share_audio(&self) {
        self.inner.end_share();
    }

    /// Gain of the peer's shared audio, 0.0 to 2.0, applied on top of the output volume.
    pub fn set_share_volume(&self, volume: f32) {
        let v = if volume.is_finite() {
            volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.inner.shared.share_volume.store(v);
    }
}

/// Whose sound a [`ShareAudioCapture`] records. Ids are OS process ids; the process's
/// children are included too (browsers play sound from a child process).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareAudioTarget {
    /// Only this process tree: for sharing one window.
    Process(u32),
    /// Everything except this process tree: for sharing a whole screen, excluding our
    /// own process so the call's playback (the peer's voice) is not sent back.
    AllExcept(u32),
}

/// Records what a process plays (WASAPI process loopback, Windows 10 build 20348+ or
/// Windows 11) and encodes it as 20 ms, 48 kHz stereo Opus frames at about
/// [`SHARE_AUDIO_KBPS`]. Silence keeps flowing as tiny packets so the stream stays
/// continuous. Dropping it stops capture.
pub struct ShareAudioCapture {
    inner: share::Running,
}

impl ShareAudioCapture {
    /// Start capturing. `on_packet` is called from a capture thread for every frame;
    /// the app sends it with `Call::send_share_audio`. Seq starts at a random value.
    ///
    /// Fails on other platforms and on Windows versions without process loopback.
    pub fn start(
        target: ShareAudioTarget,
        on_packet: Box<dyn FnMut(AudioPacket) + Send>,
    ) -> Result<Self> {
        Ok(Self {
            inner: share::start(target, on_packet)?,
        })
    }

    /// Cumulative capture/encode counters.
    pub fn stats(&self) -> ShareAudioStats {
        self.inner.stats()
    }

    /// Stop capture. Also happens on drop.
    pub fn stop(&mut self) {
        self.inner.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<AudioEngine>();
        assert_send::<ShareAudioCapture>();
        assert_send::<SoundPlayer>();
    }

    #[test]
    fn device_mismatch_follows_configured_and_default_devices() {
        let present = vec!["Speakers".to_string(), "Headset".to_string()];
        // Configured device in use: nothing to do.
        assert!(!device_mismatch(Some("Headset"), Some("Headset"), &present, Some("Speakers")));
        // Configured device was missing at start (fell back), now plugged in: switch.
        assert!(device_mismatch(Some("Headset"), Some("Speakers"), &present, Some("Speakers")));
        // Configured device still missing: stay on the fallback.
        assert!(!device_mismatch(Some("USB"), Some("Speakers"), &present, Some("Speakers")));
        // System default followed.
        assert!(!device_mismatch(None, Some("Speakers"), &present, Some("Speakers")));
        assert!(device_mismatch(None, Some("Speakers"), &present, Some("Headset")));
        // No default device at all: keep whatever runs.
        assert!(!device_mismatch(None, Some("Speakers"), &present, None));
        // No microphone at start, one appeared.
        assert!(device_mismatch(None, None, &present, Some("Headset")));
        assert!(device_mismatch(Some("Headset"), None, &present, None));
    }
}
