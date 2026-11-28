//! Windows.Graphics.Capture on our own D3D11 device, delivering frames as GPU
//! textures (no CPU readback). The frame pool is free-threaded: frames arrive on a
//! system thread-pool thread, no message loop needed.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::core::{IInspectable, Interface};

use super::Agile;
use super::d3d::Device;

const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
/// Two buffers: one being composed into while we convert the other.
const BUFFERS: i32 = 2;

/// A captured frame: the pool's BGRA texture (only valid during the callback), the
/// size of its content (top-left), and when the compositor produced it.
pub(crate) struct CapturedFrame<'a> {
    pub texture: &'a ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub captured_at: Instant,
}

pub(crate) struct WgcCapture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    arrived_token: i64,
    closed_token: i64,
}

impl WgcCapture {
    /// Start capturing `item`. `on_frame` runs on a capture thread for every frame
    /// (at most once per `min_interval` where the OS supports it); `on_closed` when
    /// the source goes away.
    pub(crate) fn start(
        device: &Device,
        item: GraphicsCaptureItem,
        min_interval: Duration,
        mut on_frame: impl FnMut(CapturedFrame<'_>) + Send + 'static,
        on_closed: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device.winrt, PIXEL_FORMAT, BUFFERS, size)
            .context("create capture frame pool")?;
        let session = pool.CreateCaptureSession(&item).context("create capture session")?;
        // All optional (older Windows 10 builds lack them).
        let _ = session.SetIsCursorCaptureEnabled(true);
        if let Err(e) = session.SetMinUpdateInterval(TimeSpan { Duration: (min_interval.as_nanos() / 100) as i64 }) {
            tracing::debug!("capture MinUpdateInterval not supported: {e}");
        }

        let winrt_device = Agile(device.winrt.clone());
        let last_size = Mutex::new(size);
        let on_frame = Mutex::new(move |f: CapturedFrame<'_>| on_frame(f));
        let arrived_token = pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |pool, _| {
                // Capture the whole `Agile` wrapper (edition 2024 would capture only
                // the non-Send field it wraps).
                let winrt_device = &winrt_device;
                let Some(pool) = pool.as_ref() else { return Ok(()) };
                let frame = match pool.TryGetNextFrame() {
                    Ok(f) => f,
                    Err(_) => return Ok(()), // nothing queued (spurious event)
                };
                let content = frame.ContentSize()?;
                {
                    let mut last = last_size.lock().unwrap_or_else(|e| e.into_inner());
                    if (content.Width, content.Height) != (last.Width, last.Height) {
                        // The source was resized: this frame's surface still has the
                        // old size. Resize the pool and wait for the next one.
                        drop(frame);
                        *last = content;
                        let size = SizeInt32 { Width: content.Width.max(1), Height: content.Height.max(1) };
                        pool.Recreate(&winrt_device.0, PIXEL_FORMAT, BUFFERS, size)?;
                        return Ok(());
                    }
                }
                let captured_at = frame_instant(frame.SystemRelativeTime().ok());
                let surface = frame.Surface()?;
                let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
                // SAFETY: the surface is a D3D11 texture on our device.
                let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
                let mut cb = on_frame.lock().unwrap_or_else(|e| e.into_inner());
                cb(CapturedFrame {
                    texture: &texture,
                    width: content.Width.max(1) as u32,
                    height: content.Height.max(1) as u32,
                    captured_at,
                });
                // Dropping `frame` returns the buffer to the pool; the GPU work queued
                // in the callback is ordered before the compositor's next write.
                Ok(())
            },
        ))?;
        let closed_token = item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            on_closed();
            Ok(())
        }))?;
        session.StartCapture().context("start capture")?;
        Ok(Self { pool, session, item, arrived_token, closed_token })
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.arrived_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// Convert a frame's QPC-based `SystemRelativeTime` into an `Instant`, so the age
/// of the frame (compositor → us) counts in pacing and timestamps.
fn frame_instant(t: Option<TimeSpan>) -> Instant {
    let now = Instant::now();
    let Some(t) = t else { return now };
    let mut counter = 0;
    let mut freq = 0;
    // SAFETY: plain out-parameter calls.
    if unsafe { QueryPerformanceCounter(&mut counter).is_err() || QueryPerformanceFrequency(&mut freq).is_err() }
        || freq <= 0
    {
        return now;
    }
    let now_100ns = (counter as i128 * 10_000_000 / freq as i128) as i64;
    let age = now_100ns - t.Duration;
    if !(0..1_000_000).contains(&age) {
        return now; // clocks disagree, or older than 100 ms: don't trust it
    }
    now.checked_sub(Duration::from_nanos(age as u64 * 100)).unwrap_or(now)
}

// SAFETY: WinRT capture objects created with a free-threaded pool are agile.
unsafe impl Send for WgcCapture {}
