//! Bounded LRU VRAM chunk pool with per-frame upload budgeting and lazy polygon triangulation cache.

use std::collections::HashMap;
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use rustlayout_core::{LayerKey, PointI32, RectI32};
use rustlayout_db::{LayerBucketMeta, LayoutDb};
use rustlayout_gds::{CellId, path_to_polygon};
use serde::{Deserialize, Serialize};

use crate::triangulate::triangulate_polygon;

/// Fixed chunk granularity (`65,536` rects = `1 MiB` per GPU slab chunk) so giant cells stream
/// cleanly into bounded VRAM without ever allocating a multi-GB single GPU buffer.
pub const RECT_CHUNK_LEN: usize = 65_536;

/// Fixed polygon chunk granularity (`1,024` polygons per lazily triangulated GPU chunk, ~1 MiB)
/// so giant curvilinear cells stream at 60–120 FPS without monolithic triangulation stalls.
pub const POLY_CHUNK_LEN: u32 = 1024;

/// Sentinel chunk ID used for a bucket's expanded `PATH` geometry.
pub const PATH_CHUNK_ID: u32 = u32::MAX;

/// Live VRAM pool residency and eviction telemetry.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct VramStats {
    /// Configured hard VRAM budget in bytes.
    pub budget_bytes: u64,
    /// Current resident GPU buffer bytes across rect chunks + triangulated polygon/path buffers.
    pub resident_bytes: u64,
    /// Peak resident GPU buffer bytes observed.
    pub peak_resident_bytes: u64,
    /// Number of resident rect chunk buffers.
    pub resident_rect_chunks: usize,
    /// Number of resident triangulated polygon/path caches.
    pub resident_poly_caches: usize,
    /// Total LRU chunk evictions performed since pool creation.
    pub evictions: u64,
    /// Bytes uploaded to GPU during the most recent frame.
    pub last_frame_upload_bytes: u64,
    /// Number of chunks deferred to HLOD fallback in the last frame due to per-frame upload cap.
    pub last_frame_deferred_chunks: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RectChunkKey {
    /// Start index in `LayoutDb::rects` aligned to `RECT_CHUNK_LEN`.
    pub chunk_id: u32,
}

#[derive(Debug)]
pub struct ResidentRectChunk {
    /// GPU storage buffer holding `RectI32` (`vec4<i32>`, 16 B/rect).
    pub buffer: Arc<wgpu::Buffer>,
    /// Bind group exposing `buffer` at `@group(1) @binding(0)`.
    pub bind_group: Arc<wgpu::BindGroup>,
    /// Number of rectangles stored in this chunk.
    pub rect_count: u32,
    /// Byte size of `buffer`.
    pub byte_len: u64,
    /// Last frame index that touched this chunk (for LRU eviction).
    pub last_used_frame: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PolyBucketKey {
    pub cell: CellId,
    pub layer: LayerKey,
    pub chunk_id: u32,
}

/// Lazily triangulated GPU buffers for all polygons & expanded paths of a `(Cell, Layer)` bucket.
#[derive(Debug)]
pub struct ResidentPolyBucket {
    /// Bind group for polygon fill triangles (`@binding(0)=verts, @binding(1)=indices`).
    pub tri_bind_group: Option<Arc<wgpu::BindGroup>>,
    /// Total triangle index count.
    pub index_count: u32,
    /// Bind group for 1px polygon/path border edges (`@binding(0)=edges`).
    pub edge_bind_group: Option<Arc<wgpu::BindGroup>>,
    /// Total boundary segment count.
    pub edge_count: u32,
    /// Total GPU buffer bytes occupied.
    pub byte_len: u64,
    /// Last frame index that touched this cache entry.
    pub last_used_frame: u64,
}

/// Bounded frame-stamped LRU VRAM chunk pool with configurable per-frame upload budget.
#[derive(Debug)]
pub struct VramPool {
    budget_bytes: u64,
    max_upload_per_frame_bytes: u64,
    resident_bytes: u64,
    peak_resident_bytes: u64,
    evictions: u64,
    frame_index: u64,
    frame_uploaded_bytes: u64,
    frame_deferred_chunks: u32,
    rect_chunks: HashMap<RectChunkKey, ResidentRectChunk>,
    poly_buckets: HashMap<PolyBucketKey, ResidentPolyBucket>,
}

impl VramPool {
    /// Creates a VRAM pool capped at `budget_mib` MiB with `max_upload_mib_per_frame` async cap.
    #[must_use]
    pub fn new(budget_mib: u64, max_upload_mib_per_frame: u64) -> Self {
        Self {
            budget_bytes: budget_mib.max(16) * 1024 * 1024,
            max_upload_per_frame_bytes: max_upload_mib_per_frame * 1024 * 1024,
            resident_bytes: 0,
            peak_resident_bytes: 0,
            evictions: 0,
            frame_index: 0,
            frame_uploaded_bytes: 0,
            frame_deferred_chunks: 0,
            rect_chunks: HashMap::new(),
            poly_buckets: HashMap::new(),
        }
    }

