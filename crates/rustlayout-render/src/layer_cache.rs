//! Per-layer GPU `RG8Unorm` mask cache enabling `< 1 ms` layer toggles/color/stipple edits
//! and GPU texture pan tile-shift for smooth border-strip-only panning.

use std::collections::HashMap;

use rustlayout_core::{CameraState, LayerKey, RectI64};
use rustlayout_gds::CellId;

/// Cache validation key identifying the geometric view baked into per-layer masks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaskCacheKey {
    /// Root cell rendered.
    pub root_cell: CellId,
    /// Layout identity tag (pointer/source bytes + cell count).
    pub layout_tag: u64,
    /// Camera state.
    pub camera: CameraState,
    /// Hierarchy depth cap.
    pub max_depth: usize,
    /// HLOD threshold in pixels (quantized to 0.05 px).
    pub lod_q: u32,
    /// Border width in pixels (quantized to 0.1 px).
    pub border_q: u32,
}

/// Action returned by [`LayerMaskCache::prepare_for_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheAction {
    /// Exact same view — every valid cached layer mask can be reused directly (`< 1 ms` composite!).
    ExactHit,
    /// Pure near-integer pixel pan shift `(shift_x_px, shift_y_px)` where shifted masks can reuse
    /// their overlap region and rasterize only newly revealed border strips!
    PanShift {
        /// Screen-space pixel shift along X (`+` moves existing content right, revealing left edge).
        shift_x: i32,
        /// Screen-space pixel shift along Y (`+` moves existing content down, revealing top edge).
        shift_y: i32,
    },
    /// Full re-rasterization required (zoom/root/layout/resize changed).
    FullInvalidate,
}

/// Cached GPU `RG8Unorm` mask texture for a single layer (`R = fill coverage`, `G = 1px border`).
#[derive(Debug)]
pub struct CachedLayerMask {
    /// Offscreen `RG8Unorm` texture.
    pub texture: wgpu::Texture,
    /// Texture view for rasterizing and compositing.
    pub view: wgpu::TextureView,
    /// Cached composite bind group referencing `view` + stipple buffer + composite dynamic ring.
    pub comp_bg: Option<wgpu::BindGroup>,
    /// Resource generation under which `comp_bg` was built.
    pub comp_bg_gen: u64,
    /// True if this layer's mask is valid for `LayerMaskCache`'s active view key.
    pub is_valid: bool,
    /// True if any geometry was rasterized into this mask (skip compositing completely empty layers!).
    pub has_content: bool,
}

/// Sparse per-layer GPU `RG8Unorm` mask cache with pan tile-shift support.
///
/// When only visibility, colors, stipples, opacity, or Z-order change (same `MaskCacheKey`),
/// **zero geometry is re-rasterized** and the composite pass finishes in `< 0.6 ms`!
#[derive(Debug, Default)]
pub struct LayerMaskCache {
    width: u32,
    height: u32,
    valid_key: Option<MaskCacheKey>,
    masks: HashMap<LayerKey, CachedLayerMask>,
    pan_scratch: Option<(wgpu::Texture, wgpu::TextureView)>,
}

