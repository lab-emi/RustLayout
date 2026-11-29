//! WGSL Compute Frustum & Sub-Pixel Culler populating GPU `DrawIndirectArgs` buffers.

use bytemuck::{Pod, Zeroable};
use rustlayout_core::{CameraState, LayoutError, RectI64, Result};

use crate::context::GpuContext;
use crate::shaders::CULL_COMPUTE_WGSL;

/// GPU descriptor of a single resident geometry chunk submitted to `CULL_COMPUTE_WGSL`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ChunkCullDesc {
    /// Camera-relative bounding box `(min_x, min_y, max_x, max_y)` in world DBU (`f32`).
    pub bounds_rel: [f32; 4],
    /// First rectangle index inside the bound slab.
    pub rect_start: u32,
    /// Number of rectangles in the chunk.
    pub rect_count: u32,
    /// Maximum single-shape extent in DBU inside this chunk.
    pub max_extent_dbu: f32,
    /// Padding to 32 bytes.
    pub _pad: u32,
}

/// GPU indirect draw arguments emitted by `CULL_COMPUTE_WGSL` (matches `wgpu::util::DrawIndirectArgs`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuDrawIndirectArgs {
    /// Vertex count (`6` for vertex-pulled rect quad).
    pub vertex_count: u32,
    /// Instance count (`rect_count`).
    pub instance_count: u32,
    /// First vertex (`0`).
    pub first_vertex: u32,
    /// First instance (`rect_start`).
    pub first_instance: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CullUniform {
    frustum_rel: [f32; 4],
    chunk_count: u32,
    min_extent_dbu: f32,
    _pad: [u32; 2],
}

#[expect(
    unsafe_code,
    reason = "Plain #[repr(C)] WGSL compute structs with explicit padding"
)]
mod pod_cull {
    use super::*;

    unsafe impl Zeroable for ChunkCullDesc {}
    unsafe impl Pod for ChunkCullDesc {}
    unsafe impl Zeroable for GpuDrawIndirectArgs {}
    unsafe impl Pod for GpuDrawIndirectArgs {}
    unsafe impl Zeroable for CullUniform {}
    unsafe impl Pod for CullUniform {}
}

/// Executes WGSL frustum & sub-pixel size culling on the GPU, writing surviving
/// [`GpuDrawIndirectArgs`] for indirect draw dispatch (`draw_indirect` / `multi_draw_indirect`).
#[derive(Debug)]
pub struct GpuChunkCuller {
    ctx: GpuContext,
    pipeline: wgpu::ComputePipeline,
    bgl: wgpu::BindGroupLayout,
}

