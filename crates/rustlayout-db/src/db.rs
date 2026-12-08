//! Core [`LayoutDb`] spatial database built from a [`ParsedLayout`] or mapped from `.rlay`.

use std::collections::BTreeMap;
use std::ops::Range;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;

#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use rustlayout_core::{LayerKey, LayoutUnits, PointI32, RectI32, RectI64, ResourceLimits, Result};
#[cfg(not(target_arch = "wasm32"))]
use rustlayout_gds::parse_gds_file;
use rustlayout_gds::{
    ArefRecord, CellId, ParseTimings, ParsedLayout, PathRecord, PolygonRecord, PropertyRecord,
    SrefRecord, TextRecord, parse_gds_bytes,
};
use serde::{Deserialize, Serialize};
use web_time::Instant;

use crate::bvh::{BvhNode4, build_bbox_bvh4, build_rect_bvh4};
use crate::hilbert::{rect_hilbert_key, sort_rects_hilbert};
use crate::store::SliceStore;

/// Index slice range descriptor serializable into `.rlay` metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanU64 {
    /// Start element index in the flat arena.
    pub start: u64,
    /// Element count.
    pub len: u64,
}

impl SpanU64 {
    /// Creates a span from `(start, len)`.
    #[must_use]
    pub const fn new(start: usize, len: usize) -> Self {
        Self {
            start: start as u64,
            len: len as u64,
        }
    }

    /// Converts to a `Range<usize>` for slicing.
    #[inline]
    #[must_use]
    pub const fn as_range(self) -> Range<usize> {
        let s = self.start as usize;
        s..(s + self.len as usize)
    }

    /// Returns `true` when `len == 0`.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// Metadata for a single `(Cell, LayerKey)` geometry bucket inside [`LayoutDb`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerBucketMeta {
    /// Layer/datatype key.
    pub layer: LayerKey,
    /// Range into [`LayoutDb::rects`] (Hilbert-sorted).
    pub rects: SpanU64,
    /// Range into [`LayoutDb::bvh_nodes`] indexing `rects` (`nodes[start]` is root).
    pub rect_bvh: SpanU64,
    /// Root HLOD density (`0..=255`) for `rects`.
    pub rect_density: u8,
    /// Maximum single rectangle dimension in DBU.
    pub rect_max_extent: u32,
    /// Range into [`LayoutDb::bvh_nodes`] indexing `polys`.
    pub poly_bvh: SpanU64,
    /// Non-rectangular polygons on this layer.
    pub polys: Vec<PolygonRecord>,
    /// Range into [`LayoutDb::points`] backing `polys` (`vertex_start` is relative to this range!).
    pub poly_points: SpanU64,
    /// Paths on this layer.
    pub paths: Vec<PathRecord>,
    /// Range into [`LayoutDb::points`] backing `paths` (`vertex_start` is relative to this range!).
    pub path_points: SpanU64,
    /// Text labels on this layer.
    pub texts: Vec<TextRecord>,
    /// Sparse shape properties.
    pub properties: Vec<(u32, PropertyRecord)>,
    /// Local bounding box of all shapes in this bucket.
    pub bbox: RectI32,
}

impl LayerBucketMeta {
    /// Total shapes (rects + polys + paths + texts) in this bucket.
    #[must_use]
    pub fn total_shapes(&self) -> u64 {
        self.rects.len + (self.polys.len() + self.paths.len() + self.texts.len()) as u64
    }
}