impl LayerMaskCache {
    /// Creates an empty mask cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks whether cached masks match `key`, or qualify for pure-pan GPU tile-shift.
    pub fn prepare_for_key(&mut self, key: MaskCacheKey) -> CacheAction {
        let w = key.camera.viewport_width.max(1);
        let h = key.camera.viewport_height.max(1);
        if self.width != w || self.height != h {
            self.masks.clear();
            self.pan_scratch = None;
            self.width = w;
            self.height = h;
            self.valid_key = Some(key);
            return CacheAction::FullInvalidate;
        }
        if let Some(prev) = self.valid_key {
            if prev == key {
                return CacheAction::ExactHit;
            }
            // Check pure near-integer pan eligibility: identical zoom, root, layout, LOD & border
            if prev.root_cell == key.root_cell
                && prev.layout_tag == key.layout_tag
                && prev.max_depth == key.max_depth
                && prev.lod_q == key.lod_q
                && prev.border_q == key.border_q
                && (prev.camera.dbu_per_pixel - key.camera.dbu_per_pixel).abs()
                    <= prev.camera.dbu_per_pixel * 1e-9
                && key.camera.dbu_per_pixel > 0.0
                && !self.masks.is_empty()
            {
                let dx_f = -(key.camera.center_x - prev.camera.center_x) / key.camera.dbu_per_pixel;
                let dy_f = (key.camera.center_y - prev.camera.center_y) / key.camera.dbu_per_pixel;
                let dx_i = dx_f.round() as i32;
                let dy_i = dy_f.round() as i32;
                let frac_ok =
                    (dx_f - f64::from(dx_i)).abs() < 0.05 && (dy_f - f64::from(dy_i)).abs() < 0.05;
                let small_shift = (dx_i != 0 || dy_i != 0)
                    && dx_i.unsigned_abs() * 4 < w
                    && dy_i.unsigned_abs() * 4 < h;
                if frac_ok && small_shift {
                    self.valid_key = Some(key);
                    return CacheAction::PanShift {
                        shift_x: dx_i,
                        shift_y: dy_i,
                    };
                }
            }
        }
        for entry in self.masks.values_mut() {
            entry.is_valid = false;
            entry.has_content = false;
        }
        self.valid_key = Some(key);
        CacheAction::FullInvalidate
    }

    /// Drops all cached textures (e.g., when switching layouts or tightening VRAM budget).
    pub fn clear(&mut self) {
        self.masks.clear();
        self.pan_scratch = None;
        self.valid_key = None;
    }

    /// Returns whether `layer` already has a valid rasterized mask for the current view.
    #[must_use]
    pub fn is_layer_valid(&self, layer: LayerKey) -> bool {
        self.masks.get(&layer).is_some_and(|m| m.is_valid)
    }

