//! Compact Structure-of-Arrays representation produced by the parallel GDSII parser.

use std::collections::BTreeMap;

use rustlayout_core::{Affine2D, LayerKey, LayoutUnits, PointI32, PointI64, RectI32, RectI64};
use serde::{Deserialize, Serialize};

/// Dense zero-based cell identifier within a [`ParsedLayout`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct CellId(pub u32);

impl CellId {
    /// Returns the index as `usize`.
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Compact polygon header referencing a slice inside [`LayerShapes::poly_vertices`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolygonRecord {
    /// Start index in `poly_vertices`.
    pub vertex_start: u32,
    /// Number of vertices (excluding redundant closing duplicate).
    pub vertex_len: u32,
    /// Tight cell-local bounding box.
    pub bbox: RectI32,
}

/// Compact GDSII `PATH` record referencing spine vertices in [`LayerShapes::path_vertices`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathRecord {
    /// Start index in `path_vertices`.
    pub vertex_start: u32,
    /// Number of spine vertices.
    pub vertex_len: u32,
    /// Path width in DBU (magnitude; negative width means non-scaling in GDSII).
    pub width: i32,
    /// GDSII `PATHTYPE` (`0` flush, `1` round, `2` half-width, `4` custom extensions).
    pub pathtype: u8,
    /// Custom begin extension (`BGNEXTN`) for `pathtype == 4`.
    pub bgnextn: i32,
    /// Custom end extension (`ENDEXTN`) for `pathtype == 4`.
    pub endextn: i32,
    /// Tight expanded cell-local bounding box.
    pub bbox: RectI32,
}

/// GDSII `TEXT` label record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextRecord {
    /// Anchor position in cell-local DBU.
    pub position: PointI32,
    /// Text string payload.
    pub text: String,
    /// GDSII `PRESENTATION` bitfield (alignment / font).
    pub presentation: u16,
    /// Optional `STRANS` bitfield.
    pub strans: u16,
    /// Text magnification (`1.0` default).
    pub mag: f64,
    /// Rotation angle in degrees (`0.0` default).
    pub angle_deg: f64,
}

/// Optional GDSII property pair (`PROPATTR` / `PROPVALUE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyRecord {
    /// Property attribute number.
    pub attr: u16,
    /// Property string value.
    pub value: String,
}

/// Single structure reference (`SREF`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SrefRecord {
    /// Target cell ID.
    pub target: CellId,
    /// Exact placement transform in parent coordinates.
    pub transform: Affine2D,
}

/// Unexpanded 2D array structure reference (`AREF`).
///
/// Array instances are never materialized in memory; element `(c, r)` is placed at
/// `transform` shifted by `round(c * col_vec / cols) + round(r * row_vec / rows)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ArefRecord {
    /// Target cell ID.
    pub target: CellId,
    /// Placement transform of element `(0, 0)` (including origin `(tx, ty)`).
    pub transform: Affine2D,
    /// Number of columns (`>= 1`).
    pub cols: u16,
    /// Number of rows (`>= 1`).
    pub rows: u16,
    /// Total column displacement vector (`p1 - p0`) in parent DBU.
    pub col_vec: PointI64,
    /// Total row displacement vector (`p2 - p0`) in parent DBU.
    pub row_vec: PointI64,
}

impl ArefRecord {
    /// Exact displacement offset `(dx, dy)` for element `(col, row)` relative to `(0, 0)`.
    #[must_use]
    pub fn instance_offset(&self, col: u16, row: u16) -> PointI64 {
        let cols = i64::from(self.cols.max(1));
        let rows = i64::from(self.rows.max(1));
        let c = i64::from(col);
        let r = i64::from(row);
        let dx = div_round_i128(i128::from(c) * i128::from(self.col_vec.x), i128::from(cols))
            + div_round_i128(i128::from(r) * i128::from(self.row_vec.x), i128::from(rows));
        let dy = div_round_i128(i128::from(c) * i128::from(self.col_vec.y), i128::from(cols))
            + div_round_i128(i128::from(r) * i128::from(self.row_vec.y), i128::from(rows));
        PointI64::new(dx, dy)
    }

    /// Exact placement transform for element `(col, row)`.
    #[must_use]
    pub fn instance_transform(&self, col: u16, row: u16) -> Affine2D {
        let off = self.instance_offset(col, row);
        Affine2D {
            linear: self.transform.linear,
            tx: self.transform.tx.saturating_add(off.x),
            ty: self.transform.ty.saturating_add(off.y),
        }
    }

    /// Exact O(1) bounding box of the entire `AREF` given the child cell's bounding box.
    #[must_use]
    pub fn exact_bbox(&self, child_bbox: RectI64) -> RectI64 {
        if child_bbox.is_empty() || self.cols == 0 || self.rows == 0 {
            return RectI64::EMPTY;
        }
        let base = self.transform.transform_rect_i64(child_bbox);
        let c_last = self.cols - 1;
        let r_last = self.rows - 1;
        let corners = [
            PointI64::new(0, 0),
            self.instance_offset(c_last, 0),
            self.instance_offset(0, r_last),
            self.instance_offset(c_last, r_last),
        ];
        let mut out = RectI64::EMPTY;
        for off in corners {
            out = out.union(base.translate(off.x, off.y));
        }
        out
    }

    /// Per-column step vector in `f64` DBU.
    #[must_use]
    pub fn col_step_f64(&self) -> (f64, f64) {
        let cols = f64::from(self.cols.max(1));
        (self.col_vec.x as f64 / cols, self.col_vec.y as f64 / cols)
    }

