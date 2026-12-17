//! Show/hide the main window from any thread, even while eframe is idle.
//!
//! CONTRACT:
//! - `init(ctx, start_hidden)`: register the main window's egui context once
//!   from the eframe creation closure; returns `true` if the window starts hidden.
//! - `show_main_window()`: thread-safe; restores, shows and focuses the main
//!   window. Works while the window is hidden (see below). If the window
//!   doesn't exist yet, the request is remembered and applied once it does.
//! - `reveal_for_incoming_call()`: thread-safe; un-hides a window hidden in the
//!   tray, without taking focus (the UI then flashes the taskbar button).
//! - `hide_main_window()`, `is_hidden()`, `request_quit()`, `quitting()`,
//!   `set_cloaked(window, cloaked)`.
//!
//! # Why viewport commands and not `ShowWindow`
//!
//! Every show/hide goes through egui's `ViewportCommand::Visible`, so winit
//! performs it. winit (0.30, Windows) keeps its own `WindowFlags::VISIBLE` and
//! only calls `ShowWindow` when that flag *changes*; it also rewrites the whole
//! window style (with or without `WS_VISIBLE`) from those flags whenever any
//! other flag changes (always-on-top, maximize, ...). A raw Win32 `ShowWindow`
//! would leave winit believing the window is hidden: a later `Visible(false)`
//! would be skipped as "no change", and toggling always-on-top could hide the
//! window behind our back. Commands keep winit's state and the real window in
//! sync.
//!
//! Commands are applied at the end of the next egui pass, and eframe 0.37 does
//! run passes for a hidden window: `request_repaint` (which `send_viewport_cmd`
//! does) wakes the event loop and, since Windows sends no `WM_PAINT` to hidden
//! windows, eframe runs the pass directly (egui/#5229), throttled to one per
//! 100 ms (egui/#7776). So a show request lands within ~100 ms, from any thread.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui::{self, ViewportCommand};

/// Serialized visibility state so `HIDDEN` and the queued `ViewportCommand`s
/// always stay in order across the main, `instance-activate`, and controller
/// threads. Never held on a hot path (`is_hidden` reads the atomic mirror).
struct WindowState {
    ctx: Option<egui::Context>,
    hidden: bool,
    pending_show: bool,
    pending_reveal: bool,
}

impl WindowState {
    const fn new() -> Self {
        Self {
            ctx: None,
            hidden: false,
            pending_show: false,
            pending_reveal: false,
        }
    }

    fn init(&mut self, ctx: egui::Context, start_hidden: bool, mut emit: impl FnMut(ViewportCommand)) -> bool {
        if self.ctx.is_some() {
            return self.hidden;
        }
        self.ctx = Some(ctx);
        let pending_show = std::mem::take(&mut self.pending_show);
        let pending_reveal = std::mem::take(&mut self.pending_reveal);
        if pending_show {
            // An explicit show (e.g. a second launch) wins over `start_hidden`.
            self.apply_show(true, &mut emit);
        } else if pending_reveal {
            // A call rang while the app was starting: don't leave it ringing
            // with no window.
            self.apply_show(false, &mut emit);
        } else if start_hidden {
            self.apply_hide(&mut emit);
        }
        self.hidden
    }

    fn show(&mut self, mut emit: impl FnMut(ViewportCommand)) {
        if self.ctx.is_some() {
            self.pending_show = false;
            self.pending_reveal = false;
            self.apply_show(true, &mut emit);
        } else {
            self.pending_show = true;
        }
    }

    fn reveal_for_incoming_call(&mut self, mut emit: impl FnMut(ViewportCommand)) {
        if self.ctx.is_some() {
            if self.hidden {
                self.apply_show(false, &mut emit);
            }
        } else {
            self.pending_reveal = true;
        }
    }

    fn hide(&mut self, mut emit: impl FnMut(ViewportCommand)) {
        if self.ctx.is_some() {
            self.apply_hide(&mut emit);
        }
    }