    /// Ensures the shared `RG8Unorm` scratch texture for GPU pan tile-shift exists.
    pub fn ensure_pan_scratch(
        &mut self,
        device: &wgpu::Device,
    ) -> (&wgpu::Texture, &wgpu::TextureView) {
        let w = self.width.max(1);
        let h = self.height.max(1);
        let entry = self.pan_scratch.get_or_insert_with(|| {
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("rustlayout-pan-scratch"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rg8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            (tex, view)
        });
        (&entry.0, &entry.1)
    }

    /// Shifts every valid cached layer mask in-place by `(shift_x, shift_y)` pixels on the GPU,
    /// zeroing newly revealed border strips cleanly!
    pub fn encode_pan_shift(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        shift_x: i32,
        shift_y: i32,
    ) {
        let w = self.width;
        let h = self.height;
        let overlap_w = w.saturating_sub(shift_x.unsigned_abs());
        let overlap_h = h.saturating_sub(shift_y.unsigned_abs());
        if overlap_w == 0 || overlap_h == 0 {
            for entry in self.masks.values_mut() {
                entry.is_valid = false;
                entry.has_content = false;
            }
            return;
        }
        let src_x = if shift_x < 0 {
            shift_x.unsigned_abs()
        } else {
            0
        };
        let dst_x = if shift_x > 0 { shift_x as u32 } else { 0 };
        let src_y = if shift_y < 0 {
            shift_y.unsigned_abs()
        } else {
            0
        };
        let dst_y = if shift_y > 0 { shift_y as u32 } else { 0 };

        let _ = self.ensure_pan_scratch(device);
        let Some((ref scratch_tex, ref scratch_view)) = self.pan_scratch else {
            return;
        };

        for mask in self.masks.values() {
            if !mask.is_valid || !mask.has_content {
                continue;
            }
            // Clear scratch to transparent (zeroes newly revealed border strips in TBDR!)
            {
                let _rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pan-scratch-clear"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: scratch_view,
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
            }
            // Copy overlapping region from mask -> shifted position in scratch
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &mask.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: src_x,
                        y: src_y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: scratch_tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: dst_x,
                        y: dst_y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: overlap_w,
                    height: overlap_h,
                    depth_or_array_layers: 1,
                },
            );
            // Copy shifted full texture back into mask
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: scratch_tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &mask.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    /// Allocates or retrieves the `RG8Unorm` mask texture for `layer`.
    pub fn get_or_create(
        &mut self,
        device: &wgpu::Device,
        layer: LayerKey,
    ) -> &mut CachedLayerMask {
        let w = self.width.max(1);
        let h = self.height.max(1);
        self.masks.entry(layer).or_insert_with(|| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("rustlayout-layer-mask"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rg8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            CachedLayerMask {
                texture,
                view,
                comp_bg: None,
                comp_bg_gen: 0,
                is_valid: false,
                has_content: false,
            }
        })
    }

    /// Immutable lookup for compositing.
    #[must_use]
    pub fn get(&self, layer: LayerKey) -> Option<&CachedLayerMask> {
        self.masks.get(&layer)
    }

    /// Mutable lookup for updating cached composite bind groups.
    pub fn get_mut(&mut self, layer: LayerKey) -> Option<&mut CachedLayerMask> {
        self.masks.get_mut(&layer)
    }

    /// Estimated VRAM consumed by cached layer mask textures (`2 bytes/px * count`).
    #[must_use]
    pub fn vram_bytes(&self) -> u64 {
        let scratch = u64::from(self.pan_scratch.is_some());
        u64::from(self.width) * u64::from(self.height) * 2 * (self.masks.len() as u64 + scratch)
    }
}

/// Cached mipmapped `RG8Unorm` die overview texture for a single layer (`R = fill`, `G = border`).
#[derive(Debug)]
pub struct OverviewLayerMask {
    /// Mipmapped `RG8Unorm` texture (`None` for layers confirmed empty in this cell).
    pub texture: Option<wgpu::Texture>,
    /// Full mip-chain view for trilinear sampling during overview compositing.
    pub full_view: Option<wgpu::TextureView>,
    /// Individual single-mip views (`0..mip_levels`) for mip-0 rasterization and 2x2 downsampling.
    pub mip_views: Vec<wgpu::TextureView>,
    /// Cached overview composite bind group referencing `full_view` + sampler + stipples + ring.
    pub comp_bg: Option<wgpu::BindGroup>,
    /// Resource generation under which `comp_bg` was built.
    pub comp_bg_gen: u64,
    /// True if any geometry was rasterized into this overview mask.
    pub has_content: bool,
}

/// Per-layer mipmapped GPU die overview pyramid enabling `< 0.5 ms` locked 60–120 FPS global zoom,
/// pan, layer toggles, and XOR diff without re-traversing millions of sub-pixel shapes.
#[derive(Debug, Default)]
pub struct OverviewMaskCache {
    db_tag: u64,
    root_cell: Option<CellId>,
    /// Base mip-0 width in texels.
    pub width: u32,
    /// Base mip-0 height in texels.
    pub height: u32,
    /// Number of mipmap levels (`1..=5`).
    pub mip_levels: u32,
    /// Exact camera used to rasterize mip level 0.
    pub camera: Option<CameraState>,
    masks: HashMap<LayerKey, OverviewLayerMask>,
}

impl OverviewMaskCache {
    /// Creates an empty overview pyramid cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ensures the overview cache metadata matches `(db_tag, root_cell)` and returns its mip-0 camera.
    pub fn ensure_layout(
        &mut self,
        db_tag: u64,
        root_cell: CellId,
        root_bbox: RectI64,
        max_dim: u32,
    ) -> Option<CameraState> {
        if root_bbox.is_empty() || root_bbox.width() <= 0 || root_bbox.height() <= 0 || max_dim < 64
        {
            return None;
        }
        if self.db_tag == db_tag
            && self.root_cell == Some(root_cell)
            && self.camera.is_some()
            && self.width.max(self.height) == (max_dim & !1).max(64)
        {
            return self.camera;
        }
        self.clear();
        let cap = (max_dim & !1).max(64);
        let bw = root_bbox.width() as f64;
        let bh = root_bbox.height() as f64;
        let (ov_w, ov_h) = if bw >= bh {
            let h = ((f64::from(cap) * (bh / bw)).round() as u32).clamp(64, cap);
            (cap, (h & !1).max(64))
        } else {
            let w = ((f64::from(cap) * (bw / bh)).round() as u32).clamp(64, cap);
            ((w & !1).max(64), cap)
        };
        let min_dim = ov_w.min(ov_h).max(1);
        let max_valid_mips = (32 - min_dim.leading_zeros()).max(1);
        let mip_levels = max_valid_mips.min(5);
        let ov_cam = CameraState::fit_rect(root_bbox, ov_w, ov_h, 0.02);

        self.db_tag = db_tag;
        self.root_cell = Some(root_cell);
        self.width = ov_w;
        self.height = ov_h;
        self.mip_levels = mip_levels;
        self.camera = Some(ov_cam);
        Some(ov_cam)
    }

