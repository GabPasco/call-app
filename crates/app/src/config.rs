//! Persistent settings: identity, contacts, device and share preferences.
//!
//! Stored as TOML in the platform config dir (`config.toml`, or
//! `config-<profile>.toml` when `--profile` is given). A missing file gives
//! defaults; a corrupt one is backed up and replaced by defaults.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// A saved friend: call them by id, no ticket needed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Contact {
    pub name: String,
    /// The peer's public id.
    pub id: String,
}

/// Maximum resolution offered for screen sharing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ShareResolution {
    #[serde(rename = "720p")]
    P720,
    #[default]
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "1440p")]
    P1440,
    #[serde(rename = "2160p")]
    P2160,
}

impl ShareResolution {
    pub const ALL: [ShareResolution; 4] = [Self::P720, Self::P1080, Self::P1440, Self::P2160];

    /// Bounding box the capture is scaled to fit in.
    pub fn max_size(self) -> (u32, u32) {
        match self {
            Self::P720 => (1280, 720),
            Self::P1080 => (1920, 1080),
            Self::P1440 => (2560, 1440),
            Self::P2160 => (3840, 2160),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::P720 => "720p",
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
            Self::P2160 => "4K",
        }
    }
}

/// Frame rates offered in settings. 60 fps is the most a share runs at
/// ([`call_video::HARDWARE_MAX_FPS`]).
pub const SHARE_FPS_CHOICES: [u32; 3] = [15, 30, 60];

/// Lowest and highest manual bitrate caps accepted for screen sharing (kbps), video
/// and its sound together. The highest is the share's slice of the call's hard cap
/// ([`call_net::MAX_SEND_KBPS`], 1.5 Mbps, what the relays carry) once voice and
/// QUIC packet overhead are set aside.
pub const SHARE_MIN_BITRATE_KBPS: u32 = 300;
pub const SHARE_MAX_BITRATE_KBPS: u32 = 1_300;

// Share + voice + ~8% packet overhead must fit under the transport cap, so the
// encoders, not the pacer, decide what gets dropped.
const _: () = assert!(
    SHARE_MAX_BITRATE_KBPS + call_audio::VOICE_KBPS + call_net::MAX_SEND_KBPS / 12
        <= call_net::MAX_SEND_KBPS
);

/// Bitrate ceiling choices offered in settings (`None` = automatic).
pub const SHARE_BITRATE_CHOICES: [Option<u32>; 5] = [
    None,
    Some(500),
    Some(750),
    Some(1_000),
    Some(SHARE_MAX_BITRATE_KBPS),
];

/// Tooltip for the bitrate setting: what the cap is and why.
pub fn share_bitrate_hint() -> String {
    format!(
        "Upper limit for screen-share bandwidth (video and its sound). Auto adapts to your \
         link. A call never sends more than {}, what relay servers carry, so a share gets \
         up to {}.",
        share_bitrate_label(Some(call_net::MAX_SEND_KBPS)),
        share_bitrate_label(Some(SHARE_MAX_BITRATE_KBPS)),
    )
}

/// Human-readable label for a bitrate cap choice.
pub fn share_bitrate_label(kbps: Option<u32>) -> String {
    match kbps {
        None => "Auto".into(),
        Some(k) if k >= 1000 && k.is_multiple_of(1000) => format!("{} Mbps", k / 1000),
        Some(k) if k >= 1000 => format!("{:.1} Mbps", k as f32 / 1000.0),
        Some(k) => format!("{k} kbps"),
    }
}

/// Preferred video codec for screen sharing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ShareCodec {
    /// Pick the best codec supported by both sides (AV1 → HEVC → H.264).
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "av1")]
    Av1,
    #[serde(rename = "hevc")]
    Hevc,
    #[serde(rename = "h264")]
    H264,
}

impl ShareCodec {
    pub const ALL: [ShareCodec; 4] = [Self::Auto, Self::Av1, Self::Hevc, Self::H264];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (best)",
            Self::Av1 => "AV1",
            Self::Hevc => "HEVC",
            Self::H264 => "H.264",
        }
    }

    pub fn video_codec(self) -> Option<call_video::VideoCodec> {
        match self {
            Self::Auto => None,
            Self::Av1 => Some(call_video::VideoCodec::Av1),
            Self::Hevc => Some(call_video::VideoCodec::Hevc),
            Self::H264 => Some(call_video::VideoCodec::H264),
        }
    }
}

