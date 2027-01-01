//! Describing files to send, and names and files that mean harm.

use std::path::{Path, PathBuf};

use call_proto::chat::MAX_FILE_NAME_LEN;
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, RgbaImage};

use super::*;

/// A directory of our own, gone when dropped.
pub(super) struct Dir(pub PathBuf);

impl Dir {
    pub(super) fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("call-app-attach-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }

    pub(super) fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.0.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn encoded(image: impl Into<DynamicImage>, format: ImageFormat) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image.into().write_to(&mut out, format).unwrap();
    out.into_inner()
}

/// Left half red, right half blue.
pub(super) fn two_halves(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, _| if x * 2 < w { Rgb([220, 20, 20]) } else { Rgb([20, 20, 220]) })
}

/// A JPEG with an EXIF orientation (1 to 8).
pub(super) fn jpeg_turned(image: RgbImage, orientation: u8) -> Vec<u8> {
    let jpeg = encoded(image, ImageFormat::Jpeg);
    // Little-endian TIFF with one tag: 0x0112, a SHORT, count 1.
    let tiff = [b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".as_slice(), &[orientation, 0, 0, 0, 0, 0, 0, 0]].concat();
    let body = [b"Exif\0\0".as_slice(), &tiff].concat();
    let len = (body.len() as u16 + 2).to_be_bytes();
    [&jpeg[..2], &[0xFF, 0xE1], &len, &body, &jpeg[2..]].concat()
}

/// A BMP header claiming `w × h`, with nothing after it.
pub(super) fn bomb(w: u32, h: u32) -> Vec<u8> {
    let words = |v: &[u32]| v.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
    [b"BM".to_vec(), words(&[54, 0, 54, 40, w, h]), vec![1, 0, 24, 0], words(&[0, 0, 0, 0, 0, 0])].concat()
}

fn error(path: &Path) -> String {
    prepare(path).unwrap_err().to_string()
}

#[test]
fn describes_images() {
    let d = Dir::new("images");
    let png = encoded(two_halves(800, 600), ImageFormat::Png);
    // The content counts, not the extension.
    let a = prepare(&d.file("My photo.mp4", &png)).unwrap();
    assert_eq!((a.kind, a.width, a.height, a.duration_ms), (AttachmentKind::Image, 800, 600, 0));
    assert_eq!((a.size, a.name.as_str()), (png.len() as u64, "My photo.mp4"));
    assert_eq!(a.hash, <[u8; 32]>::from(Sha256::digest(&png)));
    let thumb = image::load_from_memory_with_format(&a.thumb, ImageFormat::Jpeg).unwrap();
    assert_eq!((thumb.width(), thumb.height()), (320, 240));

    for format in [ImageFormat::Jpeg, ImageFormat::Gif, ImageFormat::WebP, ImageFormat::Bmp] {
        let a = prepare(&d.file("x", &encoded(two_halves(64, 40), format))).unwrap();
        assert_eq!((a.kind, a.width, a.height), (AttachmentKind::Image, 64, 40), "{format:?}");
    }
}

#[test]
fn photos_are_described_upright() {
    let d = Dir::new("upright");
    // 6: the camera was turned; the left half ends up on top.
    let a = prepare(&d.file("p.jpg", &jpeg_turned(two_halves(400, 200), 6))).unwrap();
    assert_eq!((a.width, a.height), (200, 400));
    let thumb = image::load_from_memory(&a.thumb).unwrap().into_rgb8();
    assert_eq!(thumb.dimensions(), (160, 320));
    let (top, bottom) = (thumb.get_pixel(80, 20), thumb.get_pixel(80, 300));
    assert!(top[0] > 180 && top[2] < 60 && bottom[2] > 180 && bottom[0] < 60, "{top:?} {bottom:?}");
}

#[test]
fn thumbnails_always_fit() {
    let d = Dir::new("thumbs");
    // Noise compresses worst.
    let mut x = 1u32;
    let mut noise = || {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (x >> 24) as u8
    };
    let img = RgbImage::from_fn(900, 900, |_, _| Rgb([noise(), noise(), noise()]));
    let a = prepare(&d.file("noise.png", &encoded(img, ImageFormat::Png))).unwrap();
    assert!((1..=call_proto::chat::MAX_THUMB_LEN).contains(&a.thumb.len()), "{} bytes", a.thumb.len());
    // Very long and thin, and transparent.
    let a = prepare(&d.file("line.png", &encoded(RgbaImage::new(5000, 2), ImageFormat::Png))).unwrap();
    assert_eq!((a.width, a.height), (5000, 2));
    let thumb = image::load_from_memory(&a.thumb).unwrap();
    assert_eq!((thumb.width(), thumb.height()), (320, 1));
}

#[test]
#[cfg(windows)]
fn describes_videos() {
    #[path = "../../../video/src/avi_fixture.rs"]
    mod avi_fixture;
    let d = Dir::new("videos");
    let avi = avi_fixture::avi(640, 360, 10, &[[20, 200, 20]; 15], true);
    let a = prepare(&d.file("clip.avi", &avi)).unwrap();
    assert_eq!((a.kind, a.width, a.height, a.duration_ms), (AttachmentKind::Video, 640, 360, 1500));
    let thumb = image::load_from_memory(&a.thumb).unwrap().into_rgb8();
    assert_eq!(thumb.dimensions(), (320, 180));
    assert!(thumb.get_pixel(160, 90)[1] > 180);
    // One that Windows can't read goes as it is.
    let a = prepare(&d.file("cut.avi", &avi[..200])).unwrap();
    assert_eq!((a.kind, a.size, a.name.as_str()), (AttachmentKind::File, 200, "cut.avi"));
}

#[test]
fn anything_else_goes_as_a_plain_file() {
    let d = Dir::new("plain");
    let png = encoded(two_halves(300, 300), ImageFormat::Png);
    let heic = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic".as_slice();
    let song = b"ID3\x04\0\0\0\0\0\0".as_slice();
    for (name, bytes) in [
        ("notes.txt", b"hello there".as_slice()),
        ("no extension", b"\x7fELF\x02\x01"),
        ("one byte", b"x"),
        ("setup.exe", b"MZ\x90\0\x03\0\0\0"),
        ("archive.tar.gz", b"\x1f\x8b\x08\0"),
        ("song.mp3", song),
        ("phone.heic", heic),
        // By name a picture or video, but there is none in it.
        ("text.png", b"not a picture"),
        ("noise.mp4", b"\0\0\0\x18ftypisom no video here"),
        // Pictures we can't show.
        ("cut.png", &png[..png.len() / 2]),
        ("bomb.bmp", &bomb(60_000, 60_000)),
        ("large.bmp", &bomb(16_000, 16_000)),
        ("wide.bmp", &bomb(16_385, 1)),
    ] {
        let a = prepare(&d.file(name, bytes)).unwrap();
        let want = Attachment {
            kind: AttachmentKind::File,
            hash: Sha256::digest(bytes).into(),
            size: bytes.len() as u64,
            name: name.into(),
            width: 0,
            height: 0,
            duration_ms: 0,
            thumb: vec![],
        };
        assert_eq!(a, want);
        assert_eq!(a.clone().checked().unwrap(), a, "fit for the wire");
    }
}

#[test]
fn refuses_what_it_cant_send() {
    let d = Dir::new("refused");
    assert_eq!(error(&d.file("empty.png", b"")), "it's empty");
    assert!(error(&d.0).starts_with("it's a folder."));
    assert_eq!(error(&d.0.join("gone.zip")), "it's no longer there");
    let big = d.0.join("big.iso");
    std::fs::File::create(&big).unwrap().set_len(MAX_ATTACHMENT_BYTES + 1).unwrap();
    assert_eq!(error(&big), "it's too large (201 MB). Files can have up to 200 MB");
}

#[test]
#[cfg(windows)]
fn says_when_a_file_is_in_use() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let d = Dir::new("in-use");
    let path = d.file("open.docx", b"words");
    let held = std::fs::File::options().read(true).share_mode(0).open(&path).unwrap();
    assert_eq!(error(&path), "another program is using it");
    drop(held);
    assert_eq!(prepare(&path).unwrap().size, 5);
}