    /// Drops all cached overview textures.
    pub fn clear(&mut self) {
        self.masks.clear();
        self.db_tag = 0;
        self.root_cell = None;
        self.width = 0;
        self.height = 0;
        self.mip_levels = 0;
        self.camera = None;
    }

    /// Returns `true` if `layer` has already been baked (either populated or confirmed empty).
    #[must_use]
    pub fn has_layer(&self, layer: LayerKey) -> bool {
        self.masks.contains_key(&layer)
    }

    /// Records `layer` as empty (0 bytes VRAM) so it is not re-queried on future frames.
    pub fn mark_empty(&mut self, layer: LayerKey) {
        self.masks.insert(
            layer,
            OverviewLayerMask {
                texture: None,
                full_view: None,
                mip_views: Vec::new(),
                comp_bg: None,
                comp_bg_gen: 0,
                has_content: false,
            },
        );
    }

    /// Allocates (or reuses) a mipmapped `RG8Unorm` overview texture for `layer`.
    pub fn allocate_layer(
        &mut self,
        device: &wgpu::Device,
        layer: LayerKey,
    ) -> &mut OverviewLayerMask {
        let w = self.width.max(1);
        let h = self.height.max(1);
        let mip_levels = self.mip_levels.max(1);
        let entry = self
            .masks
            .entry(layer)
            .or_insert_with(|| OverviewLayerMask {
                texture: None,
                full_view: None,
                mip_views: Vec::new(),
                comp_bg: None,
                comp_bg_gen: 0,
                has_content: false,
            });
        if entry.texture.is_none() {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("rustlayout-overview-mask"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: mip_levels,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rg8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let full_view = texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("rustlayout-overview-full-view"),
                base_mip_level: 0,
                mip_level_count: Some(mip_levels),
                ..wgpu::TextureViewDescriptor::default()
            });
            let mut mip_views = Vec::with_capacity(mip_levels as usize);
            for m in 0..mip_levels {
                mip_views.push(texture.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("rustlayout-overview-mip-view"),
                    base_mip_level: m,
                    mip_level_count: Some(1),
                    ..wgpu::TextureViewDescriptor::default()
                }));
            }
            entry.texture = Some(texture);
            entry.full_view = Some(full_view);
            entry.mip_views = mip_views;
            entry.comp_bg = None;
            entry.comp_bg_gen = 0;
        }
        entry.has_content = true;
        entry
    }

    /// Immutable lookup for overview compositing.
    #[must_use]
    pub fn get(&self, layer: LayerKey) -> Option<&OverviewLayerMask> {
        self.masks.get(&layer)
    }

    /// Mutable lookup for updating cached composite bind groups.
    pub fn get_mut(&mut self, layer: LayerKey) -> Option<&mut OverviewLayerMask> {
        self.masks.get_mut(&layer)
    }

    /// Estimated VRAM consumed by all populated mipmapped overview masks.
    #[must_use]
    pub fn vram_bytes(&self) -> u64 {
        let count = self.masks.values().filter(|m| m.texture.is_some()).count() as u64;
        if count == 0 {
            return 0;
        }
        let mut per_layer = 0u64;
        let mut mw = self.width;
        let mut mh = self.height;
        for _ in 0..self.mip_levels {
            per_layer += u64::from(mw) * u64::from(mh) * 2;
            mw = (mw / 2).max(1);
            mh = (mh / 2).max(1);
        }
        per_layer * count
    }
}