/// Which GitHub releases the updater installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    /// Only stable releases (`v1.2.3`).
    #[default]
    Stable,
    /// Stable releases and pre-releases (`v1.2.3-beta.1`, etc.).
    Beta,
}

impl UpdateChannel {
    pub const ALL: [UpdateChannel; 2] = [Self::Stable, Self::Beta];

    pub fn label(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Beta => "Beta",
        }
    }
}

/// Light or dark interface, or whichever the OS uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    /// Follow the OS (and its changes while the app runs).
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub const ALL: [ThemeMode; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

/// Lenient: an unknown value (hand-edited, or from a newer version) falls back
/// to `System` instead of throwing the whole config away as corrupt.
impl<'de> Deserialize<'de> for ThemeMode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub display_name: String,
    /// The 32-byte node secret key, hex encoded. Generated on first launch.
    pub secret_key: Option<String>,
    pub contacts: Vec<Contact>,
    /// `None` = system default device.
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub denoise: bool,
    /// Playback gain, 0.0 to 2.0.
    pub output_volume: f32,
    /// Only contacts may call us, write to us or add us to chat groups. (People in a chat
    /// group with us can still write in that group.)
    pub only_contacts_can_call: bool,
    pub share_max_resolution: ShareResolution,
    pub share_fps: u32,
    /// Preferred video codec when sharing (`Auto` picks the best common codec).
    pub share_codec: ShareCodec,
    /// Optional ceiling for screen-share bitrate in kbps (`None` = automatic).
    pub share_max_bitrate_kbps: Option<u32>,
    /// Send the sound of the shared window or screen along with it.
    pub share_audio: bool,
    /// Gain of the sound the peer shares, 0.0 to 2.0 (on top of `output_volume`).
    pub share_volume: f32,
    /// Use still visuals instead of ripples and transitions.
    pub reduce_motion: bool,
    /// Light, dark, or follow the OS.
    pub theme: ThemeMode,
    /// Keep the app window floating above other windows.
    pub always_on_top: bool,
    /// Show the connection stats overlay during calls.
    pub show_stats: bool,
    /// Download and install new versions in the background.
    pub auto_update: bool,
    /// Release channel used when checking for updates.
    pub update_channel: UpdateChannel,
    /// Save lightweight JSONL diagnostic logs for each call.
    pub call_logging: bool,
    /// Start call-app hidden in the system tray when the user signs in.
    pub launch_at_startup: bool,
    /// Closing the window keeps the app running in the system tray.
    pub close_to_tray: bool,
    /// Play a ringtone when someone calls.
    pub ringtone_enabled: bool,
    /// Play sound effects: ringback while dialing, call connected/ended, screen share
    /// started/stopped, mute/deafen, connection lost/restored and new chat messages.
    pub sounds_enabled: bool,
    /// Hide call-app's window from our own monitor share while it shows the peer's
    /// screen, so they don't see their screen mirrored back.
    pub hide_self_from_share: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            display_name: default_display_name(),
            secret_key: None,
            contacts: Vec::new(),
            input_device: None,
            output_device: None,
            denoise: true,
            output_volume: 1.0,
            only_contacts_can_call: false,
            share_max_resolution: ShareResolution::default(),
            share_fps: 30,
            share_codec: ShareCodec::default(),
            share_max_bitrate_kbps: None,
            share_audio: true,
            share_volume: 1.0,
            reduce_motion: false,
            theme: ThemeMode::default(),
            always_on_top: false,
            show_stats: false,
            auto_update: true,
            update_channel: UpdateChannel::default(),
            call_logging: true,
            launch_at_startup: true,
            close_to_tray: true,
            ringtone_enabled: true,
            sounds_enabled: true,
            hide_self_from_share: true,
        }
    }
}

fn default_display_name() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Friend".to_string())
}

impl Config {
    /// Clamp values a hand-edited file may have out of range.
    pub fn sanitize(&mut self) {
        if !self.output_volume.is_finite() {
            self.output_volume = 1.0;
        }
        self.output_volume = self.output_volume.clamp(0.0, 2.0);
        if !self.share_volume.is_finite() {
            self.share_volume = 1.0;
        }
        self.share_volume = self.share_volume.clamp(0.0, 2.0);
        self.share_fps = self.share_fps.clamp(1, call_video::HARDWARE_MAX_FPS);
        if let Some(cap) = self.share_max_bitrate_kbps.as_mut() {
            *cap = (*cap).clamp(SHARE_MIN_BITRATE_KBPS, SHARE_MAX_BITRATE_KBPS);
        }
        self.display_name = self.display_name.trim().to_string();
        if self.display_name.is_empty() {
            self.display_name = default_display_name();
        }
        self.contacts.retain(|c| !c.id.trim().is_empty());
    }

