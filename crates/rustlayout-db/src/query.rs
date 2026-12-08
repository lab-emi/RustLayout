//! Hierarchical viewport traversal with exact `AREF` index-range clamping and HLOD cutoff.

use std::collections::HashSet;

use rustlayout_core::{Affine2D, LayerKey, RectI32, RectI64};
use rustlayout_gds::{ArefRecord, CellId};
use serde::{Deserialize, Serialize};

use crate::bvh::BvhNode4;
use crate::db::{LayerBucketMeta, LayoutDb};

/// Configuration controlling hierarchical frustum culling and HLOD density collapse.
#[derive(Debug, Clone)]
pub struct QueryConfig {
    /// Root cell to traverse.
    pub root_cell: CellId,
    /// Visible world-space viewport rectangle in DBU.
    pub viewport: RectI64,
    /// World DBU per physical pixel (`0.0` disables HLOD and forces exact traversal).
    pub dbu_per_pixel: f64,
    /// Screen-space HLOD cutoff threshold `tau_lod` in physical pixels (e.g., `2.0` during pan/zoom,
    /// `1.0` at rest, `0.0` for exact geometry query).
    pub lod_threshold_px: f64,
    /// Maximum hierarchy depth to descend (`usize::MAX` for full hierarchy).
    pub max_depth: usize,
    /// Optional layer visibility filter (`None` = all layers visible).
    pub visible_layers: Option<HashSet<LayerKey>>,
    /// Hard safety cap on emitted draw items per query (`0` = unlimited).
    pub budget: QueryBudget,
}

/// Optional item budget protecting frame times on extreme queries.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct QueryBudget {
    /// Maximum emitted [`DrawItem`]s (`0` = unlimited).
    pub max_items: usize,
}

/// Visible geometry or HLOD proxy item emitted by [`query_viewport`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrawItem {
    /// Contiguous slice of Hilbert-sorted `RectI32` inside `LayoutDb::rects` under `transform`.
    RectSlice {
        /// Cell owning the bucket.
        cell: CellId,
        /// Layer/datatype key.
        layer: LayerKey,
        /// Start index in `LayoutDb::rects`.
        rect_start: u32,
        /// Number of rectangles in the slice.
        rect_len: u32,
        /// Local bounding box of this slice (for zero-fault HLOD fallback when GPU upload defers).
        bbox: RectI32,
        /// Precomputed non-inflating visual coverage density (`1..=255`).
        density: u8,
        /// World placement transform of `cell`.
        transform: Affine2D,
    },
    /// Single non-rectangular polygon (`cell`, `bucket_idx`, `poly_idx`) under `transform`.
    Polygon {
        /// Cell owning the polygon.
        cell: CellId,
        /// Bucket index in `CellDb::layers`.
        bucket_idx: u16,
        /// Polygon index in `LayerBucketMeta::polys`.
        poly_idx: u32,
        /// Layer/datatype key.
        layer: LayerKey,
        /// World placement transform of `cell`.
        transform: Affine2D,
    },
    /// Single `PATH` (`cell`, `bucket_idx`, `path_idx`) under `transform`.
    Path {
        /// Cell owning the path.
        cell: CellId,
        /// Bucket index in `CellDb::layers`.
        bucket_idx: u16,
        /// Path index in `LayerBucketMeta::paths`.
        path_idx: u32,
        /// Layer/datatype key.
        layer: LayerKey,
        /// World placement transform of `cell`.
        transform: Affine2D,
    },
    /// Single `TEXT` label under `transform`.
    Text {
        /// Cell owning the text.
        cell: CellId,
        /// Bucket index in `CellDb::layers`.
        bucket_idx: u16,
        /// Text index in `LayerBucketMeta::texts`.
        text_idx: u32,
        /// Layer/datatype key.
        layer: LayerKey,
        /// World placement transform of `cell`.
        transform: Affine2D,
    },
    /// Unexpanded visible `AREF` sub-block for native GPU instancing (when cell pitch > `tau_lod`).
    ArefBatch {
        /// Target cell ID.
        target_cell: CellId,
        /// Parent transform of element `(0, 0)`.
        base_transform: Affine2D,
        /// Array record for stride evaluation.
        aref: ArefRecord,
        /// Clamped inclusive column range `(c_min, c_max)`.
        col_range: (u16, u16),
        /// Clamped inclusive row range `(r_min, r_max)`.
        row_range: (u16, u16),
    },
    /// Collapsed sub-pixel HLOD density proxy quad in exact world coordinates.
    LodQuad {
        /// Layer/datatype key.
        layer: LayerKey,
        /// World bounding box of the collapsed BVH node / cell / AREF.
        bbox_world: RectI64,
        /// Quantized visual coverage density `1..=255`.
        density: u8,
    },
}

