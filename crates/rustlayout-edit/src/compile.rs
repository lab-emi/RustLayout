// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `LayoutDoc -> ParsedLayout -> LayoutDb::from_parsed` compilation and GDSII export.
//!
//! Each cell's geometry compiles to the parser's Structure-of-Arrays [`LayerShapes`] arenas.
//! [`IncrementalCompiler`] memoizes compiled arenas per cell keyed by `Arc` identity, so after an
//! edit only the copy-on-write cells that changed are recompiled; placements are re-resolved
//! every time (cheap) because dense `CellId`s shift when cells are added.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use rustlayout_core::{
    Affine2D, LayerKey, PointI32, PointI64, RectI32, ResourceLimits, TransformD4,
};
use rustlayout_db::LayoutDb;
use rustlayout_gds::hierarchy::{collect_library_layers, resolve_hierarchy_and_bboxes};
use rustlayout_gds::{
    ArefRecord, CellId, LayerShapes, ParseTimings, ParsedCell, ParsedLayout, PathRecord,
    PolygonRecord, SrefRecord, TextRecord, parsed_layout_to_gds_bytes, path_bbox,
};

use crate::error::{EditError, EditResult, ErrorCode};
use crate::io::write_atomic;
use crate::model::{CellDoc, Geometry, InstanceRec, LayoutDoc};

/// Compiled per-cell geometry arenas.
pub type CompiledLayers = BTreeMap<LayerKey, LayerShapes>;

fn p32(p: [i64; 2]) -> PointI32 {
    // Coordinates are validated to fit i32 when records are created.
    PointI32::new(p[0] as i32, p[1] as i32)
}

fn rect32(r: [i64; 4]) -> RectI32 {
    RectI32::new(r[0] as i32, r[1] as i32, r[2] as i32, r[3] as i32)
}

fn label(text: &str, pos: PointI32) -> TextRecord {
    TextRecord {
        position: pos,
        text: text.to_owned(),
        presentation: 0,
        strans: 0,
        mag: 1.0,
        angle_deg: 0.0,
    }
}

/// Compiles one cell's shapes, pins (rect + centered label), and texts into layer arenas.
/// Within a layer, records appear in `uid` order: shapes, then pins, then texts.
#[must_use]
pub fn compile_cell_layers(cell: &CellDoc) -> CompiledLayers {
    let mut layers: CompiledLayers = BTreeMap::new();
    for s in &cell.shapes {
        let ls = layers.entry(LayerKey::new(s.layer, s.purpose)).or_default();
        match &s.geom {
            Geometry::Rect { x0, y0, x1, y1 } => {
                let r = rect32([*x0, *y0, *x1, *y1]);
                ls.rects.push(r);
                ls.bbox = ls.bbox.union(r);
            }
            Geometry::Polygon { pts } => {
                let start = ls.poly_vertices.len() as u32;
                let mut bb = RectI32::EMPTY;
                for &p in pts {
                    let q = p32(p);
                    bb = bb.union_point(q);
                    ls.poly_vertices.push(q);
                }
                ls.polys.push(PolygonRecord {
                    vertex_start: start,
                    vertex_len: pts.len() as u32,
                    bbox: bb,
                });
                ls.bbox = ls.bbox.union(bb);
            }
            Geometry::Path {
                pts,
                width,
                end_type,
            } => {
                let spine: Vec<PointI32> = pts.iter().map(|&p| p32(p)).collect();
                let (pathtype, bgn, end) = end_type.gds();
                let (w, bgn, end) = (*width as i32, bgn as i32, end as i32);
                let bb = path_bbox(&spine, w, pathtype, bgn, end);
                let start = ls.path_vertices.len() as u32;
                ls.path_vertices.extend_from_slice(&spine);
                ls.paths.push(PathRecord {
                    vertex_start: start,
                    vertex_len: spine.len() as u32,
                    width: w,
                    pathtype,
                    bgnextn: bgn,
                    endextn: end,
                    bbox: bb,
                });
                ls.bbox = ls.bbox.union(bb);
            }
        }
    }
    for p in &cell.pins {
        let ls = layers.entry(LayerKey::new(p.layer, p.purpose)).or_default();
        let r = rect32(p.rect);
        ls.rects.push(r);
        ls.bbox = ls.bbox.union(r);
        let center = PointI32::new(
            ((i64::from(r.min_x) + i64::from(r.max_x)).div_euclid(2)) as i32,
            ((i64::from(r.min_y) + i64::from(r.max_y)).div_euclid(2)) as i32,
        );
        ls.texts.push(label(&p.name, center));
        ls.bbox = ls.bbox.union_point(center);
    }
    for t in &cell.texts {
        let ls = layers.entry(LayerKey::new(t.layer, t.purpose)).or_default();
        let pos = p32(t.pos);
        ls.texts.push(label(&t.text, pos));
        ls.bbox = ls.bbox.union_point(pos);
    }
    layers
}

