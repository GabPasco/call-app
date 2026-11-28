//! The D3D11 device shared by capture, the video processor and the encoder.

use anyhow::{Context as _, Result};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
    IDXGIFactory6,
};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::core::Interface;

/// A D3D11 device on the high-performance GPU, with video support and multithread
/// protection (capture callbacks, the encoder thread and Media Foundation all use it).
#[derive(Clone)]
pub(crate) struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    /// The same device as a WinRT object, for Windows.Graphics.Capture.
    pub winrt: IDirect3DDevice,
    pub adapter_luid: LUID,
    pub adapter_name: String,
}

// SAFETY: D3D11 devices are free-threaded, and the immediate context is guarded by
// `ID3D11Multithread::SetMultithreadProtected(true)` (set in `new`), which serializes
// every context call across threads. The WinRT device wraps the same objects.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    pub(crate) fn new() -> Result<Self> {
        let adapter = high_performance_adapter()?;
        // SAFETY: plain out-parameter call.
        let desc = unsafe { adapter.GetDesc1() }.context("adapter description")?;
        let name_len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        let adapter_name = String::from_utf16_lossy(&desc.Description[..name_len]);

        let mut device = None;
        let mut context = None;
        // SAFETY: the out-parameters are valid for the call; a non-null adapter needs
        // D3D_DRIVER_TYPE_UNKNOWN.
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .with_context(|| format!("create D3D11 video device on {adapter_name}"))?;
        let device = device.context("D3D11CreateDevice returned no device")?;
        let context = context.context("D3D11CreateDevice returned no context")?;

        // Capture callbacks, the encoder thread and the Media Foundation encoder all
        // submit work on this one immediate context.
        // SAFETY: plain COM calls on live objects.
        unsafe {
            let mt: ID3D11Multithread = context.cast()?;
            let _ = mt.SetMultithreadProtected(true);
        }

        let dxgi: IDXGIDevice = device.cast()?;
        // Schedule our GPU work ahead of normal-priority work. This
        // matters when a game saturates the GPU: without it, the video processor and
        // encoder wait behind whole game frames. Values above 0 may need privileges;
        // the call failing just leaves the default priority.
        // SAFETY: plain COM call.
        if let Err(e) = unsafe { dxgi.SetGPUThreadPriority(7) } {
            tracing::debug!("SetGPUThreadPriority: {e}");
        }
        // SAFETY: `dxgi` is a live DXGI device.
        let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()?;
        Ok(Self { device, context, winrt, adapter_luid: desc.AdapterLuid, adapter_name })
    }
}

fn high_performance_adapter() -> Result<IDXGIAdapter1> {
    // SAFETY: plain factory creation and enumeration.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().context("create DXGI factory")?;
        if let Ok(f6) = factory.cast::<IDXGIFactory6>()
            && let Ok(a) = f6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(0, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)
        {
            return Ok(a);
        }
        factory.EnumAdapters1(0).context("no graphics adapter")
    }
}