/// Traversal telemetry returned by [`query_viewport`].
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct QueryStats {
    /// Total BVH nodes visited.
    pub bvh_nodes_visited: u64,
    /// Total `RectSlice` leaf chunks emitted.
    pub rect_slices_emitted: u64,
    /// Total individual rectangles referenced across all `RectSlice` items.
    pub rects_referenced: u64,
    /// Total polygons emitted.
    pub polys_emitted: u64,
    /// Total paths emitted.
    pub paths_emitted: u64,
    /// Total texts emitted.
    pub texts_emitted: u64,
    /// Total HLOD density proxy quads emitted.
    pub lod_quads_emitted: u64,
    /// Total `SREF` instances descended.
    pub srefs_visited: u64,
    /// Total `AREF` instances evaluated (clamped).
    pub aref_instances_visited: u64,
    /// True if emission stopped early due to `QueryBudget::max_items`.
    pub budget_truncated: bool,
}

impl QueryStats {
    /// Total draw items emitted.
    #[must_use]
    pub const fn total_items(&self) -> u64 {
        self.rect_slices_emitted
            + self.polys_emitted
            + self.paths_emitted
            + self.texts_emitted
            + self.lod_quads_emitted
    }
}

/// Computes the exact inclusive `(col_min..=col_max, row_min..=row_max)` range of an `AREF`
/// whose transformed child instances can intersect `viewport_world`!
///
/// Guarantees **100% recall** (never misses a single overlapping element) across orthogonal,
/// rotated, mirrored, and skewed `AREF`s while clamping a `32767 x 32767` array in O(1) time.
#[must_use]
pub fn clamp_aref_indices(
    aref: &ArefRecord,
    parent_tf: Affine2D,
    child_bbox: RectI64,
    viewport_world: RectI64,
) -> Option<(u16, u16, u16, u16)> {
    if child_bbox.is_empty() || viewport_world.is_empty() || aref.cols == 0 || aref.rows == 0 {
        return None;
    }

    // World transform of element (0, 0)
    let base_tf = parent_tf.compose(aref.transform);
    let base_box = base_tf.transform_rect_i64(child_bbox);

    // Quick reject against full O(1) AREF bounding box
    let full_box = parent_tf.transform_rect_i64(aref.exact_bbox(child_bbox));
    if !full_box.intersects(viewport_world) {
        return None;
    }

    let c_max_idx = aref.cols - 1;
    let r_max_idx = aref.rows - 1;
    if c_max_idx == 0 && r_max_idx == 0 {
        return Some((0, 0, 0, 0));
    }

    // Compute world-space column and row step vectors (s_c, s_r)
    let [m00, m01, m10, m11] = parent_tf.linear.matrix_f64();
    let (csx_l, csy_l) = aref.col_step_f64();
    let (rsx_l, rsy_l) = aref.row_step_f64();
    let sc_x = m00 * csx_l + m01 * csy_l;
    let sc_y = m10 * csx_l + m11 * csy_l;
    let sr_x = m00 * rsx_l + m01 * rsy_l;
    let sr_y = m10 * rsx_l + m11 * rsy_l;

    // Element (c, r) has world box `base_box + c * sc + r * sr`.
    // It intersects `viewport_world` iff `(dx, dy) = c * sc + r * sr` lies in:
    //   dx in [vp.min_x - base_box.max_x, vp.max_x - base_box.min_x]
    //   dy in [vp.min_y - base_box.max_y, vp.max_y - base_box.min_y]
    let d_min_x = (viewport_world.min_x - base_box.max_x) as f64;
    let d_max_x = (viewport_world.max_x - base_box.min_x) as f64;
    let d_min_y = (viewport_world.min_y - base_box.max_y) as f64;
    let d_max_y = (viewport_world.max_y - base_box.min_y) as f64;

    let det = sc_x * sr_y - sr_x * sc_y;
    if det.abs() > 1.0e-9 {
        // Invert 2x2 lattice matrix [sc_x sr_x; sc_y sr_y] across all 4 corners of the valid (dx, dy) box!
        let inv = 1.0 / det;
        let corners = [
            (d_min_x, d_min_y),
            (d_max_x, d_min_y),
            (d_max_x, d_max_y),
            (d_min_x, d_max_y),
        ];
        let mut c_lo = f64::INFINITY;
        let mut c_hi = f64::NEG_INFINITY;
        let mut r_lo = f64::INFINITY;
        let mut r_hi = f64::NEG_INFINITY;
        for (dx, dy) in corners {
            let c = (sr_y * dx - sr_x * dy) * inv;
            let r = (-sc_y * dx + sc_x * dy) * inv;
            c_lo = c_lo.min(c);
            c_hi = c_hi.max(c);
            r_lo = r_lo.min(r);
            r_hi = r_hi.max(r);
        }
        // Conservative +/- 1 integer padding guarantees zero rounding misses
        let ci0 = (c_lo.floor() as i64 - 1).max(0);
        let ci1 = (c_hi.ceil() as i64 + 1).min(i64::from(c_max_idx));
        let ri0 = (r_lo.floor() as i64 - 1).max(0);
        let ri1 = (r_hi.ceil() as i64 + 1).min(i64::from(r_max_idx));
        if ci0 > ci1 || ri0 > ri1 {
            return None;
        }
        return Some((ci0 as u16, ci1 as u16, ri0 as u16, ri1 as u16));
    }

    // Degenerate/1D array fallback: project along whichever axis is non-zero
    Some((0, c_max_idx, 0, r_max_idx))
}

