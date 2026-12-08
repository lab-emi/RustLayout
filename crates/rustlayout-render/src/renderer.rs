//! Core GUI-agnostic `wgpu` IC layout renderer supporting headless PNG export, onscreen surfaces,
//! GPU SREF/AREF instancing, HLOD density rendering, VRAM LRU streaming, per-layer `< 1 ms` mask
//! caching, and real-time GPU XOR diff.

use std::collections::{HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::io::BufWriter;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use rustlayout_core::{Affine2D, CameraState, LayerKey, PointI64, RectI64, Result};
#[cfg(not(target_arch = "wasm32"))]
use rustlayout_core::{LayoutError, LayoutOverlay};
use rustlayout_db::{DrawItem, LayoutDb, QueryBudget, QueryConfig, query_viewport};
use rustlayout_gds::CellId;
use rustlayout_style::{LayerStyleTable, Rgba8};
use serde::{Deserialize, Serialize};
use web_time::Instant;

use crate::context::GpuContext;
use crate::layer_cache::{CacheAction, LayerMaskCache, MaskCacheKey, OverviewMaskCache};
#[cfg(not(target_arch = "wasm32"))]
use crate::overlay::{OverlayStats, composite_overlays_rgba};
use crate::shaders::{
    COMPOSITE_WGSL, CULL_COMPUTE_WGSL, EDGE_MASK_WGSL, HLOD_MASK_WGSL, MIP_DOWNSAMPLE_WGSL,
    OVERVIEW_COMPOSITE_WGSL, POLY_MASK_WGSL, RECT_MASK_WGSL, XOR_DIFF_WGSL,
};
use crate::vram::{PATH_CHUNK_ID, POLY_CHUNK_LEN, RECT_CHUNK_LEN, VramPool, VramStats};

/// Configuration flags for a single frame render.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RenderOptions {
    /// HLOD threshold `tau_lod` in physical pixels (`0.0` = exact geometry, `2.0` = interactive motion).
    pub lod_threshold_px: f64,
    /// Maximum hierarchy depth (`usize::MAX` = full hierarchy).
    pub max_depth: usize,
    /// Enable 32x32 screen-space stipple patterns.
    pub draw_stipples: bool,
    /// Enable crisp 1px analytical borders / polygon frames.
    pub draw_borders: bool,
    /// Border thickness in physical pixels (default `1.0`).
    pub border_width_px: f32,
    /// Enforce per-frame VRAM upload budget (`true` for interactive 120 FPS motion, `false` for exact export).
    pub enforce_upload_budget: bool,
    /// Enable per-layer `RG8Unorm` mask caching (`true` gives `< 1 ms` layer toggles/color edits).
    pub enable_layer_cache: bool,
    /// Enable per-layer mipmapped die overview cache for `< 1 ms` zoomed-out zoom/pan.
    pub enable_overview_cache: bool,
    /// When `true` alongside `enable_overview_cache`, allows slightly wider interactive overview range
    /// during active motion before switching to live vector rendering on settle.
    pub overview_interactive: bool,
    /// Optional hard cap on CPU query draw items (`0` = unlimited).
    pub max_query_items: usize,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            lod_threshold_px: 1.5,
            max_depth: usize::MAX,
            draw_stipples: true,
            draw_borders: true,
            border_width_px: 1.0,
            enforce_upload_budget: false,
            enable_layer_cache: true,
            enable_overview_cache: false,
            overview_interactive: false,
            max_query_items: 0,
        }
    }
}

impl RenderOptions {
    /// Exact pixel-parity mode (`tau_lod = 0.0`, full hierarchy, full upload, no approximations).
    #[must_use]
    pub const fn exact_headless() -> Self {
        Self {
            lod_threshold_px: 0.0,
            max_depth: usize::MAX,
            draw_stipples: true,
            draw_borders: true,
            border_width_px: 1.0,
            enforce_upload_budget: false,
            enable_layer_cache: false,
            enable_overview_cache: false,
            overview_interactive: false,
            max_query_items: 0,
        }
    }

    /// Interactive GB-scale 120 FPS mode (HLOD `2.0 px`, overview mip cache, VRAM upload cap, layer cache active).
    #[must_use]
    pub const fn interactive_fast() -> Self {
        Self {
            lod_threshold_px: 2.0,
            max_depth: usize::MAX,
            draw_stipples: true,
            draw_borders: true,
            border_width_px: 1.0,
            enforce_upload_budget: true,
            enable_layer_cache: true,
            enable_overview_cache: true,
            overview_interactive: true,
            max_query_items: 60_000,
        }
    }
}

/// Per-pass frame timing breakdown.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PassTimings {
    /// CPU BVH + HLOD query time in milliseconds.
    pub cull_ms: f64,
    /// GPU buffer upload / staging time in milliseconds.
    pub upload_ms: f64,
    /// Layer geometry rasterization pass encoding & submission time in milliseconds.
    pub raster_ms: f64,
    /// Fullscreen layer composite pass time in milliseconds.
    pub composite_ms: f64,
    /// Total frame wall time (including GPU completion wait when synchronous) in milliseconds.
    pub total_ms: f64,
}

