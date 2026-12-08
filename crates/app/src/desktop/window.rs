//! Show/hide the main window from any thread, even while eframe is idle.
//!
//! CONTRACT (owned by the tray agent):
//! - `show_main_window()`: thread-safe; restores, shows and focuses the main
//!   window. Works while the window is hidden (see below). If the window
//!   doesn't exist yet, the request is remembered and applied once it does.
//! - `reveal_for_incoming_call()`: thread-safe; un-hides a window hidden in the
//!   tray, without taking focus (the UI then flashes the taskbar button).
//! - `hide_main_window()`, `is_hidden()`, `request_quit()`, `quitting()`.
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

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui::{self, ViewportCommand};

static CTX: OnceLock<egui::Context> = OnceLock::new();
/// We hid the window (to the tray) and haven't shown it since.
static HIDDEN: AtomicBool = AtomicBool::new(false);
/// A show was requested before the window existed.
static PENDING_SHOW: AtomicBool = AtomicBool::new(false);
/// A call came in before the window existed, or while `init` was hiding it.
static PENDING_REVEAL: AtomicBool = AtomicBool::new(false);
/// The user chose Quit: the next close request must go through.
static QUITTING: AtomicBool = AtomicBool::new(false);

/// Register the main window's egui context. Call once, from the eframe
/// creation closure. With `start_hidden`, the window is hidden right after its
/// first frame (eframe always shows the root window after painting it once, so
/// `ViewportBuilder::with_visible(false)` alone is not enough). A show requested
/// earlier (e.g. by a second launch) wins over `start_hidden`.
pub fn init(ctx: &egui::Context, start_hidden: bool) {
    if CTX.set(ctx.clone()).is_err() {
        return;
    }
    if start_hidden {
        hide_main_window();
    }
    if PENDING_SHOW.swap(false, Ordering::SeqCst) {
        show(ctx, true);
    } else if PENDING_REVEAL.swap(false, Ordering::SeqCst) {
        // A call rang while the app was still starting (or raced the hide
        // above): don't leave it ringing with no window.
        show(ctx, false);
    }
}

/// Show, restore and focus the main window. Safe to call from any thread.
pub fn show_main_window() {
    // Flag first, then look for the context: whichever of this and `init` comes
    // second sees both and applies the show exactly once.
    PENDING_SHOW.store(true, Ordering::SeqCst);
    if let Some(ctx) = CTX.get()
        && PENDING_SHOW.swap(false, Ordering::SeqCst)
    {
        show(ctx, true);
    }
}

/// Bring back a window hidden in the tray because a call is coming in. Doesn't
/// take focus (the user may be typing elsewhere); the UI requests attention.
/// Does nothing if the window isn't hidden. Safe to call from any thread.
pub fn reveal_for_incoming_call() {
    // Flag first, like `show_main_window`: if `init` hasn't finished hiding the
    // window yet, it sees the flag afterwards and reveals it.
    PENDING_REVEAL.store(true, Ordering::SeqCst);
    if let Some(ctx) = CTX.get()
        && HIDDEN.load(Ordering::SeqCst)
        && PENDING_REVEAL.swap(false, Ordering::SeqCst)
    {
        show(ctx, false);
    }
}

fn show(ctx: &egui::Context, focus: bool) {
    HIDDEN.store(false, Ordering::SeqCst);
    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
    if focus {
        // A no-op unless minimized (winit compares with the real state).
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        // winit's focus works around the foreground lock (synthetic Alt press +
        // SetForegroundWindow); the click on the tray icon or the second launch
        // that led here also grants us the foreground right.
        ctx.send_viewport_cmd(ViewportCommand::Focus);
    }
    // `send_viewport_cmd` requested the repaint that applies the commands.
}

/// Hide the main window (to the tray). Safe to call from any thread.
pub fn hide_main_window() {
    let Some(ctx) = CTX.get() else { return };
    HIDDEN.store(true, Ordering::SeqCst);
    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
}

/// True while the window is hidden in the tray. The UI skips drawing and stops
/// its repaint timers then, so a hidden app costs nothing.
pub fn is_hidden() -> bool {
    HIDDEN.load(Ordering::Relaxed)
}

/// Quit for real (tray menu "Quit"): close the window, bypassing close-to-tray.
pub fn request_quit() {
    QUITTING.store(true, Ordering::SeqCst);
    if let Some(ctx) = CTX.get() {
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }
}

/// The user asked to quit; a close request must not be turned into a hide.
pub fn quitting() -> bool {
    QUITTING.load(Ordering::SeqCst)
}
