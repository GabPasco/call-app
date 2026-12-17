//! The icons the taskbar, Alt+Tab and tray show.
//!
//! CONTRACT:
//! - `small_icon_size()`: pixels of a tray icon.
//! - `set_window_icon(window, scale, draw)`: give the window icons drawn at the
//!   exact sizes Windows uses at `scale`. Main thread only.
//!
//! Elsewhere the window icon comes from the viewport builder.

#[cfg(windows)]
pub use imp::{set_window_icon, small_icon_size};

#[cfg(windows)]
mod imp {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateIcon, DestroyIcon, GetSystemMetrics, HICON, ICON_BIG, ICON_SMALL, SM_CXSMICON,
        SendMessageW, WM_SETICON,
    };

    pub fn small_icon_size() -> u32 {
        // SAFETY: reads a system metric; no preconditions.
        let px = unsafe { GetSystemMetrics(SM_CXSMICON) };
        u32::try_from(px).ok().filter(|&px| px > 0).unwrap_or(16)
    }

    pub fn set_window_icon(window: &impl HasWindowHandle, scale: f32, draw: impl Fn(u32) -> Vec<u8>) {
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return;
        };
        set_icons(HWND(win32.hwnd.get() as *mut _), scale, draw);
    }

    /// `hwnd` must be a live window of this thread whose icons, if any, were set here.
    fn set_icons(hwnd: HWND, scale: f32, draw: impl Fn(u32) -> Vec<u8>) {
        for (kind, points) in [(ICON_BIG, 32.0), (ICON_SMALL, 16.0)] {
            let size = (points * scale).round().clamp(16.0, 256.0) as u32;
            let icon = match create_icon(size, &draw(size)) {
                Ok(icon) => icon,
                Err(e) => {
                    tracing::debug!("no {size} px window icon: {e}");
                    continue;
                }
            };
            // SAFETY: `hwnd` is live and owned by this thread (see above), and
            // `icon` stays alive until it is replaced here.
            let old = unsafe {
                SendMessageW(hwnd, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(icon.0 as isize)))
            };
            if old.0 != 0 {
                // SAFETY: the previous icon was also made here (`ui::run` gives
                // eframe and winit none to set), and the window just let go of it.
                let _ = unsafe { DestroyIcon(HICON(old.0 as *mut _)) };
            }
        }
    }

    /// An icon from `size * size` straight-alpha RGBA pixels.
    fn create_icon(size: u32, rgba: &[u8]) -> windows::core::Result<HICON> {
        assert_eq!(rgba.len(), (size * size * 4) as usize);
        let bgra: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        // One bit per pixel in rows of whole 16-bit words. All zero: the alpha
        // channel decides what shows.
        let mask = vec![0u8; (size.div_ceil(16) * 2 * size) as usize];
        // SAFETY: both buffers have the sizes `CreateIcon` reads for a
        // `size` x `size`, 1-plane, 32-bit icon, and it copies them.
        unsafe { CreateIcon(None, size as i32, size as i32, 1, 32, mask.as_ptr(), bgra.as_ptr()) }
    }

    #[cfg(test)]
    mod tests {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetIconInfo, ICONINFO, WINDOW_EX_STYLE, WINDOW_STYLE,
            WM_GETICON,
        };
        use windows::core::w;

        use super::*;

        #[test]
        fn creates_icons_at_every_scaled_size() {
            for size in [16, 20, 24, 28, 32, 40, 48, 56, 64, 96] {
                let icon = create_icon(size, &vec![0x80; (size * size * 4) as usize]).unwrap();
                let mut info = ICONINFO::default();
                // SAFETY: `icon` is valid and `info` is writable. The two bitmaps
                // it hands back are leaked, which a test can afford.
                unsafe { GetIconInfo(icon, &mut info) }.unwrap();
                assert!(info.fIcon.as_bool() && !info.hbmColor.is_invalid(), "{size} px");
                // SAFETY: created above and not in use.
                unsafe { DestroyIcon(icon) }.unwrap();
            }
        }

        #[test]
        fn window_gets_both_icons_and_swaps_them() {
            // SAFETY: a never-shown window of the built-in STATIC class, owned by
            // this thread and destroyed below.
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!("call-app icon test"),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .unwrap();
            let icons = || {
                [ICON_BIG, ICON_SMALL].map(|kind| {
                    // SAFETY: `hwnd` is live and owned by this thread.
                    unsafe { SendMessageW(hwnd, WM_GETICON, Some(WPARAM(kind as usize)), None) }.0
                })
            };
            let sizes = std::cell::RefCell::new(Vec::new());
            let draw = |size: u32| {
                sizes.borrow_mut().push(size);
                vec![0xff; (size * size * 4) as usize]
            };
            set_icons(hwnd, 1.5, draw);
            let first = icons();
            assert!(first.iter().all(|&i| i != 0), "{first:?}");
            assert_eq!(*sizes.borrow(), [48, 24], "big, then small, at 150 %");
            set_icons(hwnd, 1.0, draw);
            let second = icons();
            assert!(second.iter().all(|&i| i != 0), "{second:?}");
            for old in first.iter().filter(|&old| !second.contains(old)) {
                let mut info = ICONINFO::default();
                // SAFETY: a stale handle makes the call fail, which is the point.
                let res = unsafe { GetIconInfo(HICON(*old as *mut _), &mut info) };
                assert!(res.is_err(), "the replaced icon leaked");
            }
            // SAFETY: created above.
            unsafe { DestroyWindow(hwnd) }.unwrap();
        }

        #[test]
        fn tray_icon_size_is_sane() {
            assert!((16..=256).contains(&small_icon_size()));
        }
    }
}

#[cfg(not(windows))]
pub fn small_icon_size() -> u32 {
    32
}

#[cfg(not(windows))]
pub fn set_window_icon<T>(_window: &T, _scale: f32, _draw: impl Fn(u32) -> Vec<u8>) {}