/// Indexed cell entry inside [`LayoutDb`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CellDb {
    /// Dense cell ID.
    pub id: CellId,
    /// Cell name.
    pub name: String,
    /// Sorted list of layer buckets owned directly by this cell.
    pub layers: Vec<LayerBucketMeta>,
    /// Child single references.
    pub srefs: Vec<SrefRecord>,
    /// Child unexpanded array references.
    pub arefs: Vec<ArefRecord>,
    /// Local bounding box (own shapes only).
    pub local_bbox: RectI64,
    /// Hierarchical bounding box (including descendants).
    pub bbox: RectI64,
    /// Representative cell HLOD density (`0..=255`) for macro zoom-out proxy.
    pub hlod_density: u8,
    /// Representative primary layer for collapsed cell proxy.
    pub hlod_layer: LayerKey,
    /// Whether this cell is an unresolved external placeholder.
    pub is_placeholder: bool,
    /// In-memory 4-wide spatial BVH over `srefs` for `O(log N)` frustum & point culling
    /// (not serialized into `.rlay` so existing binary snapshots remain 100% compatible).
    #[serde(skip)]
    pub sref_bvh: Vec<BvhNode4>,
    /// Hilbert-sorted permutation indices into `srefs` addressed by `sref_bvh` leaf ranges.
    #[serde(skip)]
    pub sref_order: Vec<u32>,
}

/// Stage timings for cold parse + spatial BVH/HLOD build (or warm `.rlay` open).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct BuildTimings {
    /// GDSII parse timings (all zero when opened from `.rlay`).
    pub parse: ParseTimings,
    /// Hilbert spatial sorting time in milliseconds.
    pub hilbert_ms: f64,
    /// 4-wide flat BVH + HLOD density construction time in milliseconds.
    pub bvh_ms: f64,
    /// Arena compaction / packing time in milliseconds.
    pub pack_ms: f64,
    /// End-to-end load + index time in milliseconds.
    pub total_ms: f64,
    /// True if loaded directly via zero-copy `.rlay` mmap cache.
    pub from_cache: bool,
}

/// Spatial IC layout database holding flat cache-aligned arenas (`RectI32`, `BvhNode4`, `PointI32`)
/// and hierarchical cell metadata.
#[derive(Debug)]
pub struct LayoutDb {
    /// Library name.
    pub lib_name: String,
    /// Unit scaling (`UNITS`).
    pub units: LayoutUnits,
    /// Indexed cells in library order.
    pub cells: Vec<CellDb>,
    /// Name -> `CellId` lookup table.
    pub cell_by_name: BTreeMap<String, CellId>,
    /// Top-level cell IDs (in-degree 0).
    pub top_cells: Vec<CellId>,
    /// Sorted list of all distinct `(layer, datatype)` keys in the library.
    pub layers: Vec<LayerKey>,
    /// Contiguous flat arena of all Hilbert-sorted `RectI32` across all cells/layers.
    pub rects: SliceStore<RectI32>,
    /// Contiguous flat arena of all 64-byte-aligned `BvhNode4` across all cells/layers.
    pub bvh_nodes: SliceStore<BvhNode4>,
    /// Contiguous flat arena of all polygon and path `PointI32` vertices.
    pub points: SliceStore<PointI32>,
    /// Original source stream size in bytes.
    pub source_bytes: u64,
    /// Build / open timings.
    pub timings: BuildTimings,
}

