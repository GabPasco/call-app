//! Which GPU adapter (and graphics API) the window renders with.
//!
//! On Windows wgpu tries Vulkan first. NVIDIA's Vulkan driver presents through
//! a DXGI swapchain of its own, and while our monitor is being captured (we
//! share our screen) a window resize can leave that swapchain cut off from the
//! window: every present still succeeds, but the compositor keeps showing the
//! last frame from before the resize, with black where the window grew. The
//! app looks frozen, and reconfiguring the surface (another resize, maximize)
//! does not bring it back. Under DX12 the same steps never stuck, so Windows
//! prefers a DX12 adapter. Vulkan and GL stay as fallbacks, and `WGPU_BACKEND`
//! still overrides the choice because it filters the adapters before we rank them.

use eframe::egui_wgpu::WgpuConfiguration;
#[cfg(windows)]
use eframe::egui_wgpu::WgpuSetup;
use eframe::wgpu;

/// eframe's wgpu settings for the main window: eframe's own defaults (which
/// keep the low-latency surface, one frame in flight; egui-wgpu's bare default
/// queues two) with our adapter choice on Windows.
pub fn wgpu_options() -> WgpuConfiguration {
    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions::default().wgpu_options;
    #[cfg(windows)]
    if let WgpuSetup::CreateNew(setup) = &mut options.wgpu_setup {
        setup.native_adapter_selector = Some(std::sync::Arc::new(select_adapter));
    }
    options
}

#[cfg(windows)]
fn select_adapter(
    adapters: &[wgpu::Adapter],
    surface: Option<&wgpu::Surface<'_>>,
) -> Result<wgpu::Adapter, String> {
    let candidates: Vec<Candidate> = adapters
        .iter()
        .map(|a| {
            let info = a.get_info();
            Candidate {
                backend: info.backend,
                device_type: info.device_type,
                presents: surface.is_none_or(|s| a.is_surface_supported(s)),
            }
        })
        .collect();
    pick(&candidates)
        .map(|i| adapters[i].clone())
        .ok_or_else(|| format!("none of the {} GPU adapters can draw to the window", adapters.len()))
}

/// What [`pick`] needs to know about one adapter.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Candidate {
    pub backend: wgpu::Backend,
    pub device_type: wgpu::DeviceType,
    /// Can present to the window's surface.
    pub presents: bool,
}

/// Index of the adapter to use: the strongest GPU that can present to the
/// window, and on that GPU DX12 before Vulkan before GL. Ties keep wgpu's order.
pub(crate) fn pick(candidates: &[Candidate]) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.presents)
        .min_by_key(|(i, c)| (device_rank(c.device_type), backend_rank(c.backend), *i))
        .map(|(i, _)| i)
}

fn device_rank(t: wgpu::DeviceType) -> u8 {
    match t {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        wgpu::DeviceType::VirtualGpu => 2,
        wgpu::DeviceType::Other => 3,
        wgpu::DeviceType::Cpu => 4,
    }
}

fn backend_rank(b: wgpu::Backend) -> u8 {
    match b {
        wgpu::Backend::Dx12 => 0,
        wgpu::Backend::Vulkan => 1,
        wgpu::Backend::Gl => 2,
        _ => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::Backend::{Dx12, Gl, Vulkan};
    use wgpu::DeviceType::{Cpu, DiscreteGpu, IntegratedGpu, Other};

    fn c(backend: wgpu::Backend, device_type: wgpu::DeviceType) -> Candidate {
        Candidate { backend, device_type, presents: true }
    }

    /// The adapter list wgpu reported on the machine where the window froze
    /// (RTX 4070 Ti + Intel UHD), in wgpu's order.
    fn freeze_machine() -> Vec<Candidate> {
        vec![
            c(Vulkan, DiscreteGpu),
            c(Vulkan, IntegratedGpu),
            c(Dx12, DiscreteGpu),
            c(Dx12, IntegratedGpu),
            c(Dx12, Cpu),
            c(Gl, Other),
        ]
    }

    #[test]
    fn options_keep_the_low_latency_surface_and_add_the_selector() {
        let o = wgpu_options();
        assert_eq!(o.surface.desired_maximum_frame_latency, Some(1));
        assert_eq!(o.surface.present_mode, wgpu::PresentMode::AutoVsync);
        #[cfg(windows)]
        match &o.wgpu_setup {
            WgpuSetup::CreateNew(s) => assert!(s.native_adapter_selector.is_some()),
            WgpuSetup::Existing(_) => panic!("expected a new instance setup"),
        }
    }

    #[test]
    fn prefers_dx12_on_the_discrete_gpu() {
        assert_eq!(pick(&freeze_machine()), Some(2));
    }

    #[test]
    fn falls_back_to_vulkan_when_dx12_cannot_present() {
        let mut list = freeze_machine();
        for a in &mut list {
            if a.backend == Dx12 {
                a.presents = false;
            }
        }
        assert_eq!(pick(&list), Some(0));
    }

    #[test]
    fn a_stronger_gpu_beats_a_preferred_api() {
        // DX12 only through the software rasterizer: the real GPU on Vulkan wins.
        assert_eq!(pick(&[c(Dx12, Cpu), c(Vulkan, DiscreteGpu)]), Some(1));
    }

    #[test]
    fn honours_a_backend_filter() {
        // WGPU_BACKEND=vulkan leaves only the Vulkan adapters to rank.
        assert_eq!(pick(&[c(Vulkan, IntegratedGpu), c(Vulkan, DiscreteGpu)]), Some(1));
        assert_eq!(pick(&[c(Gl, Other)]), Some(0));
    }

    #[test]
    fn none_when_nothing_can_present() {
        let mut only = c(Dx12, DiscreteGpu);
        only.presents = false;
        assert_eq!(pick(&[only]), None);
        assert_eq!(pick(&[]), None);
    }
}
