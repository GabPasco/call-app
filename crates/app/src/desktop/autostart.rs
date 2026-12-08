//! Launch at sign-in (Windows: `HKCU\...\CurrentVersion\Run`).
//!
//! CONTRACT (owned by the autostart agent):
//! - `sync(enabled, profile)`: make the OS entry match the config. Called once at
//!   GUI startup and whenever the setting changes. Never fails loudly.
//! - `state()`: what the OS currently says, for the settings UI.
//!
//! On Windows the entry is the `call-app` value under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, holding
//! `"<exe>" --background` (the updater swaps the exe in place, so the path stays
//! valid). Task Manager's "Startup apps" toggle lives in
//! `...\Explorer\StartupApproved\Run`: it is only ever read, never written, so a
//! user who turned the app off there keeps it off.
//!
//! The entry is never touched by debug builds (a `target\debug` exe must not start
//! at sign-in) or with `--profile` (test identities), and is a no-op elsewhere.

use std::ffi::OsString;
use std::path::Path;

use crate::config::sanitize_profile;

/// What the OS startup entry looks like right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Registered and allowed to run.
    Enabled,
    /// Not registered.
    Disabled,
    /// Registered, but the user turned it off in Task Manager / Settings > Apps > Startup.
    DisabledByUser,
    /// Not available here (debug build, `--profile`, or unsupported OS).
    Unsupported,
}

/// Argument the startup entry passes so the app starts hidden in the tray.
const BACKGROUND_ARG: &str = "--background";

/// Make the OS startup entry match `enabled`. Logs failures; never panics.
pub fn sync(enabled: bool, profile: Option<&str>) {
    if unsupported_reason(profile).is_some() {
        return;
    }
    imp::sync(enabled);
}

/// What the OS currently says (reads the registry: cache it in the UI).
pub fn state(profile: Option<&str>) -> State {
    if unsupported_reason(profile).is_some() {
        return State::Unsupported;
    }
    imp::state()
}

/// Why launching at sign-in isn't available, if it isn't (for the settings UI).
pub fn unsupported_reason(profile: Option<&str>) -> Option<&'static str> {
    if !cfg!(windows) {
        Some("Not available on this platform yet.")
    } else if cfg!(debug_assertions) {
        Some("Not available in development builds.")
    } else if profile.map(sanitize_profile).is_some_and(|p| !p.is_empty()) {
        Some("Not available when running with --profile.")
    } else {
        None
    }
}

/// The command line stored in the Run value. The path is quoted because it may
/// contain spaces (Windows paths can't contain `"`).
#[cfg_attr(not(windows), allow(dead_code))]
fn command_line(exe: &Path) -> OsString {
    let mut cmd = OsString::from("\"");
    cmd.push(exe.as_os_str());
    cmd.push("\" ");
    cmd.push(BACKGROUND_ARG);
    cmd
}

