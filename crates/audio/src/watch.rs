//! Audio device hot-plug: one long-lived `audio-devices` thread keeps a snapshot of the
//! devices present and republishes it when they change.
//!
//! On Windows the thread joins the multithreaded COM apartment *before* anything touches
//! cpal, so cpal's process-wide `IMMDeviceEnumerator` singleton is created inside the MTA,
//! which this thread keeps alive for the life of the process. (Previously the first cpal
//! call ran on a short-lived helper thread in a single-threaded apartment that was torn
//! down when the thread exited, leaving the cached enumerator blind to devices plugged in
//! later: only a restart showed them.) The thread also registers an
//! `IMMNotificationClient`, so plug/unplug and default-device changes trigger a rescan
//! within a fraction of a second; a slow fallback poll covers missed notifications and
//! other platforms.
//!
//! Enumeration never runs on the UI thread: readers take the latest snapshot (an `Arc`
//! clone) or compare [`generation`] (one atomic load).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use cpal::traits::HostTrait;

use crate::AudioDevices;
use crate::devices::device_name;

/// Fallback rescan period when OS change notifications are available.
#[cfg(windows)]
const POLL_WITH_NOTIFY: Duration = Duration::from_secs(10);
/// Rescan period without OS notifications.
const POLL: Duration = Duration::from_secs(3);
/// After a change notification, wait this long so a burst (a USB headset adds an input
/// and an output, then changes the defaults) is folded into one rescan.
const DEBOUNCE: Duration = Duration::from_millis(250);
/// How long cpal users wait for the first scan (which creates cpal's enumerator).
const READY_TIMEOUT: Duration = Duration::from_secs(3);

type Listener = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Inner {
    snapshot: Mutex<Arc<AudioDevices>>,
    /// 0 until the first scan completes; bumped whenever the snapshot changes.
    generation: AtomicU64,
    /// A rescan was requested (OS notification or [`refresh`]).
    dirty: AtomicBool,
    /// Set after the first scan; guarded for [`wait_ready`].
    ready: Mutex<bool>,
    ready_cv: Condvar,
    listeners: Mutex<Vec<Listener>>,
}

struct Watcher {
    inner: Arc<Inner>,
    /// The watcher thread, unparked to request a rescan. `None` if it could not start.
    thread: Option<Thread>,
}

static WATCHER: OnceLock<Watcher> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn watcher() -> &'static Watcher {
    WATCHER.get_or_init(|| {
        let inner = Arc::new(Inner::default());
        let thread = thread::Builder::new()
            .name("audio-devices".into())
            .spawn({
                let inner = inner.clone();
                move || run(inner)
            })
            .map(|h| h.thread().clone());
        let thread = match thread {
            Ok(t) => Some(t),
            Err(e) => {
                tracing::warn!("could not start the audio device watcher: {e}");
                // Nothing will ever scan; don't make cpal users wait for it.
                *lock(&inner.ready) = true;
                None
            }
        };
        Watcher { inner, thread }
    })
}

/// Start the watcher if needed (non-blocking).
pub fn start() {
    watcher();
}

/// Latest snapshot. Empty until the first scan finishes (see [`generation`]).
pub fn snapshot() -> Arc<AudioDevices> {
    lock(&watcher().inner.snapshot).clone()
}

/// 0 until the first scan completes, then bumped on every change. One atomic load.
pub fn generation() -> u64 {
    watcher().inner.generation.load(Ordering::Acquire)
}

/// Ask for a rescan now (non-blocking).
pub fn refresh() {
    let w = watcher();
    w.inner.dirty.store(true, Ordering::Release);
    if let Some(t) = &w.thread {
        t.unpark();
    }
}

/// Call `f` from the watcher thread after every change. Keep it cheap and non-blocking.
pub fn subscribe(f: Listener) {
    lock(&watcher().inner.listeners).push(f);
}

/// Block until the first scan is done, so cpal's enumerator singleton has been created
/// on the watcher thread (inside the long-lived COM MTA on Windows). Every cpal user in
/// this crate calls this first, through [`crate::devices::host`]. Bounded wait.
pub fn wait_ready() {
    let w = watcher();
    if w.thread.as_ref().map(|t| t.id()) == Some(thread::current().id()) {
        return;
    }
    let guard = lock(&w.inner.ready);
    let _ = w
        .inner
        .ready_cv
        .wait_timeout_while(guard, READY_TIMEOUT, |ready| !*ready);
}

