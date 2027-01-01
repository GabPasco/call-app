//! Images and video files for the chat: picking, pasting, checking and describing
//! files to send, and showing or playing the ones we have.
//!
//! CONTRACT: used by `chat` (prepare) and `ui::chat` (the rest). Functions marked
//! *blocking* must run on a worker thread.
//!
//! Files and names come from other people: what a file is gets decided by its content,
//! sizes are bounded before anything is allocated, and a file that can't be decoded is an
//! error, never a panic.
// Until the chat service and UI use all of it.
#![allow(dead_code, unused_imports)]

mod dialogs;
mod files;
mod picture;
mod player;
mod store;

use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use call_proto::chat::{Attachment, AttachmentKind, BlobHash, MAX_ATTACHMENT_BYTES};
use call_video::clip;
use sha2::{Digest, Sha256};

pub use files::{paste_files, safe_file_name};
pub use player::ClipPlayer;
pub use store::{ImageSource, ImageState, ImageStore};

/// File extensions offered in the picker and accepted on drop.
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp"];
pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv"];

/// What a file is, by its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Content {
    Image(image::ImageFormat),
    Video(clip::Container),
}

impl Content {
    fn of(head: &[u8]) -> Option<Self> {
        picture::format_of(head).map(Self::Image).or_else(|| clip::Container::of(head).map(Self::Video))
    }

    fn of_file(path: &Path) -> std::io::Result<Option<Self>> {
        let mut head = Vec::with_capacity(clip::SNIFF_LEN);
        std::fs::File::open(path)?.take(clip::SNIFF_LEN as u64).read_to_end(&mut head)?;
        Ok(Self::of(&head))
    }

    /// Extensions a file like this may have, the usual one first.
    fn extensions(self) -> &'static [&'static str] {
        use clip::Container;
        use image::ImageFormat;
        match self {
            Self::Image(ImageFormat::Png) => &["png"],
            Self::Image(ImageFormat::Jpeg) => &["jpg", "jpeg"],
            Self::Image(ImageFormat::Gif) => &["gif"],
            Self::Image(ImageFormat::WebP) => &["webp"],
            Self::Image(_) => &["bmp"],
            Self::Video(Container::Mp4) => &["mp4", "m4v", "mov"],
            Self::Video(Container::QuickTime) => &["mov", "mp4"],
            Self::Video(Container::Matroska) => &["mkv"],
            Self::Video(Container::WebM) => &["webm", "mkv"],
            Self::Video(Container::Avi) => &["avi"],
            Self::Video(Container::Asf) => &["wmv"],
        }
    }
}

/// *Blocking.* Check a file and describe it for sending: kind by content, size limit,
/// SHA-256, display size, duration and thumbnail. Errors read well in the UI.
pub fn prepare(path: &Path) -> Result<Attachment> {
    let name = safe_file_name(&path.file_name().unwrap_or_default().to_string_lossy());
    let unreadable = |e: std::io::Error| anyhow!("Can't read \"{name}\": {e}");
    let meta = std::fs::metadata(path).map_err(unreadable)?;
    if meta.is_dir() {
        bail!("\"{name}\" is a folder. Only images and videos can be sent");
    }
    if meta.len() == 0 {
        bail!("\"{name}\" is empty");
    }
    if meta.len() > MAX_ATTACHMENT_BYTES {
        const MB: u64 = 1024 * 1024;
        bail!(
            "\"{name}\" is too large ({} MB). Files can have up to {} MB",
            meta.len().div_ceil(MB),
            MAX_ATTACHMENT_BYTES / MB
        );
    }
    let (kind, width, height, duration_ms, thumb) = match Content::of_file(path).map_err(unreadable)? {
        Some(Content::Image(format)) => {
            let picture = guarded(|| picture::load(&ImageSource::File(path.to_path_buf()), format))
                .map_err(|e| anyhow!("Can't send \"{name}\": {e}"))?;
            let (w, h) = picture.size();
            (AttachmentKind::Image, w, h, 0, picture::thumbnail(picture))
        }
        Some(Content::Video(_)) => {
            let (info, thumb) = guarded(|| {
                let info = clip::probe(path)?;
                let (w, h, rgba) = clip::poster(path, 640)?;
                Ok((info, picture::thumbnail(picture::Picture::from_rgba(w, h, rgba)?)))
            })
            .map_err(|e| anyhow!("Can't send \"{name}\": {e}"))?;
            (AttachmentKind::Video, info.width, info.height, info.duration.as_millis() as u64, thumb)
        }
        None => bail!("\"{name}\" isn't an image or video call-app can send"),
    };
    let (hash, size) = hash_file(path).map_err(unreadable)?;
    if size != meta.len() {
        bail!("\"{name}\" is still being written. Try again in a moment");
    }
    Ok(Attachment { kind, hash, size, name, width, height, duration_ms, thumb })
}

/// Run a decoder on a file from who knows where: even a bug in it is only an error.
fn guarded<T>(decode: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode))
        .unwrap_or_else(|_| Err(anyhow!("The file is damaged")))
}

fn hash_file(path: &Path) -> std::io::Result<(BlobHash, u64)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    let mut size = 0;
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok((hasher.finalize().into(), size)),
            Ok(n) => {
                hasher.update(&buf[..n]);
                size += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// *Blocking.* Native "open" dialog for images and videos; empty when cancelled.
pub fn pick_files() -> Result<Vec<PathBuf>> {
    dialogs::open()
}

/// *Blocking.* Native "save as" dialog, then copy `src` there. `false` when cancelled.
/// `suggested_name` comes from a peer and is sanitized here, including its extension: a
/// picture can't be suggested as "photo.exe".
pub fn save_as(src: &Path, suggested_name: &str) -> Result<bool> {
    let content = Content::of_file(src).map_err(|e| anyhow!("Can't read the file: {e}"))?;
    let extensions = content.map_or(&["bin"][..], Content::extensions);
    let name = files::with_extension(&safe_file_name(suggested_name), extensions);
    let Some(dest) = dialogs::save(&name, extensions)? else { return Ok(false) };
    // Copying a file onto itself would empty it.
    let same = std::fs::canonicalize(&dest).is_ok_and(|d| std::fs::canonicalize(src).is_ok_and(|s| s == d));
    if !same {
        std::fs::copy(src, &dest).map_err(|e| anyhow!("Couldn't save the file: {e}"))?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