/// Traverses `db` hierarchically and invokes `emit` for every visible [`DrawItem`].
pub fn query_viewport<F>(db: &LayoutDb, cfg: &QueryConfig, mut emit: F) -> QueryStats
where
    F: FnMut(DrawItem),
{
    let mut stats = QueryStats::default();
    let Some(root_cell) = db.cells.get(cfg.root_cell.index()) else {
        return stats;
    };
    if root_cell.bbox.is_empty() || !root_cell.bbox.intersects(cfg.viewport) {
        return stats;
    }

    let lod_enabled = cfg.dbu_per_pixel > 0.0 && cfg.lod_threshold_px > 0.0;
    let lod_dbu = if lod_enabled {
        cfg.lod_threshold_px * cfg.dbu_per_pixel
    } else {
        0.0
    };
    let mut emitted_count = 0usize;
    let max_items = cfg.budget.max_items;

    // Explicit traversal stack: (CellId, world_transform, depth)
    let mut cell_stack: Vec<(CellId, Affine2D, usize)> = Vec::with_capacity(64);
    let mut bvh_stack: Vec<u32> = Vec::with_capacity(128);
    cell_stack.push((cfg.root_cell, Affine2D::IDENTITY, 0));

    while let Some((cell_id, world_tf, depth)) = cell_stack.pop() {
        if max_items > 0 && emitted_count >= max_items {
            stats.budget_truncated = true;
            break;
        }
        let cell = &db.cells[cell_id.index()];
        let cell_world_bbox = world_tf.transform_rect_i64(cell.bbox);
        if !cell_world_bbox.intersects(cfg.viewport) {
            continue;
        }

        // Cell-level HLOD proxy when the entire cell instance projects small on screen
        // (avoids descending into tens of thousands of tiny 5-10px standard cells at full-chip view!).
        if lod_enabled && depth > 0 {
            let max_dim = cell_world_bbox.width().max(cell_world_bbox.height()) as f64;
            let is_leaf_cell = cell.srefs.is_empty() && cell.arefs.is_empty();
            let cutoff = if is_leaf_cell { lod_dbu * 2.5 } else { lod_dbu };
            if max_dim <= cutoff {
                if layer_visible(&cfg.visible_layers, cell.hlod_layer) {
                    emit(DrawItem::LodQuad {
                        layer: cell.hlod_layer,
                        bbox_world: cell_world_bbox,
                        density: cell.hlod_density,
                    });
                    stats.lod_quads_emitted += 1;
                    emitted_count += 1;
                }
                continue;
            }
        }

        // Compute viewport rectangle transformed into this cell's local coordinate space!
        let local_vp = match world_tf.inverse() {
            Some(inv) => inv.transform_rect_i64(cfg.viewport).clamp_to_i32(),
            None => RectI32::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX),
        };
        let scale = world_tf.linear.max_scale();
        let local_lod_dbu = if lod_enabled && scale > 0.0 {
            lod_dbu / scale
        } else {
            0.0
        };

        let is_leaf_cell = cell.srefs.is_empty() && cell.arefs.is_empty();

        // 1. Traverse local geometry buckets of this cell
        for (bucket_idx, bucket) in cell.layers.iter().enumerate() {
            if !layer_visible(&cfg.visible_layers, bucket.layer) {
                continue;
            }
            if bucket.bbox.is_empty() || !bucket.bbox.intersects(local_vp) {
                continue;
            }

            // Rectangles via 4-wide BVH (fast-path: small pure-leaf cell buckets emit 1 unified
            // slice so tens of thousands of repeated stdcell SREFs batch into 1 GPU instanced draw!)
            if is_leaf_cell && !bucket.rects.is_empty() && bucket.rects.len <= 256 {
                let b_dim = bucket.bbox.width().max(bucket.bbox.height()) as f64;
                let max_rect = f64::from(bucket.rect_max_extent);
                if lod_enabled
                    && (b_dim <= local_lod_dbu || (max_rect > 0.0 && max_rect <= local_lod_dbu))
                {
                    emit(DrawItem::LodQuad {
                        layer: bucket.layer,
                        bbox_world: world_tf.transform_rect_i64(bucket.bbox.to_i64()),
                        density: bucket.rect_density.max(1),
                    });
                    stats.lod_quads_emitted += 1;
                    emitted_count += 1;
                } else {
                    emit(DrawItem::RectSlice {
                        cell: cell_id,
                        layer: bucket.layer,
                        rect_start: bucket.rects.start as u32,
                        rect_len: bucket.rects.len as u32,
                        bbox: bucket.bbox,
                        density: cell.hlod_density,
                        transform: world_tf,
                    });
                    stats.rect_slices_emitted += 1;
                    stats.rects_referenced += bucket.rects.len;
                    emitted_count += 1;
                }
            } else if !bucket.rect_bvh.is_empty() {
                traverse_rect_bvh(
                    db,
                    cell_id,
                    bucket,
                    world_tf,
                    local_vp,
                    lod_enabled,
                    local_lod_dbu,
                    &mut bvh_stack,
                    &mut stats,
                    &mut emitted_count,
                    max_items,
                    &mut emit,
                );
                if max_items > 0 && emitted_count >= max_items {
                    stats.budget_truncated = true;
                    break;
                }
            }

            // Polygons via 4-wide BVH
            if !bucket.poly_bvh.is_empty() {
                traverse_poly_bvh(
                    db,
                    cell_id,
                    bucket_idx as u16,
                    bucket,
                    world_tf,
                    local_vp,
                    lod_enabled,
                    local_lod_dbu,
                    &mut bvh_stack,
                    &mut stats,
                    &mut emitted_count,
                    max_items,
                    &mut emit,
                );
            }

            // Paths (fast bbox cull)
            for (path_idx, path) in bucket.paths.iter().enumerate() {
                if !path.bbox.intersects(local_vp) {
                    continue;
                }
                if lod_enabled {
                    let ext = path.bbox.width().max(path.bbox.height()) as f64;
                    if ext <= local_lod_dbu {
                        emit(DrawItem::LodQuad {
                            layer: bucket.layer,
                            bbox_world: world_tf.transform_rect_i64(path.bbox.to_i64()),
                            density: 180,
                        });
                        stats.lod_quads_emitted += 1;
                        emitted_count += 1;
                        continue;
                    }
                }
                emit(DrawItem::Path {
                    cell: cell_id,
                    bucket_idx: bucket_idx as u16,
                    path_idx: path_idx as u32,
                    layer: bucket.layer,
                    transform: world_tf,
                });
                stats.paths_emitted += 1;
                emitted_count += 1;
            }

            // Texts
            for (text_idx, txt) in bucket.texts.iter().enumerate() {
                if local_vp.contains_point(txt.position) {
                    emit(DrawItem::Text {
                        cell: cell_id,
                        bucket_idx: bucket_idx as u16,
                        text_idx: text_idx as u32,
                        layer: bucket.layer,
                        transform: world_tf,
                    });
                    stats.texts_emitted += 1;
                    emitted_count += 1;
                }
            }
        }

        if depth >= cfg.max_depth {
            continue;
        }

        // 2. Descend SREFs (accelerated via 4-wide Hilbert SREF BVH when available)
        if !cell.sref_bvh.is_empty() {
            bvh_stack.clear();
            bvh_stack.push(0);
            while let Some(node_idx) = bvh_stack.pop() {
                stats.bvh_nodes_visited += 1;
                let node = &cell.sref_bvh[node_idx as usize];
                let count = usize::from(node.valid_count);
                for s in 0..count {
                    if node.min_x[s] > local_vp.max_x
                        || node.max_x[s] < local_vp.min_x
                        || node.min_y[s] > local_vp.max_y
                        || node.max_y[s] < local_vp.min_y
                    {
                        continue;
                    }
                    if node.is_child_leaf(s) {
                        let start = node.child_start[s] as usize;
                        let end = start + node.child_shape_count(s) as usize;
                        for &sref_idx in &cell.sref_order[start..end] {
                            let sref = &cell.srefs[sref_idx as usize];
                            let child = &db.cells[sref.target.index()];
                            if child.bbox.is_empty() {
                                continue;
                            }
                            let child_world_tf = world_tf.compose(sref.transform);
                            let child_world_box = child_world_tf.transform_rect_i64(child.bbox);
                            if !child_world_box.intersects(cfg.viewport) {
                                continue;
                            }
                            stats.srefs_visited += 1;
                            cell_stack.push((sref.target, child_world_tf, depth + 1));
                        }
                    } else {
                        bvh_stack.push(node.child_start[s]);
                    }
                }
            }
        } else {
            for sref in &cell.srefs {
                let child = &db.cells[sref.target.index()];
                if child.bbox.is_empty() {
                    continue;
                }
                let child_world_tf = world_tf.compose(sref.transform);
                let child_world_box = child_world_tf.transform_rect_i64(child.bbox);
                if !child_world_box.intersects(cfg.viewport) {
                    continue;
                }
                stats.srefs_visited += 1;
                cell_stack.push((sref.target, child_world_tf, depth + 1));
            }
        }

        // 3. Descend AREFs with O(1) exact index-range clamping & sub-pixel array HLOD!
        for aref in &cell.arefs {
            let child = &db.cells[aref.target.index()];
            if child.bbox.is_empty() {
                continue;
            }
            let Some((c0, c1, r0, r1)) =
                clamp_aref_indices(aref, world_tf, child.bbox, cfg.viewport)
            else {
                continue;
            };

            // If HLOD is active and individual AREF elements are sub-pixel, collapse the entire
            // visible AREF sub-block into ONE density proxy quad (O(1) even for 32767x32767!).
            if lod_enabled {
                let elem_tf = world_tf.compose(aref.transform);
                let elem_box = elem_tf.transform_rect_i64(child.bbox);
                let elem_dim = elem_box.width().max(elem_box.height()) as f64;
                if elem_dim <= lod_dbu {
                    let vis_count_c = u64::from(c1 - c0) + 1;
                    let vis_count_r = u64::from(r1 - r0) + 1;
                    if vis_count_c * vis_count_r > 4 {
                        let first_tf = world_tf.compose(aref.instance_transform(c0, r0));
                        let last_c_tf = world_tf.compose(aref.instance_transform(c1, r0));
                        let last_r_tf = world_tf.compose(aref.instance_transform(c0, r1));
                        let last_cr_tf = world_tf.compose(aref.instance_transform(c1, r1));
                        let vis_bbox = first_tf
                            .transform_rect_i64(child.bbox)
                            .union(last_c_tf.transform_rect_i64(child.bbox))
                            .union(last_r_tf.transform_rect_i64(child.bbox))
                            .union(last_cr_tf.transform_rect_i64(child.bbox));
                        if layer_visible(&cfg.visible_layers, child.hlod_layer) {
                            emit(DrawItem::LodQuad {
                                layer: child.hlod_layer,
                                bbox_world: vis_bbox,
                                density: child.hlod_density,
                            });
                            stats.lod_quads_emitted += 1;
                            emitted_count += 1;
                        }
                        continue;
                    }
                }
            }

            // Native GPU AREF Instancing fast-path: if `lod_enabled`, target is a pure-rect leaf
            // cell, and multiple array elements are visible, emit ONE unexpanded `DrawItem::ArefBatch`
            // so the GPU vertex shader evaluates `(col, row)` directly with zero CPU expansion!
            let vis_count = u64::from(c1 - c0 + 1) * u64::from(r1 - r0 + 1);
            let is_pure_rect_leaf = child.srefs.is_empty()
                && child.arefs.is_empty()
                && child
                    .layers
                    .iter()
                    .all(|b| b.polys.is_empty() && b.paths.is_empty() && b.texts.is_empty());
            if lod_enabled && is_pure_rect_leaf && vis_count > 1 {
                let base_tf = world_tf.compose(aref.instance_transform(c0, r0));
                emit(DrawItem::ArefBatch {
                    target_cell: aref.target,
                    base_transform: base_tf,
                    aref: *aref,
                    col_range: (c0, c1),
                    row_range: (r0, r1),
                });
                stats.aref_instances_visited += vis_count;
                emitted_count += 1;
                continue;
            }

            // Descend only clamped visible (c, r) instances
            for r in r0..=r1 {
                for c in c0..=c1 {
                    let inst_tf = world_tf.compose(aref.instance_transform(c, r));
                    let inst_box = inst_tf.transform_rect_i64(child.bbox);
                    if inst_box.intersects(cfg.viewport) {
                        stats.aref_instances_visited += 1;
                        cell_stack.push((aref.target, inst_tf, depth + 1));
                    }
                }
            }
        }
    }

    stats
}