fn run(inner: Arc<Inner>) {
    #[cfg(windows)]
    let notify = win::Notifier::start();
    #[cfg(windows)]
    let poll = if notify.is_some() {
        POLL_WITH_NOTIFY
    } else {
        POLL
    };
    #[cfg(not(windows))]
    let poll = POLL;

    loop {
        inner.dirty.store(false, Ordering::Release);
        match catch_unwind(AssertUnwindSafe(scan)) {
            Ok(list) => publish(&inner, list),
            Err(_) => tracing::warn!("audio device scan panicked"),
        }
        if !*lock(&inner.ready) {
            *lock(&inner.ready) = true;
            inner.ready_cv.notify_all();
        }
        let deadline = Instant::now() + poll;
        loop {
            if inner.dirty.load(Ordering::Acquire) {
                // Fold a burst of notifications into one rescan.
                thread::sleep(DEBOUNCE);
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            thread::park_timeout(deadline - now);
        }
    }
}

fn publish(inner: &Inner, list: AudioDevices) {
    {
        let mut snap = lock(&inner.snapshot);
        let first = inner.generation.load(Ordering::Acquire) == 0;
        if !first && **snap == list {
            return;
        }
        if !first {
            log_changes(&snap, &list);
        }
        *snap = Arc::new(list);
        inner.generation.fetch_add(1, Ordering::AcqRel);
    }
    // A panicking listener must not take the process-lifetime watcher down with it.
    for f in lock(&inner.listeners).iter() {
        if catch_unwind(AssertUnwindSafe(f)).is_err() {
            tracing::warn!("audio device change listener panicked");
        }
    }
}

fn log_changes(old: &AudioDevices, new: &AudioDevices) {
    let (added, removed) = diff(&old.inputs, &new.inputs);
    for d in added {
        tracing::info!("audio input device added: {d:?}");
    }
    for d in removed {
        tracing::info!("audio input device removed: {d:?}");
    }
    let (added, removed) = diff(&old.outputs, &new.outputs);
    for d in added {
        tracing::info!("audio output device added: {d:?}");
    }
    for d in removed {
        tracing::info!("audio output device removed: {d:?}");
    }
    if old.default_input != new.default_input {
        tracing::info!("default input device is now {:?}", new.default_input);
    }
    if old.default_output != new.default_output {
        tracing::info!("default output device is now {:?}", new.default_output);
    }
}

/// Names in `new` but not `old`, and in `old` but not `new`.
pub(crate) fn diff<'a>(old: &'a [String], new: &'a [String]) -> (Vec<&'a str>, Vec<&'a str>) {
    let added = new
        .iter()
        .filter(|d| !old.contains(d))
        .map(String::as_str)
        .collect();
    let removed = old
        .iter()
        .filter(|d| !new.contains(d))
        .map(String::as_str)
        .collect();
    (added, removed)
}

/// Enumerate now, on the calling thread (the watcher). Uses cpal directly: going through
/// `devices::host()` here would wait on ourselves.
fn scan() -> AudioDevices {
    let host = cpal::default_host();
    AudioDevices {
        inputs: crate::devices::names(&host, true),
        outputs: crate::devices::names(&host, false),
        default_input: host.default_input_device().as_ref().and_then(device_name),
        default_output: host.default_output_device().as_ref().and_then(device_name),
    }
}

#[cfg(windows)]
mod win {
    use std::sync::atomic::Ordering;

    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        DEVICE_STATE, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
        IMMNotificationClient_Impl, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows_core::{PCWSTR, implement};

    use super::WATCHER;

    /// Keeps the endpoint-change registration alive. Lives as long as the watcher thread
    /// (the process); unregistered on drop should that thread ever unwind.
    pub struct Notifier {
        enumerator: IMMDeviceEnumerator,
        client: IMMNotificationClient,
    }

    impl Drop for Notifier {
        fn drop(&mut self) {
            // SAFETY: `client` was registered on `enumerator` in `start`, both are still
            // alive, and this thread is still in the MTA (never uninitialized). The API
            // requires unregistering before the client is released.
            let _ = unsafe {
                self.enumerator
                    .UnregisterEndpointNotificationCallback(&self.client)
            };
        }
    }

