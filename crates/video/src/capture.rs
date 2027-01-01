//! Windows.Graphics.Capture via `windows-capture`: source listing and the
//! capture thread feeding the encoder's frame slot.

use std::ffi::c_void;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, GraphicsCaptureItemType,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;
use windows::Graphics::Capture::GraphicsCaptureItem;

use crate::sharer::FrameSink;
use crate::{CaptureSource, SourceKind};

type HandlerError = Box<dyn std::error::Error + Send + Sync>;

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmGetWindowAttribute(hwnd: *mut c_void, attr: u32, value: *mut c_void, size: u32) -> i32;
}
#[link(name = "user32")]
unsafe extern "system" {
    fn IsIconic(hwnd: *mut c_void) -> i32;
    fn FindWindowExW(parent: *mut c_void, after: *mut c_void, class: *const u16, title: *const u16) -> *mut c_void;
}
#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(period_ms: u32) -> u32;
    fn timeEndPeriod(period_ms: u32) -> u32;
}

/// Raises this process's timer resolution to 1 ms while it lives. The encoder paces
/// frames with condvar timeouts, which otherwise round up to the 15.6 ms system tick:
/// at 60 fps (a 16.7 ms frame interval) that makes nearly every wait overshoot a frame.
/// Sending needs it too: QUIC's pacer allows bursts of 10 ms and forfeits what it
/// oversleeps, so with 15.6 ms ticks a call can't send more than ~750 kbps, and BBR
/// takes that for the path's rate.
pub(crate) struct TimerResolution;

impl TimerResolution {
    pub(crate) fn raise() -> Option<Self> {
        if let Err(e) = keep_timer_resolution_in_background() {
            // Windows 10 doesn't know the flag, and doesn't ignore the resolution either.
            tracing::debug!("can't keep the timer resolution in the background: {e}");
        }
        // SAFETY: plain winmm call; 0 (TIMERR_NOERROR) means it must be paired with timeEndPeriod.
        (unsafe { timeBeginPeriod(1) } == 0).then_some(Self)
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        // SAFETY: pairs the successful timeBeginPeriod(1) in `raise`.
        unsafe { timeEndPeriod(1) };
    }
}

/// Windows 11 ignores a raised timer resolution while the process's windows are minimized
/// or covered, which is normal for someone who shares a game: opt out of that. It stays
/// set, since it does nothing without a raised resolution.
fn keep_timer_resolution_in_background() -> windows::core::Result<()> {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0, // off: don't ignore it
    };
    // SAFETY: the pointer and size describe `state`, which outlives the call; the pseudo
    // handle of the current process is always valid.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }
}

/// Minimized windows produce no capture frames until restored.
fn is_minimized(hwnd: *mut c_void) -> bool {
    // SAFETY: IsIconic only reads window state; an invalid handle returns 0.
    unsafe { IsIconic(hwnd) != 0 }
}
const DWMWA_CLOAKED: u32 = 14;

/// Cloaked windows (suspended UWP apps, windows on other virtual desktops) are
/// "visible" but show nothing.
fn is_cloaked(hwnd: *mut c_void) -> bool {
    let mut cloaked: u32 = 0;
    // SAFETY: DWMWA_CLOAKED writes a DWORD into the provided buffer.
    let hr = unsafe { DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4) };
    hr == 0 && cloaked != 0
}

/// Process owning the window with handle `id`. UWP windows are frames owned by
/// `ApplicationFrameHost`; the app itself owns the `CoreWindow` hosted inside, and
/// that is the process that plays the sound.
pub(crate) fn window_process_id(id: u64) -> Option<u32> {
    let hwnd = id as usize as *mut c_void;
    let class: Vec<u16> = "Windows.UI.Core.CoreWindow\0".encode_utf16().collect();
    // SAFETY: `class` is NUL-terminated and outlives the call; an invalid parent returns null.
    let core = unsafe { FindWindowExW(hwnd, std::ptr::null_mut(), class.as_ptr(), std::ptr::null()) };
    let owner = |h: *mut c_void| Window::from_raw_hwnd(h).process_id().ok().filter(|&p| p != 0);
    (!core.is_null()).then(|| owner(core)).flatten().or_else(|| owner(hwnd))
}

pub(crate) fn list_sources() -> Result<Vec<CaptureSource>> {
    let mut out = Vec::new();

    let primary = Monitor::primary().ok();
    let monitors = Monitor::enumerate().map_err(|e| anyhow!("enumerate monitors: {e}"))?;
    for (i, m) in monitors.iter().enumerate() {
        let size = match (m.width(), m.height()) {
            (Ok(w), Ok(h)) => format!(" — {w}×{h}"),
            _ => String::new(),
        };
        let primary = if primary == Some(*m) { " (primary)" } else { "" };
        out.push(CaptureSource {
            id: i as u64,
            name: format!("Monitor {}{size}{primary}", i + 1),
            kind: SourceKind::Monitor,
        });
    }

    let own_pid = std::process::id();
    let windows = Window::enumerate().map_err(|e| anyhow!("enumerate windows: {e}"))?;
    for w in windows {
        let Ok(title) = w.title() else { continue };
        let title = title.trim();
        if title.is_empty()
            || w.process_id().is_ok_and(|p| p == own_pid)
            || is_cloaked(w.as_raw_hwnd())
            || is_minimized(w.as_raw_hwnd())
            || !matches!((w.width(), w.height()), (Ok(x), Ok(y)) if x > 0 && y > 0)
        {
            continue;
        }
        out.push(CaptureSource {
            id: w.as_raw_hwnd() as usize as u64,
            name: title.to_string(),
            kind: SourceKind::Window,
        });
    }
    Ok(out)
}

enum Target {
    Monitor(Monitor),
    Window(Window),
}