/// Exact D4 orientation of an instance.
#[must_use]
pub fn instance_d4(inst: &InstanceRec) -> TransformD4 {
    TransformD4::from_reflect_and_quarters(
        inst.mirror_x,
        (inst.angle_deg.rem_euclid(360) / 90) as u8,
    )
}

/// Exact placement transform of an instance (element `(0, 0)` for arrays).
#[must_use]
pub fn instance_transform(inst: &InstanceRec) -> Affine2D {
    Affine2D::from_d4(instance_d4(inst), inst.origin[0], inst.origin[1])
}

/// Statistics of one compilation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompileStats {
    /// Cells whose geometry was (re)compiled.
    pub cells_compiled: usize,
    /// Cells whose memoized geometry was reused.
    pub cells_reused: usize,
}

fn assemble(
    doc: &LayoutDoc,
    mut layers_of: impl FnMut(&str, &Arc<CellDoc>) -> CompiledLayers,
) -> EditResult<ParsedLayout> {
    let units = rustlayout_gds::layout_units_from_dbu_per_um(doc.dbu_per_um)
        .ok_or_else(|| EditError::new(ErrorCode::Compile, "dbu_per_um must be positive"))?;
    let mut cell_by_name: BTreeMap<String, CellId> = BTreeMap::new();
    for (i, name) in doc.cells.keys().enumerate() {
        cell_by_name.insert(name.clone(), CellId(i as u32));
    }
    let resolve = |name: &str| -> EditResult<CellId> {
        cell_by_name.get(name).copied().ok_or_else(|| {
            EditError::new(
                ErrorCode::CellNotFound,
                format!("instance references missing cell '{name}'"),
            )
        })
    };
    let mut cells: Vec<ParsedCell> = Vec::with_capacity(doc.cells.len());
    for (i, (name, cell)) in doc.cells.iter().enumerate() {
        let mut srefs = Vec::new();
        let mut arefs = Vec::new();
        for inst in &cell.instances {
            let target = resolve(&inst.cell)?;
            let transform = instance_transform(inst);
            match inst.array {
                None => srefs.push(SrefRecord { target, transform }),
                Some(a) => arefs.push(ArefRecord {
                    target,
                    transform,
                    cols: a.cols,
                    rows: a.rows,
                    col_vec: PointI64::new(
                        i64::from(a.cols) * a.col_pitch[0],
                        i64::from(a.cols) * a.col_pitch[1],
                    ),
                    row_vec: PointI64::new(
                        i64::from(a.rows) * a.row_pitch[0],
                        i64::from(a.rows) * a.row_pitch[1],
                    ),
                }),
            }
        }
        cells.push(ParsedCell {
            id: CellId(i as u32),
            name: name.clone(),
            layers: layers_of(name, cell),
            srefs,
            arefs,
            ..ParsedCell::default()
        });
    }
    let mut top_cells = resolve_hierarchy_and_bboxes(&mut cells, &ResourceLimits::standard())
        .map_err(|e| EditError::new(ErrorCode::Compile, e.to_string()))?;
    if let Some(&top) = cell_by_name.get(&doc.top_cell) {
        if let Some(pos) = top_cells.iter().position(|&c| c == top) {
            top_cells.remove(pos);
            top_cells.insert(0, top);
        }
    }
    let layers = collect_library_layers(&cells);
    Ok(ParsedLayout {
        lib_name: doc.top_cell.clone(),
        units,
        cells,
        cell_by_name,
        top_cells,
        layers,
        source_bytes: 0,
        timings: ParseTimings::default(),
    })
}

