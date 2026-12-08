//! One GUI instance per profile. A second launch wakes the first one up.
//!
//! CONTRACT:
//! - `acquire(profile, activate)`: `Some(guard)` if we are the first instance;
//!   `None` if another instance already runs (with `activate`, it has been told
//!   to show its window); the caller should then exit.
//!   Never fails: if the OS objects can't be created, the app runs without the
//!   single-instance guarantee.
//! - `Guard::on_activate(f)`: run `f` (on a background thread) each time another
//!   launch asks this instance to show itself. The GUI passes
//!   `desktop::window::show_main_window`.
//!
//! Windows: a named mutex marks the running instance and a named auto-reset event
//! carries "show yourself" requests (both in the session's `Local\` namespace, so
//! other signed-in users are unaffected). Dropping the [`Guard`] releases the
//! mutex, so a process that relaunches itself (the updater's "Restart now") must
//! drop it first. Only the GUI uses this; terminal subcommands never do.

use crate::config::sanitize_profile;

/// Proof that this process is the running instance for its profile. Keep it alive
/// for the whole GUI run.
pub struct Guard {
    #[cfg(windows)]
    inner: imp::Inner,
}

impl Guard {
    /// Call `f` on a background thread each time another launch asks this
    /// instance to show itself. Call it once; later calls do nothing.
    pub fn on_activate(&self, f: impl Fn() + Send + 'static) {
        #[cfg(windows)]
        self.inner.on_activate(f);
        #[cfg(not(windows))]
        let _ = f;
    }
}

/// Become the running instance for `profile`, or (with `activate`) wake the one
/// that already is. `activate` is false for the sign-in autostart launch, which
/// must not pop up a window the user started earlier.
pub fn acquire(profile: Option<&str>, activate: bool) -> Option<Guard> {
    #[cfg(windows)]
    {
        imp::acquire(&object_names(profile), activate).map(|inner| Guard { inner })
    }
    #[cfg(not(windows))]
    {
        let _ = (profile, activate);
        Some(Guard {})
    }
}

/// Mutex and event names for `profile`. Sanitized profiles only contain
/// `[A-Za-z0-9_-]`, so the `.` separator keeps them from colliding with each other
/// or with the default profile.
#[cfg_attr(not(windows), allow(dead_code))]
fn object_names(profile: Option<&str>) -> (String, String) {
    match profile.map(sanitize_profile).filter(|p| !p.is_empty()) {
        Some(p) => (
            format!(r"Local\call-app.instance.{p}"),
            format!(r"Local\call-app.activate.{p}"),
        ),
        None => (
            r"Local\call-app.instance".to_string(),
            r"Local\call-app.activate".to_string(),
        ),
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::Mutex;

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, INFINITE, SetEvent, WaitForSingleObject,
    };
    use windows::core::HSTRING;

    /// A kernel handle this module owns. Kernel handles may be used from any thread.
    struct Handle(HANDLE);

    // SAFETY: a kernel object handle is a process-wide value with no thread
    // affinity; synchronization objects are made to be used across threads.
    unsafe impl Send for Handle {}

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: we own this handle and close it exactly once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    pub struct Inner {
        /// Held (open) for as long as this is the running instance.
        _mutex: Option<Handle>,
        /// Handed to the activation thread by `on_activate`.
        event: Mutex<Option<Handle>>,
    }

    /// `None` if another instance runs (and was asked to show itself).
    pub fn acquire((mutex_name, event_name): &(String, String), activate: bool) -> Option<Inner> {
        // The event is created (or opened) before the mutex, so a second launch
        // always has it to signal, even while the first one is still starting.
        // SAFETY: default security attributes; the name is a valid HSTRING that
        // outlives the call. Auto-reset, initially unsignaled.
        let event = match unsafe { CreateEventW(None, false, false, &HSTRING::from(event_name)) } {
            Ok(h) => Some(Handle(h)),
            Err(e) => {
                tracing::warn!("single instance: couldn't create the activation event: {e}");
                None
            }
        };
        let mutex_name = HSTRING::from(mutex_name);
        // SAFETY: as above; we don't take ownership, the open handle is the lock.
        let mutex = unsafe { CreateMutexW(None, false, &mutex_name) };
        // SAFETY: reads this thread's last error right after CreateMutexW, which
        // sets ERROR_ALREADY_EXISTS on success when the mutex existed, while
        // `mutex_name` is still alive (so HeapFree cannot clobber it).
        let existed = mutex.is_ok() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let mutex = match mutex {
            Ok(h) => Some(Handle(h)),
            Err(e) => {
                // Not worth refusing to start over: run without the guarantee.
                tracing::warn!("single instance: couldn't create the instance mutex: {e}");
                None
            }
        };
        if existed {
            if activate && let Some(event) = &event {
                // We were just launched by the user, so we may hand our foreground
                // right to the running instance; otherwise Windows' foreground lock
                // can keep its window from coming to the front.
                // SAFETY: plain Win32 call with a constant argument; failure only
                // means the window may flash instead of coming forward.
                let _ = unsafe {
                    windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                        windows::Win32::UI::WindowsAndMessaging::ASFW_ANY,
                    )
                };
                // SAFETY: `event` is a live event handle we opened above.
                if let Err(e) = unsafe { SetEvent(event.0) } {
                    tracing::warn!("single instance: couldn't wake the running instance: {e}");
                }
            }
            return None;
        }
        Some(Inner { _mutex: mutex, event: Mutex::new(event) })
    }

    impl Inner {
        pub fn on_activate(&self, f: impl Fn() + Send + 'static) {
            let Some(event) = self.event.lock().ok().and_then(|mut e| e.take()) else {
                return;
            };
            // The thread owns the event and lives for the rest of the process:
            // closing a handle while a wait on it is pending is undefined, and an
            // idle thread blocked in the kernel costs nothing.
            let spawned = std::thread::Builder::new()
                .name("instance-activate".into())
                .spawn(move || {
                    let event = event; // own the whole `Handle`, not just its field
                    loop {
                        // SAFETY: `event` stays open for this thread's lifetime.
                        let r = unsafe { WaitForSingleObject(event.0, INFINITE) };
                        if r != WAIT_OBJECT_0 {
                            tracing::warn!("single instance: activation wait failed ({r:?})");
                            return;
                        }
                        tracing::info!("another launch asked to show the window");
                        f();
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!("single instance: couldn't start the activation thread: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_names_per_profile() {
        let default = object_names(None);
        assert_eq!(default.0, r"Local\call-app.instance");
        assert_eq!(default.1, r"Local\call-app.activate");
        assert_eq!(object_names(Some("  ")), default);
        let a = object_names(Some("a b"));
        assert_eq!(a.0, r"Local\call-app.instance.a_b");
        assert_eq!(a.1, r"Local\call-app.activate.a_b");
        assert_ne!(object_names(Some("default")), default);
    }

    #[cfg(windows)]
    #[test]
    fn second_acquire_wakes_the_first() {
        use std::sync::mpsc;
        use std::time::Duration;

        // A per-run profile so the test never meets a real running app.
        let profile = format!("test-{}", std::process::id());
        let first = acquire(Some(&profile), true).expect("first instance");
        let (tx, rx) = mpsc::channel();
        first.on_activate(move || {
            let _ = tx.send(());
        });
        assert!(acquire(Some(&profile), true).is_none());
        rx.recv_timeout(Duration::from_secs(5)).expect("activation");
        drop(first);
        // Released: the next launch is the running instance again.
        assert!(acquire(Some(&profile), true).is_some());
    }
}
