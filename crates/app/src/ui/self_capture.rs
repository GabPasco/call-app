//! Keeps call-app's own window out of our screen share while it shows the peer's.
//!
//! When both people share and we share a whole monitor, our call window (showing
//! *their* screen) would be captured and sent back: they'd see their own screen
//! mirrored inside ours, a frame or two late, and the encoder would spend the call's
//! bandwidth on that moving picture. Excluding the window from capture
//! (`WDA_EXCLUDEFROMCAPTURE`, Windows 10 2004+) fixes both; Windows.Graphics.Capture
//! honors it, so the peer sees what is behind our window instead. It is only set
//! while that loop could happen, because it also hides the window from other
//! capture tools, and the user can turn it off (`Config::hide_self_from_share`). Before Windows 10 2004 the OS treats the flag as `WDA_MONITOR`:
//! the window is captured as a black rectangle instead, which still breaks the loop.

use std::sync::atomic::{AtomicBool, Ordering};

use call_video::SourceKind;

use crate::call::CallInfo;

/// Whether our window should be hidden from screen capture: the setting is on and
/// we share a monitor (window shares never include us) while a remote screen is
/// on display.
pub fn wanted(enabled: bool, in_call: bool, info: Option<&CallInfo>) -> bool {
    enabled
        && in_call
        && info.is_some_and(|c| {
            c.sharing.is_some()
                && c.watched().is_some()
                && c.sharing_source
                    .as_ref()
                    .is_some_and(|s| s.kind == SourceKind::Monitor)
        })
}

/// What was last applied, so the OS is only called when it changes.
static APPLIED: AtomicBool = AtomicBool::new(false);

/// Apply [`wanted`]'s answer to our windows. Call from the UI thread (it owns them);
/// cheap when nothing changes.
pub fn sync(exclude: bool) {
    if APPLIED.swap(exclude, Ordering::Relaxed) == exclude {
        return;
    }
    tracing::debug!("call window hidden from screen capture: {exclude}");
    imp::apply(exclude);
}

#[cfg(windows)]
mod imp {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, IsWindowVisible, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
        WDA_NONE,
    };
    use windows::core::BOOL;

    unsafe extern "system" fn set_one(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let affinity = if lparam.0 != 0 {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        // SAFETY: `hwnd` comes from EnumThreadWindows for a live top-level window of
        // this thread (so of this process, as SetWindowDisplayAffinity requires). A
        // failure only leaves that window as it was (before Windows 10 2004 the call
        // succeeds and acts as WDA_MONITOR: captured as black).
        unsafe {
            if IsWindowVisible(hwnd).as_bool()
                && let Err(e) = SetWindowDisplayAffinity(hwnd, affinity)
            {
                tracing::debug!("SetWindowDisplayAffinity failed: {e}");
            }
        }
        BOOL(1)
    }

    pub(super) fn apply(exclude: bool) {
        // SAFETY: plain Win32 calls on the calling (UI) thread; `set_one` matches
        // WNDENUMPROC and only reads its arguments.
        unsafe {
            let _ = EnumThreadWindows(
                GetCurrentThreadId(),
                Some(set_one),
                LPARAM(isize::from(exclude)),
            );
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub(super) fn apply(_exclude: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use call_video::CaptureSource;

    fn info(sharing: Option<SourceKind>, remote: bool) -> CallInfo {
        let mut c = CallInfo::new("Bob".into(), "peer".into(), false);
        if let Some(kind) = sharing {
            c.sharing = Some("src".into());
            c.sharing_source = Some(CaptureSource {
                id: 1,
                name: "src".into(),
                kind,
            });
        }
        if remote {
            c.peers[0].remote_share = Some((1920, 1080));
            c.watched_share = Some("peer".into());
        }
        c
    }

    #[test]
    fn hidden_only_while_a_monitor_share_would_mirror_their_screen() {
        // Both share, ours a monitor: the call window would loop back to them.
        assert!(wanted(true, true, Some(&info(Some(SourceKind::Monitor), true))));
        // Peer shares, but we are not watching them: nothing to mirror.
        let mut unwatched = info(Some(SourceKind::Monitor), true);
        unwatched.watched_share = None;
        assert!(!wanted(true, true, Some(&unwatched)));
        // A window share never includes us; one-way shares have nothing to mirror.
        assert!(!wanted(true, true, Some(&info(Some(SourceKind::Window), true))));
        assert!(!wanted(true, true, Some(&info(Some(SourceKind::Monitor), false))));
        assert!(!wanted(true, true, Some(&info(None, true))));
        // Outside a call (or after it ended) the window is always capturable again.
        assert!(!wanted(true, false, Some(&info(Some(SourceKind::Monitor), true))));
        assert!(!wanted(true, true, None));
        // Turned off in settings: never hidden.
        assert!(!wanted(false, true, Some(&info(Some(SourceKind::Monitor), true))));
    }
}