fn resolve(source: &CaptureSource) -> Result<Target> {
    Ok(match source.kind {
        SourceKind::Monitor => {
            let monitors = Monitor::enumerate().map_err(|e| anyhow!("enumerate monitors: {e}"))?;
            let m = monitors.get(source.id as usize).with_context(|| format!("monitor {} not found", source.id))?;
            Target::Monitor(*m)
        }
        SourceKind::Window => {
            let w = Window::from_raw_hwnd(source.id as usize as *mut c_void);
            if !w.is_valid() {
                bail!("window \"{}\" is gone", source.name);
            }
            Target::Window(w)
        }
    })
}

/// The Windows.Graphics.Capture item for a target, with its size in physical pixels.
fn graphics_item(target: &Target) -> Result<(GraphicsCaptureItem, u32, u32)> {
    let item: GraphicsCaptureItemType = match target {
        Target::Monitor(m) => (*m).try_into(),
        Target::Window(w) => (*w).try_into(),
    }
    .map_err(|e| anyhow!("create capture item: {e}"))?;
    let item = match item {
        GraphicsCaptureItemType::Monitor((i, _)) | GraphicsCaptureItemType::Window((i, _)) => i,
        GraphicsCaptureItemType::Unknown((i, _)) => i,
    };
    let size = item.Size().map_err(|e| anyhow!("capture item size: {e}"))?;
    anyhow::ensure!(size.Width > 0 && size.Height > 0, "capture source has no area");
    Ok((item, size.Width as u32, size.Height as u32))
}

/// Size in physical pixels of what Windows.Graphics.Capture will deliver.
fn item_size(target: &Target) -> Result<(u32, u32)> {
    graphics_item(target).map(|(_, w, h)| (w, h))
}

/// The capture item for `source` (for the GPU capture path), with its size.
pub(crate) fn capture_item(source: &CaptureSource) -> Result<(GraphicsCaptureItem, u32, u32)> {
    graphics_item(&resolve(source)?)
}

struct Handler {
    sink: FrameSink,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = FrameSink;
    type Error = HandlerError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self { sink: ctx.flags })
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame, control: InternalCaptureControl) -> Result<(), Self::Error> {
        if self.sink.0.stopping() {
            control.stop();
            return Ok(());
        }
        let mut buf = frame.buffer()?;
        let (w, h, pitch) = (buf.width(), buf.height(), buf.row_pitch() as usize);
        self.sink.push_bgra(buf.as_raw_buffer(), w, h, pitch);
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        tracing::info!("capture source closed");
        self.sink.capture_ended();
        Ok(())
    }
}

/// A running capture thread.
pub(crate) struct Capture {
    control: Option<CaptureControl<Handler, HandlerError>>,
    _timer: Option<TimerResolution>,
}

impl Capture {
    /// Resolve the source and return its capture size, plus a starter that begins
    /// capturing into a sink (split so the encoder can be sized first).
    pub(crate) fn prepare(source: &CaptureSource) -> Result<(u32, u32, PreparedCapture)> {
        let target = resolve(source)?;
        let (w, h) = item_size(&target)?;
        Ok((w, h, PreparedCapture { target }))
    }

    pub(crate) fn stop(&mut self) {
        if let Some(c) = self.control.take()
            && let Err(e) = c.stop()
        {
            tracing::warn!("stopping capture: {e}");
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) struct PreparedCapture {
    target: Target,
}

impl PreparedCapture {
    pub(crate) fn start(self, sink: FrameSink, fps: u32) -> Result<Capture> {
        let cursor = if GraphicsCaptureApi::is_cursor_settings_supported().unwrap_or(false) {
            CursorCaptureSettings::WithCursor
        } else {
            CursorCaptureSettings::Default // the OS default also draws the cursor
        };
        // Let the OS coalesce updates near the target rate (it then delivers the latest
        // content, so a final change before the screen goes static is never lost).
        // Ask for 2/3 of the frame interval: compositor frames land on vsync, so
        // exactly 1/fps skips every frame that arrives a hair early (60 fps on a 60 Hz
        // display becomes 30) and rounds up to whole vsyncs elsewhere (60 fps on
        // 144 Hz becomes 48). The encoder's pacing grid then keeps the target rate.
        let interval = if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
            MinimumUpdateIntervalSettings::Custom(Duration::from_secs(1) * 2 / (fps.max(1) * 3))
        } else {
            MinimumUpdateIntervalSettings::Default
        };
        let control = match self.target {
            Target::Monitor(m) => Handler::start_free_threaded(settings(m, cursor, interval, sink)),
            Target::Window(w) => Handler::start_free_threaded(settings(w, cursor, interval, sink)),
        }
        .map_err(|e| anyhow!("start screen capture: {e}"))?;
        Ok(Capture { control: Some(control), _timer: TimerResolution::raise() })
    }
}

fn settings<T: TryInto<GraphicsCaptureItemType>>(
    item: T,
    cursor: CursorCaptureSettings,
    interval: MinimumUpdateIntervalSettings,
    sink: FrameSink,
) -> Settings<FrameSink, T> {
    Settings::new(
        item,
        cursor,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        interval,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        sink,
    )
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
    };

    use super::*;

    #[test]
    fn timer_resolution_survives_the_background() {
        if let Err(e) = keep_timer_resolution_in_background() {
            eprintln!("not supported here: {e}");
            return;
        }
        let mut state =
            PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ..Default::default() };
        // SAFETY: the pointer and size describe `state`, which outlives the call; the
        // pseudo handle of the current process is always valid.
        unsafe {
            GetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw mut state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        }
        .expect("readable once set");
        assert_eq!(state.ControlMask & PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION);
        assert_eq!(state.StateMask & PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, 0, "{state:?}");
    }
}