impl GpuChunkCuller {
    /// Creates a GPU compute culler on `ctx`.
    #[must_use]
    pub fn new(ctx: GpuContext) -> Self {
        let shader = ctx
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("cull-compute-wgsl"),
                source: wgpu::ShaderSource::Wgsl(CULL_COMPUTE_WGSL.into()),
            });
        let bgl = ctx
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("cull-bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: true },
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: false },
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: false },
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
            });
        let pl = ctx
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("cull-pl"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
        let pipeline = ctx
            .device
            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("cull-compute"),
                layout: Some(&pl),
                module: &shader,
                entry_point: Some("cs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            });
        Self { ctx, pipeline, bgl }
    }

    /// Builds a camera-relative [`ChunkCullDesc`] from a world bounding box.
    #[must_use]
    pub fn make_desc(
        bbox_world: RectI64,
        camera: &CameraState,
        rect_start: u32,
        rect_count: u32,
        max_extent_dbu: f32,
    ) -> ChunkCullDesc {
        let anchor = camera.anchor_dbu();
        let frac = camera.anchor_frac_f32();
        ChunkCullDesc {
            bounds_rel: [
                (bbox_world.min_x - anchor.x) as f32 - frac[0],
                (bbox_world.min_y - anchor.y) as f32 - frac[1],
                (bbox_world.max_x - anchor.x) as f32 - frac[0],
                (bbox_world.max_y - anchor.y) as f32 - frac[1],
            ],
            rect_start,
            rect_count,
            max_extent_dbu,
            _pad: 0,
        }
    }

    /// Runs the WGSL compute culling pass on `chunks` against `camera` and `min_extent_dbu`,
    /// returning the surviving [`GpuDrawIndirectArgs`] read back for verification or indirect submission.
    ///
    /// # Errors
    /// Returns [`LayoutError::Render`] on GPU map failure.
    pub fn cull_chunks_sync(
        &self,
        chunks: &[ChunkCullDesc],
        camera: &CameraState,
        min_extent_dbu: f32,
    ) -> Result<Vec<GpuDrawIndirectArgs>> {
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        let (hx, hy) = camera.half_extents_dbu();
        let u = CullUniform {
            frustum_rel: [-(hx as f32), -(hy as f32), hx as f32, hy as f32],
            chunk_count: chunks.len() as u32,
            min_extent_dbu,
            _pad: [0; 2],
        };

        let u_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cull-u"),
            size: size_of::<CullUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.ctx
            .queue
            .write_buffer(&u_buf, 0, bytemuck::bytes_of(&u));

        let in_bytes: &[u8] = bytemuck::cast_slice(chunks);
        let in_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cull-in"),
            size: in_bytes.len() as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.ctx.queue.write_buffer(&in_buf, 0, in_bytes);

        let out_size = (chunks.len() * size_of::<GpuDrawIndirectArgs>()) as u64;
        let out_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cull-out"),
            size: out_size,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::INDIRECT
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let count_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cull-count"),
            size: 4,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        self.ctx.queue.write_buffer(&count_buf, 0, &[0u8; 4]);

        let bg = self
            .ctx
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("cull-bg"),
                layout: &self.bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: u_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: in_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: out_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: count_buf.as_entire_binding(),
                    },
                ],
            });

        let read_count = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cull-count-read"),
            size: 4,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let read_out = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cull-out-read"),
            size: out_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut enc = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("cull-enc"),
            });
        {
            let mut cpass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("cull-pass"),
                timestamp_writes: None,
            });
            cpass.set_pipeline(&self.pipeline);
            cpass.set_bind_group(0, &bg, &[]);
            let groups = (chunks.len() as u32).div_ceil(64);
            cpass.dispatch_workgroups(groups, 1, 1);
        }
        enc.copy_buffer_to_buffer(&count_buf, 0, &read_count, 0, 4);
        enc.copy_buffer_to_buffer(&out_buf, 0, &read_out, 0, out_size);
        let sub = self.ctx.queue.submit(Some(enc.finish()));

        let c_slice = read_count.slice(..);
        let o_slice = read_out.slice(..);
        let (tx1, rx1) = std::sync::mpsc::channel();
        let (tx2, rx2) = std::sync::mpsc::channel();
        c_slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx1.send(r);
        });
        o_slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx2.send(r);
        });
        let _ = self.ctx.device.poll(wgpu::PollType::Wait {
            submission_index: Some(sub),
            timeout: None,
        });
        rx1.recv()
            .map_err(|e| LayoutError::Render(e.to_string()))?
            .map_err(|e| LayoutError::Render(e.to_string()))?;
        rx2.recv()
            .map_err(|e| LayoutError::Render(e.to_string()))?
            .map_err(|e| LayoutError::Render(e.to_string()))?;

        let cnt_view = c_slice
            .get_mapped_range()
            .map_err(|e| LayoutError::Render(e.to_string()))?;
        let survived = u32::from_le_bytes(cnt_view[..4].try_into().expect("4 bytes")) as usize;
        drop(cnt_view);
        read_count.unmap();

        let out_view = o_slice
            .get_mapped_range()
            .map_err(|e| LayoutError::Render(e.to_string()))?;
        let all_args: &[GpuDrawIndirectArgs] = bytemuck::cast_slice(&out_view);
        let result = all_args[..survived.min(all_args.len())].to_vec();
        drop(out_view);
        read_out.unmap();
        Ok(result)
    }
}