    fn apply_show(&mut self, focus: bool, emit: &mut impl FnMut(ViewportCommand)) {
        self.hidden = false;
        emit(ViewportCommand::Visible(true));
        if focus {
            // A no-op unless minimized (winit compares with the real state).
            emit(ViewportCommand::Minimized(false));
            // winit's focus works around the foreground lock (synthetic Alt press +
            // SetForegroundWindow); the click on the tray icon or the second launch
            // that led here also grants us the foreground right.
            emit(ViewportCommand::Focus);
        }
    }

    fn apply_hide(&mut self, emit: &mut impl FnMut(ViewportCommand)) {
        self.hidden = true;
        emit(ViewportCommand::Visible(false));
    }
}

static STATE: Mutex<WindowState> = Mutex::new(WindowState::new());
/// Lock-free mirror of `STATE.hidden` for `is_hidden()`, updated under `STATE`.
static HIDDEN: AtomicBool = AtomicBool::new(false);
/// The user asked to quit; a close request must not be turned into a hide.
static QUITTING: AtomicBool = AtomicBool::new(false);

fn lock_state() -> std::sync::MutexGuard<'static, WindowState> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Register the main window's egui context. Call once, from the eframe
/// creation closure. With `start_hidden`, the window is hidden right after its
/// first frame (eframe always shows the root window after painting it once, so
/// `ViewportBuilder::with_visible(false)` alone is not enough). A show or
/// incoming call requested earlier wins over `start_hidden`. Returns `true` if
/// the window starts hidden.
pub fn init(ctx: &egui::Context, start_hidden: bool) -> bool {
    let mut s = lock_state();
    let hidden = s.init(ctx.clone(), start_hidden, |cmd| ctx.send_viewport_cmd(cmd));
    HIDDEN.store(hidden, Ordering::Release);
    hidden
}

/// Show, restore and focus the main window. Safe to call from any thread.
pub fn show_main_window() {
    let mut s = lock_state();
    let ctx = s.ctx.clone();
    s.show(|cmd| {
        if let Some(ctx) = &ctx {
            ctx.send_viewport_cmd(cmd);
        }
    });
    HIDDEN.store(s.hidden, Ordering::Release);
}

/// Bring back a window hidden in the tray because a call is coming in. Doesn't
/// take focus (the user may be typing elsewhere); the UI requests attention.
/// Does nothing if the window isn't hidden. Safe to call from any thread.
pub fn reveal_for_incoming_call() {
    let mut s = lock_state();
    let ctx = s.ctx.clone();
    s.reveal_for_incoming_call(|cmd| {
        if let Some(ctx) = &ctx {
            ctx.send_viewport_cmd(cmd);
        }
    });
    HIDDEN.store(s.hidden, Ordering::Release);
}

/// Hide the main window (to the tray). Safe to call from any thread.
pub fn hide_main_window() {
    let mut s = lock_state();
    let ctx = s.ctx.clone();
    s.hide(|cmd| {
        if let Some(ctx) = &ctx {
            ctx.send_viewport_cmd(cmd);
        }
    });
    HIDDEN.store(s.hidden, Ordering::Release);
}

/// True while the window is hidden in the tray. The UI skips drawing and stops
/// its repaint timers then, so a hidden app costs nothing.
pub fn is_hidden() -> bool {
    HIDDEN.load(Ordering::Acquire)
}

/// Quit for real (tray menu "Quit"): close the window, bypassing close-to-tray.
pub fn request_quit() {
    QUITTING.store(true, Ordering::SeqCst);
    let s = lock_state();
    if let Some(ctx) = &s.ctx {
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }
}

/// The user asked to quit; a close request must not be turned into a hide.
pub fn quitting() -> bool {
    QUITTING.load(Ordering::SeqCst)
}

/// Cloak or uncloak the OS window in DWM (Windows). Used during `--background`
/// startup so eframe's unavoidable first-frame `ShowWindow` doesn't visibly
/// flash a blank window before `Visible(false)` hides it.
#[cfg(windows)]
pub fn set_cloaked(window: &impl raw_window_handle::HasWindowHandle, cloaked: bool) {
    use raw_window_handle::RawWindowHandle;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut _);
    let value = i32::from(cloaked);
    // SAFETY: `hwnd` is borrowed from a live window handle on the main thread,
    // and `value` is a 4-byte Win32 `BOOL` as `DWMWA_CLOAK` requires.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            (&raw const value).cast(),
            std::mem::size_of::<i32>() as u32,
        )
    };
}