impl LayoutDb {
    /// Parses a `.gds` file (or opens a `.rlay` cache directly if extension is `.rlay`) and builds
    /// the full spatial database.
    ///
    /// # Errors
    /// Returns [`rustlayout_core::LayoutError`] on I/O, parse, cycle, cache, or limit failures.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open(path: &Path, limits: &ResourceLimits) -> Result<Self> {
        if path.extension().and_then(|e| e.to_str()) == Some("rlay") {
            return crate::cache::open_rlay_mmap(path, limits);
        }
        let t0 = Instant::now();
        let parsed = parse_gds_file(path, limits)?;
        let mut db = Self::from_parsed(parsed);
        db.timings.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(db)
    }

    /// Opens a `.rlay` binary snapshot directly from an in-memory byte slice.
    ///
    /// # Errors
    /// Returns [`rustlayout_core::LayoutError::InvalidCache`] or limit errors.
    pub fn from_rlay_bytes(data: &[u8], limits: &ResourceLimits) -> Result<Self> {
        crate::cache::open_rlay_bytes(data, limits)
    }

    /// Opens either a `.rlay` binary snapshot (detected via `RLAY0001` magic) or a GDSII / gzip
    /// GDSII stream from an in-memory byte slice.
    ///
    /// # Errors
    /// Returns [`rustlayout_core::LayoutError`] on parse, cache, cycle, or limit failures.
    pub fn from_bytes_auto(data: &[u8], limits: &ResourceLimits) -> Result<Self> {
        if crate::cache::is_rlay_bytes(data) {
            Self::from_rlay_bytes(data, limits)
        } else {
            Self::from_gds_bytes(data, limits)
        }
    }

    /// Parses GDSII bytes in memory and builds the full spatial database.
    ///
    /// # Errors
    /// Returns [`rustlayout_core::LayoutError`] on parse, cycle, or limit failures.
    pub fn from_gds_bytes(data: &[u8], limits: &ResourceLimits) -> Result<Self> {
        let t0 = Instant::now();
        let parsed = parse_gds_bytes(data, limits)?;
        let mut db = Self::from_parsed(parsed);
        db.timings.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(db)
    }

    /// Builds a [`LayoutDb`] from an already-parsed [`ParsedLayout`], Hilbert-sorting all rect
    /// buckets, constructing flat 4-wide BVH trees with HLOD density, and compacting into flat arenas.
    #[must_use]
    pub fn from_parsed(mut parsed: ParsedLayout) -> Self {
        let t_start = Instant::now();
        let parse_timings = parsed.timings;

        // Step 1: Hilbert-sort rects.
        // Large buckets (>= 65_536 rects) sort one bucket at a time using full multi-core
        // parallelism (keeping scratch RAM <= 42 MiB!), while small buckets sort in parallel across buckets!
        let t_hilbert = Instant::now();
        let mut large_buckets: Vec<(usize, LayerKey)> = Vec::new();
        for (ci, cell) in parsed.cells.iter().enumerate() {
            for (&lk, ls) in &cell.layers {
                if ls.rects.len() >= 65_536 {
                    large_buckets.push((ci, lk));
                }
            }
        }
        for (ci, lk) in large_buckets {
            if let Some(ls) = parsed.cells[ci].layers.get_mut(&lk) {
                let bbox = ls.bbox;
                sort_rects_hilbert(&mut ls.rects, bbox);
            }
        }
        // Small buckets sorted across cells (parallel on native, serial on wasm32)
        #[cfg(not(target_arch = "wasm32"))]
        parsed.cells.par_iter_mut().for_each(|cell| {
            for ls in cell.layers.values_mut() {
                if ls.rects.len() > 32 && ls.rects.len() < 65_536 {
                    let bbox = ls.bbox;
                    sort_rects_hilbert(&mut ls.rects, bbox);
                }
            }
        });
        #[cfg(target_arch = "wasm32")]
        for cell in &mut parsed.cells {
            for ls in cell.layers.values_mut() {
                if ls.rects.len() > 32 && ls.rects.len() < 65_536 {
                    let bbox = ls.bbox;
                    sort_rects_hilbert(&mut ls.rects, bbox);
                }
            }
        }
        let hilbert_ms = t_hilbert.elapsed().as_secs_f64() * 1000.0;

        // Step 2: Build 4-wide BVH + HLOD density for every bucket.
        let t_bvh = Instant::now();
        struct BuiltBucket {
            layer: LayerKey,
            rects: Vec<RectI32>,
            rect_bvh: Vec<BvhNode4>,
            rect_density: u8,
            rect_max_extent: u32,
            polys: Vec<PolygonRecord>,
            poly_points: Vec<PointI32>,
            poly_bvh: Vec<BvhNode4>,
            paths: Vec<PathRecord>,
            path_points: Vec<PointI32>,
            texts: Vec<TextRecord>,
            properties: Vec<(u32, PropertyRecord)>,
            bbox: RectI32,
        }

        struct BuiltCell {
            id: CellId,
            name: String,
            buckets: Vec<BuiltBucket>,
            srefs: Vec<SrefRecord>,
            arefs: Vec<ArefRecord>,
            local_bbox: RectI64,
            bbox: RectI64,
            is_placeholder: bool,
        }

        let build_cell = |cell: rustlayout_gds::ParsedCell| {
            let mut buckets = Vec::with_capacity(cell.layers.len());
            for (layer, ls) in cell.layers {
                let (rect_bvh, rect_density, rect_max_extent) = build_rect_bvh4(&ls.rects);
                let poly_bvh = if ls.polys.is_empty() {
                    Vec::new()
                } else {
                    let pb: Vec<RectI32> = ls.polys.iter().map(|p| p.bbox).collect();
                    build_bbox_bvh4(&pb).0
                };
                buckets.push(BuiltBucket {
                    layer,
                    rects: ls.rects,
                    rect_bvh,
                    rect_density,
                    rect_max_extent,
                    polys: ls.polys,
                    poly_points: ls.poly_vertices,
                    poly_bvh,
                    paths: ls.paths,
                    path_points: ls.path_vertices,
                    texts: ls.texts,
                    properties: ls.properties,
                    bbox: ls.bbox,
                });
            }
            BuiltCell {
                id: cell.id,
                name: cell.name,
                buckets,
                srefs: cell.srefs,
                arefs: cell.arefs,
                local_bbox: cell.local_bbox,
                bbox: cell.bbox,
                is_placeholder: cell.is_placeholder,
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let built_cells: Vec<BuiltCell> = parsed.cells.into_par_iter().map(build_cell).collect();
        #[cfg(target_arch = "wasm32")]
        let built_cells: Vec<BuiltCell> = parsed.cells.into_iter().map(build_cell).collect();
        let bvh_ms = t_bvh.elapsed().as_secs_f64() * 1000.0;

        // Step 3: Compact into flat SliceStore arenas (exact capacity, moving/dropping per bucket to avoid RAM spike).
        let t_pack = Instant::now();
        let total_rects: usize = built_cells
            .iter()
            .flat_map(|c| c.buckets.iter())
            .map(|b| b.rects.len())
            .sum();
        let total_bvh: usize = built_cells
            .iter()
            .flat_map(|c| c.buckets.iter())
            .map(|b| b.rect_bvh.len() + b.poly_bvh.len())
            .sum();
        let total_points: usize = built_cells
            .iter()
            .flat_map(|c| c.buckets.iter())
            .map(|b| b.poly_points.len() + b.path_points.len())
            .sum();

        let mut flat_rects = Vec::with_capacity(total_rects);
        let mut flat_bvh = Vec::with_capacity(total_bvh);
        let mut flat_points = Vec::with_capacity(total_points);
        let mut cells = Vec::with_capacity(built_cells.len());

        for BuiltCell {
            id,
            name,
            buckets,
            srefs,
            arefs,
            local_bbox,
            bbox,
            is_placeholder,
        } in built_cells
        {
            let mut layer_metas = Vec::with_capacity(buckets.len());
            let mut best_layer = LayerKey::new(0, 0);
            let mut best_shapes = 0u64;
            let mut max_density = 0u8;

            for mut b in buckets {
                let rect_start = flat_rects.len();
                let rect_len = b.rects.len();
                flat_rects.extend_from_slice(&b.rects);
                b.rects = Vec::new(); // release immediately!

                let bvh_start = flat_bvh.len();
                let bvh_len = b.rect_bvh.len();
                flat_bvh.extend_from_slice(&b.rect_bvh);
                b.rect_bvh = Vec::new();

                let poly_bvh_start = flat_bvh.len();
                let poly_bvh_len = b.poly_bvh.len();
                flat_bvh.extend_from_slice(&b.poly_bvh);
                b.poly_bvh = Vec::new();

                let poly_pt_start = flat_points.len();
                let poly_pt_len = b.poly_points.len();
                flat_points.extend_from_slice(&b.poly_points);
                b.poly_points = Vec::new();

                let path_pt_start = flat_points.len();
                let path_pt_len = b.path_points.len();
                flat_points.extend_from_slice(&b.path_points);
                b.path_points = Vec::new();

                let meta = LayerBucketMeta {
                    layer: b.layer,
                    rects: SpanU64::new(rect_start, rect_len),
                    rect_bvh: SpanU64::new(bvh_start, bvh_len),
                    rect_density: b.rect_density,
                    rect_max_extent: b.rect_max_extent,
                    poly_bvh: SpanU64::new(poly_bvh_start, poly_bvh_len),
                    polys: b.polys,
                    poly_points: SpanU64::new(poly_pt_start, poly_pt_len),
                    paths: b.paths,
                    path_points: SpanU64::new(path_pt_start, path_pt_len),
                    texts: b.texts,
                    properties: b.properties,
                    bbox: b.bbox,
                };
                let sc = meta.total_shapes();
                if sc >= best_shapes {
                    best_shapes = sc;
                    best_layer = meta.layer;
                }
                max_density = max_density.max(meta.rect_density);
                layer_metas.push(meta);
            }

            cells.push(CellDb {
                id,
                name,
                layers: layer_metas,
                srefs,
                arefs,
                local_bbox,
                bbox,
                hlod_density: max_density.max(128),
                hlod_layer: best_layer,
                is_placeholder,
                sref_bvh: Vec::new(),
                sref_order: Vec::new(),
            });
        }
        let pack_ms = t_pack.elapsed().as_secs_f64() * 1000.0;
        let total_ms = parse_timings.total_ms + t_start.elapsed().as_secs_f64() * 1000.0;

        let mut db = Self {
            lib_name: parsed.lib_name,
            units: parsed.units,
            cells,
            cell_by_name: parsed.cell_by_name,
            top_cells: parsed.top_cells,
            layers: parsed.layers,
            rects: SliceStore::owned(flat_rects),
            bvh_nodes: SliceStore::owned(flat_bvh),
            points: SliceStore::owned(flat_points),
            source_bytes: parsed.source_bytes,
            timings: BuildTimings {
                parse: parse_timings,
                hilbert_ms,
                bvh_ms,
                pack_ms,
                total_ms,
                from_cache: false,
            },
        };
        db.build_sref_indices();
        db
    }

    /// Builds in-memory Hilbert-ordered 4-wide spatial BVHs over `CellDb::srefs` for any cell
    /// containing many child instances (`>= 256` SREFs), accelerating viewport frustum culling and
    /// point picking from `O(N)` to `O(log N)` while remaining 100% compatible with `.rlay` files.
    pub fn build_sref_indices(&mut self) {
        const SREF_BVH_THRESHOLD: usize = 256;
        let i32_lo = i64::from(i32::MIN) + 1;
        let i32_hi = i64::from(i32::MAX) - 1;

        let child_bboxes: Vec<RectI64> = self.cells.iter().map(|c| c.bbox).collect();
        for ci in 0..self.cells.len() {
            if self.cells[ci].srefs.len() < SREF_BVH_THRESHOLD {
                self.cells[ci].sref_bvh.clear();
                self.cells[ci].sref_order.clear();
                continue;
            }
            let cell_bbox = self.cells[ci].bbox;
            if cell_bbox.is_empty() {
                continue;
            }
            let origin_x = cell_bbox.min_x as f64;
            let origin_y = cell_bbox.min_y as f64;
            let inv_w = 65535.0 / (cell_bbox.width() as f64).max(1.0);
            let inv_h = 65535.0 / (cell_bbox.height() as f64).max(1.0);

            let mut entries: Vec<(u32, u32, RectI32)> =
                Vec::with_capacity(self.cells[ci].srefs.len());
            let mut overflowed = false;
            for (si, sref) in self.cells[ci].srefs.iter().enumerate() {
                let cb = child_bboxes[sref.target.index()];
                if cb.is_empty() {
                    continue;
                }
                let wb = sref.transform.transform_rect_i64(cb);
                if wb.min_x < i32_lo || wb.min_y < i32_lo || wb.max_x > i32_hi || wb.max_y > i32_hi
                {
                    overflowed = true;
                    break;
                }
                let r32 = RectI32::new(
                    wb.min_x as i32,
                    wb.min_y as i32,
                    wb.max_x as i32,
                    wb.max_y as i32,
                );
                let key = rect_hilbert_key(r32, origin_x, origin_y, inv_w, inv_h);
                entries.push((key, si as u32, r32));
            }
            if overflowed || entries.len() < SREF_BVH_THRESHOLD {
                self.cells[ci].sref_bvh.clear();
                self.cells[ci].sref_order.clear();
                continue;
            }
            entries.sort_unstable_by_key(|&(k, _, _)| k);
            let mut order = Vec::with_capacity(entries.len());
            let mut boxes = Vec::with_capacity(entries.len());
            for (_, si, r32) in entries {
                order.push(si);
                boxes.push(r32);
            }
            let (bvh, _, _) = build_bbox_bvh4(&boxes);
            self.cells[ci].sref_bvh = bvh;
            self.cells[ci].sref_order = order;
        }
    }

    /// Saves this database as a zero-copy 64-byte-aligned `.rlay` binary cache file.
    ///
    /// # Errors
    /// Propagates any I/O or serialization failure.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn save_rlay(&self, path: &Path) -> Result<u64> {
        crate::cache::write_rlay(self, path)
    }

    /// Opens a `.rlay` binary cache file via zero-copy `mmap`.
    ///
    /// # Errors
    /// Returns [`rustlayout_core::LayoutError::InvalidCache`] or I/O errors.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_rlay(path: &Path, limits: &ResourceLimits) -> Result<Self> {
        crate::cache::open_rlay_mmap(path, limits)
    }

    /// Looks up a cell ID by name.
    #[must_use]
    pub fn cell_id(&self, name: &str) -> Option<CellId> {
        self.cell_by_name.get(name).copied()
    }

    /// Returns the primary top cell, if any.
    #[must_use]
    pub fn primary_top_cell(&self) -> Option<&CellDb> {
        self.top_cells
            .first()
            .and_then(|id| self.cells.get(id.index()))
    }

    /// Returns the `RectI32` slice for a layer bucket.
    #[inline]
    #[must_use]
    pub fn bucket_rects(&self, bucket: &LayerBucketMeta) -> &[RectI32] {
        &self.rects.as_slice()[bucket.rects.as_range()]
    }

    /// Returns the `BvhNode4` slice for a bucket's rectangle BVH.
    #[inline]
    #[must_use]
    pub fn bucket_rect_bvh(&self, bucket: &LayerBucketMeta) -> &[BvhNode4] {
        &self.bvh_nodes.as_slice()[bucket.rect_bvh.as_range()]
    }

    /// Returns the `BvhNode4` slice for a bucket's polygon BVH.
    #[inline]
    #[must_use]
    pub fn bucket_poly_bvh(&self, bucket: &LayerBucketMeta) -> &[BvhNode4] {
        &self.bvh_nodes.as_slice()[bucket.poly_bvh.as_range()]
    }

    /// Returns the vertex slice for a polygon record within `bucket`.
    #[inline]
    #[must_use]
    pub fn polygon_vertices(&self, bucket: &LayerBucketMeta, poly: &PolygonRecord) -> &[PointI32] {
        let base = bucket.poly_points.start as usize + poly.vertex_start as usize;
        &self.points.as_slice()[base..base + poly.vertex_len as usize]
    }

    /// Returns the spine vertex slice for a path record within `bucket`.
    #[inline]
    #[must_use]
    pub fn path_vertices(&self, bucket: &LayerBucketMeta, path: &PathRecord) -> &[PointI32] {
        let base = bucket.path_points.start as usize + path.vertex_start as usize;
        &self.points.as_slice()[base..base + path.vertex_len as usize]
    }

    /// Total rectangles stored across the entire database.
    #[must_use]
    pub fn total_rects(&self) -> usize {
        self.rects.len()
    }

    /// Total BVH nodes stored across the entire database.
    #[must_use]
    pub fn total_bvh_nodes(&self) -> usize {
        self.bvh_nodes.len()
    }
}
