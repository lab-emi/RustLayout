//! 64-byte-aligned 4-wide flat BVH (`BvhNode4`) with non-inflating `u8` area-density HLOD.

use bytemuck::{Pod, Zeroable};
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use rustlayout_core::RectI32;

/// Number of shapes packed into a single BVH leaf slice (32 rects = 512 B, warp-friendly).
pub const BVH_LEAF_SIZE: usize = 32;

/// High bit of [`BvhNode4::child_len`] marking a leaf slot (points into shape slice) vs. internal node.
pub const BVH_LEAF_FLAG: u32 = 0x8000_0000;

/// Cache-aligned 4-wide flat BVH node (exact 128 bytes = 2 cache lines).
///
/// - Cache line 0 (`0..64`): SoA child bounding boxes (`min_x[4], min_y[4], max_x[4], max_y[4]`)
///   for single-instruction SIMD/WGSL 4-way frustum tests.
/// - Cache line 1 (`64..128`): `child_start[4]`, `child_len[4]` (MSB = leaf tag), `max_extent[4]`
///   (largest single shape dimension inside subtree for sub-pixel HLOD), `density[4]` (`0..=255`).
#[repr(C, align(64))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BvhNode4 {
    /// Minimum X of each of the 4 child bounding boxes.
    pub min_x: [i32; 4],
    /// Minimum Y of each of the 4 child bounding boxes.
    pub min_y: [i32; 4],
    /// Maximum X of each of the 4 child bounding boxes.
    pub max_x: [i32; 4],
    /// Maximum Y of each of the 4 child bounding boxes.
    pub max_y: [i32; 4],
    /// If leaf (`child_len[i] & BVH_LEAF_FLAG != 0`): start index into shapes array.
    /// If internal: child node index within the layer's BVH node slice.
    pub child_start: [u32; 4],
    /// If leaf: `BVH_LEAF_FLAG | count`. If internal: total shape count in subtree (`0` = unused slot).
    pub child_len: [u32; 4],
    /// Maximum individual shape width/height (`max(w, h)`) in DBU within this child subtree.
    pub max_extent: [u32; 4],
    /// Quantized area coverage density `0..=255` (`rho = covered_area / bbox_area`), non-inflating.
    pub density: [u8; 4],
    /// Number of valid child slots (`1..=4`).
    pub valid_count: u8,
    /// Padding to exact 128-byte (2 cache line) alignment.
    pub _pad: [u8; 11],
}

#[expect(
    unsafe_code,
    reason = "Plain #[repr(C, align(64))] integer struct with explicit zeroed padding bytes"
)]
mod pod_bvh {
    use super::*;

    // SAFETY: BvhNode4 is #[repr(C, align(64))] with explicit padding and only integer fields
    // totaling 128 bytes (4*16 + 3*16 + 4 + 1 + 11 = 128).
    unsafe impl Zeroable for BvhNode4 {}
    unsafe impl Pod for BvhNode4 {}
}

const _: () = {
    assert!(size_of::<BvhNode4>() == 128);
    assert!(align_of::<BvhNode4>() == 64);
};

impl Default for BvhNode4 {
    fn default() -> Self {
        Self::zeroed()
    }
}

impl BvhNode4 {
    /// Extracts the `i`-th child bounding box as a [`RectI32`].
    #[inline]
    #[must_use]
    pub const fn child_bbox(&self, i: usize) -> RectI32 {
        RectI32::new(self.min_x[i], self.min_y[i], self.max_x[i], self.max_y[i])
    }

    /// Returns `true` if slot `i` points directly to a leaf slice of shapes.
    #[inline]
    #[must_use]
    pub const fn is_child_leaf(&self, i: usize) -> bool {
        (self.child_len[i] & BVH_LEAF_FLAG) != 0
    }

    /// Returns the shape count for a leaf slot or total subtree shape count for an internal slot.
    #[inline]
    #[must_use]
    pub const fn child_shape_count(&self, i: usize) -> u32 {
        self.child_len[i] & !BVH_LEAF_FLAG
    }
}

/// Summary descriptor of a single bottom-up BVH level entry prior to packing into `BvhNode4`.
#[derive(Debug, Clone, Copy)]
struct BuildEntry {
    bbox: RectI32,
    start_or_node: u32,
    len_or_tagged: u32,
    max_extent: u32,
    density: u8,
}