    /// The decoded secret key, if present and valid.
    pub fn secret_key_bytes(&self) -> Option<[u8; 32]> {
        let hex = self.secret_key.as_deref()?;
        let bytes = hex_decode(hex.trim())?;
        bytes.try_into().ok()
    }

    pub fn set_secret_key(&mut self, key: &[u8; 32]) {
        self.secret_key = Some(hex_encode(key));
    }

    pub fn contact(&self, id: &str) -> Option<&Contact> {
        self.contacts.iter().find(|c| c.id == id)
    }

    pub fn is_contact(&self, id: &str) -> bool {
        self.contact(id).is_some()
    }

    /// Add or rename a contact. Returns true if something changed.
    pub fn upsert_contact(&mut self, name: &str, id: &str) -> bool {
        let name = name.trim();
        let name = if name.is_empty() { "Friend" } else { name };
        if let Some(c) = self.contacts.iter_mut().find(|c| c.id == id) {
            if c.name == name {
                return false;
            }
            c.name = name.to_string();
        } else {
            self.contacts.push(Contact {
                name: name.to_string(),
                id: id.to_string(),
            });
        }
        true
    }

    pub fn remove_contact(&mut self, id: &str) {
        self.contacts.retain(|c| c.id != id);
    }

    pub fn audio_config(&self) -> call_audio::AudioConfig {
        call_audio::AudioConfig {
            input_device: self.input_device.clone(),
            output_device: self.output_device.clone(),
            denoise: self.denoise,
        }
    }

    pub fn share_settings(&self) -> call_video::ShareSettings {
        let (max_width, max_height) = self.share_max_resolution.max_size();
        call_video::ShareSettings {
            max_width,
            max_height,
            fps: self.share_fps,
            ..Default::default()
        }
    }
}

/// Loads and saves one config file.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    /// The store for `profile` in the platform config dir.
    pub fn for_profile(profile: Option<&str>) -> Result<Self> {
        let dirs = directories::ProjectDirs::from("", "", "call-app")
            .context("could not determine the config directory")?;
        Ok(Self::at(dirs.config_dir().join(file_name(profile))))
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load the config. Missing → defaults. Unparseable → backed up, defaults.
    pub fn load(&self) -> Config {
        let text = match fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Config::default(),
            Err(e) => {
                tracing::warn!(
                    "could not read {}: {e}; using defaults",
                    self.path.display()
                );
                return Config::default();
            }
        };
        match toml::from_str::<Config>(&text) {
            Ok(mut cfg) => {
                cfg.sanitize();
                cfg
            }
            Err(e) => {
                let backup = self.path.with_extension("toml.corrupt");
                tracing::warn!(
                    "config {} is corrupt ({e}); backing it up to {} and using defaults",
                    self.path.display(),
                    backup.display()
                );
                if let Err(e) = fs::rename(&self.path, &backup) {
                    tracing::warn!("could not back up corrupt config: {e}");
                }
                Config::default()
            }
        }
    }

    /// Write atomically (temp file + rename).
    pub fn save(&self, cfg: &Config) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let text = toml::to_string_pretty(cfg).context("serializing config")?;
        let tmp = self.path.with_extension("toml.tmp");
        fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("replacing {}", self.path.display()))?;
        Ok(())
    }
}

fn file_name(profile: Option<&str>) -> String {
    match profile.map(sanitize_profile).filter(|p| !p.is_empty()) {
        Some(p) => format!("config-{p}.toml"),
        None => "config.toml".to_string(),
    }
}