/// Frame rendering telemetry returned by every render call.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct RenderStats {
    /// Per-pass timings.
    pub timings: PassTimings,
    /// True if all visible layers hit the GPU layer mask cache (composite-only `< 1 ms` fast path!).
    pub composite_only_hit: bool,
    /// True if rendered via the mipmapped per-layer die overview pyramid (`< 1 ms` macro zoom/pan!).
    pub overview_hit: bool,
    /// Total GPU draw calls submitted.
    pub draw_calls: u32,
    /// Total rectangles drawn.
    pub rects_drawn: u64,
    /// Total polygon/path buckets drawn.
    pub poly_buckets_drawn: u32,
    /// Total HLOD density proxy quads drawn.
    pub lod_quads_drawn: u64,
    /// Current VRAM residency statistics (chunk pool + layer masks).
    pub vram: VramStats,
    /// VRAM used by cached per-layer mask textures in bytes.
    pub layer_cache_vram_bytes: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CameraUniform {
    inv_half_extent: [f32; 2],
    viewport_px: [f32; 2],
    dbu_per_pixel: f32,
    border_width_px: f32,
    _pad: [f32; 2],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct BatchUniform {
    mat: [f32; 4],
    residual_world: [f32; 2],
    local_pivot: [i32; 2],
    col_step_world: [f32; 2],
    row_step_world: [f32; 2],
    rects_per_inst: u32,
    aref_vis_cols: u32,
    rect_base: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct InstanceMeta {
    first_batch_idx: u32,
    rects_per_inst: u32,
    rect_base: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct HlodQuadGpu {
    bounds_rel: [f32; 4],
    density: f32,
    _pad: [f32; 3],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct LayerCompositeUniform {
    fill_color: [f32; 4],
    frame_color: [f32; 4],
    params: [u32; 4],
    extras: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct OverviewCompositeUniform {
    fill_color: [f32; 4],
    frame_color: [f32; 4],
    params: [u32; 4],
    uv_xform: [f32; 4],
    extras: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct XorUniform {
    color_a_only: [f32; 4],
    color_b_only: [f32; 4],
    color_both: [f32; 4],
}

#[expect(
    unsafe_code,
    reason = "Plain #[repr(C)] WGSL uniform/storage structs with explicit alignment and padding"
)]
mod pod_gpu {
    use super::*;

    unsafe impl Zeroable for CameraUniform {}
    unsafe impl Pod for CameraUniform {}
    unsafe impl Zeroable for BatchUniform {}
    unsafe impl Pod for BatchUniform {}
    unsafe impl Zeroable for InstanceMeta {}
    unsafe impl Pod for InstanceMeta {}
    unsafe impl Zeroable for HlodQuadGpu {}
    unsafe impl Pod for HlodQuadGpu {}
    unsafe impl Zeroable for LayerCompositeUniform {}
    unsafe impl Pod for LayerCompositeUniform {}
    unsafe impl Zeroable for OverviewCompositeUniform {}
    unsafe impl Pod for OverviewCompositeUniform {}
    unsafe impl Zeroable for XorUniform {}
    unsafe impl Pod for XorUniform {}
}

type ScissorRect = (u32, u32, u32, u32);
type QueryRegion = (Option<ScissorRect>, RectI64);

struct PreparedLayerDraw {
    layer: LayerKey,
    // (slab_bg, meta_slot, total_instances_to_draw)
    rect_draws: Vec<(Arc<wgpu::BindGroup>, u32, u32)>,
    poly_draws: Vec<(Arc<wgpu::BindGroup>, u32, u32)>,
    edge_draws: Vec<(Arc<wgpu::BindGroup>, u32, u32)>,
    hlod_range: (u32, u32),
}

impl PreparedLayerDraw {
    fn has_any(&self) -> bool {
        !self.rect_draws.is_empty()
            || !self.poly_draws.is_empty()
            || !self.edge_draws.is_empty()
            || self.hlod_range.1 > 0
    }
}

struct XorDiffCache {
    width: u32,
    height: u32,
    _tex_a: wgpu::Texture,
    view_a: wgpu::TextureView,
    _tex_b: wgpu::Texture,
    view_b: wgpu::TextureView,
    _ubuf: wgpu::Buffer,
    bg: wgpu::BindGroup,
}

/// Pure-Rust `wgpu` IC layout renderer (zero dependency on `winit` or `egui`).
pub struct LayoutRenderer {
    ctx: GpuContext,
    rect_slab_bgl: wgpu::BindGroupLayout,
    batch_storage_bgl: wgpu::BindGroupLayout,
    meta_bgl: wgpu::BindGroupLayout,
    batch_uniform_bgl: wgpu::BindGroupLayout,
    poly_bgl: wgpu::BindGroupLayout,
    edge_bgl: wgpu::BindGroupLayout,
    hlod_bgl: wgpu::BindGroupLayout,
    composite_bgl: wgpu::BindGroupLayout,
    mip_downsample_bgl: wgpu::BindGroupLayout,
    ov_composite_bgl: wgpu::BindGroupLayout,
    xor_bgl: wgpu::BindGroupLayout,
    rect_mask_pipeline: wgpu::RenderPipeline,
    poly_mask_pipeline: wgpu::RenderPipeline,
    edge_mask_pipeline: wgpu::RenderPipeline,
    hlod_mask_pipeline: wgpu::RenderPipeline,
    mip_downsample_pipeline: wgpu::RenderPipeline,
    _cull_compute_pipeline: wgpu::ComputePipeline,
    composite_shader: wgpu::ShaderModule,
    composite_layout: wgpu::PipelineLayout,
    composite_pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    ov_sampler: wgpu::Sampler,
    ov_composite_shader: wgpu::ShaderModule,
    ov_composite_layout: wgpu::PipelineLayout,
    ov_composite_pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    xor_shader: wgpu::ShaderModule,
    xor_layout: wgpu::PipelineLayout,
    xor_pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    camera_buf: wgpu::Buffer,
    camera_bg: wgpu::BindGroup,
    ov_camera_buf: wgpu::Buffer,
    ov_camera_bg: wgpu::BindGroup,
    stipple_buf: wgpu::Buffer,
    stipple_count: usize,
    // Storage buffer holding instanced BatchUniforms for SREF/AREF multi-instance rect draws!
    inst_batch_buf: wgpu::Buffer,
    inst_batch_bg: wgpu::BindGroup,
    inst_batch_capacity: usize,
    // Dynamic uniform ring buffer for per-draw InstanceMeta (rect draws) & BatchUniform (poly draws)
    meta_ring_buf: wgpu::Buffer,
    meta_bg: wgpu::BindGroup,
    meta_ring_capacity: usize,
    meta_align: u32,
    meta_staged: Vec<u8>,
    poly_batch_ring_buf: wgpu::Buffer,
    poly_batch_bg: wgpu::BindGroup,
    poly_batch_ring_capacity: usize,
    poly_batch_align: u32,
    poly_staged: Vec<u8>,
    hlod_buf: wgpu::Buffer,
    hlod_bg: wgpu::BindGroup,
    hlod_capacity: usize,
    comp_ring_buf: wgpu::Buffer,
    comp_ring_capacity: usize,
    comp_align: u32,
    ov_comp_ring_buf: wgpu::Buffer,
    ov_comp_ring_capacity: usize,
    ov_comp_align: u32,
    ov_comp_staged: Vec<u8>,
    comp_res_gen: u64,
    max_vram_mib: u64,
    vram: VramPool,
    vram_tag: u64,
    vram_b: VramPool,
    vram_b_tag: u64,
    xor_cache: Option<XorDiffCache>,
    layer_cache: LayerMaskCache,
    overview_cache: OverviewMaskCache,
    overview_cache_b: OverviewMaskCache,
}

impl std::fmt::Debug for LayoutRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayoutRenderer")
            .field("adapter", &self.ctx.capabilities.adapter_name)
            .field("vram", &self.vram.stats())
            .finish()
    }
}

impl LayoutRenderer {
    /// Creates a new [`LayoutRenderer`] using `ctx` and VRAM budget `max_vram_mib`.
    #[must_use]
    pub fn new(ctx: GpuContext, max_vram_mib: u64) -> Self {
        let device = &ctx.device;

        let camera_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("camera-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let rect_slab_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rect-slab-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let batch_storage_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("batch-storage-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let meta_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("meta-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let batch_uniform_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("batch-uniform-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let poly_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("poly-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let edge_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("edge-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let hlod_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("hlod-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let composite_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("composite-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let mip_downsample_bgl =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("mip-downsample-bgl"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                }],
            });

        let ov_composite_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("ov-composite-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let xor_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("xor-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let mask_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Max,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Max,
            },
        };

        let rect_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rect-mask-wgsl"),
            source: wgpu::ShaderSource::Wgsl(RECT_MASK_WGSL.into()),
        });
        let rect_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rect-mask-pl"),
            bind_group_layouts: &[
                Some(&camera_bgl),
                Some(&rect_slab_bgl),
                Some(&batch_storage_bgl),
                Some(&meta_bgl),
            ],
            immediate_size: 0,
        });
        let rect_mask_pipeline = create_mask_pipeline(
            device,
            "rect-mask-pipe",
            &rect_layout,
            &rect_shader,
            mask_blend,
        );

        let poly_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("poly-mask-wgsl"),
            source: wgpu::ShaderSource::Wgsl(POLY_MASK_WGSL.into()),
        });
        let poly_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("poly-mask-pl"),
            bind_group_layouts: &[Some(&camera_bgl), Some(&poly_bgl), Some(&batch_uniform_bgl)],
            immediate_size: 0,
        });
        let poly_mask_pipeline = create_mask_pipeline(
            device,
            "poly-mask-pipe",
            &poly_layout,
            &poly_shader,
            mask_blend,
        );

        let edge_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("edge-mask-wgsl"),
            source: wgpu::ShaderSource::Wgsl(EDGE_MASK_WGSL.into()),
        });
        let edge_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("edge-mask-pl"),
            bind_group_layouts: &[Some(&camera_bgl), Some(&edge_bgl), Some(&batch_uniform_bgl)],
            immediate_size: 0,
        });
        let edge_mask_pipeline = create_mask_pipeline(
            device,
            "edge-mask-pipe",
            &edge_layout,
            &edge_shader,
            mask_blend,
        );

        let hlod_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("hlod-mask-wgsl"),
            source: wgpu::ShaderSource::Wgsl(HLOD_MASK_WGSL.into()),
        });
        let hlod_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("hlod-mask-pl"),
            bind_group_layouts: &[Some(&camera_bgl), Some(&hlod_bgl)],
            immediate_size: 0,
        });
        let hlod_mask_pipeline = create_mask_pipeline(
            device,
            "hlod-mask-pipe",
            &hlod_layout,
            &hlod_shader,
            mask_blend,
        );

        let mip_downsample_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mip-downsample-wgsl"),
            source: wgpu::ShaderSource::Wgsl(MIP_DOWNSAMPLE_WGSL.into()),
        });
        let mip_downsample_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("mip-downsample-pl"),
                bind_group_layouts: &[Some(&mip_downsample_bgl)],
                immediate_size: 0,
            });
        let mip_downsample_pipeline =
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("mip-downsample-pipe"),
                layout: Some(&mip_downsample_layout),
                vertex: wgpu::VertexState {
                    module: &mip_downsample_shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &mip_downsample_shader,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rg8Unorm,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            });

        let ov_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("ov-trilinear-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..wgpu::SamplerDescriptor::default()
        });
        let ov_composite_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("ov-composite-wgsl"),
            source: wgpu::ShaderSource::Wgsl(OVERVIEW_COMPOSITE_WGSL.into()),
        });
        let ov_composite_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("ov-composite-pl"),
            bind_group_layouts: &[Some(&ov_composite_bgl)],
            immediate_size: 0,
        });

        let cull_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("cull-compute-wgsl"),
            source: wgpu::ShaderSource::Wgsl(CULL_COMPUTE_WGSL.into()),
        });
        let cull_compute_pipeline =
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("cull-compute-pipe"),
                layout: None,
                module: &cull_shader,
                entry_point: Some("cs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            });

        let composite_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("composite-wgsl"),
            source: wgpu::ShaderSource::Wgsl(COMPOSITE_WGSL.into()),
        });
        let composite_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("composite-pl"),
            bind_group_layouts: &[Some(&composite_bgl)],
            immediate_size: 0,
        });

        let xor_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("xor-diff-wgsl"),
            source: wgpu::ShaderSource::Wgsl(XOR_DIFF_WGSL.into()),
        });
        let xor_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("xor-pl"),
            bind_group_layouts: &[Some(&xor_bgl)],
            immediate_size: 0,
        });

        let camera_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("camera-uniform"),
            size: size_of::<CameraUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let camera_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("camera-bg"),
            layout: &camera_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: camera_buf.as_entire_binding(),
            }],
        });

        let ov_camera_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ov-camera-uniform"),
            size: size_of::<CameraUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let ov_camera_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ov-camera-bg"),
            layout: &camera_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: ov_camera_buf.as_entire_binding(),
            }],
        });

        let stipple_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("stipple-catalog"),
            size: 64 * 32 * 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let min_align = device.limits().min_uniform_buffer_offset_alignment.max(256);
        let meta_align = align_up_u32(size_of::<InstanceMeta>() as u32, min_align);
        let meta_ring_capacity = 4096usize;
        let meta_ring_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("meta-ring"),
            size: (meta_ring_capacity as u64) * u64::from(meta_align),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let meta_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("meta-ring-bg"),
            layout: &meta_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &meta_ring_buf,
                    offset: 0,
                    size: std::num::NonZeroU64::new(size_of::<InstanceMeta>() as u64),
                }),
            }],
        });

        let inst_batch_capacity = 32_768usize;
        let inst_batch_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("inst-batch-storage"),
            size: (inst_batch_capacity as u64) * (size_of::<BatchUniform>() as u64),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let inst_batch_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("inst-batch-bg"),
            layout: &batch_storage_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: inst_batch_buf.as_entire_binding(),
            }],
        });

        let poly_batch_align = align_up_u32(size_of::<BatchUniform>() as u32, min_align);
        let poly_batch_ring_capacity = 2048usize;
        let poly_batch_ring_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("poly-batch-ring"),
            size: (poly_batch_ring_capacity as u64) * u64::from(poly_batch_align),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let poly_batch_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("poly-batch-ring-bg"),
            layout: &batch_uniform_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &poly_batch_ring_buf,
                    offset: 0,
                    size: std::num::NonZeroU64::new(size_of::<BatchUniform>() as u64),
                }),
            }],
        });

        let hlod_capacity = 65_536usize;
        let hlod_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("hlod-quads"),
            size: (hlod_capacity as u64) * (size_of::<HlodQuadGpu>() as u64),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let hlod_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("hlod-bg"),
            layout: &hlod_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: hlod_buf.as_entire_binding(),
            }],
        });

        let comp_align = align_up_u32(size_of::<LayerCompositeUniform>() as u32, min_align);
        let comp_ring_capacity = 256usize;
        let comp_ring_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("layer-comp-ring"),
            size: (comp_ring_capacity as u64) * u64::from(comp_align),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let ov_comp_align = align_up_u32(size_of::<OverviewCompositeUniform>() as u32, min_align);
        let ov_comp_ring_capacity = 256usize;
        let ov_comp_ring_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ov-layer-comp-ring"),
            size: (ov_comp_ring_capacity as u64) * u64::from(ov_comp_align),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Self {
            ctx,
            rect_slab_bgl,
            batch_storage_bgl,
            meta_bgl,
            batch_uniform_bgl,
            poly_bgl,
            edge_bgl,
            hlod_bgl,
            composite_bgl,
            mip_downsample_bgl,
            ov_composite_bgl,
            xor_bgl,
            rect_mask_pipeline,
            poly_mask_pipeline,
            edge_mask_pipeline,
            hlod_mask_pipeline,
            mip_downsample_pipeline,
            _cull_compute_pipeline: cull_compute_pipeline,
            composite_shader,
            composite_layout,
            composite_pipelines: HashMap::new(),
            ov_sampler,
            ov_composite_shader,
            ov_composite_layout,
            ov_composite_pipelines: HashMap::new(),
            xor_shader,
            xor_layout,
            xor_pipelines: HashMap::new(),
            camera_buf,
            camera_bg,
            ov_camera_buf,
            ov_camera_bg,
            stipple_buf,
            stipple_count: 0,
            inst_batch_buf,
            inst_batch_bg,
            inst_batch_capacity,
            meta_ring_buf,
            meta_bg,
            meta_ring_capacity,
            meta_align,
            meta_staged: Vec::new(),
            poly_batch_ring_buf,
            poly_batch_bg,
            poly_batch_ring_capacity,
            poly_batch_align,
            poly_staged: Vec::new(),
            hlod_buf,
            hlod_bg,
            hlod_capacity,
            comp_ring_buf,
            comp_ring_capacity,
            comp_align,
            ov_comp_ring_buf,
            ov_comp_ring_capacity,
            ov_comp_align,
            ov_comp_staged: Vec::new(),
            comp_res_gen: 1,
            max_vram_mib,
            vram: VramPool::new(max_vram_mib, 4),
            vram_tag: 0,
            vram_b: VramPool::new(max_vram_mib, 4),
            vram_b_tag: 0,
            xor_cache: None,
            layer_cache: LayerMaskCache::new(),
            overview_cache: OverviewMaskCache::new(),
            overview_cache_b: OverviewMaskCache::new(),
        }
    }

    /// Returns the shared [`GpuContext`].
    #[must_use]
    pub const fn context(&self) -> &GpuContext {
        &self.ctx
    }

    /// Clears all VRAM caches (call when replacing the active [`LayoutDb`]).
    pub fn reset_caches(&mut self) {
        self.vram.clear();
        self.vram_tag = 0;
        self.vram_b.clear();
        self.vram_b_tag = 0;
        self.layer_cache.clear();
        self.overview_cache.clear();
        self.overview_cache_b.clear();
    }

    /// Updates the VRAM pool budget ceiling in MiB.
    pub fn set_max_vram_mib(&mut self, mib: u64) {
        self.max_vram_mib = mib;
        self.vram.set_budget_mib(mib);
    }

    fn sync_stipples(&mut self, styles: &LayerStyleTable) {
        let words = styles.stipples.pack_gpu_words();
        if words.is_empty() {
            return;
        }
        let needed = (words.len() * 4) as u64;
        if self.stipple_buf.size() < needed
            || self.stipple_count != styles.stipples.patterns().len()
        {
            if self.stipple_buf.size() < needed {
                self.stipple_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("stipple-catalog"),
                    size: needed.next_power_of_two(),
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.comp_res_gen = self.comp_res_gen.wrapping_add(1);
            }
            self.ctx
                .queue
                .write_buffer(&self.stipple_buf, 0, bytemuck::cast_slice(&words));
            self.stipple_count = styles.stipples.patterns().len();
        }
    }

    fn ensure_composite_pipeline(&mut self, format: wgpu::TextureFormat) {
        if self.composite_pipelines.contains_key(&format) {
            return;
        }
        let pipe = self
            .ctx
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("composite-pipe"),
                layout: Some(&self.composite_layout),
                vertex: wgpu::VertexState {
                    module: &self.composite_shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.composite_shader,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            });
        self.composite_pipelines.insert(format, pipe);
    }

    fn ensure_xor_pipeline(&mut self, format: wgpu::TextureFormat) {
        if self.xor_pipelines.contains_key(&format) {
            return;
        }
        let pipe = self
            .ctx
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("xor-pipe"),
                layout: Some(&self.xor_layout),
                vertex: wgpu::VertexState {
                    module: &self.xor_shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.xor_shader,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            });
        self.xor_pipelines.insert(format, pipe);
    }

    fn ensure_ov_composite_pipeline(&mut self, format: wgpu::TextureFormat) {
        if self.ov_composite_pipelines.contains_key(&format) {
            return;
        }
        let pipe = self
            .ctx
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("ov-composite-pipe"),
                layout: Some(&self.ov_composite_layout),
                vertex: wgpu::VertexState {
                    module: &self.ov_composite_shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.ov_composite_shader,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            });
        self.ov_composite_pipelines.insert(format, pipe);
    }

    fn write_camera_uniform(
        &self,
        buf: &wgpu::Buffer,
        camera: &CameraState,
        draw_borders: bool,
        border_width_px: f32,
    ) {
        let (hx, hy) = camera.half_extents_dbu();
        let cam_u = CameraUniform {
            inv_half_extent: [1.0 / (hx.max(1e-6) as f32), 1.0 / (hy.max(1e-6) as f32)],
            viewport_px: [camera.viewport_width as f32, camera.viewport_height as f32],
            dbu_per_pixel: camera.dbu_per_pixel as f32,
            border_width_px: if draw_borders { border_width_px } else { 0.0 },
            _pad: [0.0; 2],
        };
        self.ctx
            .queue
            .write_buffer(buf, 0, bytemuck::bytes_of(&cam_u));
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_layer_draws(
        &mut self,
        db: &LayoutDb,
        root_cell: CellId,
        camera: &CameraState,
        options: RenderOptions,
        layers_to_render: &HashSet<LayerKey>,
        query_regions: &[QueryRegion],
        stats: &mut RenderStats,
    ) -> Vec<PreparedLayerDraw> {
        struct RectSliceEntry {
            cell: CellId,
            start: u32,
            len: u32,
            bbox: rustlayout_core::RectI32,
            density: u8,
            tf: Affine2D,
        }

        struct ArefDrawEntry {
            rect_start: u32,
            rect_len: u32,
            base_tf: Affine2D,
            col_step_w: [f32; 2],
            row_step_w: [f32; 2],
            vis_cols: u32,
            vis_rows: u32,
        }

        type PolyChunkKeyTuple = (CellId, u16, u32, AffineKey);

        #[derive(Default)]
        struct LayerDrawList {
            root_slices: Vec<RectSliceEntry>,
            sref_slices: Vec<RectSliceEntry>,
            aref_batches: Vec<ArefDrawEntry>,
            poly_chunks: HashMap<PolyChunkKeyTuple, (Affine2D, rustlayout_core::RectI32)>,
            hlod_quads: Vec<HlodQuadGpu>,
        }

        let t_cull = Instant::now();
        let mut per_layer: HashMap<LayerKey, LayerDrawList> = HashMap::new();

        for &(_, region_vp) in query_regions {
            let qcfg = QueryConfig {
                root_cell,
                viewport: region_vp,
                dbu_per_pixel: camera.dbu_per_pixel,
                lod_threshold_px: options.lod_threshold_px,
                max_depth: options.max_depth,
                visible_layers: Some(layers_to_render.clone()),
                budget: QueryBudget {
                    max_items: options.max_query_items,
                },
            };

            let _qstats = query_viewport(db, &qcfg, |item| match item {
                DrawItem::RectSlice {
                    cell,
                    layer,
                    rect_start,
                    rect_len,
                    bbox,
                    density,
                    transform,
                } => {
                    let list = per_layer.entry(layer).or_default();
                    let entry = RectSliceEntry {
                        cell,
                        start: rect_start,
                        len: rect_len,
                        bbox,
                        density,
                        tf: transform,
                    };
                    if cell == root_cell && transform == Affine2D::IDENTITY {
                        list.root_slices.push(entry);
                    } else {
                        list.sref_slices.push(entry);
                    }
                }
                DrawItem::ArefBatch {
                    target_cell,
                    base_transform,
                    aref,
                    col_range: (c0, c1),
                    row_range: (r0, r1),
                } => {
                    let child = &db.cells[target_cell.index()];
                    let vis_cols = u32::from(c1 - c0) + 1;
                    let vis_rows = u32::from(r1 - r0) + 1;
                    let (csx, csy) = aref.col_step_f64();
                    let (rsx, rsy) = aref.row_step_f64();
                    let parent_lin = aref
                        .transform
                        .linear
                        .inverse()
                        .map_or(base_transform.linear, |inv| {
                            base_transform.linear.compose(inv)
                        });
                    let [m00, m01, m10, m11] = parent_lin.matrix_f64();
                    let col_step_w = [
                        (m00 * csx + m01 * csy) as f32,
                        (m10 * csx + m11 * csy) as f32,
                    ];
                    let row_step_w = [
                        (m00 * rsx + m01 * rsy) as f32,
                        (m10 * rsx + m11 * rsy) as f32,
                    ];
                    for bucket in &child.layers {
                        if !layers_to_render.contains(&bucket.layer) || bucket.rects.is_empty() {
                            continue;
                        }
                        per_layer
                            .entry(bucket.layer)
                            .or_default()
                            .aref_batches
                            .push(ArefDrawEntry {
                                rect_start: bucket.rects.start as u32,
                                rect_len: bucket.rects.len as u32,
                                base_tf: base_transform,
                                col_step_w,
                                row_step_w,
                                vis_cols,
                                vis_rows,
                            });
                    }
                }
                DrawItem::Polygon {
                    cell,
                    bucket_idx,
                    poly_idx,
                    layer,
                    transform,
                } => {
                    let list = per_layer.entry(layer).or_default();
                    let ak = AffineKey::from_affine(transform);
                    let chunk_id = poly_idx / POLY_CHUNK_LEN;
                    let pbox = db.cells[cell.index()].layers[usize::from(bucket_idx)].polys
                        [poly_idx as usize]
                        .bbox;
                    list.poly_chunks
                        .entry((cell, bucket_idx, chunk_id, ak))
                        .and_modify(|(_, b)| *b = b.union(pbox))
                        .or_insert((transform, pbox));
                }
                DrawItem::Path {
                    cell,
                    bucket_idx,
                    path_idx,
                    layer,
                    transform,
                } => {
                    let list = per_layer.entry(layer).or_default();
                    let ak = AffineKey::from_affine(transform);
                    let pbox = db.cells[cell.index()].layers[usize::from(bucket_idx)].paths
                        [path_idx as usize]
                        .bbox;
                    list.poly_chunks
                        .entry((cell, bucket_idx, PATH_CHUNK_ID, ak))
                        .and_modify(|(_, b)| *b = b.union(pbox))
                        .or_insert((transform, pbox));
                }
                DrawItem::LodQuad {
                    layer,
                    bbox_world,
                    density,
                } => {
                    let q = make_hlod_quad(bbox_world, density, camera);
                    per_layer.entry(layer).or_default().hlod_quads.push(q);
                }
                DrawItem::Text { .. } => {}
            });
        }
        stats.timings.cull_ms += t_cull.elapsed().as_secs_f64() * 1000.0;

        let t_upload = Instant::now();
        let mut inst_batches: Vec<BatchUniform> = Vec::with_capacity(4096);
        let mut draw_metas: Vec<InstanceMeta> = Vec::with_capacity(512);
        let mut poly_batches: Vec<BatchUniform> = Vec::with_capacity(256);
        let mut all_hlod: Vec<HlodQuadGpu> = Vec::new();

        let mut prepared_layers: Vec<PreparedLayerDraw> =
            Vec::with_capacity(layers_to_render.len());
        let all_rects = db.rects.as_slice();
        let border_flag = u32::from(options.draw_borders);

        for &layer_key in layers_to_render {
            let Some(mut list) = per_layer.remove(&layer_key) else {
                prepared_layers.push(PreparedLayerDraw {
                    layer: layer_key,
                    rect_draws: Vec::new(),
                    poly_draws: Vec::new(),
                    edge_draws: Vec::new(),
                    hlod_range: (0, 0),
                });
                continue;
            };

            let mut rect_draws = Vec::new();
            let mut poly_draws = Vec::new();
            let mut edge_draws = Vec::new();

            // 1. Coalesce root-cell flat rect slices
            let mut root_chunk_spans: Vec<(u32, u32, u32, rustlayout_core::RectI32, u8)> =
                Vec::new();
            if !list.root_slices.is_empty() {
                list.root_slices.sort_unstable_by_key(|s| s.start);
                let mut prev: Option<(u32, u32, rustlayout_core::RectI32, u8)> = None;
                let mut push_root_span =
                    |start: u32, len: u32, bbox: rustlayout_core::RectI32, density: u8| {
                        let mut cur = start as usize;
                        let end = cur + len as usize;
                        while cur < end {
                            let chunk_id = (cur / RECT_CHUNK_LEN) as u32;
                            let chunk_start = (chunk_id as usize) * RECT_CHUNK_LEN;
                            let chunk_end = (chunk_start + RECT_CHUNK_LEN).min(end);
                            let sub_len = (chunk_end - cur) as u32;
                            let local_off = (cur - chunk_start) as u32;
                            root_chunk_spans.push((chunk_id, local_off, sub_len, bbox, density));
                            cur = chunk_end;
                        }
                    };
                for s in list.root_slices {
                    if let Some((p_st, p_len, p_box, p_den)) = prev {
                        let p_end = p_st + p_len;
                        let same_chunk = (p_st as usize / RECT_CHUNK_LEN)
                            == (s.start as usize / RECT_CHUNK_LEN)
                            && ((s.start + s.len - 1) as usize / RECT_CHUNK_LEN)
                                == (p_st as usize / RECT_CHUNK_LEN);
                        if same_chunk && s.start <= p_end.saturating_add(1024) {
                            let new_end = p_end.max(s.start + s.len);
                            prev = Some((
                                p_st,
                                new_end - p_st,
                                p_box.union(s.bbox),
                                p_den.max(s.density),
                            ));
                            continue;
                        }
                        push_root_span(p_st, p_len, p_box, p_den);
                    }
                    prev = Some((s.start, s.len, s.bbox, s.density));
                }
                if let Some((p_st, p_len, p_box, p_den)) = prev {
                    push_root_span(p_st, p_len, p_box, p_den);
                }
            }

            for (chunk_id, local_off, sub_len, local_box, density) in root_chunk_spans {
                if let Some((bg, _)) = self.vram.get_or_upload_rect_chunk(
                    &self.ctx.device,
                    &self.ctx.queue,
                    &self.rect_slab_bgl,
                    all_rects,
                    chunk_id,
                    options.enforce_upload_budget,
                ) {
                    let first_batch_idx = inst_batches.len() as u32;
                    inst_batches.push(make_batch_uniform(
                        Affine2D::IDENTITY,
                        camera,
                        sub_len,
                        local_off,
                        border_flag,
                    ));
                    let meta_slot = draw_metas.len() as u32;
                    draw_metas.push(InstanceMeta {
                        first_batch_idx,
                        rects_per_inst: sub_len,
                        rect_base: local_off,
                        flags: border_flag,
                    });
                    rect_draws.push((bg, meta_slot, sub_len));
                    stats.rects_drawn += u64::from(sub_len);
                } else if !local_box.is_empty() {
                    list.hlod_quads.push(make_hlod_quad(
                        local_box.to_i64(),
                        density.max(96),
                        camera,
                    ));
                }
            }

            // 2. Batch repeated SREF slices across instances into single multi-instance GPU draws
            type SrefBatchVal = (rustlayout_core::RectI32, u8, Vec<Affine2D>);
            let mut by_slice: HashMap<(u32, u32, u32), SrefBatchVal> = HashMap::new();
            let mut prev_s: Option<RectSliceEntry> = None;
            let mut push_sref = |s: RectSliceEntry| {
                let mut cur = s.start as usize;
                let end = cur + s.len as usize;
                while cur < end {
                    let chunk_id = (cur / RECT_CHUNK_LEN) as u32;
                    let chunk_start = (chunk_id as usize) * RECT_CHUNK_LEN;
                    let chunk_end = (chunk_start + RECT_CHUNK_LEN).min(end);
                    let sub_len = (chunk_end - cur) as u32;
                    let local_off = (cur - chunk_start) as u32;
                    let entry = by_slice
                        .entry((chunk_id, local_off, sub_len))
                        .or_insert_with(|| (s.bbox, s.density, Vec::new()));
                    entry.0 = entry.0.union(s.bbox);
                    entry.1 = entry.1.max(s.density);
                    entry.2.push(s.tf);
                    cur = chunk_end;
                }
            };
            for s in list.sref_slices {
                if let Some(p) = prev_s {
                    let p_end = p.start + p.len;
                    let same_chunk = (p.start as usize / RECT_CHUNK_LEN)
                        == (s.start as usize / RECT_CHUNK_LEN)
                        && ((s.start + s.len - 1) as usize / RECT_CHUNK_LEN)
                            == (p.start as usize / RECT_CHUNK_LEN);
                    if same_chunk
                        && p.cell == s.cell
                        && p.tf == s.tf
                        && s.start >= p.start
                        && s.start <= p_end.saturating_add(128)
                    {
                        let new_end = p_end.max(s.start + s.len);
                        prev_s = Some(RectSliceEntry {
                            cell: p.cell,
                            start: p.start,
                            len: new_end - p.start,
                            bbox: p.bbox.union(s.bbox),
                            density: p.density.max(s.density),
                            tf: p.tf,
                        });
                        continue;
                    }
                    push_sref(p);
                }
                prev_s = Some(s);
            }
            if let Some(p) = prev_s {
                push_sref(p);
            }

            for ((chunk_id, local_off, sub_len), (local_box, density, transforms)) in by_slice {
                if let Some((bg, _)) = self.vram.get_or_upload_rect_chunk(
                    &self.ctx.device,
                    &self.ctx.queue,
                    &self.rect_slab_bgl,
                    all_rects,
                    chunk_id,
                    options.enforce_upload_budget,
                ) {
                    let first_batch_idx = inst_batches.len() as u32;
                    let num_insts = transforms.len() as u32;
                    for tf in transforms {
                        inst_batches.push(make_batch_uniform(
                            tf,
                            camera,
                            sub_len,
                            local_off,
                            border_flag,
                        ));
                    }
                    let meta_slot = draw_metas.len() as u32;
                    let multi_flag = if num_insts > 1 { 2u32 } else { 0u32 };
                    draw_metas.push(InstanceMeta {
                        first_batch_idx,
                        rects_per_inst: sub_len,
                        rect_base: local_off,
                        flags: border_flag | multi_flag,
                    });
                    let total_rect_insts = sub_len.saturating_mul(num_insts);
                    rect_draws.push((bg, meta_slot, total_rect_insts));
                    stats.rects_drawn += u64::from(total_rect_insts);
                } else if !local_box.is_empty() {
                    let lb64 = local_box.to_i64();
                    for tf in transforms {
                        let wb = tf.transform_rect_i64(lb64);
                        list.hlod_quads
                            .push(make_hlod_quad(wb, density.max(96), camera));
                    }
                }
            }

            // 3. Native unexpanded GPU AREF instanced draws
            for ArefDrawEntry {
                rect_start: start,
                rect_len: len,
                base_tf,
                col_step_w,
                row_step_w,
                vis_cols,
                vis_rows,
            } in list.aref_batches
            {
                let mut cur = start as usize;
                let end = cur + len as usize;
                while cur < end {
                    let chunk_id = (cur / RECT_CHUNK_LEN) as u32;
                    let chunk_start = (chunk_id as usize) * RECT_CHUNK_LEN;
                    let chunk_end = (chunk_start + RECT_CHUNK_LEN).min(end);
                    let sub_len = (chunk_end - cur) as u32;
                    let local_off = (cur - chunk_start) as u32;
                    if let Some((bg, _)) = self.vram.get_or_upload_rect_chunk(
                        &self.ctx.device,
                        &self.ctx.queue,
                        &self.rect_slab_bgl,
                        all_rects,
                        chunk_id,
                        options.enforce_upload_budget,
                    ) {
                        let first_batch_idx = inst_batches.len() as u32;
                        let mut b =
                            make_batch_uniform(base_tf, camera, sub_len, local_off, border_flag);
                        b.col_step_world = col_step_w;
                        b.row_step_world = row_step_w;
                        b.aref_vis_cols = vis_cols;
                        inst_batches.push(b);

                        let meta_slot = draw_metas.len() as u32;
                        draw_metas.push(InstanceMeta {
                            first_batch_idx,
                            rects_per_inst: sub_len,
                            rect_base: local_off,
                            flags: border_flag,
                        });
                        let total_insts = sub_len.saturating_mul(vis_cols).saturating_mul(vis_rows);
                        rect_draws.push((bg, meta_slot, total_insts));
                        stats.rects_drawn += u64::from(total_insts);
                    }
                    cur = chunk_end;
                }
            }

            // 4. Polygons & paths
            for ((cell_id, bucket_idx, chunk_id, _ak), (tf, local_box)) in list.poly_chunks {
                let bucket = &db.cells[cell_id.index()].layers[usize::from(bucket_idx)];
                if let Some(cached) = self.vram.get_or_build_poly_chunk(
                    &self.ctx.device,
                    &self.ctx.queue,
                    &self.poly_bgl,
                    &self.edge_bgl,
                    db,
                    cell_id,
                    bucket,
                    chunk_id,
                    options.enforce_upload_budget,
                ) {
                    let batch_slot = poly_batches.len() as u32;
                    poly_batches.push(make_batch_uniform(tf, camera, 1, 0, border_flag));
                    if let Some(ref bg) = cached.tri_bind_group {
                        poly_draws.push((Arc::clone(bg), batch_slot, cached.index_count));
                    }
                    if options.draw_borders {
                        if let Some(ref ebg) = cached.edge_bind_group {
                            edge_draws.push((Arc::clone(ebg), batch_slot, cached.edge_count));
                        }
                    }
                    stats.poly_buckets_drawn += 1;
                } else if !local_box.is_empty() {
                    let wb = tf.transform_rect_i64(local_box.to_i64());
                    list.hlod_quads.push(make_hlod_quad(wb, 180, camera));
                }
            }

            let hlod_start = all_hlod.len() as u32;
            let hlod_len = list.hlod_quads.len() as u32;
            all_hlod.extend(list.hlod_quads);
            stats.lod_quads_drawn += u64::from(hlod_len);

            prepared_layers.push(PreparedLayerDraw {
                layer: layer_key,
                rect_draws,
                poly_draws,
                edge_draws,
                hlod_range: (hlod_start, hlod_len),
            });
        }

        // Upload instanced BatchUniform storage buffer
        if inst_batches.len() > self.inst_batch_capacity {
            self.inst_batch_capacity = inst_batches.len().next_power_of_two();
            self.inst_batch_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("inst-batch-storage"),
                size: (self.inst_batch_capacity as u64) * (size_of::<BatchUniform>() as u64),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.inst_batch_bg = self
                .ctx
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("inst-batch-bg"),
                    layout: &self.batch_storage_bgl,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.inst_batch_buf.as_entire_binding(),
                    }],
                });
        }
        if !inst_batches.is_empty() {
            self.ctx.queue.write_buffer(
                &self.inst_batch_buf,
                0,
                bytemuck::cast_slice(&inst_batches),
            );
        }

        // Upload InstanceMeta dynamic uniform ring
        if draw_metas.len() > self.meta_ring_capacity {
            self.meta_ring_capacity = draw_metas.len().next_power_of_two();
            self.meta_ring_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("meta-ring"),
                size: (self.meta_ring_capacity as u64) * u64::from(self.meta_align),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.meta_bg = self
                .ctx
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("meta-ring-bg"),
                    layout: &self.meta_bgl,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.meta_ring_buf,
                            offset: 0,
                            size: std::num::NonZeroU64::new(size_of::<InstanceMeta>() as u64),
                        }),
                    }],
                });
        }
        if !draw_metas.is_empty() {
            let stride = self.meta_align as usize;
            let need = draw_metas.len() * stride;
            if self.meta_staged.len() < need {
                self.meta_staged.resize(need, 0);
            }
            for (i, m) in draw_metas.iter().enumerate() {
                let off = i * stride;
                self.meta_staged[off..off + size_of::<InstanceMeta>()]
                    .copy_from_slice(bytemuck::bytes_of(m));
            }
            self.ctx
                .queue
                .write_buffer(&self.meta_ring_buf, 0, &self.meta_staged[..need]);
        }

        // Upload poly/edge BatchUniform dynamic ring
        if poly_batches.len() > self.poly_batch_ring_capacity {
            self.poly_batch_ring_capacity = poly_batches.len().next_power_of_two();
            self.poly_batch_ring_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("poly-batch-ring"),
                size: (self.poly_batch_ring_capacity as u64) * u64::from(self.poly_batch_align),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.poly_batch_bg = self
                .ctx
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("poly-batch-ring-bg"),
                    layout: &self.batch_uniform_bgl,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.poly_batch_ring_buf,
                            offset: 0,
                            size: std::num::NonZeroU64::new(size_of::<BatchUniform>() as u64),
                        }),
                    }],
                });
        }
        if !poly_batches.is_empty() {
            let stride = self.poly_batch_align as usize;
            let need = poly_batches.len() * stride;
            if self.poly_staged.len() < need {
                self.poly_staged.resize(need, 0);
            }
            for (i, b) in poly_batches.iter().enumerate() {
                let off = i * stride;
                self.poly_staged[off..off + size_of::<BatchUniform>()]
                    .copy_from_slice(bytemuck::bytes_of(b));
            }
            self.ctx
                .queue
                .write_buffer(&self.poly_batch_ring_buf, 0, &self.poly_staged[..need]);
        }

        // Upload HLOD buffer
        if all_hlod.len() > self.hlod_capacity {
            self.hlod_capacity = all_hlod.len().next_power_of_two();
            self.hlod_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("hlod-quads"),
                size: (self.hlod_capacity as u64) * (size_of::<HlodQuadGpu>() as u64),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.hlod_bg = self
                .ctx
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("hlod-bg"),
                    layout: &self.hlod_bgl,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.hlod_buf.as_entire_binding(),
                    }],
                });
        }
        if !all_hlod.is_empty() {
            self.ctx
                .queue
                .write_buffer(&self.hlod_buf, 0, bytemuck::cast_slice(&all_hlod));
        }
        stats.timings.upload_ms += t_upload.elapsed().as_secs_f64() * 1000.0;

        prepared_layers
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_prepared_layer_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        load_op: wgpu::LoadOp<wgpu::Color>,
        camera_bg: &wgpu::BindGroup,
        scissor_rects: &[Option<ScissorRect>],
        prep: &PreparedLayerDraw,
        stats: &mut RenderStats,
    ) {
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("layer-mask-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: load_op,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });

        for &scissor in scissor_rects {
            if let Some((sx, sy, sw, sh)) = scissor {
                rpass.set_scissor_rect(sx, sy, sw, sh);
            }

            if !prep.rect_draws.is_empty() {
                rpass.set_pipeline(&self.rect_mask_pipeline);
                rpass.set_bind_group(0, camera_bg, &[]);
                rpass.set_bind_group(2, &self.inst_batch_bg, &[]);
                for (slab_bg, meta_slot, inst_count) in &prep.rect_draws {
                    rpass.set_bind_group(1, slab_bg.as_ref(), &[]);
                    rpass.set_bind_group(3, &self.meta_bg, &[meta_slot * self.meta_align]);
                    rpass.draw(0..6, 0..*inst_count);
                    stats.draw_calls += 1;
                }
            }

            if !prep.poly_draws.is_empty() {
                rpass.set_pipeline(&self.poly_mask_pipeline);
                rpass.set_bind_group(0, camera_bg, &[]);
                for (poly_bg, batch_slot, idx_count) in &prep.poly_draws {
                    rpass.set_bind_group(1, poly_bg.as_ref(), &[]);
                    rpass.set_bind_group(
                        2,
                        &self.poly_batch_bg,
                        &[batch_slot * self.poly_batch_align],
                    );
                    rpass.draw(0..*idx_count, 0..1);
                    stats.draw_calls += 1;
                }
            }

            if !prep.edge_draws.is_empty() {
                rpass.set_pipeline(&self.edge_mask_pipeline);
                rpass.set_bind_group(0, camera_bg, &[]);
                for (edge_bg, batch_slot, edge_count) in &prep.edge_draws {
                    rpass.set_bind_group(1, edge_bg.as_ref(), &[]);
                    rpass.set_bind_group(
                        2,
                        &self.poly_batch_bg,
                        &[batch_slot * self.poly_batch_align],
                    );
                    rpass.draw(0..6, 0..*edge_count);
                    stats.draw_calls += 1;
                }
            }

            if prep.hlod_range.1 > 0 {
                rpass.set_pipeline(&self.hlod_mask_pipeline);
                rpass.set_bind_group(0, camera_bg, &[]);
                rpass.set_bind_group(1, &self.hlod_bg, &[]);
                rpass.draw(
                    0..6,
                    prep.hlod_range.0..(prep.hlod_range.0 + prep.hlod_range.1),
                );
                stats.draw_calls += 1;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_via_overview(
        &mut self,
        db: &LayoutDb,
        root_cell: CellId,
        camera: &CameraState,
        ov_cam: CameraState,
        styles: &LayerStyleTable,
        options: RenderOptions,
        target_view: &wgpu::TextureView,
        target_format: wgpu::TextureFormat,
        wait_gpu: bool,
        t_frame: Instant,
    ) -> Result<RenderStats> {
        self.ensure_ov_composite_pipeline(target_format);

        let visible_styles: Vec<_> = styles.layers.iter().filter(|l| l.visible).collect();
        let missing_ov: HashSet<LayerKey> = visible_styles
            .iter()
            .map(|s| s.layer)
            .filter(|&k| !self.overview_cache.has_layer(k))
            .collect();

        let mut stats = RenderStats {
            overview_hit: true,
            ..RenderStats::default()
        };

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustlayout-overview-encoder"),
            });

        if missing_ov.is_empty() {
            stats.composite_only_hit = true;
        } else {
            // Bake missing overview layers ONCE at full exact ground-truth fidelity with 1px borders
            // stored in G so the exact same mipmapped masks serve Layout, border toggles, AND XOR!
            self.write_camera_uniform(&self.ov_camera_buf, &ov_cam, true, 1.0);
            let bake_opts = RenderOptions {
                lod_threshold_px: 0.0,
                max_depth: usize::MAX,
                draw_stipples: false,
                draw_borders: true,
                border_width_px: 1.0,
                enforce_upload_budget: false,
                enable_layer_cache: false,
                enable_overview_cache: false,
                overview_interactive: false,
                max_query_items: 0,
            };
            let query_regions = [(None, ov_cam.visible_world_rect())];
            let prepared = self.prepare_layer_draws(
                db,
                root_cell,
                &ov_cam,
                bake_opts,
                &missing_ov,
                &query_regions,
                &mut stats,
            );

            let t_raster = Instant::now();
            // Step 1: Allocate mipmapped textures for non-empty layers (mark empty layers 0-VRAM)
            for prep in &prepared {
                if prep.has_any() {
                    let _ = self
                        .overview_cache
                        .allocate_layer(&self.ctx.device, prep.layer);
                } else {
                    self.overview_cache.mark_empty(prep.layer);
                }
            }
            // Step 2: Rasterize mip 0 and generate 2x2 mipmap pyramid on GPU
            let scissor_none = [None];
            let mip_levels = self.overview_cache.mip_levels as usize;
            for prep in &prepared {
                if !prep.has_any() {
                    continue;
                }
                let Some(ov_mask) = self.overview_cache.get(prep.layer) else {
                    continue;
                };
                if ov_mask.mip_views.is_empty() {
                    continue;
                }
                self.encode_prepared_layer_pass(
                    &mut encoder,
                    &ov_mask.mip_views[0],
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    &self.ov_camera_bg,
                    &scissor_none,
                    prep,
                    &mut stats,
                );
                for m in 1..mip_levels.min(ov_mask.mip_views.len()) {
                    let src_bg = self
                        .ctx
                        .device
                        .create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("mip-downsample-bg"),
                            layout: &self.mip_downsample_bgl,
                            entries: &[wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(
                                    &ov_mask.mip_views[m - 1],
                                ),
                            }],
                        });
                    let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("mip-downsample-pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &ov_mask.mip_views[m],
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    rpass.set_pipeline(&self.mip_downsample_pipeline);
                    rpass.set_bind_group(0, &src_bg, &[]);
                    rpass.draw(0..3, 0..1);
                    stats.draw_calls += 1;
                }
            }
            stats.timings.raster_ms = t_raster.elapsed().as_secs_f64() * 1000.0;
        }

        // Exact f64-precomputed linear frag_coord -> overview UV transform (zero sub-pixel drift!)
        let t_comp = Instant::now();
        let ov_w = f64::from(self.overview_cache.width.max(1));
        let ov_h = f64::from(self.overview_cache.height.max(1));
        let ratio = camera.dbu_per_pixel / ov_cam.dbu_per_pixel.max(1e-9);
        let scale_u = (ratio / ov_w) as f32;
        let scale_v = (ratio / ov_h) as f32;
        let wx0 = camera.center_x
            + (-0.5 * f64::from(camera.viewport_width) - 0.5) * camera.dbu_per_pixel;
        let wy0 = camera.center_y
            - (-0.5 * f64::from(camera.viewport_height) + 0.5) * camera.dbu_per_pixel;
        let u0 =
            (((wx0 - ov_cam.center_x) / ov_cam.dbu_per_pixel + 0.5 * ov_w + 0.5) / ov_w) as f32;
        let v0 =
            ((-(wy0 - ov_cam.center_y) / ov_cam.dbu_per_pixel + 0.5 * ov_h - 0.5) / ov_h) as f32;
        let max_mip = f64::from(self.overview_cache.mip_levels.saturating_sub(1));
        let mip_lod = ratio.max(1.0).log2().clamp(0.0, max_mip) as f32;

        let mut comp_entries: Vec<(LayerKey, OverviewCompositeUniform)> =
            Vec::with_capacity(visible_styles.len());
        for style in &visible_styles {
            let Some(mask) = self.overview_cache.get(style.layer) else {
                continue;
            };
            if !mask.has_content || mask.full_view.is_none() {
                continue;
            }
            comp_entries.push((
                style.layer,
                OverviewCompositeUniform {
                    fill_color: style.fill_color.to_f32_array(),
                    frame_color: style.frame_color.to_f32_array(),
                    params: [
                        style.stipple_id,
                        u32::from(options.draw_stipples),
                        u32::from(options.draw_borders && style.width > 0),
                        0,
                    ],
                    uv_xform: [u0, v0, scale_u, scale_v],
                    extras: [style.opacity, mip_lod, 0.0, 0.0],
                },
            ));
        }

        if comp_entries.len() > self.ov_comp_ring_capacity {
            self.ov_comp_ring_capacity = comp_entries.len().next_power_of_two();
            self.ov_comp_ring_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("ov-layer-comp-ring"),
                size: (self.ov_comp_ring_capacity as u64) * u64::from(self.ov_comp_align),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.comp_res_gen = self.comp_res_gen.wrapping_add(1);
        }

        if !comp_entries.is_empty() {
            let stride = self.ov_comp_align as usize;
            let need = comp_entries.len() * stride;
            if self.ov_comp_staged.len() < need {
                self.ov_comp_staged.resize(need, 0);
            }
            for (i, (_, u)) in comp_entries.iter().enumerate() {
                let off = i * stride;
                self.ov_comp_staged[off..off + size_of::<OverviewCompositeUniform>()]
                    .copy_from_slice(bytemuck::bytes_of(u));
            }
            self.ctx
                .queue
                .write_buffer(&self.ov_comp_ring_buf, 0, &self.ov_comp_staged[..need]);

            let res_gen = self.comp_res_gen;
            for &(layer_key, _) in &comp_entries {
                if let Some(mask) = self.overview_cache.get_mut(layer_key) {
                    if mask.comp_bg.is_none() || mask.comp_bg_gen != res_gen {
                        if let Some(ref full_view) = mask.full_view {
                            mask.comp_bg = Some(self.ctx.device.create_bind_group(
                                &wgpu::BindGroupDescriptor {
                                    label: Some("ov-layer-comp-bg"),
                                    layout: &self.ov_composite_bgl,
                                    entries: &[
                                        wgpu::BindGroupEntry {
                                            binding: 0,
                                            resource: wgpu::BindingResource::TextureView(full_view),
                                        },
                                        wgpu::BindGroupEntry {
                                            binding: 1,
                                            resource: wgpu::BindingResource::Sampler(
                                                &self.ov_sampler,
                                            ),
                                        },
                                        wgpu::BindGroupEntry {
                                            binding: 2,
                                            resource: self.stipple_buf.as_entire_binding(),
                                        },
                                        wgpu::BindGroupEntry {
                                            binding: 3,
                                            resource: wgpu::BindingResource::Buffer(
                                                wgpu::BufferBinding {
                                                    buffer: &self.ov_comp_ring_buf,
                                                    offset: 0,
                                                    size: std::num::NonZeroU64::new(size_of::<
                                                        OverviewCompositeUniform,
                                                    >(
                                                    )
                                                        as u64),
                                                },
                                            ),
                                        },
                                    ],
                                },
                            ));
                            mask.comp_bg_gen = res_gen;
                        }
                    }
                }
            }
        }

        let bg_c = styles.background.to_f32_array();
        let ov_pipe = self
            .ov_composite_pipelines
            .get(&target_format)
            .expect("overview composite pipeline created");
        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ov-composite-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(bg_c[0]),
                            g: f64::from(bg_c[1]),
                            b: f64::from(bg_c[2]),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rpass.set_pipeline(ov_pipe);
            for (slot, (layer_key, _)) in comp_entries.iter().enumerate() {
                if let Some(bg) = self
                    .overview_cache
                    .get(*layer_key)
                    .and_then(|m| m.comp_bg.as_ref())
                {
                    rpass.set_bind_group(0, bg, &[(slot as u32) * self.ov_comp_align]);
                    rpass.draw(0..3, 0..1);
                    stats.draw_calls += 1;
                }
            }
        }

        let sub = self.ctx.queue.submit(Some(encoder.finish()));
        if wait_gpu {
            let _ = self.ctx.device.poll(wgpu::PollType::Wait {
                submission_index: Some(sub),
                timeout: None,
            });
        }
        stats.timings.composite_ms = t_comp.elapsed().as_secs_f64() * 1000.0;
        stats.timings.total_ms = t_frame.elapsed().as_secs_f64() * 1000.0;
        stats.vram = self.vram.stats();
        stats.layer_cache_vram_bytes = self.layer_cache.vram_bytes()
            + self.overview_cache.vram_bytes()
            + self.overview_cache_b.vram_bytes();
        Ok(stats)
    }

    /// Renders `db` into any `wgpu::TextureView` (onscreen swapchain, `egui` viewport texture, or
    /// offscreen PNG target).
    ///
    /// # Errors
    /// Returns [`LayoutError::Render`] if rendering fails.
    pub fn render_to_view(
        &mut self,
        db: &LayoutDb,
        root_cell: CellId,
        camera: &CameraState,
        styles: &LayerStyleTable,
        options: RenderOptions,
        target_view: &wgpu::TextureView,
        target_format: wgpu::TextureFormat,
        wait_gpu: bool,
    ) -> Result<RenderStats> {
        let t_frame = Instant::now();
        let db_tag = layout_db_tag(db);
        if self.vram_tag != db_tag {
            self.vram.clear();
            self.layer_cache.clear();
            self.overview_cache.clear();
            self.vram_tag = db_tag;
        }
        self.vram.begin_frame();
        self.sync_stipples(styles);

        // Per-layer mipmapped die overview fast path for macro / zoomed-out views:
        // when screen pixel size is >= overview texel resolution, composite directly from cached
        // mipmapped RG8Unorm masks in < 0.5 ms with zero CPU SREF traversal!
        if options.enable_overview_cache && options.max_depth == usize::MAX {
            if let Some(root_bbox) = db.cells.get(root_cell.index()).map(|c| c.bbox) {
                let max_dim = self
                    .ctx
                    .device
                    .limits()
                    .max_texture_dimension_2d
                    .min(if self.max_vram_mib >= 256 { 2048 } else { 1024 });
                if let Some(ov_cam) = self
                    .overview_cache
                    .ensure_layout(db_tag, root_cell, root_bbox, max_dim)
                {
                    let switch_ratio = if options.overview_interactive {
                        0.28
                    } else {
                        0.92
                    };
                    if camera.dbu_per_pixel >= ov_cam.dbu_per_pixel * switch_ratio {
                        return self.render_via_overview(
                            db,
                            root_cell,
                            camera,
                            ov_cam,
                            styles,
                            options,
                            target_view,
                            target_format,
                            wait_gpu,
                            t_frame,
                        );
                    }
                }
            }
        }

        self.ensure_composite_pipeline(target_format);
        self.write_camera_uniform(
            &self.camera_buf,
            camera,
            options.draw_borders,
            options.border_width_px,
        );

        let visible_styles: Vec<_> = styles.layers.iter().filter(|l| l.visible).collect();

        let layout_tag =
            db.source_bytes ^ ((db.cells.len() as u64) << 32) ^ (db.total_rects() as u64);
        let cache_key = MaskCacheKey {
            root_cell,
            layout_tag,
            camera: *camera,
            max_depth: options.max_depth,
            lod_q: (options.lod_threshold_px * 20.0).round() as u32,
            border_q: (options.border_width_px * 10.0).round() as u32,
        };
        if !options.enable_layer_cache {
            self.layer_cache.clear();
        }
        let cache_action = self.layer_cache.prepare_for_key(cache_key);

        let missing_layers: HashSet<LayerKey> = visible_styles
            .iter()
            .map(|s| s.layer)
            .filter(|&k| !options.enable_layer_cache || !self.layer_cache.is_layer_valid(k))
            .collect();

        let mut stats = RenderStats::default();
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustlayout-frame-encoder"),
            });

        // Determine if pure GPU pan tile-shift can reuse existing masks and only draw border strips!
        let pan_shift_strips: Option<(Vec<ScissorRect>, HashSet<LayerKey>)> =
            if let CacheAction::PanShift { shift_x, shift_y } = cache_action {
                if options.enable_layer_cache && missing_layers.is_empty() {
                    self.layer_cache.encode_pan_shift(
                        &self.ctx.device,
                        &mut encoder,
                        shift_x,
                        shift_y,
                    );
                    let w = camera.viewport_width.max(1);
                    let h = camera.viewport_height.max(1);
                    let mut strips = Vec::with_capacity(2);
                    let dst_y = if shift_y > 0 { shift_y as u32 } else { 0 };
                    let overlap_h = h.saturating_sub(shift_y.unsigned_abs());
                    if shift_y > 0 {
                        strips.push((0, 0, w, shift_y as u32));
                    } else if shift_y < 0 {
                        let sh = shift_y.unsigned_abs();
                        strips.push((0, h - sh, w, sh));
                    }
                    if shift_x > 0 && overlap_h > 0 {
                        strips.push((0, dst_y, shift_x as u32, overlap_h));
                    } else if shift_x < 0 && overlap_h > 0 {
                        let sw = shift_x.unsigned_abs();
                        strips.push((w - sw, dst_y, sw, overlap_h));
                    }
                    let visible_set: HashSet<LayerKey> =
                        visible_styles.iter().map(|s| s.layer).collect();
                    Some((strips, visible_set))
                } else {
                    None
                }
            } else {
                None
            };

        let (layers_to_render, query_regions, pan_load_existing): (
            HashSet<LayerKey>,
            Vec<QueryRegion>,
            bool,
        ) = if let Some((strips, vis_set)) = pan_shift_strips {
            let regions = strips
                .into_iter()
                .map(|(sx, sy, sw, sh)| {
                    // Pad world query box by 2px so 1px stroke borders straddling strip boundary render cleanly
                    let (wx0, wy_top) =
                        camera.screen_to_world(f64::from(sx) - 2.0, f64::from(sy) - 2.0);
                    let (wx1, wy_bot) =
                        camera.screen_to_world(f64::from(sx + sw) + 2.0, f64::from(sy + sh) + 2.0);
                    let wbox = RectI64::from_corners(
                        wx0.floor() as i64,
                        wy_bot.floor() as i64,
                        wx1.ceil() as i64,
                        wy_top.ceil() as i64,
                    );
                    (Some((sx, sy, sw, sh)), wbox)
                })
                .collect();
            (vis_set, regions, true)
        } else if missing_layers.is_empty() {
            (HashSet::new(), Vec::new(), false)
        } else {
            (
                missing_layers,
                vec![(None, camera.visible_world_rect())],
                false,
            )
        };

        if layers_to_render.is_empty() {
            stats.composite_only_hit = true;
        } else {
            let scissor_rects: Vec<Option<(u32, u32, u32, u32)>> =
                query_regions.iter().map(|&(s, _)| s).collect();
            let prepared_layers = self.prepare_layer_draws(
                db,
                root_cell,
                camera,
                options,
                &layers_to_render,
                &query_regions,
                &mut stats,
            );

            let t_raster = Instant::now();
            for prep in &prepared_layers {
                let has_any = prep.has_any();
                if !has_any && pan_load_existing {
                    continue;
                }
                let mask = self.layer_cache.get_or_create(&self.ctx.device, prep.layer);
                mask.is_valid = true;
                if pan_load_existing {
                    mask.has_content = mask.has_content || has_any;
                } else {
                    mask.has_content = has_any;
                }
            }
            let load_op = if pan_load_existing {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            };
            for prep in &prepared_layers {
                if !prep.has_any() {
                    continue;
                }
                let Some(mask) = self.layer_cache.get(prep.layer) else {
                    continue;
                };
                self.encode_prepared_layer_pass(
                    &mut encoder,
                    &mask.view,
                    load_op,
                    &self.camera_bg,
                    &scissor_rects,
                    prep,
                    &mut stats,
                );
            }
            stats.timings.raster_ms = t_raster.elapsed().as_secs_f64() * 1000.0;
        }

        // Fullscreen Z-order composite pass (zero per-frame buffer/bind-group allocations!)
        let t_comp = Instant::now();
        let bg_c = styles.background.to_f32_array();
        let comp_pipe = self
            .composite_pipelines
            .get(&target_format)
            .expect("composite pipeline created");

        let mut comp_entries: Vec<(LayerKey, LayerCompositeUniform)> =
            Vec::with_capacity(visible_styles.len());
        for style in &visible_styles {
            let Some(mask) = self.layer_cache.get(style.layer) else {
                continue;
            };
            if !mask.has_content {
                continue;
            }
            comp_entries.push((
                style.layer,
                LayerCompositeUniform {
                    fill_color: style.fill_color.to_f32_array(),
                    frame_color: style.frame_color.to_f32_array(),
                    params: [
                        style.stipple_id,
                        u32::from(options.draw_stipples),
                        u32::from(options.draw_borders && style.width > 0),
                        0,
                    ],
                    extras: [0.0, 0.0, style.opacity, camera.viewport_width as f32],
                },
            ));
        }

        if comp_entries.len() > self.comp_ring_capacity {
            self.comp_ring_capacity = comp_entries.len().next_power_of_two();
            self.comp_ring_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("layer-comp-ring"),
                size: (self.comp_ring_capacity as u64) * u64::from(self.comp_align),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.comp_res_gen = self.comp_res_gen.wrapping_add(1);
        }

        if !comp_entries.is_empty() {
            let stride = self.comp_align as usize;
            let mut staged = vec![0u8; comp_entries.len() * stride];
            for (i, (_, u)) in comp_entries.iter().enumerate() {
                let off = i * stride;
                staged[off..off + size_of::<LayerCompositeUniform>()]
                    .copy_from_slice(bytemuck::bytes_of(u));
            }
            self.ctx.queue.write_buffer(&self.comp_ring_buf, 0, &staged);

            let res_gen = self.comp_res_gen;
            for &(layer_key, _) in &comp_entries {
                if let Some(mask) = self.layer_cache.get_mut(layer_key) {
                    if mask.comp_bg.is_none() || mask.comp_bg_gen != res_gen {
                        mask.comp_bg = Some(self.ctx.device.create_bind_group(
                            &wgpu::BindGroupDescriptor {
                                label: Some("layer-comp-bg"),
                                layout: &self.composite_bgl,
                                entries: &[
                                    wgpu::BindGroupEntry {
                                        binding: 0,
                                        resource: wgpu::BindingResource::TextureView(&mask.view),
                                    },
                                    wgpu::BindGroupEntry {
                                        binding: 1,
                                        resource: self.stipple_buf.as_entire_binding(),
                                    },
                                    wgpu::BindGroupEntry {
                                        binding: 2,
                                        resource: wgpu::BindingResource::Buffer(
                                            wgpu::BufferBinding {
                                                buffer: &self.comp_ring_buf,
                                                offset: 0,
                                                size: std::num::NonZeroU64::new(size_of::<
                                                    LayerCompositeUniform,
                                                >(
                                                )
                                                    as u64),
                                            },
                                        ),
                                    },
                                ],
                            },
                        ));
                        mask.comp_bg_gen = res_gen;
                    }
                }
            }
        }

        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("composite-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(bg_c[0]),
                            g: f64::from(bg_c[1]),
                            b: f64::from(bg_c[2]),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rpass.set_pipeline(comp_pipe);
            for (slot, (layer_key, _)) in comp_entries.iter().enumerate() {
                if let Some(bg) = self
                    .layer_cache
                    .get(*layer_key)
                    .and_then(|m| m.comp_bg.as_ref())
                {
                    rpass.set_bind_group(0, bg, &[(slot as u32) * self.comp_align]);
                    rpass.draw(0..3, 0..1);
                    stats.draw_calls += 1;
                }
            }
        }

        let sub = self.ctx.queue.submit(Some(encoder.finish()));
        if wait_gpu {
            let _ = self.ctx.device.poll(wgpu::PollType::Wait {
                submission_index: Some(sub),
                timeout: None,
            });
        }
        stats.timings.composite_ms = t_comp.elapsed().as_secs_f64() * 1000.0;
        stats.timings.total_ms = t_frame.elapsed().as_secs_f64() * 1000.0;
        stats.vram = self.vram.stats();
        stats.layer_cache_vram_bytes = self.layer_cache.vram_bytes()
            + self.overview_cache.vram_bytes()
            + self.overview_cache_b.vram_bytes();
        Ok(stats)
    }

    /// Renders `db` headlessly into an `RGBA8Unorm` pixel buffer (`width * height * 4` bytes).
    ///
    /// # Errors
    /// Returns [`LayoutError::Render`] on GPU readback failure.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn render_to_rgba(
        &mut self,
        db: &LayoutDb,
        root_cell: CellId,
        camera: &CameraState,
        styles: &LayerStyleTable,
        options: RenderOptions,
    ) -> Result<(Vec<u8>, RenderStats)> {
        let w = camera.viewport_width.max(1);
        let h = camera.viewport_height.max(1);
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let tex = self.ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("headless-rgba-target"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let stats =
            self.render_to_view(db, root_cell, camera, styles, options, &view, format, false)?;
        let rgba = self.readback_rgba8_texture(&tex, w, h)?;
        Ok((rgba, stats))
    }

    /// Renders `db` headlessly and saves a pure-Rust PNG to `out_path`.
    ///
    /// # Errors
    /// Returns [`LayoutError::Render`] or [`LayoutError::Io`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn render_to_png(
        &mut self,
        db: &LayoutDb,
        root_cell: CellId,
        camera: &CameraState,
        styles: &LayerStyleTable,
        options: RenderOptions,
        out_path: &Path,
    ) -> Result<RenderStats> {
        self.render_to_png_with_overlay(db, root_cell, camera, styles, options, &[], out_path)
            .map(|(stats, _)| stats)
    }

    /// Renders the layout and composites ordered overlays into the exported PNG.
    ///
    /// # Errors
    /// Returns an error if an overlay uses a different DBU grid, or rendering or PNG export fails.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn render_to_png_with_overlay(
        &mut self,
        db: &LayoutDb,
        root_cell: CellId,
        camera: &CameraState,
        styles: &LayerStyleTable,
        options: RenderOptions,
        overlays: &[LayoutOverlay],
        out_path: &Path,
    ) -> Result<(RenderStats, OverlayStats)> {
        for overlay in overlays {
            overlay.validate_layout_units(db.units)?;
        }
        let (mut rgba, mut stats) = self.render_to_rgba(db, root_cell, camera, styles, options)?;
        let overlay_stats = if overlays.is_empty() {
            OverlayStats::default()
        } else {
            let start = Instant::now();
            let result = composite_overlays_rgba(&mut rgba, camera, overlays)?;
            stats.timings.total_ms += start.elapsed().as_secs_f64() * 1000.0;
            result
        };
        write_rgba_png(
            out_path,
            camera.viewport_width,
            camera.viewport_height,
            &rgba,
        )?;
        Ok((stats, overlay_stats))
    }

    /// Renders a real-time GPU Visual XOR Diff between `db_a` and `db_b` into `target_view`.
    ///
    /// # Errors
    /// Returns [`LayoutError::Render`] on GPU errors.
    pub fn render_xor_diff_to_view(
        &mut self,
        db_a: &LayoutDb,
        root_a: CellId,
        db_b: &LayoutDb,
        root_b: CellId,
        camera: &CameraState,
        styles: &LayerStyleTable,
        options: RenderOptions,
        target_view: &wgpu::TextureView,
        target_format: wgpu::TextureFormat,
        wait_gpu: bool,
    ) -> Result<RenderStats> {
        let t0 = Instant::now();
        let w = camera.viewport_width.max(1);
        let h = camera.viewport_height.max(1);
        let mask_fmt = wgpu::TextureFormat::Rgba8Unorm;

        let mut diff_styles = styles.clone();
        diff_styles.background = Rgba8::BLACK;
        for l in &mut diff_styles.layers {
            // Preserve per-layer colors so upper-metal diffs remain visible even over shared wells/active.
            if l.fill_color.r < 24 && l.fill_color.g < 24 && l.fill_color.b < 24 {
                l.fill_color = Rgba8::WHITE;
                l.frame_color = Rgba8::WHITE;
            }
            l.opacity = 1.0;
        }
        diff_styles.set_all_solid();
        let mask_opts = RenderOptions {
            draw_stipples: false,
            draw_borders: false,
            enable_layer_cache: false,
            ..options
        };

        let need_rebuild = !matches!(
            &self.xor_cache,
            Some(c) if c.width == w && c.height == h
        );
        if need_rebuild {
            let make_tex = |label: &str| {
                self.ctx.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: mask_fmt,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
            };
            let tex_a = make_tex("xor-mask-a");
            let view_a = tex_a.create_view(&wgpu::TextureViewDescriptor::default());
            let tex_b = make_tex("xor-mask-b");
            let view_b = tex_b.create_view(&wgpu::TextureViewDescriptor::default());
            let xor_u = XorUniform {
                color_a_only: Rgba8::SIGNAL_FORGE_COPPER.to_f32_array(),
                color_b_only: Rgba8::SIGNAL_FORGE_MINT.to_f32_array(),
                color_both: Rgba8::rgba(0x40, 0x50, 0x60, 0xB0).to_f32_array(),
            };
            let ubuf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("xor-u"),
                size: size_of::<XorUniform>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.ctx
                .queue
                .write_buffer(&ubuf, 0, bytemuck::bytes_of(&xor_u));
            let bg = self
                .ctx
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("xor-bg"),
                    layout: &self.xor_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view_a),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(&view_b),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: ubuf.as_entire_binding(),
                        },
                    ],
                });
            self.xor_cache = Some(XorDiffCache {
                width: w,
                height: h,
                _tex_a: tex_a,
                view_a,
                _tex_b: tex_b,
                view_b,
                _ubuf: ubuf,
                bg,
            });
        }

        // Borrow cached offscreen views cleanly by temporarily taking xor_cache (zero GPU allocs!).
        // Render db_b first using the primary VRAM + overview pool (already warm from Layout mode!),
        // then swap to vram_b + overview_cache_b for baseline db_a so BOTH stay cached in VRAM!
        let cache = self.xor_cache.take().expect("xor cache initialized");
        let stats_b = match self.render_to_view(
            db_b,
            root_b,
            camera,
            &diff_styles,
            mask_opts,
            &cache.view_b,
            mask_fmt,
            false,
        ) {
            Ok(s) => s,
            Err(e) => {
                self.xor_cache = Some(cache);
                return Err(e);
            }
        };
        std::mem::swap(&mut self.vram, &mut self.vram_b);
        std::mem::swap(&mut self.vram_tag, &mut self.vram_b_tag);
        std::mem::swap(&mut self.overview_cache, &mut self.overview_cache_b);
        let res_a = self.render_to_view(
            db_a,
            root_a,
            camera,
            &diff_styles,
            mask_opts,
            &cache.view_a,
            mask_fmt,
            false,
        );
        std::mem::swap(&mut self.vram, &mut self.vram_b);
        std::mem::swap(&mut self.vram_tag, &mut self.vram_b_tag);
        std::mem::swap(&mut self.overview_cache, &mut self.overview_cache_b);
        let mut stats_a = match res_a {
            Ok(s) => s,
            Err(e) => {
                self.xor_cache = Some(cache);
                return Err(e);
            }
        };

        self.ensure_xor_pipeline(target_format);

        let bg_c = styles.background.to_f32_array();
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("xor-diff-encoder"),
            });
        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("xor-diff-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(bg_c[0]),
                            g: f64::from(bg_c[1]),
                            b: f64::from(bg_c[2]),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rpass.set_pipeline(self.xor_pipelines.get(&target_format).expect("xor pipe"));
            rpass.set_bind_group(0, &cache.bg, &[]);
            rpass.draw(0..3, 0..1);
        }
        self.xor_cache = Some(cache);
        let sub = self.ctx.queue.submit(Some(encoder.finish()));
        if wait_gpu {
            let _ = self.ctx.device.poll(wgpu::PollType::Wait {
                submission_index: Some(sub),
                timeout: None,
            });
        }
        stats_a.draw_calls += stats_b.draw_calls + 1;
        stats_a.rects_drawn += stats_b.rects_drawn;
        stats_a.lod_quads_drawn += stats_b.lod_quads_drawn;
        stats_a.overview_hit = stats_a.overview_hit && stats_b.overview_hit;
        stats_a.composite_only_hit = stats_a.composite_only_hit && stats_b.composite_only_hit;
        stats_a.timings.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(stats_a)
    }

    /// Renders a headless GPU XOR diff to RGBA8 pixels + count of differing pixels (`A ^ B`).
    ///
    /// # Errors
    /// Returns [`LayoutError::Render`] on GPU errors.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn render_xor_diff_to_rgba(
        &mut self,
        db_a: &LayoutDb,
        root_a: CellId,
        db_b: &LayoutDb,
        root_b: CellId,
        camera: &CameraState,
        styles: &LayerStyleTable,
        options: RenderOptions,
    ) -> Result<(Vec<u8>, u64, RenderStats)> {
        let w = camera.viewport_width.max(1);
        let h = camera.viewport_height.max(1);
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let tex = self.ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("xor-rgba-target"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let stats = self.render_xor_diff_to_view(
            db_a, root_a, db_b, root_b, camera, styles, options, &view, format, false,
        )?;
        let rgba = self.readback_rgba8_texture(&tex, w, h)?;
        let a_only = Rgba8::SIGNAL_FORGE_COPPER;
        let b_only = Rgba8::SIGNAL_FORGE_MINT;
        let mut diff_px = 0u64;
        for px in rgba.as_chunks::<4>().0 {
            if (px[0] == a_only.r && px[1] == a_only.g && px[2] == a_only.b)
                || (px[0] == b_only.r && px[1] == b_only.g && px[2] == b_only.b)
            {
                diff_px += 1;
            }
        }
        Ok((rgba, diff_px, stats))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn readback_rgba8_texture(
        &self,
        tex: &wgpu::Texture,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>> {
        let unpadded_row = width * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_row = align_up_u32(unpadded_row, align);
        let buf_size = u64::from(padded_row) * u64::from(height);

        let readback = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rgba-readback"),
            size: buf_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("readback-encoder"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let sub = self.ctx.queue.submit(Some(encoder.finish()));

        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = self.ctx.device.poll(wgpu::PollType::Wait {
            submission_index: Some(sub),
            timeout: None,
        });
        rx.recv()
            .map_err(|e| LayoutError::Render(format!("readback channel error: {e}")))?
            .map_err(|e| LayoutError::Render(format!("GPU buffer map failed: {e}")))?;

        let mapped = slice
            .get_mapped_range()
            .map_err(|e| LayoutError::Render(format!("GPU mapped range failed: {e}")))?;
        let mut out = vec![0u8; (unpadded_row as usize) * (height as usize)];
        for y in 0..(height as usize) {
            let src_start = y * (padded_row as usize);
            let dst_start = y * (unpadded_row as usize);
            out[dst_start..dst_start + unpadded_row as usize]
                .copy_from_slice(&mapped[src_start..src_start + unpadded_row as usize]);
        }
        drop(mapped);
        readback.unmap();
        Ok(out)
    }
}

#[inline]
fn layout_db_tag(db: &LayoutDb) -> u64 {
    let mut h = (std::ptr::from_ref(db) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= (db.rects.as_slice().as_ptr() as u64).rotate_left(13);
    h ^= (db.rects.len() as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= db.source_bytes.rotate_left(29);
    h ^= (db.cells.len() as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
    if let Some(first) = db.rects.as_slice().first() {
        h ^= (first.min_x as u64)
            ^ ((first.min_y as u64).rotate_left(16))
            ^ ((first.max_x as u64).rotate_left(32))
            ^ ((first.max_y as u64).rotate_left(48));
    }
    if let Some(last) = db.rects.as_slice().last() {
        h ^= ((last.min_x as u64).rotate_left(7))
            ^ ((last.max_x as u64).rotate_left(23))
            ^ ((last.max_y as u64).rotate_left(41));
    }
    if h == 0 { 1 } else { h }
}

/// Writes an `RGBA8` buffer as a fast lossless PNG file using pure-Rust `png`.
///
/// # Errors
/// Returns [`LayoutError::Io`] or [`LayoutError::Render`].
#[cfg(not(target_arch = "wasm32"))]
pub fn write_rgba_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| LayoutError::io(path, e))?;
    }
    let file = File::create(path).map_err(|e| LayoutError::io(path, e))?;
    let w = BufWriter::with_capacity(1024 * 1024, file);
    let mut encoder = png::Encoder::new(w, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.set_filter(png::Filter::Sub);
    let mut writer = encoder
        .write_header()
        .map_err(|e| LayoutError::Render(format!("PNG header error: {e}")))?;
    writer
        .write_image_data(rgba)
        .map_err(|e| LayoutError::Render(format!("PNG encode error: {e}")))?;
    Ok(())
}

fn create_mask_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    blend: wgpu::BlendState,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::Rg8Unorm,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn make_batch_uniform(
    tf: Affine2D,
    camera: &CameraState,
    rects_per_inst: u32,
    rect_base: u32,
    flags: u32,
) -> BatchUniform {
    let [m00, m01, m10, m11] = tf.linear.matrix_f64();
    let (px, py) = if let Some(inv) = tf.inverse() {
        let (lx, ly) = inv.transform_point_f64(camera.center_x, camera.center_y);
        (
            lx.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32,
            ly.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32,
        )
    } else {
        (0, 0)
    };

    let pivot_world_x = m00 * f64::from(px) + m01 * f64::from(py) + (tf.tx as f64);
    let pivot_world_y = m10 * f64::from(px) + m11 * f64::from(py) + (tf.ty as f64);
    let res_x = (pivot_world_x - camera.center_x) as f32;
    let res_y = (pivot_world_y - camera.center_y) as f32;

    BatchUniform {
        mat: [m00 as f32, m01 as f32, m10 as f32, m11 as f32],
        residual_world: [res_x, res_y],
        local_pivot: [px, py],
        col_step_world: [0.0, 0.0],
        row_step_world: [0.0, 0.0],
        rects_per_inst: rects_per_inst.max(1),
        aref_vis_cols: 1,
        rect_base,
        flags,
    }
}

fn make_hlod_quad(bbox_world: RectI64, density: u8, camera: &CameraState) -> HlodQuadGpu {
    let anchor: PointI64 = camera.anchor_dbu();
    let frac = camera.anchor_frac_f32();
    HlodQuadGpu {
        bounds_rel: [
            (bbox_world.min_x - anchor.x) as f32 - frac[0],
            (bbox_world.min_y - anchor.y) as f32 - frac[1],
            (bbox_world.max_x - anchor.x) as f32 - frac[0],
            (bbox_world.max_y - anchor.y) as f32 - frac[1],
        ],
        density: f32::from(density) / 255.0,
        _pad: [0.0; 3],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct AffineKey {
    m: [u64; 4],
    tx: i64,
    ty: i64,
}

impl AffineKey {
    fn from_affine(tf: Affine2D) -> Self {
        let [a, b, c, d] = tf.linear.matrix_f64();
        Self {
            m: [a.to_bits(), b.to_bits(), c.to_bits(), d.to_bits()],
            tx: tf.tx,
            ty: tf.ty,
        }
    }
}

const fn align_up_u32(val: u32, align: u32) -> u32 {
    (val + (align - 1)) & !(align - 1)
}
