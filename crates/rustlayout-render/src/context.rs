//! Headless and window-shareable `wgpu` device context with automatic feature detection.

use std::sync::Arc;

use rustlayout_core::{LayoutError, Result};
use serde::{Deserialize, Serialize};

/// Detected GPU adapter capabilities guiding fast-path indirect draw and slab sizing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterCapabilities {
    /// Adapter marketing/driver name (e.g., `"Apple M6"` or `"llvmpipe"`).
    pub adapter_name: String,
    /// Active graphics API backend (`"Metal"`, `"Vulkan"`, `"Dx12"`, `"Gl"`).
    pub backend: String,
    /// True if `MULTI_DRAW_INDIRECT` is supported and enabled on the device.
    pub has_multi_draw_indirect: bool,
    /// True if `TIMESTAMP_QUERY` is supported and enabled on the device.
    pub has_timestamp_query: bool,
    /// Maximum single storage buffer binding size in bytes.
    pub max_storage_buffer_binding_size: u64,
    /// Maximum single buffer allocation size in bytes.
    pub max_buffer_size: u64,
}

/// Shared GPU execution context (`Device`, `Queue`, `Capabilities`), independent of any GUI shell.
#[derive(Debug, Clone)]
pub struct GpuContext {
    /// `wgpu` instance (retained for creating window surfaces when used in a desktop shell).
    pub instance: Arc<wgpu::Instance>,
    /// Selected GPU adapter.
    pub adapter: Arc<wgpu::Adapter>,
    /// Logical GPU device.
    pub device: Arc<wgpu::Device>,
    /// Command submission queue.
    pub queue: Arc<wgpu::Queue>,
    /// Probed device capabilities.
    pub capabilities: AdapterCapabilities,
}

impl GpuContext {
    /// Creates a headless GPU context selecting the highest-performance available adapter
    /// (Metal on macOS, Vulkan/DX12 on Linux/Windows, software fallback such as Lavapipe in CI).
    ///
    /// # Errors
    /// Returns [`LayoutError::Render`] if no compatible GPU or software adapter is available.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_headless() -> Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        Self::init_with_instance(instance, None)
    }

    /// Creates a GPU context initialized alongside an optional compatible window surface.
    ///
    /// # Errors
    /// Returns [`LayoutError::Render`] if adapter or device creation fails.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn init_with_instance(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self> {
        pollster::block_on(Self::init_with_instance_async(instance, compatible_surface))
    }

    /// Asynchronously creates a GPU context initialized alongside an optional compatible surface
    /// (works on both native platforms and browser WebGPU under `wasm32`).
    ///
    /// # Errors
    /// Returns [`LayoutError::Render`] if adapter or device creation fails.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub async fn init_with_instance_async(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self> {
        let adapter = match instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface,
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            })
            .await
        {
            Ok(adapter) => adapter,
            Err(_) => instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface,
                    force_fallback_adapter: true,
                    apply_limit_buckets: false,
                })
                .await
                .map_err(|err| {
                    LayoutError::Render(format!("no compatible wgpu adapter found: {err}"))
                })?,
        };

        let adapter_info = adapter.get_info();
        let supported = adapter.features();
        let mut required_features = wgpu::Features::empty();
        let has_multi_draw_indirect = supported.contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT);
        if has_multi_draw_indirect {
            required_features |= wgpu::Features::MULTI_DRAW_INDIRECT_COUNT;
        }
        let has_timestamp_query = supported.contains(wgpu::Features::TIMESTAMP_QUERY);
        if has_timestamp_query {
            required_features |= wgpu::Features::TIMESTAMP_QUERY;
        }

        // Request adapter's safe storage/buffer/texture limits without exceeding adapter capabilities.
        let adapter_limits = adapter.limits();
        #[cfg(target_arch = "wasm32")]
        let required_limits = wgpu::Limits {
            max_storage_buffer_binding_size: adapter_limits
                .max_storage_buffer_binding_size
                .min(256 * 1024 * 1024),
            max_buffer_size: adapter_limits.max_buffer_size.min(512 * 1024 * 1024),
            max_texture_dimension_2d: adapter_limits.max_texture_dimension_2d.min(8192),
            ..adapter_limits
        };
        #[cfg(not(target_arch = "wasm32"))]
        let required_limits = wgpu::Limits {
            max_storage_buffer_binding_size: adapter_limits
                .max_storage_buffer_binding_size
                .min(512 * 1024 * 1024),
            max_buffer_size: adapter_limits.max_buffer_size.min(1024 * 1024 * 1024),
            max_texture_dimension_2d: adapter_limits.max_texture_dimension_2d.min(8192),
            ..wgpu::Limits::default()
        };

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("rustlayout-device"),
                required_features,
                required_limits: required_limits.clone(),
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                memory_hints: wgpu::MemoryHints::Performance,
                trace: wgpu::Trace::Off,
            })
            .await
            .map_err(|err| LayoutError::Render(format!("wgpu device creation failed: {err}")))?;

        let capabilities = AdapterCapabilities {
            adapter_name: adapter_info.name,
            backend: format!("{:?}", adapter_info.backend),
            has_multi_draw_indirect,
            has_timestamp_query,
            max_storage_buffer_binding_size: required_limits.max_storage_buffer_binding_size,
            max_buffer_size: required_limits.max_buffer_size,
        };

        Ok(Self {
            instance: Arc::new(instance),
            adapter: Arc::new(adapter),
            device: Arc::new(device),
            queue: Arc::new(queue),
            capabilities,
        })
    }

    /// Wraps externally-owned `wgpu` handles (for embedding into `rustlayout-app` or `RustEDA Studio`).
    #[must_use]
    pub fn from_external(
        instance: Arc<wgpu::Instance>,
        adapter: Arc<wgpu::Adapter>,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
    ) -> Self {
        let info = adapter.get_info();
        let features = device.features();
        let limits = device.limits();
        let capabilities = AdapterCapabilities {
            adapter_name: info.name,
            backend: format!("{:?}", info.backend),
            has_multi_draw_indirect: features.contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT),
            has_timestamp_query: features.contains(wgpu::Features::TIMESTAMP_QUERY),
            max_storage_buffer_binding_size: limits.max_storage_buffer_binding_size,
            max_buffer_size: limits.max_buffer_size,
        };
        Self {
            instance,
            adapter,
            device,
            queue,
            capabilities,
        }
    }
}