/// Keep profile names safe to use in a file name.
pub(crate) fn sanitize_profile(p: &str) -> String {
    p.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> ConfigStore {
        let dir = std::env::temp_dir().join(format!("call-app-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        ConfigStore::at(dir.join("config.toml"))
    }

    #[test]
    fn missing_file_gives_defaults() {
        let store = temp_store("missing");
        let cfg = store.load();
        assert_eq!(cfg, Config::default());
        assert!(cfg.output_volume == 1.0 && cfg.share_fps == 30 && cfg.denoise);
        assert_eq!(cfg.update_channel, UpdateChannel::Stable);
        assert!(cfg.ringtone_enabled && cfg.sounds_enabled);
        assert_eq!(cfg.theme, ThemeMode::System);
    }

    #[test]
    fn roundtrip() {
        let store = temp_store("roundtrip");
        let mut cfg = Config {
            display_name: "Gabriel".into(),
            input_device: Some("Mic (USB)".into()),
            output_volume: 1.5,
            only_contacts_can_call: true,
            share_max_resolution: ShareResolution::P1440,
            share_fps: 15,
            share_codec: ShareCodec::Hevc,
            share_max_bitrate_kbps: Some(1_000),
            always_on_top: true,
            show_stats: true,
            update_channel: UpdateChannel::Beta,
            ringtone_enabled: false,
            sounds_enabled: false,
            hide_self_from_share: false,
            theme: ThemeMode::Dark,
            ..Default::default()
        };
        cfg.set_secret_key(&[7u8; 32]);
        cfg.upsert_contact("Bob", "abc123");
        store.save(&cfg).unwrap();
        let raw = fs::read_to_string(store.path()).unwrap();
        assert!(raw.contains("update_channel = \"beta\""));
        assert!(raw.contains("theme = \"dark\""));
        let loaded = store.load();
        assert_eq!(loaded, cfg);
        assert_eq!(loaded.secret_key_bytes(), Some([7u8; 32]));
        let _ = fs::remove_dir_all(store.path().parent().unwrap());
    }

    #[test]
    fn corrupt_file_is_backed_up() {
        let store = temp_store("corrupt");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), "display_name = [this is not toml").unwrap();
        let cfg = store.load();
        assert_eq!(cfg, Config::default());
        assert!(store.path().with_extension("toml.corrupt").exists());
        assert!(!store.path().exists());
        let _ = fs::remove_dir_all(store.path().parent().unwrap());
    }

    #[test]
    fn partial_file_fills_defaults_and_sanitizes() {
        let store = temp_store("partial");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(
            store.path(),
            "output_volume = 9.0\nshare_fps = 0\nshare_max_bitrate_kbps = 999999\n",
        )
        .unwrap();
        let cfg = store.load();
        assert_eq!(cfg.output_volume, 2.0);
        assert_eq!(cfg.share_fps, 1);
        assert_eq!(cfg.share_max_bitrate_kbps, Some(SHARE_MAX_BITRATE_KBPS));
        assert_eq!(cfg.share_codec, ShareCodec::Auto);
        assert!(cfg.denoise);
        // Configs saved before sound settings existed turn sounds on.
        assert!(cfg.ringtone_enabled && cfg.sounds_enabled);
        assert!(cfg.hide_self_from_share);
        // Configs saved before themes existed follow the OS.
        assert_eq!(cfg.theme, ThemeMode::System);
        let _ = fs::remove_dir_all(store.path().parent().unwrap());
    }

    #[test]
    fn theme_mode_parses_lowercase_and_tolerates_unknown_values() {
        let parse = |s: &str| toml::from_str::<Config>(s).unwrap().theme;
        assert_eq!(parse("theme = \"system\""), ThemeMode::System);
        assert_eq!(parse("theme = \"light\""), ThemeMode::Light);
        assert_eq!(parse("theme = \"dark\""), ThemeMode::Dark);
        assert_eq!(parse("theme = \"Dark\""), ThemeMode::Dark);
        assert_eq!(parse(""), ThemeMode::System);
        // An unknown value keeps the rest of the file instead of discarding it.
        let cfg = toml::from_str::<Config>("theme = \"sepia\"\nshare_fps = 15\n").unwrap();
        assert_eq!((cfg.theme, cfg.share_fps), (ThemeMode::System, 15));
        for mode in ThemeMode::ALL {
            let raw = toml::to_string(&Config { theme: mode, ..Default::default() }).unwrap();
            assert!(raw.contains(&format!("theme = \"{}\"", mode.label().to_lowercase())));
            assert_eq!(toml::from_str::<Config>(&raw).unwrap().theme, mode);
        }
    }

    #[test]
    fn old_high_share_settings_are_brought_under_the_cap() {
        let store = temp_store("old-share");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), "share_fps = 240\nshare_max_bitrate_kbps = 50000\n").unwrap();
        let cfg = store.load();
        assert_eq!(cfg.share_fps, 60);
        assert_eq!(cfg.share_max_bitrate_kbps, Some(SHARE_MAX_BITRATE_KBPS));
        let _ = fs::remove_dir_all(store.path().parent().unwrap());
    }

    #[test]
    fn bitrate_choices_fit_the_budget() {
        assert_eq!(*SHARE_FPS_CHOICES.last().unwrap(), call_video::HARDWARE_MAX_FPS);
        for kbps in SHARE_BITRATE_CHOICES.iter().flatten() {
            assert!((SHARE_MIN_BITRATE_KBPS..=SHARE_MAX_BITRATE_KBPS).contains(kbps));
        }
        assert_eq!(share_bitrate_label(Some(750)), "750 kbps");
        assert_eq!(share_bitrate_label(Some(1_000)), "1 Mbps");
        assert_eq!(share_bitrate_label(Some(SHARE_MAX_BITRATE_KBPS)), "1.3 Mbps");
        let hint = share_bitrate_hint();
        assert!(hint.contains("1.5 Mbps") && hint.contains("1.3 Mbps"), "{hint}");
    }

    /// Both people sharing at once needs no lower ceiling: `MAX_SEND_KBPS` caps each
    /// sender's pacer, so each direction carries one share plus voice, and the only
    /// extra our side sends is acknowledgements for the peer's share. Worst case (none
    /// ride on our own packets) that is one ~60-byte ACK packet per two ~1200-byte
    /// packets of theirs, and it still fits next to a full share.
    #[test]
    fn both_sharing_fits_each_direction() {
        const PACKET_BYTES: u32 = 1_200;
        // IP/UDP/QUIC short header + AEAD tag per full packet.
        const HEADER_BYTES: u32 = 40;
        const ACK_PACKET_BYTES: u32 = 60;
        let media = SHARE_MAX_BITRATE_KBPS + call_audio::VOICE_KBPS;
        let headers = media * HEADER_BYTES / PACKET_BYTES;
        let peer_packets_per_sec = call_net::MAX_SEND_KBPS * 1000 / 8 / PACKET_BYTES;
        let acks = peer_packets_per_sec / 2 * ACK_PACKET_BYTES * 8 / 1000;
        assert!(acks <= 40, "{acks} kbps of ACKs");
        assert!(
            media + headers + acks <= call_net::MAX_SEND_KBPS,
            "{media} + {headers} + {acks} kbps"
        );
        // To a peer whose link loses packets, every voice packet goes out twice.
        let copies = call_audio::VOICE_KBPS;
        assert!(
            media + headers + copies + acks <= call_net::MAX_SEND_KBPS,
            "{media} + {headers} + {copies} + {acks} kbps"
        );
    }

    #[test]
    fn secret_key_validation() {
        let mut cfg = Config {
            secret_key: Some("zz".into()),
            ..Default::default()
        };
        assert_eq!(cfg.secret_key_bytes(), None);
        cfg.secret_key = Some("ab".repeat(31));
        assert_eq!(cfg.secret_key_bytes(), None);
        cfg.secret_key = Some("AB".repeat(32));
        assert_eq!(cfg.secret_key_bytes(), Some([0xab; 32]));
    }

    #[test]
    fn contacts() {
        let mut cfg = Config::default();
        assert!(cfg.upsert_contact("Bob", "id1"));
        assert!(!cfg.upsert_contact("Bob", "id1"));
        assert!(cfg.upsert_contact("Robert", "id1"));
        assert_eq!(cfg.contacts.len(), 1);
        assert_eq!(cfg.contact("id1").unwrap().name, "Robert");
        cfg.remove_contact("id1");
        assert!(!cfg.is_contact("id1"));
    }

    #[test]
    fn profile_file_names() {
        assert_eq!(file_name(None), "config.toml");
        assert_eq!(file_name(Some("alice")), "config-alice.toml");
        assert_eq!(file_name(Some("../evil")), "config-___evil.toml");
        assert_eq!(file_name(Some("  ")), "config.toml");
    }

    #[test]
    fn share_settings_from_config() {
        let cfg = Config {
            share_max_resolution: ShareResolution::P720,
            share_fps: 15,
            ..Default::default()
        };
        let s = cfg.share_settings();
        assert_eq!((s.max_width, s.max_height, s.fps), (1280, 720, 15));
    }
}