/// Whether `StartupApproved\Run` data says the user disabled the entry. The first
/// byte is 0x02/0x06 when enabled and 0x03/0x07 when disabled (the rest is the
/// time it was disabled); a missing or empty value means enabled.
#[cfg_attr(not(windows), allow(dead_code))]
fn disabled_by_user(approved: &[u8]) -> bool {
    approved.first().is_some_and(|b| b & 1 == 1)
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_ROUTINE_FLAGS, REG_SZ, RRF_NOEXPAND, RRF_RT_ANY,
        RRF_RT_REG_BINARY, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    };
    use windows::core::{PCWSTR, w};

    use super::{State, command_line, disabled_by_user};

    const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    const APPROVED_KEY: PCWSTR =
        w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
    /// Value name in both keys.
    const NAME: PCWSTR = w!("call-app");

    pub fn sync(enabled: bool) {
        if !enabled {
            match read(RUN_KEY, RRF_RT_ANY | RRF_NOEXPAND) {
                Ok(None) => {}
                _ => match delete() {
                    Ok(()) => tracing::info!("removed the sign-in startup entry"),
                    Err(e) => tracing::warn!("couldn't remove the sign-in startup entry: {e}"),
                },
            }
            return;
        }
        let exe = match crate::update::exe_path() {
            Ok(exe) => exe,
            Err(e) => {
                tracing::warn!("couldn't register to start at sign-in: {e:#}");
                return;
            }
        };
        let want: Vec<u16> = command_line(&exe).encode_wide().collect();
        let current = read(RUN_KEY, RRF_RT_ANY | RRF_NOEXPAND).ok().flatten();
        if current.is_some_and(|bytes| utf16_trimmed(&bytes) == want) {
            return;
        }
        match write(&want) {
            Ok(()) => tracing::info!("registered to start at sign-in ({})", exe.display()),
            Err(e) => tracing::warn!("couldn't register to start at sign-in: {e}"),
        }
    }

    pub fn state() -> State {
        match read(RUN_KEY, RRF_RT_ANY | RRF_NOEXPAND) {
            Ok(Some(_)) => {}
            Ok(None) => return State::Disabled,
            Err(e) => {
                tracing::debug!("couldn't read the sign-in startup entry: {e}");
                return State::Disabled;
            }
        }
        match read(APPROVED_KEY, RRF_RT_REG_BINARY) {
            Ok(Some(data)) if disabled_by_user(&data) => State::DisabledByUser,
            _ => State::Enabled,
        }
    }

    /// A registry value's bytes, `None` if it doesn't exist.
    fn read(subkey: PCWSTR, flags: REG_ROUTINE_FLAGS) -> windows::core::Result<Option<Vec<u8>>> {
        let mut len = 0u32;
        // SAFETY: size query with no data buffer; the key and value names are
        // static NUL-terminated UTF-16 strings and `len` outlives the call.
        let err = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, subkey, NAME, flags, None, None, Some(&mut len))
        };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        err.ok()?;
        let mut buf = vec![0u8; len as usize];
        // SAFETY: `buf` has `len` writable bytes and `len` tells RegGetValueW so; it
        // writes at most that many and stores the actual size back in `len`.
        let err = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey,
                NAME,
                flags,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        err.ok()?;
        buf.truncate(len as usize);
        Ok(Some(buf))
    }

    fn write(cmd: &[u16]) -> windows::core::Result<()> {
        let data: Vec<u16> = cmd.iter().copied().chain(Some(0)).collect();
        // SAFETY: `data` is a NUL-terminated UTF-16 string that outlives the call,
        // and `cbdata` is its size in bytes including the NUL, as REG_SZ requires.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                NAME,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                (data.len() * 2) as u32,
            )
        }
        .ok()
    }

    fn delete() -> windows::core::Result<()> {
        // SAFETY: static NUL-terminated key and value names.
        let err = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, NAME) };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        err.ok()
    }

    /// Registry string bytes as UTF-16, without the trailing NUL(s).
    fn utf16_trimmed(bytes: &[u8]) -> Vec<u16> {
        let mut s: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        while s.last() == Some(&0) {
            s.pop();
        }
        s
    }
}

#[cfg(not(windows))]
mod imp {
    use super::State;

    pub fn sync(_enabled: bool) {}

    pub fn state() -> State {
        State::Unsupported
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_quotes_the_path() {
        let cmd = command_line(Path::new(r"C:\Program Files\call app\call-app.exe"));
        assert_eq!(
            cmd.to_str().unwrap(),
            r#""C:\Program Files\call app\call-app.exe" --background"#
        );
    }

    #[test]
    fn startup_approved_bytes() {
        assert!(!disabled_by_user(&[]));
        assert!(!disabled_by_user(&[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(!disabled_by_user(&[0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(disabled_by_user(&[0x03, 1, 2, 3, 4, 5, 6, 7, 0, 0, 0, 0]));
        assert!(disabled_by_user(&[0x07, 1, 2, 3, 4, 5, 6, 7, 0, 0, 0, 0]));
    }

    #[test]
    fn profiles_and_dev_builds_are_unsupported() {
        assert!(unsupported_reason(Some("a")).is_some());
        assert_eq!(state(Some("a")), State::Unsupported);
        // Whitespace-only profiles fall back to the default profile.
        assert_eq!(unsupported_reason(Some("  ")), unsupported_reason(None));
        if cfg!(debug_assertions) {
            assert_eq!(state(None), State::Unsupported);
        }
    }
}