    /// Per-row step vector in `f64` DBU.
    #[must_use]
    pub fn row_step_f64(&self) -> (f64, f64) {
        let rows = f64::from(self.rows.max(1));
        (self.row_vec.x as f64 / rows, self.row_vec.y as f64 / rows)
    }
}

#[inline]
fn div_round_i128(num: i128, den: i128) -> i64 {
    if num >= 0 {
        ((num + den / 2) / den) as i64
    } else {
        ((num - den / 2) / den) as i64
    }
}

/// Geometry arena for a single `(Cell, LayerKey)` pair.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LayerShapes {
    /// Axis-aligned rectangles (`BOUNDARY` 5-pt fast-path and `BOX`).
    pub rects: Vec<RectI32>,
    /// General non-rectangular polygons.
    pub polys: Vec<PolygonRecord>,
    /// Packed vertex buffer backing `polys`.
    pub poly_vertices: Vec<PointI32>,
    /// Path records.
    pub paths: Vec<PathRecord>,
    /// Packed spine vertex buffer backing `paths`.
    pub path_vertices: Vec<PointI32>,
    /// Text labels.
    pub texts: Vec<TextRecord>,
    /// Number of GDSII `NODE` elements encountered on this layer (tracked separately from shapes).
    pub node_count: u64,
    /// Optional sparse properties attached to shapes on this layer.
    pub properties: Vec<(u32, PropertyRecord)>,
    /// Local bounding box across all shapes on this layer.
    pub bbox: RectI32,
}

impl LayerShapes {
    /// Total geometric + text shape count matching KLayout's `Shapes::size()` convention
    /// (rects + polygons + paths + texts; excludes `NODE`).
    #[must_use]
    pub fn total_shapes(&self) -> u64 {
        (self.rects.len() + self.polys.len() + self.paths.len() + self.texts.len()) as u64
    }

    /// Returns `true` if no shapes, texts, or nodes exist on this layer.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
            && self.polys.is_empty()
            && self.paths.is_empty()
            && self.texts.is_empty()
            && self.node_count == 0
    }
}

/// Parsed cell / GDSII structure.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParsedCell {
    /// Dense cell identifier.
    pub id: CellId,
    /// Structure name (`STRNAME`).
    pub name: String,
    /// Per-layer geometry arenas sorted by [`LayerKey`].
    pub layers: BTreeMap<LayerKey, LayerShapes>,
    /// Child `SREF` placements.
    pub srefs: Vec<SrefRecord>,
    /// Child unexpanded `AREF` placements.
    pub arefs: Vec<ArefRecord>,
    /// Local geometry bounding box (excluding child references).
    pub local_bbox: RectI64,
    /// Full hierarchical bounding box (including all nested `SREF`/`AREF` descendants).
    pub bbox: RectI64,
    /// Whether this cell was created as a placeholder for an unresolved external `SNAME`.
    pub is_placeholder: bool,
}

/// Stage-level timing breakdown captured during GDSII ingestion.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct ParseTimings {
    /// Phase 0 record scan + intra-cell chunk discovery time in milliseconds.
    pub scan_ms: f64,
    /// Phase 1 parallel chunk decode + layer merge time in milliseconds.
    pub decode_ms: f64,
    /// Hierarchy resolution, DAG cycle check, and bottom-up bbox propagation time in milliseconds.
    pub hierarchy_ms: f64,
    /// Total end-to-end parse time in milliseconds.
    pub total_ms: f64,
    /// Number of parallel chunks dispatched to Rayon workers.
    pub chunks_processed: usize,
}

/// Complete parsed GDSII layout library.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedLayout {
    /// Library name (`LIBNAME`).
    pub lib_name: String,
    /// Database and user unit scaling (`UNITS`).
    pub units: LayoutUnits,
    /// All cells in deterministic library order.
    pub cells: Vec<ParsedCell>,
    /// Name-to-ID lookup map.
    pub cell_by_name: BTreeMap<String, CellId>,
    /// Top-level cell IDs (in-degree 0), preserving library appearance order.
    pub top_cells: Vec<CellId>,
    /// All distinct `(layer, datatype)` keys present across the library.
    pub layers: Vec<LayerKey>,
    /// Input stream length in bytes.
    pub source_bytes: u64,
    /// Stage timings.
    pub timings: ParseTimings,
}

impl ParsedLayout {
    /// Looks up a cell by name.
    #[must_use]
    pub fn cell_id(&self, name: &str) -> Option<CellId> {
        self.cell_by_name.get(name).copied()
    }

    /// Returns the primary top cell (first top cell in library order, if any).
    #[must_use]
    pub fn primary_top_cell(&self) -> Option<&ParsedCell> {
        self.top_cells
            .first()
            .and_then(|id| self.cells.get(id.index()))
    }

    /// Estimates resident heap memory usage of the parsed geometry in bytes.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> u64 {
        let mut total: u64 = (self.cells.len() * size_of::<ParsedCell>()) as u64;
        for cell in &self.cells {
            total += cell.name.capacity() as u64;
            total += (cell.srefs.capacity() * size_of::<SrefRecord>()) as u64;
            total += (cell.arefs.capacity() * size_of::<ArefRecord>()) as u64;
            for shapes in cell.layers.values() {
                total += (shapes.rects.capacity() * size_of::<RectI32>()) as u64;
                total += (shapes.polys.capacity() * size_of::<PolygonRecord>()) as u64;
                total += (shapes.poly_vertices.capacity() * size_of::<PointI32>()) as u64;
                total += (shapes.paths.capacity() * size_of::<PathRecord>()) as u64;
                total += (shapes.path_vertices.capacity() * size_of::<PointI32>()) as u64;
                total += (shapes.texts.capacity() * size_of::<TextRecord>()) as u64;
            }
        }
        total
    }
}
