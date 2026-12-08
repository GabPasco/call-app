//! Desktop shell integration: launch at sign-in, system tray, single instance.
//!
//! OS-specific code stays inside these modules behind `#[cfg(windows)]`; other
//! platforms get no-op fallbacks so Linux/macOS backends can plug in later.

pub mod autostart;
pub mod single_instance;
pub mod tray;
pub mod window;