#[test]
fn damaged_images_never_panic() {
    let d = Dir::new("fuzz");
    let mut x = 7u32;
    let mut random = || {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (x >> 8) as usize
    };
    for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::Gif, ImageFormat::WebP, ImageFormat::Bmp] {
        let good = encoded(two_halves(40, 30), format);
        for _ in 0..60 {
            let mut bytes = good.clone();
            for _ in 0..3 {
                let i = random() % bytes.len();
                bytes[i] = random() as u8;
            }
            bytes.truncate(good.len() - random() % 20);
            // Not through `prepare`, whose guard would hide a panic.
            let source = ImageSource::File(d.file("x", &bytes));
            if let Some(format) = picture::format_of(&bytes) {
                let _ = picture::load(&source, format).map(picture::thumbnail);
                if let Ok(Some(mut a)) = picture::Animation::open(&source, format, 100) {
                    for _ in 0..5 {
                        a.next_looping();
                    }
                }
            }
        }
    }
}

#[test]
fn file_names_are_made_safe() {
    for (name, want) in [
        ("photo.jpg", "photo.jpg"),
        ("férias na praia 🏖.png", "férias na praia 🏖.png"),
        ("../../../etc/passwd", "passwd"),
        ("C:\\Windows\\System32\\evil.dll", "evil.dll"),
        ("a<b>c:d\"e|f?g*h.png", "a_b_c_d_e_f_g_h.png"),
        ("line\nbreak\0.png", "linebreak.png"),
        ("trailing. . .", "trailing"),
        (".hidden.png", ".hidden.png"),
        (".gitignore", ".gitignore"),
        (".env", ".env"),
        (" . ..env", ".env"),
        (".con", ".con"),
        ("CON", "_CON"),
        ("con.png", "_con.png"),
        ("aux.tar.gz", "_aux.tar.gz"),
        ("LPT¹.png", "_LPT¹.png"),
        ("com10.png", "com10.png"),
        ("console.png", "console.png"),
        // Shown as "harmlessexe.png" by anything that honors the direction mark.
        ("harmless\u{202E}gnp.exe", "harmlessgnp.exe"),
        ("", "file"),
        (".", "file"),
        ("..", "file"),
        ("...", "file"),
        (" . . ", "file"),
        ("/", "file"),
        ("   .png", ".png"),
        // Nothing pushes the end out of sight, nor hides in between.
        ("photo.jpg                    .exe", "photo.jpg.exe"),
        ("photo.jpg \u{2003}\u{a0}\u{3000}  x.exe", "photo.jpg x.exe"),
        ("photo.jpg\u{3164}\u{2800}\u{ad}\u{E0020}.exe", "photo.jpg.exe"),
        ("run.exe:Zone.Identifier", "run.exe_Zone.Identifier"),
        ("run.exe::$DATA", "run.exe__$DATA"),
        ("setup.exe . .", "setup.exe"),
    ] {
        assert_eq!(safe_file_name(name), want, "{name:?}");
    }
    // What a long name is cut to doesn't end in a dot, nor in an extension it didn't have.
    let x = |n| "x".repeat(n);
    for (name, want) in [
        (x(119) + "." + &x(50), x(119)),
        (x(118) + " ." + &x(50), x(118)),
        (x(116) + ".exercise-book", x(106) + ".exercise-book"),
        (x(116) + ".exercise-book for the summer", x(116)),
        (x(115) + "...." + &x(50) + ".png", x(115) + ".png"),
        (x(300) + ".jpeg", x(115) + ".jpeg"),
        (".".to_string() + &x(300), ".".to_string() + &x(119)),
        ("con.".to_string() + &x(300) + ".txt", "_con.".to_string() + &x(111) + ".txt"),
        // Any alphabet gets as many letters, as far as 255 bytes go.
        ("ж".repeat(300) + ".docx", "ж".repeat(115) + ".docx"),
        ("語".repeat(300) + ".docx", "語".repeat(81) + ".docx"),
    ] {
        assert_eq!(safe_file_name(&name), want, "{name:?}");
        assert_eq!(safe_file_name(&want), want, "already safe");
    }
    for long in ["é".repeat(300) + ".jpeg", "x".repeat(300), format!("a.{}", "b".repeat(300))] {
        let safe = safe_file_name(&long);
        assert!((1..=MAX_FILE_NAME_LEN).contains(&safe.len()), "{} bytes", safe.len());
        assert!(safe.encode_utf16().count() <= 120, "{safe}");
        assert_eq!(safe.ends_with(".jpeg"), long.ends_with(".jpeg"));
        assert_eq!(safe_file_name(&safe), safe, "already safe");
    }
}

