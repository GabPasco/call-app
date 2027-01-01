//! Images and video files for the chat: picking, pasting, checking and describing
//! files to send, and showing or playing the ones we have.
//!
//! CONTRACT: used by `chat` (prepare) and `ui::chat` (the rest). Functions marked
//! *blocking* must run on a worker thread.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};
use call_proto::chat::Attachment;
use call_video::DecodedFrame;
use eframe::egui;

/// File extensions offered in the picker and accepted on drop.
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp"];
pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv"];

/// *Blocking.* Check a file and describe it for sending: kind by content, size limit,
/// SHA-256, display size, duration and thumbnail. Errors read well in the UI.
pub fn prepare(_path: &Path) -> Result<Attachment> {
    bail!("not implemented")
}

/// *Blocking.* Native "open" dialog for images and videos; empty when cancelled.
pub fn pick_files() -> Result<Vec<PathBuf>> {
    Ok(Vec::new())
}

/// *Blocking.* Native "save as" dialog, then copy `src` there. `false` when cancelled.
/// `suggested_name` comes from a peer and is sanitized here.
pub fn save_as(_src: &Path, _suggested_name: &str) -> Result<bool> {
    Ok(false)
}

/// *Blocking.* What a Ctrl+V means for attachments: files copied in Explorer, or a
/// bitmap written as PNG into `dir`. Empty when the clipboard has neither.
pub fn paste_files(_dir: &Path) -> Result<Vec<PathBuf>> {
    Ok(Vec::new())
}

/// A file name that is safe to create on any OS (no paths, reserved names, controls).
pub fn safe_file_name(name: &str) -> String {
    name.to_string()
}

/// Where an image's bytes are.
#[derive(Clone)]
pub enum ImageSource {
    /// A thumbnail from an [`Attachment`].
    Bytes(std::sync::Arc<[u8]>),
    File(PathBuf),
}

/// What [`ImageStore::get`] knows about an image right now.
#[derive(Clone)]
pub enum ImageState {
    Loading,
    /// The texture (current frame, for an animated GIF) and the image's size in pixels.
    Ready { texture: egui::TextureId, size: egui::Vec2 },
    Failed,
}

/// Decodes images on a worker thread and keeps their textures within a memory budget
/// (least recently drawn go first). Owned by the UI.
#[derive(Default)]
pub struct ImageStore {}

impl ImageStore {
    /// Call every frame the image is visible. `key` names the image (e.g. hash + size
    /// class); `max_side` bounds the texture. Never blocks; requests a repaint when ready.
    pub fn get(
        &mut self,
        _ctx: &egui::Context,
        _key: &str,
        _source: &ImageSource,
        _max_side: u32,
    ) -> ImageState {
        ImageState::Loading
    }

    /// Free everything (leaving the chat).
    pub fn clear(&mut self) {}
}

/// Plays one video file with sound, on its own thread. Dropping it stops playback.
pub struct ClipPlayer {}

impl ClipPlayer {
    /// Starts playing at once. Problems show up in [`ClipPlayer::error`].
    pub fn open(_ctx: &egui::Context, _path: &Path, _output_device: Option<String>) -> Self {
        Self {}
    }
    pub fn set_playing(&self, _playing: bool) {}
    pub fn is_playing(&self) -> bool {
        false
    }
    /// Reached the end (playing again starts over).
    pub fn ended(&self) -> bool {
        false
    }
    pub fn seek(&self, _to: Duration) {}
    pub fn set_volume(&self, _volume: f32) {}
    pub fn position(&self) -> Duration {
        Duration::ZERO
    }
    pub fn duration(&self) -> Duration {
        Duration::ZERO
    }
    /// The newest frame due, once. Show it with `ui::video::RemoteVideo::update`.
    pub fn take_frame(&self) -> Option<DecodedFrame> {
        None
    }
    pub fn error(&self) -> Option<String> {
        None
    }
}