    impl Notifier {
        /// Join the MTA for the rest of this thread's (the process's) life, then register
        /// for endpoint notifications. `None` if registration fails (polling still works).
        pub fn start() -> Option<Self> {
            // SAFETY: plain COM call on this thread. Deliberately never paired with
            // CoUninitialize: the thread runs until the process exits, and keeping the MTA
            // alive is the point (cpal's cached enumerator is created in it next).
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_err() {
                tracing::warn!("audio device watcher: joining the COM MTA failed: {hr:?}");
            }
            // SAFETY: COM is initialized on this thread (or already was); standard creation
            // of the system's device enumerator.
            let enumerator: IMMDeviceEnumerator =
                match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
                    Ok(e) => e,
                    Err(e) => {
                        tracing::warn!("audio device watcher: no device enumerator: {e}");
                        return None;
                    }
                };
            let client: IMMNotificationClient = Client.into();
            // SAFETY: both COM objects are valid; the registration stays alive with them
            // in the returned value, which outlives every callback.
            if let Err(e) = unsafe { enumerator.RegisterEndpointNotificationCallback(&client) } {
                tracing::warn!("audio device watcher: no change notifications: {e}");
                return None;
            }
            Some(Self { enumerator, client })
        }
    }

    /// Endpoint-change callbacks. They run on a system thread and must not block, so they
    /// only flag a rescan and wake the watcher.
    #[implement(IMMNotificationClient)]
    struct Client;

    fn changed() {
        // `get`, not `watcher()`: never block a system callback on initialization. If the
        // watcher is still being set up the event is dropped and the poll catches it.
        if let Some(w) = WATCHER.get() {
            w.inner.dirty.store(true, Ordering::Release);
            if let Some(t) = &w.thread {
                t.unpark();
            }
        }
    }

    impl IMMNotificationClient_Impl for Client_Impl {
        fn OnDeviceStateChanged(
            &self,
            _device_id: &PCWSTR,
            _new_state: DEVICE_STATE,
        ) -> windows_core::Result<()> {
            changed();
            Ok(())
        }

        fn OnDeviceAdded(&self, _device_id: &PCWSTR) -> windows_core::Result<()> {
            changed();
            Ok(())
        }

        fn OnDeviceRemoved(&self, _device_id: &PCWSTR) -> windows_core::Result<()> {
            changed();
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            _flow: EDataFlow,
            _role: ERole,
            _default_device_id: &PCWSTR,
        ) -> windows_core::Result<()> {
            changed();
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _device_id: &PCWSTR,
            _key: &PROPERTYKEY,
        ) -> windows_core::Result<()> {
            // Fires often (e.g. format/property tweaks); renames are caught by the poll.
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn diff_reports_added_and_removed() {
        let old = s(&["Speakers", "Headset"]);
        let new = s(&["Speakers", "USB Mic"]);
        let (added, removed) = diff(&old, &new);
        assert_eq!(added, vec!["USB Mic"]);
        assert_eq!(removed, vec!["Headset"]);
        let (added, removed) = diff(&new, &new);
        assert!(added.is_empty() && removed.is_empty());
    }

    #[test]
    fn watcher_publishes_a_first_scan() {
        // Works with or without audio hardware: an empty system still publishes once.
        start();
        wait_ready();
        assert!(generation() >= 1);
        let snap = snapshot();
        refresh();
        tracing::debug!("devices: {snap:?}");
    }

    #[test]
    fn publish_bumps_generation_only_on_change() {
        let inner = Inner::default();
        let calls = Arc::new(AtomicU64::new(0));
        {
            let calls = calls.clone();
            lock(&inner.listeners).push(Box::new(move || {
                calls.fetch_add(1, Ordering::Relaxed);
            }));
        }
        let a = AudioDevices {
            inputs: s(&["Mic"]),
            outputs: s(&["Speakers"]),
            default_input: Some("Mic".into()),
            default_output: Some("Speakers".into()),
        };
        // The first scan always publishes, even if empty-equal.
        publish(&inner, a.clone());
        assert_eq!(inner.generation.load(Ordering::Relaxed), 1);
        publish(&inner, a.clone());
        assert_eq!(inner.generation.load(Ordering::Relaxed), 1);
        let mut b = a.clone();
        b.outputs.push("Headphones".into());
        publish(&inner, b.clone());
        assert_eq!(inner.generation.load(Ordering::Relaxed), 2);
        assert_eq!(*lock(&inner.snapshot).as_ref(), b);
        let mut c = b;
        c.default_output = Some("Headphones".into());
        publish(&inner, c);
        assert_eq!(inner.generation.load(Ordering::Relaxed), 3);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }
}