/// Memoizing per-cell compiler (see module docs).
#[derive(Debug, Default)]
pub struct IncrementalCompiler {
    cache: HashMap<String, (Arc<CellDoc>, Arc<CompiledLayers>)>,
    last: CompileStats,
}

impl IncrementalCompiler {
    /// Empty compiler.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Statistics of the most recent [`Self::compile`].
    #[must_use]
    pub const fn last_stats(&self) -> CompileStats {
        self.last
    }

    /// Compiles `doc`, recompiling only cells whose `Arc` changed since the previous call.
    ///
    /// # Errors
    /// `RLAYOUT_COMPILE` / `RLAYOUT_CELL_NOT_FOUND` on an inconsistent document.
    pub fn compile(&mut self, doc: &LayoutDoc) -> EditResult<ParsedLayout> {
        let mut stats = CompileStats::default();
        let cache = &mut self.cache;
        let parsed = assemble(doc, |name, cell| {
            if let Some((cached, layers)) = cache.get(name) {
                if Arc::ptr_eq(cached, cell) {
                    stats.cells_reused += 1;
                    return (**layers).clone();
                }
            }
            stats.cells_compiled += 1;
            let layers = Arc::new(compile_cell_layers(cell));
            cache.insert(name.to_owned(), (Arc::clone(cell), Arc::clone(&layers)));
            (*layers).clone()
        })?;
        self.cache.retain(|name, _| doc.cells.contains_key(name));
        self.last = stats;
        Ok(parsed)
    }

    /// Compiles and indexes `doc` into an immutable GPU-ready [`LayoutDb`].
    ///
    /// # Errors
    /// See [`Self::compile`].
    pub fn compile_db(&mut self, doc: &LayoutDoc) -> EditResult<LayoutDb> {
        Ok(LayoutDb::from_parsed(self.compile(doc)?))
    }
}

impl LayoutDoc {
    /// Compiles the whole document into a [`ParsedLayout`] (cells in name order, the document
    /// `top_cell` first among the hierarchy roots).
    ///
    /// # Errors
    /// `RLAYOUT_COMPILE` / `RLAYOUT_CELL_NOT_FOUND` on an inconsistent document.
    pub fn to_parsed_layout(&self) -> EditResult<ParsedLayout> {
        assemble(self, |_, cell| compile_cell_layers(cell))
    }

    /// Compiles and indexes the document into an immutable GPU-ready [`LayoutDb`].
    ///
    /// # Errors
    /// See [`Self::to_parsed_layout`].
    pub fn to_layout_db(&self) -> EditResult<LayoutDb> {
        Ok(LayoutDb::from_parsed(self.to_parsed_layout()?))
    }

    /// Byte-deterministic GDSII stream of the document (library name = `top_cell`).
    ///
    /// # Errors
    /// `RLAYOUT_COMPILE` on compile / serialization failure.
    pub fn to_gds_bytes(&self) -> EditResult<Vec<u8>> {
        let parsed = self.to_parsed_layout()?;
        parsed_layout_to_gds_bytes(&parsed)
            .map_err(|e| EditError::new(ErrorCode::Compile, format!("GDSII write failed: {e}")))
    }

    /// Atomically writes the GDSII export to `path` (temp file + fsync + rename). Returns the
    /// `sha256:<hex>` of the written bytes.
    ///
    /// # Errors
    /// `RLAYOUT_COMPILE` or `RLAYOUT_IO`.
    pub fn export_gds(&self, path: &Path) -> EditResult<String> {
        let bytes = self.to_gds_bytes()?;
        write_atomic(path, &bytes)?;
        Ok(crate::canonical::sha256_tagged(&bytes))
    }
}