/// Computes non-inflating leaf coverage density (`1..=255`) using an 8x8 (`u64`) bitmask combined
/// with exact area summation so overlapping rectangles never inflate coverage past 100%, while
/// tiny sparse fill shapes keep accurate fractional coverage!
#[inline]
#[must_use]
pub fn estimate_leaf_density(rects: &[RectI32], bbox: RectI32) -> (u8, u32) {
    if rects.is_empty() || bbox.is_empty() {
        return (0, 0);
    }
    let bw = bbox.width();
    let bh = bbox.height();
    let mut max_ext: u32 = 0;

    if bw <= 0 || bh <= 0 {
        for r in rects {
            let ext = r.width().max(r.height()).clamp(0, i64::from(u32::MAX)) as u32;
            max_ext = max_ext.max(ext);
        }
        return (255, max_ext);
    }

    let mut mask: u64 = 0;
    let mut area_sum: u128 = 0;
    let inv_w = 8.0 / (bw as f64);
    let inv_h = 8.0 / (bh as f64);
    let ox = f64::from(bbox.min_x);
    let oy = f64::from(bbox.min_y);

    for &r in rects {
        let rw = r.width();
        let rh = r.height();
        let ext = rw.max(rh).clamp(0, i64::from(u32::MAX)) as u32;
        max_ext = max_ext.max(ext);
        area_sum = area_sum.saturating_add((rw as u128) * (rh as u128));

        let x0 = ((f64::from(r.min_x) - ox) * inv_w).floor().clamp(0.0, 7.0) as u32;
        let x1 = ((f64::from(r.max_x) - ox) * inv_w).floor().clamp(0.0, 7.0) as u32;
        let y0 = ((f64::from(r.min_y) - oy) * inv_h).floor().clamp(0.0, 7.0) as u32;
        let y1 = ((f64::from(r.max_y) - oy) * inv_h).floor().clamp(0.0, 7.0) as u32;
        let row_bits: u64 = ((1u64 << (x1 - x0 + 1)) - 1) << x0;
        for gy in y0..=y1 {
            mask |= row_bits << (gy * 8);
        }
    }

    let bbox_area = (bw as u128) * (bh as u128);
    let area_ratio = (area_sum as f64 / bbox_area as f64).min(1.0);
    let mask_ratio = (mask.count_ones() as f64) / 64.0;
    let rho = area_ratio.min(mask_ratio).clamp(0.0, 1.0);
    let q = (rho * 255.0).round() as u8;
    (q.max(1), max_ext)
}

/// Builds a linear bottom-up 4-wide flat BVH over a Hilbert-sorted rectangle slice.
///
/// Returns `(nodes, root_density, root_max_extent)` where `nodes[0]` is ALWAYS the root node
/// (if `rects` is non-empty).
#[must_use]
pub fn build_rect_bvh4(rects: &[RectI32]) -> (Vec<BvhNode4>, u8, u32) {
    if rects.is_empty() {
        return (Vec::new(), 0, 0);
    }

    let num_leaves = rects.len().div_ceil(BVH_LEAF_SIZE);
    #[cfg(not(target_arch = "wasm32"))]
    let mut level: Vec<BuildEntry> = if num_leaves >= 4096 {
        (0..num_leaves)
            .into_par_iter()
            .map(|leaf_idx| make_leaf_entry(rects, leaf_idx))
            .collect()
    } else {
        (0..num_leaves)
            .map(|leaf_idx| make_leaf_entry(rects, leaf_idx))
            .collect()
    };
    #[cfg(target_arch = "wasm32")]
    let mut level: Vec<BuildEntry> = (0..num_leaves)
        .map(|leaf_idx| make_leaf_entry(rects, leaf_idx))
        .collect();

    build_bvh4_from_leaves(&mut level)
}

/// Builds a 4-wide flat BVH from any sequence of bounding boxes (e.g., polygons or paths).
#[must_use]
pub fn build_bbox_bvh4(bboxes: &[RectI32]) -> (Vec<BvhNode4>, u8, u32) {
    build_rect_bvh4(bboxes)
}

#[inline]
fn make_leaf_entry(rects: &[RectI32], leaf_idx: usize) -> BuildEntry {
    let start = leaf_idx * BVH_LEAF_SIZE;
    let end = (start + BVH_LEAF_SIZE).min(rects.len());
    let slice = &rects[start..end];
    let mut bbox = RectI32::EMPTY;
    for &r in slice {
        bbox = bbox.union(r);
    }
    let (density, max_extent) = estimate_leaf_density(slice, bbox);
    BuildEntry {
        bbox,
        start_or_node: start as u32,
        len_or_tagged: BVH_LEAF_FLAG | (slice.len() as u32),
        max_extent,
        density,
    }
}