#[test]
fn an_extension_is_short_and_has_no_spaces() {
    assert_eq!(split_extension("a.b.pdf"), ("a.b", ".pdf"));
    assert_eq!(split_extension(".hidden.png"), (".hidden", ".png"));
    for none in ["", "Makefile", "ends.", "Dr. Who", ".gitignore", "a.jpg...........................x y"] {
        assert_eq!(split_extension(none), (none, ""));
    }
    // What the save dialog adds to a name typed without one.
    let d = Dir::new("extension");
    let stored = d.file("0a1b.bin", b"text");
    let of = |name| outside_name(&stored, name, AttachmentKind::File).unwrap();
    for name in ["Report v1.2 final draft with figures", "Dr. Who", ".gitignore", "Makefile"] {
        assert_eq!(of(name), (name.to_string(), vec![]));
    }
    assert_eq!(of("backup.tar.gz"), ("backup.tar.gz".into(), vec!["gz".into()]));
}

#[test]
fn saved_files_get_an_honest_extension() {
    let ext = |name, e: &[&str]| files::with_extension(name, e);
    assert_eq!(ext("a.JPEG", &["jpg", "jpeg"]), "a.JPEG");
    assert_eq!(ext("photo.exe", &["png"]), "photo.exe.png");
    assert_eq!(ext("photo", &["png"]), "photo.png");
    let of = |bytes: &[u8]| Content::of(bytes).map(|c| c.extensions()[0]);
    assert_eq!(of(&encoded(two_halves(2, 2), ImageFormat::Jpeg)), Some("jpg"));
    assert_eq!(of(b"MZ\x90\0\x03\0\0\0"), None);
}