/// Convenience helper collecting all visible [`DrawItem`]s into a `Vec`.
#[must_use]
pub fn query_viewport_collect(db: &LayoutDb, cfg: &QueryConfig) -> (Vec<DrawItem>, QueryStats) {
    let mut items = Vec::with_capacity(4096);
    let stats = query_viewport(db, cfg, |item| items.push(item));
    (items, stats)
}

#[inline]
fn layer_visible(filter: &Option<HashSet<LayerKey>>, key: LayerKey) -> bool {
    match filter {
        None => true,
        Some(set) => set.contains(&key),
    }
}

fn traverse_rect_bvh<F>(
    db: &LayoutDb,
    cell: CellId,
    bucket: &LayerBucketMeta,
    world_tf: Affine2D,
    local_vp: RectI32,
    lod_enabled: bool,
    local_lod_dbu: f64,
    stack: &mut Vec<u32>,
    stats: &mut QueryStats,
    emitted: &mut usize,
    max_items: usize,
    emit: &mut F,
) where
    F: FnMut(DrawItem),
{
    let nodes = db.bucket_rect_bvh(bucket);
    if nodes.is_empty() {
        return;
    }
    let rect_base = bucket.rects.start as u32;
    let subpixel_shape_cutoff = local_lod_dbu * 1.25;
    let subpixel_node_max_span = local_lod_dbu * 48.0;

    stack.clear();
    stack.push(0);

    while let Some(node_idx) = stack.pop() {
        if max_items > 0 && *emitted >= max_items {
            stats.budget_truncated = true;
            return;
        }
        stats.bvh_nodes_visited += 1;
        let node: &BvhNode4 = &nodes[node_idx as usize];
        let count = usize::from(node.valid_count);

        for s in 0..count {
            // Fast 4-way AABB overlap check in local integer DBU
            if node.min_x[s] > local_vp.max_x
                || node.max_x[s] < local_vp.min_x
                || node.min_y[s] > local_vp.max_y
                || node.max_y[s] < local_vp.min_y
            {
                continue;
            }

            let cbox = node.child_bbox(s);
            if lod_enabled {
                let node_dim = cbox.width().max(cbox.height()) as f64;
                let max_shape = f64::from(node.max_extent[s]);
                // HLOD collapse:
                // 1) Whole node is smaller than tau_lod, OR
                // 2) Every individual shape inside this subtree is sub-pixel (<= 1.25 * tau_lod)
                //    and the node proxy stays compact (<= 48 * tau_lod px).
                if node_dim <= local_lod_dbu
                    || (max_shape <= subpixel_shape_cutoff && node_dim <= subpixel_node_max_span)
                {
                    emit(DrawItem::LodQuad {
                        layer: bucket.layer,
                        bbox_world: world_tf.transform_rect_i64(cbox.to_i64()),
                        density: node.density[s],
                    });
                    stats.lod_quads_emitted += 1;
                    *emitted += 1;
                    continue;
                }
            }

            if node.is_child_leaf(s) {
                let len = node.child_shape_count(s);
                emit(DrawItem::RectSlice {
                    cell,
                    layer: bucket.layer,
                    rect_start: rect_base + node.child_start[s],
                    rect_len: len,
                    bbox: cbox,
                    density: node.density[s],
                    transform: world_tf,
                });
                stats.rect_slices_emitted += 1;
                stats.rects_referenced += u64::from(len);
                *emitted += 1;
            } else {
                stack.push(node.child_start[s]);
            }
        }
    }
}

