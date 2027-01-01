//! Files for the chat: picking, pasting, checking and describing those to send, showing
//! or playing the images and videos we have, and handing files over to the user.
//!
//! CONTRACT: used by `chat` (prepare) and `ui::chat` (the rest). Functions marked
//! *blocking* must run on a worker thread.
//!
//! Files and names come from other people: what a file is gets decided by its content,
//! sizes are bounded before anything is allocated, and a file that can't be decoded is an
//! error, never a panic. Nothing here opens or runs a file, and what leaves the chat's
//! storage is marked as coming from the internet.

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

pub use files::{copy_out, paste_files, safe_file_name, split_extension};
pub use player::ClipPlayer;
pub use store::{ImageSource, ImageState, ImageStore};

/// File extensions of what we can show or play, as far as names go.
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

/// Why a file can't be attached, if its size or type already says so. Reads on from
/// "Couldn't attach <name>: ".
pub fn refusal(meta: &std::fs::Metadata) -> Option<String> {
    const MB: u64 = 1024 * 1024;
    if meta.is_dir() {
        Some("it's a folder. Send its files, or a ZIP of it".into())
    } else if meta.len() == 0 {
        Some("it's empty".into())
    } else if meta.len() > MAX_ATTACHMENT_BYTES {
        let (size, max) = (meta.len().div_ceil(MB), MAX_ATTACHMENT_BYTES / MB);
        Some(format!("it's too large ({size} MB). Files can have up to {max} MB"))
    } else {
        None
    }
}

/// *Blocking.* Check a file and describe it for sending: kind by content, size limit,
/// SHA-256, and for images and videos display size, duration and thumbnail. Those we can't
/// show go as plain files. Errors read like those of [`refusal`].
pub fn prepare(path: &Path) -> Result<Attachment> {
    let name = safe_file_name(&path.file_name().unwrap_or_default().to_string_lossy());
    let meta = std::fs::metadata(path).map_err(unreadable)?;
    if let Some(why) = refusal(&meta) {
        bail!(why);
    }
    let content = Content::of_file(path).map_err(unreadable)?;
    let shown = content.and_then(|c| {
        guarded(|| describe(path, c)).inspect_err(|e| tracing::debug!("sending {c:?} as a plain file: {e:#}")).ok()
    });
    let (kind, width, height, duration_ms, thumb) = shown.unwrap_or((AttachmentKind::File, 0, 0, 0, Vec::new()));
    let (hash, size) = hash_file(path).map_err(unreadable)?;
    if size != meta.len() {
        bail!("it's still being written. Try again in a moment");
    }
    Ok(Attachment { kind, hash, size, name, width, height, duration_ms, thumb })
}

/// Kind, display size, duration and thumbnail of an image or video.
fn describe(path: &Path, content: Content) -> Result<(AttachmentKind, u32, u32, u64, Vec<u8>)> {
    Ok(match content {
        Content::Image(format) => {
            let picture = picture::load(&ImageSource::File(path.to_path_buf()), format)?;
            let (w, h) = picture.size();
            (AttachmentKind::Image, w, h, 0, picture::thumbnail(picture))
        }
        Content::Video(_) => {
            let info = clip::probe(path)?;
            let (w, h, rgba) = clip::poster(path, 640)?;
            let thumb = picture::thumbnail(picture::Picture::from_rgba(w, h, rgba)?);
            (AttachmentKind::Video, info.width, info.height, info.duration.as_millis() as u64, thumb)
        }
    })
}

fn unreadable(e: std::io::Error) -> anyhow::Error {
    /// ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
    const IN_USE: [i32; 2] = [32, 33];
    match (e.kind(), e.raw_os_error()) {
        (_, Some(code)) if cfg!(windows) && IN_USE.contains(&code) => anyhow!("another program is using it"),
        (std::io::ErrorKind::NotFound, _) => anyhow!("it's no longer there"),
        (std::io::ErrorKind::PermissionDenied, _) => anyhow!("you don't have permission to read it"),
        _ => anyhow!("it can't be read: {e}"),
    }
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

/// *Blocking.* Native "open" dialog for any files; empty when cancelled.
pub fn pick_files() -> Result<Vec<PathBuf>> {
    dialogs::open()
}

/// The name a stored file leaves the chat under, and the extensions that fit it. `name`
/// comes from a peer. What was shown as a picture or video gets an extension of that kind,
/// so a "photo" can't turn out to be "photo.exe"; a plain file was shown with its whole
/// name and keeps it.
fn outside_name(src: &Path, name: &str, kind: AttachmentKind) -> Result<(String, Vec<String>)> {
    let name = safe_file_name(name);
    if kind == AttachmentKind::File {
        let ext = split_extension(&name).1.strip_prefix('.').map(str::to_string);
        return Ok((name, ext.into_iter().collect()));
    }
    let content = Content::of_file(src)?;
    let extensions = content.map_or(&["bin"][..], Content::extensions);
    Ok((files::with_extension(&name, extensions), extensions.iter().map(|e| e.to_string()).collect()))
}

/// *Blocking.* Native "save as" dialog, then copy `src` there. `false` when cancelled.
/// `suggested_name` comes from a peer and is made safe here (see [`outside_name`]).
pub fn save_as(src: &Path, suggested_name: &str, kind: AttachmentKind) -> Result<bool> {
    let (name, extensions) = outside_name(src, suggested_name, kind)?;
    let Some(dest) = dialogs::save(&name, &extensions)? else { return Ok(false) };
    files::export(src, &dest)?;
    Ok(true)
}

#[cfg(test)]
mod tests;