    /// Advances the frame clock and resets per-frame upload accounting.
    pub fn begin_frame(&mut self) {
        self.frame_index += 1;
        self.frame_uploaded_bytes = 0;
        self.frame_deferred_chunks = 0;
    }

    /// Clears all resident GPU buffers (e.g., when switching to a brand-new layout file).
    pub fn clear(&mut self) {
        self.rect_chunks.clear();
        self.poly_buckets.clear();
        self.resident_bytes = 0;
    }

    /// Updates the VRAM cap in MiB and immediately evicts cold chunks if over budget.
    pub fn set_budget_mib(&mut self, budget_mib: u64) {
        self.budget_bytes = budget_mib.max(16) * 1024 * 1024;
        self.evict_until_under_budget(0);
    }

    /// Returns current VRAM telemetry.
    #[must_use]
    pub fn stats(&self) -> VramStats {
        VramStats {
            budget_bytes: self.budget_bytes,
            resident_bytes: self.resident_bytes,
            peak_resident_bytes: self.peak_resident_bytes,
            resident_rect_chunks: self.rect_chunks.len(),
            resident_poly_caches: self.poly_buckets.len(),
            evictions: self.evictions,
            last_frame_upload_bytes: self.frame_uploaded_bytes,
            last_frame_deferred_chunks: self.frame_deferred_chunks,
        }
    }