#[test]
fn files_leave_the_chat_named_as_shown_and_marked() {
    let d = Dir::new("copies");
    let png = encoded(two_halves(8, 8), ImageFormat::Png);
    let (stored, picture) = (d.file("0a1b.bin", b"MZ program"), d.file("2c3d.png", &png));
    let copies = d.0.join("copies");
    let copy = |src: &Path, name: &str, kind| files::copy_into(&copies, src, name, kind).unwrap();
    let name = |p: &Path| p.file_name().unwrap().to_str().unwrap().to_string();

    let a = copy(&stored, "..\\setup\u{202E}gpj.exe", AttachmentKind::File);
    assert_eq!((name(&a).as_str(), std::fs::read(&a).unwrap().as_slice()), ("setupgpj.exe", b"MZ program".as_slice()));
    assert_eq!(name(&copy(&stored, "Makefile", AttachmentKind::File)), "Makefile");
    // What was shown as a photo is one.
    assert_eq!(name(&copy(&picture, "lake.png", AttachmentKind::Image)), "lake.png");
    assert_eq!(name(&copy(&picture, "lake.exe", AttachmentKind::Image)), "lake.exe.png");
    assert_eq!(name(&copy(&stored, "lake.exe", AttachmentKind::Image)), "lake.exe.bin");
    // The same name again is another file, and recent ones stay.
    let b = copy(&stored, "setup.exe", AttachmentKind::File);
    let c = copy(&stored, "setup.exe", AttachmentKind::File);
    assert!(b != c && a.exists() && b.exists() && c.exists());

    // Over something else, and onto itself.
    let dest = d.file("old.exe", b"something longer than that");
    files::export(&stored, &dest).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"MZ program");
    files::export(&dest, &dest).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"MZ program");
    assert!(files::export(&stored, &d.0.join("no such folder/x")).is_err());

    #[cfg(windows)]
    for file in [&a, &dest] {
        let mark = std::fs::read_to_string(format!("{}:Zone.Identifier", file.display()));
        // The temporary directory could be on a disk that has no room for the mark.
        match mark {
            Ok(mark) => assert_eq!(mark, "[ZoneTransfer]\r\nZoneId=3\r\n"),
            Err(e) => assert!(std::fs::write(d.0.join("probe:x"), "x").is_err(), "{e}"),
        }
    }
}

