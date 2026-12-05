//! GUI-agnostic pure-Rust `wgpu` rendering engine for RustLayout.

pub mod context;
pub mod culler;
pub mod layer_cache;
pub mod overlay;
pub mod renderer;
pub mod shaders;
pub mod triangulate;
pub mod vram;

pub use context::{AdapterCapabilities, GpuContext};
pub use culler::{ChunkCullDesc, GpuChunkCuller, GpuDrawIndirectArgs};
pub use overlay::{OverlayStats, composite_overlays_rgba, paint_overlays};
pub use renderer::{LayoutRenderer, PassTimings, RenderOptions, RenderStats, write_rgba_png};
pub use triangulate::triangulate_polygon;
pub use vram::VramStats;
