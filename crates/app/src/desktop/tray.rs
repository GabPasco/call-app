//! System tray icon and menu.
//!
//! CONTRACT:
//! - `Tray::new(icon, size, on_action)`: create the icon on the main (event
//!   loop) thread. `Err` if the OS has no tray we support; the caller must then
//!   not hide the window, since nothing could bring it back.
//! - `Tray::set_status(&status)`: tooltip and in-call menu entries; only
//!   touches the OS when something changed, so it can run every frame.
//! - `Tray::set_icon(icon, size)`: swap the picture; `Err` leaves the old one.
//! - Dropping the `Tray` removes the icon.
//! - `on_action` runs on the main thread (inside the event loop's message
//!   dispatch) for clicks and menu picks. It must not block. The OS event
//!   hooks are process-global and installed once, so the first `on_action`
//!   passed stays in effect for the life of the process.
//!
//! Windows only for now; other platforms get `Err` from `Tray::new`.

/// What the user picked in the tray.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Left click / double click on the icon, or "Open".
    Open,
    ToggleMute,
    HangUp,
    Quit,
}

/// What the tray shows.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    pub tooltip: String,
    /// `Some(muted)` during a call: shows "Mute"/"Unmute" and "Hang up".
    pub call: Option<bool>,
}

#[cfg(windows)]
pub use imp::Tray;

#[cfg(windows)]
mod imp {
    use std::sync::{Arc, OnceLock};

    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    use super::{Action, Status};

    type OnAction = Box<dyn Fn(Action) + Send + Sync>;

    /// The app's handler, shared by the process-global tray and menu hooks.
    static ON_ACTION: OnceLock<OnAction> = OnceLock::new();

    const ID_OPEN: &str = "open";
    const ID_MUTE: &str = "mute";
    const ID_HANG_UP: &str = "hang-up";
    const ID_QUIT: &str = "quit";

    /// The Windows tooltip buffer holds 128 UTF-16 units including the
    /// terminator, and tray-icon doesn't leave room for it.
    const TOOLTIP_MAX_UTF16: usize = 127;

    pub struct Tray {
        icon: TrayIcon,
        menu: Menu,
        mute: MenuItem,
        hang_up: MenuItem,
        shown: Status,
    }

    impl Tray {
        pub fn new(
            rgba: Vec<u8>,
            size: u32,
            on_action: impl Fn(Action) + Send + Sync + 'static,
        ) -> anyhow::Result<Self> {
            install_hooks(Box::new(on_action));
            let menu = Menu::new();
            let open = MenuItem::with_id(ID_OPEN, "Open call-app", true, None);
            let mute = MenuItem::with_id(ID_MUTE, "Mute", true, None);
            let hang_up = MenuItem::with_id(ID_HANG_UP, "Hang up", true, None);
            let quit = MenuItem::with_id(ID_QUIT, "Quit", true, None);
            menu.append(&open)?;
            menu.append(&PredefinedMenuItem::separator())?;
            menu.append(&quit)?;
            let icon = TrayIconBuilder::new()
                .with_icon(tray_icon::Icon::from_rgba(rgba, size, size)?)
                .with_tooltip("call-app")
                .with_menu(Box::new(menu.clone()))
                // Left click opens the window; the menu is on the right button.
                .with_menu_on_left_click(false)
                .build()?;
            Ok(Self {
                icon,
                menu,
                mute,
                hang_up,
                shown: Status {
                    tooltip: "call-app".into(),
                    call: None,
                },
            })
        }

        pub fn set_icon(&mut self, rgba: Vec<u8>, size: u32) -> anyhow::Result<()> {
            let icon = tray_icon::Icon::from_rgba(rgba, size, size)?;
            Ok(self.icon.set_icon(Some(icon))?)
        }

        pub fn set_status(&mut self, status: &Status) {
            if *status == self.shown {
                return;
            }
            if status.tooltip != self.shown.tooltip {
                let tip = truncate_utf16(&status.tooltip, TOOLTIP_MAX_UTF16);
                match self.icon.set_tooltip(Some(tip)) {
                    Ok(()) => self.shown.tooltip = status.tooltip.clone(),
                    Err(e) => {
                        // E.g. Explorer not up yet at sign-in: keep the old tooltip
                        // as "shown" so the next call retries, without blocking
                        // menu updates below.
                        tracing::debug!("tray tooltip: {e}");
                    }
                }
            }
            if status.call != self.shown.call {
                match (self.shown.call, status.call) {
                    (None, Some(_)) => {
                        // Right after "Open call-app".
                        let _ = self.menu.insert(&self.mute, 1);
                        let _ = self.menu.insert(&self.hang_up, 2);
                    }
                    (Some(_), None) => {
                        let _ = self.menu.remove(&self.mute);
                        let _ = self.menu.remove(&self.hang_up);
                    }
                    _ => {}
                }
                if let Some(muted) = status.call {
                    self.mute.set_text(if muted { "Unmute" } else { "Mute" });
                }
                self.shown.call = status.call;
            }
        }
    }

    /// Route the tray's clicks and menu picks to `on_action`. tray-icon and muda
    /// queue events in unbounded channels until a handler is set (mouse moves
    /// over the icon included), so a handler must always be installed.
    fn install_hooks(on_action: OnAction) {
        if ON_ACTION.set(on_action).is_err() {
            return; // already installed by an earlier tray
        }
        let act = |a: Action| {
            if let Some(f) = ON_ACTION.get() {
                f(a);
            }
        };
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| match e {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => act(Action::Open),
            _ => {}
        }));
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            let action = match e.id.0.as_str() {
                ID_OPEN => Action::Open,
                ID_MUTE => Action::ToggleMute,
                ID_HANG_UP => Action::HangUp,
                ID_QUIT => Action::Quit,
                _ => return,
            };
            act(action);
        })));
    }

    /// At most `max` UTF-16 units of `s`, cut on a char boundary.
    fn truncate_utf16(s: &str, max: usize) -> &str {
        let mut units = 0;
        for (i, c) in s.char_indices() {
            units += c.len_utf16();
            if units > max {
                return &s[..i];
            }
        }
        s
    }

    #[cfg(test)]
    mod tests {
        use super::truncate_utf16;

        #[test]
        fn tooltip_truncates_on_char_boundary() {
            assert_eq!(truncate_utf16("call-app", 127), "call-app");
            assert_eq!(truncate_utf16("abcdef", 3), "abc");
            // '😀' is two UTF-16 units: it doesn't fit in the last slot.
            assert_eq!(truncate_utf16("ab😀", 3), "ab");
            assert_eq!(truncate_utf16("ab😀", 4), "ab😀");
        }
    }
}

#[cfg(not(windows))]
pub struct Tray;

#[cfg(not(windows))]
impl Tray {
    pub fn new(
        _rgba: Vec<u8>,
        _size: u32,
        _on_action: impl Fn(Action) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        anyhow::bail!("no system tray support on this platform yet")
    }

    pub fn set_icon(&mut self, _rgba: Vec<u8>, _size: u32) -> anyhow::Result<()> {
        Ok(())
    }

    pub fn set_status(&mut self, _status: &Status) {}
}
