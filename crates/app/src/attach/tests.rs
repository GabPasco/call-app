//! Describing files to send, and names and files that mean harm.

use std::path::{Path, PathBuf};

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
    assert_eq!(error(&d.file("cut.avi", &avi[..200])), "Can't send \"cut.avi\": Windows can't read this video file");
}

#[test]
fn refuses_what_it_cant_send() {
    let d = Dir::new("refused");
    assert_eq!(error(&d.file("a.txt", b"hello there")), "\"a.txt\" isn't an image or video call-app can send");
    assert_eq!(error(&d.file("empty.png", b"")), "\"empty.png\" is empty");
    assert!(error(&d.0).contains("is a folder"));
    assert!(error(&d.0.join("gone.png")).starts_with("Can't read \"gone.png\""));
    let big = d.0.join("big.mp4");
    std::fs::File::create(&big).unwrap().set_len(MAX_ATTACHMENT_BYTES + 1).unwrap();
    assert_eq!(error(&big), "\"big.mp4\" is too large (201 MB). Files can have up to 200 MB");

    let png = encoded(two_halves(300, 300), ImageFormat::Png);
    assert_eq!(error(&d.file("cut.png", &png[..png.len() / 2])), "Can't send \"cut.png\": The file is damaged");
    for (w, h) in [(60_000, 60_000), (16_000, 16_000), (16_385, 1)] {
        assert!(error(&d.file("bomb.bmp", &bomb(w, h))).contains("too large"), "{w}×{h}");
    }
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
        (".hidden.png", "hidden.png"),
        ("CON", "_CON"),
        ("con.png", "_con.png"),
        ("aux.tar.gz", "_aux.tar.gz"),
        ("LPT¹.png", "_LPT¹.png"),
        ("com10.png", "com10.png"),
        ("console.png", "console.png"),
        // Shown as "harmlessexe.png" by anything that honors the direction mark.
        ("harmless\u{202E}gnp.exe", "harmlessgnp.exe"),
        ("", "file"),
        ("..", "file"),
        ("/", "file"),
        ("   .png", "png"),
    ] {
        assert_eq!(safe_file_name(name), want, "{name:?}");
    }
    // What a long name is cut to doesn't end in a dot, nor in an extension it didn't have.
    let x = |n| "x".repeat(n);
    for (name, want) in [
        (x(119) + "." + &x(50), x(119)),
        (x(118) + " ." + &x(50), x(118)),
        (x(116) + ".exercise-book", x(116)),
        (x(115) + "...." + &x(50) + ".png", x(115) + ".png"),
        (x(300) + ".jpeg", x(115) + ".jpeg"),
    ] {
        assert_eq!(safe_file_name(&name), want, "{name:?}");
        assert_eq!(safe_file_name(&want), want, "already safe");
    }
    for long in ["é".repeat(300) + ".jpeg", "x".repeat(300), format!("a.{}", "b".repeat(300))] {
        let safe = safe_file_name(&long);
        assert!((1..=121).contains(&safe.len()), "{} bytes", safe.len());
        assert_eq!(safe.ends_with(".jpeg"), long.ends_with(".jpeg"));
        assert_eq!(safe_file_name(&safe), safe, "already safe");
    }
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
    assert!(!save_as(&png, "../CON.exe").unwrap());
    t.join().unwrap();
}