fn traverse_poly_bvh<F>(
    db: &LayoutDb,
    cell: CellId,
    bucket_idx: u16,
    bucket: &LayerBucketMeta,
    world_tf: Affine2D,
    local_vp: RectI32,
    lod_enabled: bool,
    local_lod_dbu: f64,
    stack: &mut Vec<u32>,
    stats: &mut QueryStats,
    emitted: &mut usize,
    max_items: usize,
    emit: &mut F,
) where
    F: FnMut(DrawItem),
{
    let nodes = db.bucket_poly_bvh(bucket);
    if nodes.is_empty() {
        return;
    }
    let subpixel_shape_cutoff = local_lod_dbu * 1.25;
    let subpixel_node_max_span = local_lod_dbu * 48.0;

    stack.clear();
    stack.push(0);

    while let Some(node_idx) = stack.pop() {
        if max_items > 0 && *emitted >= max_items {
            stats.budget_truncated = true;
            return;
        }
        stats.bvh_nodes_visited += 1;
        let node = &nodes[node_idx as usize];
        let count = usize::from(node.valid_count);

        for s in 0..count {
            if node.min_x[s] > local_vp.max_x
                || node.max_x[s] < local_vp.min_x
                || node.min_y[s] > local_vp.max_y
                || node.max_y[s] < local_vp.min_y
            {
                continue;
            }
            let cbox = node.child_bbox(s);
            if lod_enabled {
                let node_dim = cbox.width().max(cbox.height()) as f64;
                let max_shape = f64::from(node.max_extent[s]);
                if node_dim <= local_lod_dbu
                    || (max_shape <= subpixel_shape_cutoff && node_dim <= subpixel_node_max_span)
                {
                    emit(DrawItem::LodQuad {
                        layer: bucket.layer,
                        bbox_world: world_tf.transform_rect_i64(cbox.to_i64()),
                        density: node.density[s],
                    });
                    stats.lod_quads_emitted += 1;
                    *emitted += 1;
                    continue;
                }
            }
            if node.is_child_leaf(s) {
                let start = node.child_start[s] as usize;
                let end = start + node.child_shape_count(s) as usize;
                for pi in start..end {
                    let poly = &bucket.polys[pi];
                    if poly.bbox.intersects(local_vp) {
                        emit(DrawItem::Polygon {
                            cell,
                            bucket_idx,
                            poly_idx: pi as u32,
                            layer: bucket.layer,
                            transform: world_tf,
                        });
                        stats.polys_emitted += 1;
                        *emitted += 1;
                    }
                }
            } else {
                stack.push(node.child_start[s]);
            }
        }
    }
}