#[test]
fn pasted_pictures_become_png_files() {
    let d = Dir::new("paste");
    let dir = d.0.join("new folder");
    let rgba = [[255u8, 0, 0, 255], [0, 0, 255, 128]].concat();
    let path = files::write_png(&dir, 2, 1, &rgba).unwrap();
    assert!(path.starts_with(&dir));
    let back = image::open(&path).unwrap().into_rgba8();
    assert_eq!((back.dimensions(), back.into_raw()), ((2, 1), rgba));
    assert!(files::write_png(&dir, 20, 20, &[0; 5]).is_err());
    let a = prepare(&path).unwrap();
    assert_eq!((a.width, a.height), (2, 1));
}

/// Shows both dialogs for a moment and cancels them: run it by hand.
#[test]
#[ignore = "opens windows"]
#[cfg(windows)]
fn dialogs_open_and_cancel() {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    };
    use windows::core::BOOL;

    /// Close our dialogs ("#32770" is their window class), counting them.
    extern "system" fn close(window: HWND, found: LPARAM) -> BOOL {
        let (mut process, mut class) = (0, [0u16; 16]);
        // SAFETY: queries on a window handed to us by the system; `found` is the counter
        // below, which outlives the enumeration.
        unsafe {
            GetWindowThreadProcessId(window, Some(&mut process));
            let n = GetClassNameW(window, &mut class) as usize;
            let dialog = String::from_utf16_lossy(&class[..n]) == "#32770";
            if process == std::process::id() && dialog && IsWindowVisible(window).as_bool() {
                let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
                *(found.0 as *mut usize) += 1;
            }
        }
        true.into()
    }
    let cancel_soon = || {
        std::thread::spawn(|| {
            let mut found = 0usize;
            for _ in 0..200 {
                std::thread::sleep(std::time::Duration::from_millis(50));
                // SAFETY: the callback only uses `found` during this call.
                let _ = unsafe { EnumWindows(Some(close), LPARAM(&raw mut found as isize)) };
                if found > 0 {
                    return;
                }
            }
            panic!("no dialog came up");
        })
    };
    let d = Dir::new("dialogs");
    let png = d.file("blob", &encoded(two_halves(8, 8), ImageFormat::Png));
    let t = cancel_soon();
    assert_eq!(pick_files().unwrap(), Vec::<PathBuf>::new());
    t.join().unwrap();
    let t = cancel_soon();
    assert!(!save_as(&png, "../CON.exe", AttachmentKind::Image).unwrap());
    t.join().unwrap();
    for name in ["setup.exe", "Makefile"] {
        let t = cancel_soon();
        assert!(!save_as(&png, name, AttachmentKind::File).unwrap());
        t.join().unwrap();
    }
}
