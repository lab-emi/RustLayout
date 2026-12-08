//! GUI-agnostic pure-Rust `wgpu` rendering engine for RustLayout.

pub mod context;
#[cfg(not(target_arch = "wasm32"))]
pub mod cpu_raster;
#[cfg(not(target_arch = "wasm32"))]
pub mod culler;
pub mod layer_cache;
pub mod overlay;
pub mod renderer;
pub mod shaders;
pub mod triangulate;
pub mod vram;

pub use context::{AdapterCapabilities, GpuContext};
#[cfg(not(target_arch = "wasm32"))]
pub use cpu_raster::{
    render_to_png_with_overlay_cpu, render_to_rgba_cpu, render_xor_diff_to_rgba_cpu,
};
#[cfg(not(target_arch = "wasm32"))]
pub use culler::{ChunkCullDesc, GpuChunkCuller, GpuDrawIndirectArgs};
pub use overlay::{OverlayStats, composite_overlays_rgba, paint_overlays};
#[cfg(not(target_arch = "wasm32"))]
pub use renderer::write_rgba_png;
pub use renderer::{LayoutRenderer, PassTimings, RenderOptions, RenderStats};
pub use triangulate::triangulate_polygon;
pub use vram::VramStats;