/// No-op on platforms without DWM cloaking.
#[cfg(not(windows))]
pub fn set_cloaked<T>(_window: &T, _cloaked: bool) {}

/// Give a window without OS decorations the look of a normal Windows 11 one:
/// rounded corners and the DWM drop shadow (which DWM only draws when part of
/// the frame is extended into the client area; one pixel at the top is enough
/// and stays hidden under the app's own paint).
#[cfg(windows)]
pub fn style_frameless(window: &impl raw_window_handle::HasWindowHandle) {
    use raw_window_handle::RawWindowHandle;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmExtendFrameIntoClientArea,
        DwmSetWindowAttribute,
    };
    use windows::Win32::UI::Controls::MARGINS;

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut _);
    let corner = DWMWCP_ROUND;
    let margins = MARGINS {
        cxLeftWidth: 0,
        cxRightWidth: 0,
        cyTopHeight: 1,
        cyBottomHeight: 0,
    };
    // SAFETY: `hwnd` is borrowed from a live window handle on the main thread;
    // `corner` is the 4-byte `DWM_WINDOW_CORNER_PREFERENCE` the attribute takes
    // (Windows 10 rejects the attribute, which is harmless), and `margins` lives
    // for the duration of the call.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            std::mem::size_of_val(&corner) as u32,
        );
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
}

/// No-op where the OS draws the window frame.
#[cfg(not(windows))]
pub fn style_frameless<T>(_window: &T) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_hidden_hides_and_reveals_for_call() {
        let mut s = WindowState::new();
        let mut cmds = Vec::new();
        assert!(s.init(egui::Context::default(), true, |c| cmds.push(c)));
        assert!(s.hidden);
        assert_eq!(cmds, vec![ViewportCommand::Visible(false)]);

        cmds.clear();
        s.reveal_for_incoming_call(|c| cmds.push(c));
        assert!(!s.hidden);
        assert_eq!(cmds, vec![ViewportCommand::Visible(true)]);

        // Calling reveal while already visible is a no-op and leaves no pending flag.
        cmds.clear();
        s.reveal_for_incoming_call(|c| cmds.push(c));
        assert!(cmds.is_empty());
        assert!(!s.pending_reveal);
    }

    #[test]
    fn early_show_wins_over_start_hidden_and_reveal() {
        let mut s = WindowState::new();
        let mut cmds = Vec::new();
        s.reveal_for_incoming_call(|c| cmds.push(c));
        s.show(|c| cmds.push(c));
        assert!(cmds.is_empty());

        assert!(!s.init(egui::Context::default(), true, |c| cmds.push(c)));
        assert!(!s.hidden);
        assert_eq!(
            cmds,
            vec![
                ViewportCommand::Visible(true),
                ViewportCommand::Minimized(false),
                ViewportCommand::Focus,
            ]
        );
    }

    #[test]
    fn early_incoming_call_wins_over_start_hidden() {
        let mut s = WindowState::new();
        let mut cmds = Vec::new();
        s.reveal_for_incoming_call(|c| cmds.push(c));
        assert!(!s.init(egui::Context::default(), true, |c| cmds.push(c)));
        assert!(!s.hidden);
        assert_eq!(cmds, vec![ViewportCommand::Visible(true)]);
    }

    #[test]
    fn hide_then_show_focuses() {
        let mut s = WindowState::new();
        let mut cmds = Vec::new();
        assert!(!s.init(egui::Context::default(), false, |c| cmds.push(c)));
        assert!(cmds.is_empty());

        s.hide(|c| cmds.push(c));
        assert!(s.hidden);
        assert_eq!(cmds, vec![ViewportCommand::Visible(false)]);

        cmds.clear();
        s.show(|c| cmds.push(c));
        assert!(!s.hidden);
        assert_eq!(
            cmds,
            vec![
                ViewportCommand::Visible(true),
                ViewportCommand::Minimized(false),
                ViewportCommand::Focus,
            ]
        );
    }
}
