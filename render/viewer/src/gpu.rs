//! Adapter and device: in the browser WebGPU when it works, else WebGL2
//! (wgpu's GL backend); natively Vulkan, Metal, DX12 or GL. The device is
//! always asked for WebGL2's limits (with the adapter's real texture sizes), so
//! whatever runs on one backend runs on all of them.

use crate::draw::DEPTH_FORMAT;

/// The device the viewer draws with.
pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    /// "webgpu", "webgl2", "vulkan", "metal", "dx12", "gl".
    pub backend: &'static str,
    pub adapter_name: String,
    /// 4x MSAA works for the target format.
    pub msaa: bool,
    pub max_texture: u32,
}

/// The name the API reports for an adapter's backend.
pub fn backend_name(info: &wgpu::AdapterInfo) -> &'static str {
    match info.backend {
        wgpu::Backend::BrowserWebGpu => "webgpu",
        wgpu::Backend::Gl if cfg!(target_arch = "wasm32") => "webgl2",
        wgpu::Backend::Gl => "gl",
        wgpu::Backend::Vulkan => "vulkan",
        wgpu::Backend::Metal => "metal",
        wgpu::Backend::Dx12 => "dx12",
        _ => "other",
    }
}

fn msaa_works(adapter: &wgpu::Adapter, format: wgpu::TextureFormat) -> bool {
    if adapter.get_info().backend == wgpu::Backend::BrowserWebGpu {
        // WebGPU guarantees 4x for the canvas formats and depth32float.
        return true;
    }
    let ok = |f: wgpu::TextureFormat| adapter.get_texture_format_features(f).flags.contains(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4);
    ok(format) && ok(DEPTH_FORMAT)
}

impl Gpu {
    /// A device on `adapter` for drawing into `format`.
    pub async fn new(adapter: &wgpu::Adapter, format: wgpu::TextureFormat) -> Result<Gpu, String> {
        let info = adapter.get_info();
        let limits = wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits());
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor { label: Some("rove-render"), required_features: wgpu::Features::empty(), required_limits: limits.clone(), ..Default::default() })
            .await
            .map_err(|e| format!("The GPU refused a device: {e}"))?;
        Ok(Gpu {
            device,
            queue,
            backend: backend_name(&info),
            adapter_name: info.name.clone(),
            msaa: msaa_works(adapter, format),
            max_texture: limits.max_texture_dimension_2d,
        })
    }
}