/// Bottom-up 4-ary packing storing levels top-down so `nodes[0]` is always the root!
fn build_bvh4_from_leaves(level: &mut Vec<BuildEntry>) -> (Vec<BvhNode4>, u8, u32) {
    // Collect levels from bottom to top, then reindex top-down so root is at index 0
    // (ideal CPU/GPU cache locality!).
    let mut levels: Vec<Vec<BvhNode4>> = Vec::new();
    let mut cur = std::mem::take(level);

    loop {
        let num_nodes = cur.len().div_ceil(4);
        let mut nodes = Vec::with_capacity(num_nodes);
        let mut next_level = Vec::with_capacity(num_nodes);

        for (node_i, group) in cur.chunks(4).enumerate() {
            let mut node = BvhNode4 {
                valid_count: group.len() as u8,
                ..BvhNode4::default()
            };
            let mut parent_bbox = RectI32::EMPTY;
            let mut parent_max_ext = 0u32;
            let mut total_shapes = 0u32;
            let mut weighted_area: f64 = 0.0;

            for (slot, entry) in group.iter().enumerate() {
                node.min_x[slot] = entry.bbox.min_x;
                node.min_y[slot] = entry.bbox.min_y;
                node.max_x[slot] = entry.bbox.max_x;
                node.max_y[slot] = entry.bbox.max_y;
                node.child_start[slot] = entry.start_or_node;
                node.child_len[slot] = entry.len_or_tagged;
                node.max_extent[slot] = entry.max_extent;
                node.density[slot] = entry.density;

                parent_bbox = parent_bbox.union(entry.bbox);
                parent_max_ext = parent_max_ext.max(entry.max_extent);
                total_shapes = total_shapes.saturating_add(entry.len_or_tagged & !BVH_LEAF_FLAG);
                let child_area = entry.bbox.area_u128() as f64;
                weighted_area += child_area * (f64::from(entry.density) / 255.0);
            }

            let parent_area = parent_bbox.area_u128() as f64;
            let parent_rho = if parent_area > 0.0 {
                (weighted_area / parent_area).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let parent_density = ((parent_rho * 255.0).round() as u8).max(1);

            nodes.push(node);
            next_level.push(BuildEntry {
                bbox: parent_bbox,
                start_or_node: node_i as u32,
                len_or_tagged: total_shapes,
                max_extent: parent_max_ext,
                density: parent_density,
            });
        }

        levels.push(nodes);
        if next_level.len() == 1 {
            let root_summary = next_level[0];
            // Flatten levels in top-down order (root level first -> index 0!)
            let total_nodes: usize = levels.iter().map(Vec::len).sum();
            let mut flat = Vec::with_capacity(total_nodes);

            // Compute starting offset of each level when placed top-down.
            // levels.last() is root (depth 0), levels[0] is deepest internal level (pointing to leaves).
            let num_levels = levels.len();
            let mut level_base = vec![0u32; num_levels];
            let mut cursor = 0u32;
            for lv in (0..num_levels).rev() {
                level_base[lv] = cursor;
                cursor += levels[lv].len() as u32;
            }

            for lv in (0..num_levels).rev() {
                let child_base = if lv > 0 { level_base[lv - 1] } else { 0 };
                for mut node in std::mem::take(&mut levels[lv]) {
                    if lv > 0 {
                        for s in 0..usize::from(node.valid_count) {
                            if !node.is_child_leaf(s) {
                                node.child_start[s] += child_base;
                            }
                        }
                    }
                    flat.push(node);
                }
            }

            return (flat, root_summary.density, root_summary.max_extent);
        }
        cur = next_level;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bvh4_builds_valid_tree_and_non_inflating_density() {
        // 100 identical overlapping rects -> density must stay <= 255 (1.0), never overflow!
        let stacked = vec![RectI32::new(0, 0, 100, 100); 100];
        let (nodes, dens, max_ext) = build_rect_bvh4(&stacked);
        assert!(!nodes.is_empty());
        assert_eq!(dens, 255);
        assert_eq!(max_ext, 100);

        // Sparse grid of tiny rects -> density should be small (~0.01..0.05)
        let mut sparse = Vec::new();
        for gx in 0..10 {
            for gy in 0..10 {
                let x = gx * 1000;
                let y = gy * 1000;
                sparse.push(RectI32::new(x, y, x + 100, y + 100));
            }
        }
        let (snodes, sdens, smax) = build_rect_bvh4(&sparse);
        assert!(!snodes.is_empty());
        assert_eq!(smax, 100);
        assert!(
            sdens < 40,
            "expected low density for 1% coverage, got {sdens}"
        );
    }
}
