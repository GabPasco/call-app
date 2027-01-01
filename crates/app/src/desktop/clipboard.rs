//! Put a file on the clipboard, as copying it in the file manager does, so it can
//! be pasted there, into another app, or back into a chat.
//!
//! CONTRACT: `copy_file(path)` blocks briefly (the clipboard is shared with every
//! app); call it on a worker thread. Windows only for now.

use std::path::Path;

pub fn copy_file(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("The file is no longer there.".into());
    }
    imp::copy_file(path)
}

#[cfg(not(windows))]
mod imp {
    pub fn copy_file(_path: &std::path::Path) -> Result<(), String> {
        Err("Copying files isn't supported on this system yet.".into())
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::time::Duration;

    // Declared here because the app's `windows` features don't include the clipboard.
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(owner: *mut c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn CloseClipboard() -> i32;
        fn SetClipboardData(format: u32, mem: *mut c_void) -> *mut c_void;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalLock(mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(mem: *mut c_void) -> i32;
        fn GlobalFree(mem: *mut c_void) -> *mut c_void;
    }

    pub const CF_HDROP: u32 = 15;
    const GMEM_MOVEABLE: u32 = 2;
    const BUSY: &str = "Another app is using the clipboard. Try again.";

    /// A DROPFILES header (20 bytes: offset of the list, drop point, flags, wide
    /// chars) and a list of one path, ended by an empty one.
    pub fn drop_list(path: &Path) -> Vec<u8> {
        let mut v = Vec::new();
        for field in [20u32, 0, 0, 0, 1] {
            v.extend_from_slice(&field.to_le_bytes());
        }
        for unit in path.as_os_str().encode_wide().chain([0, 0]) {
            v.extend_from_slice(&unit.to_le_bytes());
        }
        v
    }

    pub fn copy_file(path: &Path) -> Result<(), String> {
        let data = drop_list(path);
        // SAFETY: the block is `data.len()` bytes and only written while locked. The
        // clipboard is closed on every path after opening it. Windows owns the block
        // once SetClipboardData succeeds; otherwise it is freed here.
        unsafe {
            let mem = GlobalAlloc(GMEM_MOVEABLE, data.len());
            if mem.is_null() {
                return Err("Out of memory.".into());
            }
            let at = GlobalLock(mem);
            if at.is_null() {
                GlobalFree(mem);
                return Err("Out of memory.".into());
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), at.cast::<u8>(), data.len());
            GlobalUnlock(mem);
            // Clipboard managers hold it for a moment after every change.
            let opened = (0..10).any(|i| {
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(20));
                }
                OpenClipboard(std::ptr::null_mut()) != 0
            });
            if !opened {
                GlobalFree(mem);
                return Err(BUSY.into());
            }
            let ok = EmptyClipboard() != 0 && !SetClipboardData(CF_HDROP, mem).is_null();
            CloseClipboard();
            if !ok {
                GlobalFree(mem);
                return Err(BUSY.into());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn drop_list_has_header_and_double_terminated_wide_path() {
            let d = drop_list(Path::new("C:\\é.png"));
            assert_eq!(&d[..4], &20u32.to_le_bytes());
            assert_eq!(&d[16..20], &1u32.to_le_bytes());
            let wide: Vec<u16> = d[20..].chunks(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
            assert_eq!(String::from_utf16(&wide[..8]).unwrap(), "C:\\é.png");
            assert_eq!(&wide[8..], &[0, 0]);
        }

        #[link(name = "user32")]
        unsafe extern "system" {
            fn CreateWindowStationW(name: *const u16, flags: u32, access: u32, attrs: *const c_void) -> *mut c_void;
            fn SetProcessWindowStation(station: *mut c_void) -> i32;
            fn GetClipboardData(format: u32) -> *mut c_void;
        }
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn DragQueryFileW(drop: *mut c_void, i: u32, buf: *mut u16, len: u32) -> u32;
        }

        /// Run by itself (`cargo test -p call-app copied_file -- --ignored`): it moves
        /// the whole process to a window station of its own, which has its own
        /// clipboard, so the user's isn't touched.
        #[test]
        #[ignore = "moves the process to another window station"]
        fn copied_file_is_on_the_clipboard() {
            const WINSTA_ALL_ACCESS: u32 = 0x37f;
            let path = std::env::current_exe().unwrap();
            // SAFETY: plain calls with valid arguments; the buffer is as long as said,
            // and the clipboard's data is only read while it is open.
            let copied = unsafe {
                let station = CreateWindowStationW(std::ptr::null(), 0, WINSTA_ALL_ACCESS, std::ptr::null());
                assert!(!station.is_null() && SetProcessWindowStation(station) != 0, "no window station");
                super::super::copy_file(&path).unwrap();
                assert_ne!(OpenClipboard(std::ptr::null_mut()), 0);
                let drop = GetClipboardData(CF_HDROP);
                assert!(!drop.is_null(), "no files on the clipboard");
                assert_eq!(DragQueryFileW(drop, u32::MAX, std::ptr::null_mut(), 0), 1);
                let mut buf = [0u16; 1024];
                let n = DragQueryFileW(drop, 0, buf.as_mut_ptr(), buf.len() as u32);
                CloseClipboard();
                String::from_utf16(&buf[..n as usize]).unwrap()
            };
            assert_eq!(Path::new(&copied), path);
        }
    }
}
