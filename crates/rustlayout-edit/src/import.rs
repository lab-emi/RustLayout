// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `import_cell`: lossless import of a GDSII cell hierarchy into a [`LayoutDoc`].
//!
//! Geometry (rects, boxes, polygons, paths), text anchors/strings, and exact D4 `SREF`/`AREF`
//! placements are imported exactly. Imports are refused (never silently approximated) for
//! non-orthogonal or magnified placements, non-integral `AREF` pitches, negative (absolute) path
//! widths, unresolved external references, and DBU mismatches. Text presentation / magnification
//! / rotation attributes, `NODE` elements, and element properties are not carried into the
//! document (they carry no mask area).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustlayout_core::ResourceLimits;
use rustlayout_gds::{CellId, ParsedLayout, parse_gds_bytes};

use crate::canonical::sha256_tagged;
use crate::error::{EditError, EditResult, ErrorCode};
use crate::model::{
    ArraySpec, CellDoc, CellOrigin, Geometry, InstanceRec, LayoutDoc, PathEndType, ShapeRec,
    TextRec, check_cell_name, check_geometry,
};
use crate::ops::ApplyContext;

fn import_err(msg: impl Into<String>) -> EditError {
    EditError::new(ErrorCode::Import, msg)
}

fn resolve_path(path: &str, ctx: &ApplyContext) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    match &ctx.base_dir {
        Some(base) => base.join(p),
        None => p.to_path_buf(),
    }
}

/// Imports `source_cell` (default: primary top cell) of the GDSII file at `path` and all of its
/// descendants. Returns the created cell names (sorted).
pub(crate) fn import_gds_hierarchy(
    doc: &mut LayoutDoc,
    path: &str,
    source_cell: Option<&str>,
    prefix: Option<&str>,
    as_name: Option<&str>,
    ctx: &ApplyContext,
) -> EditResult<Vec<String>> {
    let full = resolve_path(path, ctx);
    let bytes = std::fs::read(&full).map_err(|e| EditError::io(&full, &e))?;
    let gds_sha = sha256_tagged(&bytes);
    let layout = parse_gds_bytes(&bytes, &ResourceLimits::standard())
        .map_err(|e| import_err(format!("cannot parse '{path}': {e}")))?;

    let expected = rustlayout_gds::layout_units_from_dbu_per_um(doc.dbu_per_um)
        .ok_or_else(|| EditError::new(ErrorCode::Parse, "dbu_per_um must be positive"))?;
    let rel =
        (layout.units.meters_per_dbu - expected.meters_per_dbu).abs() / expected.meters_per_dbu;
    if rel > 1.0e-9 {
        return Err(EditError::new(
            ErrorCode::DbuMismatch,
            format!(
                "'{path}' uses {:.6} nm/DBU but the document uses {:.6} nm/DBU",
                layout.units.meters_per_dbu * 1.0e9,
                expected.meters_per_dbu * 1.0e9
            ),
        ));
    }

    let root = match source_cell {
        Some(name) => layout
            .cell_id(name)
            .ok_or_else(|| import_err(format!("cell '{name}' not found in '{path}'")))?,
        None => layout
            .primary_top_cell()
            .map(|c| c.id)
            .ok_or_else(|| import_err(format!("'{path}' has no top cell")))?,
    };

    // Collect the hierarchy below `root`.
    let mut order: BTreeSet<usize> = BTreeSet::new();
    let mut stack = vec![root.index()];
    while let Some(i) = stack.pop() {
        if !order.insert(i) {
            continue;
        }
        let cell = &layout.cells[i];
        if cell.is_placeholder {
            return Err(import_err(format!(
                "'{path}' references undefined cell '{}'",
                cell.name
            )));
        }
        stack.extend(cell.srefs.iter().map(|s| s.target.index()));
        stack.extend(cell.arefs.iter().map(|a| a.target.index()));
    }

    let mut rename: BTreeMap<usize, String> = BTreeMap::new();
    for &i in &order {
        let src = &layout.cells[i].name;
        let name = if i == root.index() {
            as_name.map_or_else(|| format!("{}{src}", prefix.unwrap_or("")), str::to_owned)
        } else {
            format!("{}{src}", prefix.unwrap_or(""))
        };
        check_cell_name(&name)?;
        if doc.cells.contains_key(&name) {
            return Err(EditError::new(
                ErrorCode::CellExists,
                format!("import target cell '{name}' already exists"),
            ));
        }
        rename.insert(i, name);
    }
    let names: BTreeSet<&String> = rename.values().collect();
    if names.len() != rename.len() {
        return Err(import_err("import would map two source cells to one name"));
    }

    let mut created = Vec::with_capacity(order.len());
    for &i in &order {
        let cell = convert_cell(&layout, i, &rename, &gds_sha)?;
        let name = rename[&i].clone();
        doc.cells.insert(name.clone(), Arc::new(cell));
        created.push(name);
    }
    created.sort();
    Ok(created)
}