    /// Ensures the `RECT_CHUNK_LEN` chunk containing `rect_start` is resident in VRAM.
    ///
    /// Returns `None` only when `enforce_upload_budget == true` and the per-frame staging budget
    /// has been exhausted (allowing the caller to render an instant zero-hitch HLOD proxy for 1 frame!).
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub fn get_or_upload_rect_chunk(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        all_rects: &[RectI32],
        chunk_id: u32,
        enforce_upload_budget: bool,
    ) -> Option<(Arc<wgpu::BindGroup>, u32)> {
        let key = RectChunkKey { chunk_id };
        if let Some(entry) = self.rect_chunks.get_mut(&key) {
            entry.last_used_frame = self.frame_index;
            return Some((Arc::clone(&entry.bind_group), entry.rect_count));
        }

        let start = (chunk_id as usize) * RECT_CHUNK_LEN;
        if start >= all_rects.len() {
            return None;
        }
        let end = (start + RECT_CHUNK_LEN).min(all_rects.len());
        let slice = &all_rects[start..end];
        let bytes: &[u8] = bytemuck::cast_slice(slice);
        let byte_len = bytes.len() as u64;

        if enforce_upload_budget
            && self.max_upload_per_frame_bytes > 0
            && self.frame_uploaded_bytes + byte_len > self.max_upload_per_frame_bytes
            && self.frame_uploaded_bytes > 0
        {
            self.frame_deferred_chunks += 1;
            return None;
        }

        self.evict_until_under_budget(byte_len);

        let buffer = Arc::new(device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rustlayout-rect-chunk"),
            size: byte_len.max(16),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        queue.write_buffer(&buffer, 0, bytes);

        let bind_group = Arc::new(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rustlayout-rect-chunk-bg"),
            layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: buffer.as_entire_binding(),
            }],
        }));

        self.resident_bytes += byte_len;
        self.peak_resident_bytes = self.peak_resident_bytes.max(self.resident_bytes);
        self.frame_uploaded_bytes += byte_len;

        let rect_count = slice.len() as u32;
        self.rect_chunks.insert(
            key,
            ResidentRectChunk {
                buffer,
                bind_group: Arc::clone(&bind_group),
                rect_count,
                byte_len,
                last_used_frame: self.frame_index,
            },
        );
        Some((bind_group, rect_count))
    }

    /// Lazily triangulates and uploads one `POLY_CHUNK_LEN` chunk of polygons (or `PATH_CHUNK_ID`
    /// for paths) of `(cell, bucket)` into VRAM, respecting `enforce_upload_budget`.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub fn get_or_build_poly_chunk(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tri_layout: &wgpu::BindGroupLayout,
        edge_layout: &wgpu::BindGroupLayout,
        db: &LayoutDb,
        cell: CellId,
        bucket: &LayerBucketMeta,
        chunk_id: u32,
        enforce_upload_budget: bool,
    ) -> Option<&ResidentPolyBucket> {
        let key = PolyBucketKey {
            cell,
            layer: bucket.layer,
            chunk_id,
        };
        if let Some(entry) = self.poly_buckets.get_mut(&key) {
            entry.last_used_frame = self.frame_index;
            return self.poly_buckets.get(&key);
        }

        if enforce_upload_budget
            && self.max_upload_per_frame_bytes > 0
            && self.frame_uploaded_bytes >= self.max_upload_per_frame_bytes
        {
            self.frame_deferred_chunks += 1;
            return None;
        }

        let mut all_verts: Vec<PointI32> = Vec::new();
        let mut all_indices: Vec<u32> = Vec::new();
        let mut all_edges: Vec<[i32; 4]> = Vec::new();

        if chunk_id == PATH_CHUNK_ID {
            for path in &bucket.paths {
                let spine = db.path_vertices(bucket, path);
                let expanded =
                    path_to_polygon(spine, path.width, path.pathtype, path.bgnextn, path.endextn);
                if expanded.len() < 3 {
                    continue;
                }
                let base = all_verts.len() as u32;
                all_verts.extend_from_slice(&expanded);
                let tris = triangulate_polygon(&expanded);
                for idx in tris {
                    all_indices.push(base + idx);
                }
                for i in 0..expanded.len() {
                    let a = expanded[i];
                    let b = expanded[(i + 1) % expanded.len()];
                    all_edges.push([a.x, a.y, b.x, b.y]);
                }
            }
        } else {
            let start = (chunk_id as usize) * (POLY_CHUNK_LEN as usize);
            let end = (start + POLY_CHUNK_LEN as usize).min(bucket.polys.len());
            if start < end {
                let slice = &bucket.polys[start..end];
                #[cfg(not(target_arch = "wasm32"))]
                let use_par = slice.len() >= 32;
                #[cfg(target_arch = "wasm32")]
                let use_par = false;
                if use_par {
                    #[cfg(not(target_arch = "wasm32"))]
                    let per_poly: Vec<(&[PointI32], Vec<u32>)> = slice
                        .par_iter()
                        .filter_map(|poly| {
                            let verts = db.polygon_vertices(bucket, poly);
                            if verts.len() < 3 {
                                None
                            } else {
                                Some((verts, triangulate_polygon(verts)))
                            }
                        })
                        .collect();
                    #[cfg(target_arch = "wasm32")]
                    let per_poly: Vec<(&[PointI32], Vec<u32>)> = Vec::new();
                    for (verts, tris) in per_poly {
                        let base = all_verts.len() as u32;
                        all_verts.extend_from_slice(verts);
                        for idx in tris {
                            all_indices.push(base + idx);
                        }
                        for i in 0..verts.len() {
                            let a = verts[i];
                            let b = verts[(i + 1) % verts.len()];
                            all_edges.push([a.x, a.y, b.x, b.y]);
                        }
                    }
                } else {
                    for poly in slice {
                        let verts = db.polygon_vertices(bucket, poly);
                        if verts.len() < 3 {
                            continue;
                        }
                        let base = all_verts.len() as u32;
                        all_verts.extend_from_slice(verts);
                        let tris = triangulate_polygon(verts);
                        for idx in tris {
                            all_indices.push(base + idx);
                        }
                        for i in 0..verts.len() {
                            let a = verts[i];
                            let b = verts[(i + 1) % verts.len()];
                            all_edges.push([a.x, a.y, b.x, b.y]);
                        }
                    }
                }
            }
        }

        let vb_bytes: &[u8] = bytemuck::cast_slice(&all_verts);
        let ib_bytes: &[u8] = bytemuck::cast_slice(&all_indices);
        let eb_bytes: &[u8] = bytemuck::cast_slice(&all_edges);
        let total_incoming = (if !all_verts.is_empty() && !all_indices.is_empty() {
            vb_bytes.len() as u64 + ib_bytes.len() as u64
        } else {
            0
        }) + (if !all_edges.is_empty() {
            eb_bytes.len() as u64
        } else {
            0
        });

        self.evict_until_under_budget(total_incoming);

        let mut byte_len = 0u64;
        let tri_bind_group = if !all_verts.is_empty() && !all_indices.is_empty() {
            let vb_len = vb_bytes.len() as u64;
            let ib_len = ib_bytes.len() as u64;

            let vb = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("rustlayout-poly-verts"),
                size: vb_len.max(16),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            queue.write_buffer(&vb, 0, vb_bytes);

            let ib = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("rustlayout-poly-indices"),
                size: ib_len.max(16),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            queue.write_buffer(&ib, 0, ib_bytes);

            byte_len += vb_len + ib_len;
            Some(Arc::new(device.create_bind_group(
                &wgpu::BindGroupDescriptor {
                    label: Some("rustlayout-poly-bg"),
                    layout: tri_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: vb.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: ib.as_entire_binding(),
                        },
                    ],
                },
            )))
        } else {
            None
        };

        let edge_bind_group = if !all_edges.is_empty() {
            let eb_len = eb_bytes.len() as u64;
            let eb = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("rustlayout-poly-edges"),
                size: eb_len.max(16),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            queue.write_buffer(&eb, 0, eb_bytes);
            byte_len += eb_len;
            Some(Arc::new(device.create_bind_group(
                &wgpu::BindGroupDescriptor {
                    label: Some("rustlayout-edge-bg"),
                    layout: edge_layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: eb.as_entire_binding(),
                    }],
                },
            )))
        } else {
            None
        };

        self.resident_bytes += byte_len;
        self.peak_resident_bytes = self.peak_resident_bytes.max(self.resident_bytes);
        self.frame_uploaded_bytes += byte_len;

        self.poly_buckets.insert(
            key,
            ResidentPolyBucket {
                tri_bind_group,
                index_count: all_indices.len() as u32,
                edge_bind_group,
                edge_count: all_edges.len() as u32,
                byte_len,
                last_used_frame: self.frame_index,
            },
        );
        self.poly_buckets.get(&key)
    }

    /// Evicts coldest (oldest `last_used_frame`) GPU chunks until `resident_bytes + incoming <= budget_bytes`.
    fn evict_until_under_budget(&mut self, incoming: u64) {
        while self.resident_bytes + incoming > self.budget_bytes {
            // Find oldest rect chunk (strictly older than current frame first; fallback to oldest overall)
            let oldest_rect = self
                .rect_chunks
                .iter()
                .min_by_key(|(_, v)| v.last_used_frame)
                .map(|(&k, v)| (k, v.last_used_frame));
            let oldest_poly = self
                .poly_buckets
                .iter()
                .min_by_key(|(_, v)| v.last_used_frame)
                .map(|(&k, v)| (k, v.last_used_frame));

            match (oldest_rect, oldest_poly) {
                (Some((rk, rf)), Some((pk, pf))) => {
                    if rf <= pf {
                        if let Some(removed) = self.rect_chunks.remove(&rk) {
                            self.resident_bytes =
                                self.resident_bytes.saturating_sub(removed.byte_len);
                            self.evictions += 1;
                        }
                    } else if let Some(removed) = self.poly_buckets.remove(&pk) {
                        self.resident_bytes = self.resident_bytes.saturating_sub(removed.byte_len);
                        self.evictions += 1;
                    }
                }
                (Some((rk, _)), None) => {
                    if let Some(removed) = self.rect_chunks.remove(&rk) {
                        self.resident_bytes = self.resident_bytes.saturating_sub(removed.byte_len);
                        self.evictions += 1;
                    }
                }
                (None, Some((pk, _))) => {
                    if let Some(removed) = self.poly_buckets.remove(&pk) {
                        self.resident_bytes = self.resident_bytes.saturating_sub(removed.byte_len);
                        self.evictions += 1;
                    }
                }
                (None, None) => break,
            }
        }
    }
}
