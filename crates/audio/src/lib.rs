//! Audio pipeline: mic → resample to 48 kHz mono → (denoise) → Opus → packets,
//! and packets → jitter buffer → Opus decode (PLC on loss) → resample → speaker.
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

mod codec;
mod convert;
mod denoise;
mod devices;
mod engine;
mod jitter;
mod resample;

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

/// Names of available input devices.
pub fn input_devices() -> Vec<String> {
    devices::list(true)
}

/// Names of available output devices.
pub fn output_devices() -> Vec<String> {
    devices::list(false)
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

    /// Feed a packet received from the network. Non-blocking; any thread.
    pub fn push_incoming(&self, pkt: AudioPacket) {
        self.inner.push_incoming(pkt);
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

    /// False if the microphone could not be opened and the engine is playback-only.
    pub fn has_input(&self) -> bool {
        self.inner.has_input
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<AudioEngine>();
    }
}