fn convert_cell(
    layout: &ParsedLayout,
    idx: usize,
    rename: &BTreeMap<usize, String>,
    gds_sha: &str,
) -> EditResult<CellDoc> {
    let src = &layout.cells[idx];
    let mut out = CellDoc {
        origin: Some(CellOrigin {
            gds_sha256: gds_sha.to_owned(),
            source_cell: src.name.clone(),
        }),
        ..CellDoc::default()
    };
    let (mut nr, mut np, mut nw, mut nt) = (0usize, 0usize, 0usize, 0usize);
    for (key, shapes) in &src.layers {
        for r in &shapes.rects {
            out.shapes.push(ShapeRec {
                uid: format!("r{nr:06}"),
                layer: key.layer,
                purpose: key.datatype,
                net: None,
                locked: false,
                attach: Vec::new(),
                geom: Geometry::Rect {
                    x0: i64::from(r.min_x),
                    y0: i64::from(r.min_y),
                    x1: i64::from(r.max_x),
                    y1: i64::from(r.max_y),
                },
            });
            nr += 1;
        }
        for poly in &shapes.polys {
            let s = poly.vertex_start as usize;
            let pts: Vec<[i64; 2]> = shapes.poly_vertices[s..s + poly.vertex_len as usize]
                .iter()
                .map(|p| [i64::from(p.x), i64::from(p.y)])
                .collect();
            let geom = Geometry::Polygon { pts };
            check_geometry(&geom, &src.name).map_err(|e| {
                import_err(format!(
                    "polygon in '{}' is not importable: {}",
                    src.name, e.message
                ))
            })?;
            out.shapes.push(ShapeRec {
                uid: format!("p{np:06}"),
                layer: key.layer,
                purpose: key.datatype,
                net: None,
                locked: false,
                attach: Vec::new(),
                geom,
            });
            np += 1;
        }
        for path in &shapes.paths {
            if path.width <= 0 {
                return Err(import_err(format!(
                    "path in '{}' has non-positive/absolute width {}",
                    src.name, path.width
                )));
            }
            let end_type = match path.pathtype {
                0 => PathEndType::Flush,
                1 => PathEndType::Round,
                2 => PathEndType::Square,
                4 => PathEndType::Custom {
                    bgn_ext: i64::from(path.bgnextn),
                    end_ext: i64::from(path.endextn),
                },
                other => {
                    return Err(import_err(format!(
                        "path in '{}' uses unsupported PATHTYPE {other}",
                        src.name
                    )));
                }
            };
            let s = path.vertex_start as usize;
            let pts: Vec<[i64; 2]> = shapes.path_vertices[s..s + path.vertex_len as usize]
                .iter()
                .map(|p| [i64::from(p.x), i64::from(p.y)])
                .collect();
            out.shapes.push(ShapeRec {
                uid: format!("w{nw:06}"),
                layer: key.layer,
                purpose: key.datatype,
                net: None,
                locked: false,
                attach: Vec::new(),
                geom: Geometry::Path {
                    pts,
                    width: i64::from(path.width),
                    end_type,
                },
            });
            nw += 1;
        }
        for t in &shapes.texts {
            if t.text.is_empty() {
                continue;
            }
            out.texts.push(TextRec {
                uid: format!("t{nt:06}"),
                text: t.text.clone(),
                layer: key.layer,
                purpose: key.datatype,
                pos: [i64::from(t.position.x), i64::from(t.position.y)],
            });
            nt += 1;
        }
    }
    let target_name = |id: CellId| -> EditResult<String> {
        rename
            .get(&id.index())
            .cloned()
            .ok_or_else(|| import_err("reference target outside imported hierarchy"))
    };
    let mut ni = 0usize;
    for sref in &src.srefs {
        let d4 = sref.transform.as_d4().ok_or_else(|| {
            import_err(format!(
                "SREF in '{}' uses a non-orthogonal or magnified transform",
                src.name
            ))
        })?;
        out.instances.push(InstanceRec {
            uid: format!("i{ni:06}"),
            name: format!("I{ni}"),
            cell: target_name(sref.target)?,
            origin: [sref.transform.tx, sref.transform.ty],
            mirror_x: d4.is_mirrored(),
            angle_deg: i16::from(d4.rotation_quarters()) * 90,
            locked: false,
            schem_uid: None,
            pcell: None,
            array: None,
            conns: BTreeMap::new(),
            attach: None,
        });
        ni += 1;
    }
    for aref in &src.arefs {
        let d4 = aref.transform.as_d4().ok_or_else(|| {
            import_err(format!(
                "AREF in '{}' uses a non-orthogonal or magnified transform",
                src.name
            ))
        })?;
        let cols = i64::from(aref.cols.max(1));
        let rows = i64::from(aref.rows.max(1));
        let exact = |v: i64, n: i64| (v % n == 0).then_some(v / n);
        let (Some(cx), Some(cy), Some(rx), Some(ry)) = (
            exact(aref.col_vec.x, cols),
            exact(aref.col_vec.y, cols),
            exact(aref.row_vec.x, rows),
            exact(aref.row_vec.y, rows),
        ) else {
            return Err(import_err(format!(
                "AREF in '{}' has a non-integral pitch",
                src.name
            )));
        };
        out.instances.push(InstanceRec {
            uid: format!("i{ni:06}"),
            name: format!("I{ni}"),
            cell: target_name(aref.target)?,
            origin: [aref.transform.tx, aref.transform.ty],
            mirror_x: d4.is_mirrored(),
            angle_deg: i16::from(d4.rotation_quarters()) * 90,
            locked: false,
            schem_uid: None,
            pcell: None,
            array: Some(ArraySpec {
                cols: aref.cols,
                rows: aref.rows,
                col_pitch: [cx, cy],
                row_pitch: [rx, ry],
            }),
            conns: BTreeMap::new(),
            attach: None,
        });
        ni += 1;
    }
    out.sort_records();
    Ok(out)
}
