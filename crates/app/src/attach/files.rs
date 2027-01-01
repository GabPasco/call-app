//! File names from peers, and what the clipboard offers to attach.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, anyhow};

/// Longest name kept, in bytes. File systems allow 255; paths have to fit too.
const MAX_NAME_LEN: usize = 120;

/// A file name that is safe to create on any OS (no paths, reserved names, controls).
pub fn safe_file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = last
        .chars()
        .filter(|&c| !c.is_control() && !is_invisible(c))
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    // Windows ignores dots and spaces at the end; a leading dot hides files elsewhere.
    let clean = clean.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let (stem, ext) = match clean.rsplit_once('.') {
        // Anything long isn't an extension.
        Some((stem, ext)) if !stem.is_empty() && ext.len() <= 10 => (stem, Some(ext)),
        _ => (clean, None),
    };
    let room = MAX_NAME_LEN - ext.map_or(0, |e| e.len() + 1);
    let mut kept = &stem[..floor_char_boundary(stem, room)];
    if ext.is_none()
        && kept.len() < stem.len()
        && let Some((before, end)) = kept.rsplit_once('.')
        && end.len() <= 10
    {
        // What the cut made look like an extension isn't one: ".exercise" isn't ".exe".
        kept = before;
    }
    let stem = kept.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    if stem.is_empty() {
        return match ext {
            Some(ext) => format!("file.{ext}"),
            None => "file".into(),
        };
    }
    // "CON.png" is the console, whatever follows the first dot.
    let device = stem.split('.').next().unwrap_or_default().trim_end();
    let stem = if is_reserved(device) { format!("_{stem}") } else { stem.to_string() };
    match ext {
        Some(ext) => format!("{stem}.{ext}"),
        None => stem,
    }
}

/// Characters that show nothing but change how the name reads, such as the direction
/// marks that make "gpj.exe" look like "exe.jpg".
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}' | '\u{061C}')
}

fn is_reserved(stem: &str) -> bool {
    let s = stem.to_uppercase();
    if matches!(s.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    s.strip_prefix("COM").or_else(|| s.strip_prefix("LPT")).is_some_and(|n| {
        let mut n = n.chars();
        matches!((n.next(), n.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
    })
}

fn floor_char_boundary(s: &str, at: usize) -> usize {
    (0..=at.min(s.len())).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0)
}

/// `name` if it ends in one of `extensions`, else with the first one added.
pub(super) fn with_extension(name: &str, extensions: &[&str]) -> String {
    match name.rsplit_once('.') {
        Some((_, ext)) if extensions.iter().any(|e| ext.eq_ignore_ascii_case(e)) => name.into(),
        _ => format!("{name}.{}", extensions[0]),
    }
}

/// *Blocking.* What a Ctrl+V means for attachments: files copied in Explorer, or a
/// bitmap written as PNG into `dir`. Empty when the clipboard has neither, or has text
/// next to the picture (copied from a document or a spreadsheet: the text is meant).
pub fn paste_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut clipboard = patiently(arboard::Clipboard::new)?.context("The clipboard isn't available")?;
    if let Some(files) = patiently(|| clipboard.get().file_list())? {
        return Ok(files.into_iter().filter(|f| f.is_file()).collect());
    }
    if patiently(|| clipboard.get_text())?.is_some_and(|t| !t.trim().is_empty()) {
        return Ok(Vec::new());
    }
    match patiently(|| clipboard.get_image())? {
        Some(i) => Ok(vec![write_png(dir, i.width as u32, i.height as u32, &i.bytes)?]),
        None => Ok(Vec::new()),
    }
}

/// Ask the clipboard, waiting a little if another program has it open. `None` if it
/// doesn't have what was asked for.
fn patiently<T>(mut ask: impl FnMut() -> std::result::Result<T, arboard::Error>) -> Result<Option<T>> {
    for _ in 0..10 {
        match ask() {
            Ok(v) => return Ok(Some(v)),
            Err(arboard::Error::ClipboardOccupied) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                tracing::debug!("clipboard: {e}");
                return Ok(None);
            }
        }
    }
    Err(anyhow!("Another program is using the clipboard. Try again"))
}

/// Write RGBA pixels as a new PNG in `dir`.
pub(super) fn write_png(dir: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<PathBuf> {
    let save = || -> Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        let path = dir.join(format!("pasted-{}.png", now.as_micros()));
        image::save_buffer_with_format(
            &path,
            rgba.get(..width as usize * height as usize * 4).context("short picture")?,
            width,
            height,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )?;
        Ok(path)
    };
    save().map_err(|e| anyhow!("Couldn't paste the picture: {e}"))
}
