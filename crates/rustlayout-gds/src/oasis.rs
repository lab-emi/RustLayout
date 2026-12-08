//! Clean-room pure-Rust SEMI P39 OASIS (`.oas`) parser with parallel `CBLOCK` RFC1951 inflate,
//! full modal state machine, and direct native unexpanded `AREF` mapping for regular repetitions.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;

use flate2::read::DeflateDecoder;
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use rustlayout_core::{
    Affine2D, LayerKey, LayoutError, LayoutUnits, PointI32, PointI64, RectI32, ResourceLimits,
    Result,
};
use web_time::Instant;

use crate::geometry::{detect_axis_aligned_rect, path_bbox};
use crate::hierarchy::{collect_library_layers, resolve_hierarchy_and_bboxes};
#[cfg(not(target_arch = "wasm32"))]
use crate::mmap::map_readonly_file;
use crate::model::{
    ArefRecord, CellId, LayerShapes, ParseTimings, ParsedCell, ParsedLayout, PathRecord,
    PolygonRecord, SrefRecord, TextRecord,
};

/// Standard 13-byte SEMI P39 OASIS magic prefix (`%SEMI-OASIS\r\n`).
pub const OASIS_MAGIC: &[u8; 13] = b"%SEMI-OASIS\r\n";

/// Returns `true` if `bytes` begins with the SEMI P39 OASIS magic header.
#[must_use]
pub fn is_oasis_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= OASIS_MAGIC.len() && &bytes[..OASIS_MAGIC.len()] == OASIS_MAGIC
}

/// Parses an OASIS (`.oas`) file from disk into a [`ParsedLayout`].
///
/// # Errors
/// Returns a structured [`LayoutError`] on I/O, malformed OASIS syntax, cycle, or resource limits.
#[cfg(not(target_arch = "wasm32"))]
pub fn parse_oasis_file(path: &Path, limits: &ResourceLimits) -> Result<ParsedLayout> {
    let mmap = map_readonly_file(path, limits)?;
    parse_oasis_bytes(&mmap, limits)
}

/// Parses an in-memory SEMI P39 OASIS byte slice into a [`ParsedLayout`].
///
/// Supports `CBLOCK` (record 34) parallel RFC1951 raw-deflate inflation, explicit/implicit
/// name tables (both header- and footer-indexed), full modal state tracking, and direct
/// unexpanded `AREF` mapping for repetition types `1, 2, 3, 8, 9`.
///
/// # Errors
/// Returns a structured [`LayoutError`] on malformed OASIS syntax, cycle, or resource limits.
pub fn parse_oasis_bytes(data: &[u8], limits: &ResourceLimits) -> Result<ParsedLayout> {
    let t_total = Instant::now();
    let t_scan = Instant::now();

    if !is_oasis_bytes(data) {
        return Err(LayoutError::InvalidOasisRecord {
            offset: 0,
            message: "missing %SEMI-OASIS\\r\\n magic header".to_owned(),
        });
    }
    ResourceLimits::check_u64("max_file_bytes", data.len() as u64, limits.max_file_bytes)?;

    // Expand all top-level CBLOCK (record 34) streams in parallel with rayon + pure-Rust flate2!
    let (stream, cblock_count) = expand_cblocks_parallel(data, limits)?;
    let scan_ms = t_scan.elapsed().as_secs_f64() * 1000.0;

    let t_decode = Instant::now();
    let mut r = OasisReader::new(&stream);

    // 1. Parse START record (record 1)
    let start_rec = r.read_u8()?;
    if start_rec != 1 {
        return Err(r.err(format!("expected OASIS START record (1), got {start_rec}")));
    }
    let _version = r.read_string()?;
    let unit_per_um = r.read_real()?;
    let dbu_per_um = if unit_per_um > 0.0 && unit_per_um.is_finite() {
        unit_per_um
    } else {
        1000.0
    };
    let units = LayoutUnits {
        user_unit_per_dbu: 1.0 / dbu_per_um,
        meters_per_dbu: 1.0e-6 / dbu_per_um,
    };
    let offset_flag = r.read_u64()?;
    if offset_flag == 0 {
        // 12 table-offset fields in START header
        for _ in 0..12 {
            let _ = r.read_u64()?;
        }
    }

    // State accumulated during single linear pass over the inflated stream
    let mut cellname_table: HashMap<u64, String> = HashMap::new();
    let mut next_cellname_ref = 0u64;
    let mut textstring_table: HashMap<u64, String> = HashMap::new();
    let mut next_textstring_ref = 0u64;
    let mut propname_table: HashMap<u64, String> = HashMap::new();
    let mut next_propname_ref = 0u64;
    let mut propstring_table: HashMap<u64, String> = HashMap::new();
    let mut next_propstring_ref = 0u64;

    // Decoded cells (cell references resolved AFTER the full stream so footer CELLNAME tables work!)
    let mut raw_cells: Vec<RawOasisCell> = Vec::new();
    let mut current_cell: Option<RawOasisCell> = None;
    let mut modal = ModalState::default();

    while !r.is_eof() {
        let rec_id = r.read_u8()?;
        match rec_id {
            0 => {
                // PAD
            }
            2 => {
                // END record (always terminates the OASIS stream; padded to 256 bytes via overlong LEB128)
                break;
            }
            3 => {
                // CELLNAME implicit ref
                let name = r.read_string()?;
                cellname_table.insert(next_cellname_ref, name);
                next_cellname_ref += 1;
            }
            4 => {
                // CELLNAME explicit ref
                let name = r.read_string()?;
                let ref_num = r.read_u64()?;
                cellname_table.insert(ref_num, name);
            }
            5 => {
                // TEXTSTRING implicit ref
                let s = r.read_string()?;
                textstring_table.insert(next_textstring_ref, s);
                next_textstring_ref += 1;
            }
            6 => {
                // TEXTSTRING explicit ref
                let s = r.read_string()?;
                let ref_num = r.read_u64()?;
                textstring_table.insert(ref_num, s);
            }
            7 => {
                let s = r.read_string()?;
                propname_table.insert(next_propname_ref, s);
                next_propname_ref += 1;
            }
            8 => {
                let s = r.read_string()?;
                let ref_num = r.read_u64()?;
                propname_table.insert(ref_num, s);
            }
            9 => {
                let s = r.read_string()?;
                propstring_table.insert(next_propstring_ref, s);
                next_propstring_ref += 1;
            }
            10 => {
                let s = r.read_string()?;
                let ref_num = r.read_u64()?;
                propstring_table.insert(ref_num, s);
            }
            11 | 12 => {
                // LAYERNAME (geometry / text)
                let _name = r.read_string()?;
                r.skip_interval()?;
                r.skip_interval()?;
            }
            13 => {
                // CELL by reference number
                if let Some(prev) = current_cell.take() {
                    raw_cells.push(prev);
                }
                let ref_num = r.read_u64()?;
                modal = ModalState::default();
                current_cell = Some(RawOasisCell::new(CellTarget::Ref(ref_num)));
                ResourceLimits::check_u64(
                    "max_cells",
                    (raw_cells.len() + 1) as u64,
                    limits.max_cells as u64,
                )?;
            }
            14 => {
                // CELL by name string
                if let Some(prev) = current_cell.take() {
                    raw_cells.push(prev);
                }
                let name = r.read_string()?;
                modal = ModalState::default();
                current_cell = Some(RawOasisCell::new(CellTarget::Name(name)));
                ResourceLimits::check_u64(
                    "max_cells",
                    (raw_cells.len() + 1) as u64,
                    limits.max_cells as u64,
                )?;
            }
            15 => modal.xy_relative = false,
            16 => modal.xy_relative = true,
            17 | 18 => {
                // PLACEMENT (17 = orthogonal D4, 18 = general mag/angle)
                let info = r.read_u8()?;
                let has_cell = (info & 0x80) != 0;
                let cell_is_ref = (info & 0x40) != 0;
                let has_x = (info & 0x20) != 0;
                let has_y = (info & 0x10) != 0;
                let has_rep = (info & 0x08) != 0;
                let reflect_x = (info & 0x01) != 0;

                if has_cell {
                    modal.placement_cell = Some(if cell_is_ref {
                        CellTarget::Ref(r.read_u64()?)
                    } else {
                        CellTarget::Name(r.read_string()?)
                    });
                }

                let (mag, angle_deg) = if rec_id == 17 {
                    let rot_idx = (info >> 1) & 3;
                    (1.0, f64::from(rot_idx) * 90.0)
                } else {
                    let has_mag = (info & 0x04) != 0;
                    let has_ang = (info & 0x02) != 0;
                    let m = if has_mag { r.read_real()? } else { 1.0 };
                    let a = if has_ang { r.read_real()? } else { 0.0 };
                    (m, a)
                };

                if has_x {
                    let v = r.read_i64()?;
                    modal.placement_x = if modal.xy_relative {
                        modal.placement_x.saturating_add(v)
                    } else {
                        v
                    };
                }
                if has_y {
                    let v = r.read_i64()?;
                    modal.placement_y = if modal.xy_relative {
                        modal.placement_y.saturating_add(v)
                    } else {
                        v
                    };
                }
                let rep = if has_rep {
                    Some(r.read_repetition(&mut modal)?)
                } else {
                    None
                };

                if let (Some(cell), Some(target)) =
                    (current_cell.as_mut(), modal.placement_cell.clone())
                {
                    let tf = Affine2D::from_gds(
                        reflect_x,
                        mag,
                        angle_deg,
                        modal.placement_x,
                        modal.placement_y,
                    );
                    emit_oasis_placement(cell, target, tf, rep.as_ref());
                }
            }
            19 => {
                // TEXT
                let info = r.read_u8()?;
                let has_str = (info & 0x40) != 0;
                let str_is_ref = (info & 0x20) != 0;
                let has_x = (info & 0x10) != 0;
                let has_y = (info & 0x08) != 0;
                let has_rep = (info & 0x04) != 0;
                let has_dt = (info & 0x02) != 0;
                let has_layer = (info & 0x01) != 0;

                if has_str {
                    modal.text_string = Some(if str_is_ref {
                        TextTarget::Ref(r.read_u64()?)
                    } else {
                        TextTarget::Literal(r.read_string()?)
                    });
                }
                if has_layer {
                    modal.text_layer = Some(r.read_u64()? as u16);
                }
                if has_dt {
                    modal.text_type = Some(r.read_u64()? as u16);
                }
                if has_x {
                    let v = r.read_i64()?;
                    modal.text_x = if modal.xy_relative {
                        modal.text_x.saturating_add(v)
                    } else {
                        v
                    };
                }
                if has_y {
                    let v = r.read_i64()?;
                    modal.text_y = if modal.xy_relative {
                        modal.text_y.saturating_add(v)
                    } else {
                        v
                    };
                }
                let rep = if has_rep {
                    Some(r.read_repetition(&mut modal)?)
                } else {
                    None
                };

                if let (Some(cell), Some(layer), Some(dt), Some(txt)) = (
                    current_cell.as_mut(),
                    modal.text_layer,
                    modal.text_type,
                    modal.text_string.clone(),
                ) {
                    let lk = LayerKey::new(layer, dt);
                    for_each_rep_offset(rep.as_ref(), |dx, dy| {
                        let px = (modal.text_x + dx).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                            as i32;
                        let py = (modal.text_y + dy).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                            as i32;
                        cell.texts.push((lk, PointI32::new(px, py), txt.clone()));
                    });
                }
            }
            20 => {
                // RECTANGLE
                let info = r.read_u8()?;
                let square = (info & 0x80) != 0;
                let has_w = (info & 0x40) != 0;
                let has_h = (info & 0x20) != 0;
                let has_x = (info & 0x10) != 0;
                let has_y = (info & 0x08) != 0;
                let has_rep = (info & 0x04) != 0;
                let has_dt = (info & 0x02) != 0;
                let has_layer = (info & 0x01) != 0;

                if has_layer {
                    modal.layer = Some(r.read_u64()? as u16);
                }
                if has_dt {
                    modal.datatype = Some(r.read_u64()? as u16);
                }
                if has_w {
                    modal.geometry_w = Some(r.read_u64()? as i64);
                }
                if has_h {
                    modal.geometry_h = Some(r.read_u64()? as i64);
                }
                if has_x {
                    let v = r.read_i64()?;
                    modal.geometry_x = if modal.xy_relative {
                        modal.geometry_x.saturating_add(v)
                    } else {
                        v
                    };
                }
                if has_y {
                    let v = r.read_i64()?;
                    modal.geometry_y = if modal.xy_relative {
                        modal.geometry_y.saturating_add(v)
                    } else {
                        v
                    };
                }
                let rep = if has_rep {
                    Some(r.read_repetition(&mut modal)?)
                } else {
                    None
                };

                if let (Some(cell), Some(layer), Some(dt), Some(w)) = (
                    current_cell.as_mut(),
                    modal.layer,
                    modal.datatype,
                    modal.geometry_w,
                ) {
                    let h = if square {
                        w
                    } else {
                        modal.geometry_h.unwrap_or(0)
                    };
                    let lk = LayerKey::new(layer, dt);
                    let ls = cell.layers.entry(lk).or_default();
                    for_each_rep_offset(rep.as_ref(), |dx, dy| {
                        let x0 = (modal.geometry_x + dx)
                            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                            as i32;
                        let y0 = (modal.geometry_y + dy)
                            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                            as i32;
                        let x1 = (modal.geometry_x + dx + w)
                            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                            as i32;
                        let y1 = (modal.geometry_y + dy + h)
                            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                            as i32;
                        let r = RectI32::from_corners(x0, y0, x1, y1);
                        ls.rects.push(r);
                        ls.bbox = ls.bbox.union(r);
                    });
                }
            }
            21 => {
                // POLYGON
                let info = r.read_u8()?;
                let has_pl = (info & 0x20) != 0;
                let has_x = (info & 0x10) != 0;
                let has_y = (info & 0x08) != 0;
                let has_rep = (info & 0x04) != 0;
                let has_dt = (info & 0x02) != 0;
                let has_layer = (info & 0x01) != 0;

                if has_layer {
                    modal.layer = Some(r.read_u64()? as u16);
                }
                if has_dt {
                    modal.datatype = Some(r.read_u64()? as u16);
                }
                if has_pl {
                    modal.polygon_pts = Some(r.read_point_list(true, limits)?);
                }
                if has_x {
                    let v = r.read_i64()?;
                    modal.geometry_x = if modal.xy_relative {
                        modal.geometry_x.saturating_add(v)
                    } else {
                        v
                    };
                }
                if has_y {
                    let v = r.read_i64()?;
                    modal.geometry_y = if modal.xy_relative {
                        modal.geometry_y.saturating_add(v)
                    } else {
                        v
                    };
                }
                let rep = if has_rep {
                    Some(r.read_repetition(&mut modal)?)
                } else {
                    None
                };

                if let (Some(cell), Some(layer), Some(dt), Some(rel_pts)) = (
                    current_cell.as_mut(),
                    modal.layer,
                    modal.datatype,
                    modal.polygon_pts.as_ref(),
                ) {
                    let lk = LayerKey::new(layer, dt);
                    let ls = cell.layers.entry(lk).or_default();
                    let mut pts = Vec::with_capacity(rel_pts.len());
                    for_each_rep_offset(rep.as_ref(), |dx, dy| {
                        pts.clear();
                        let ox = modal.geometry_x + dx;
                        let oy = modal.geometry_y + dy;
                        for &(rx, ry) in rel_pts {
                            let x =
                                (ox + rx).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                            let y =
                                (oy + ry).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                            pts.push(PointI32::new(x, y));
                        }
                        push_polygon_or_rect(ls, &pts);
                    });
                }
            }
            22 => {
                // PATH
                let info = r.read_u8()?;
                let has_ext = (info & 0x80) != 0;
                let has_hw = (info & 0x40) != 0;
                let has_pl = (info & 0x20) != 0;
                let has_x = (info & 0x10) != 0;
                let has_y = (info & 0x08) != 0;
                let has_rep = (info & 0x04) != 0;
                let has_dt = (info & 0x02) != 0;
                let has_layer = (info & 0x01) != 0;

                if has_layer {
                    modal.layer = Some(r.read_u64()? as u16);
                }
                if has_dt {
                    modal.datatype = Some(r.read_u64()? as u16);
                }
                if has_hw {
                    modal.path_halfwidth = Some(r.read_u64()? as i64);
                }
                if has_ext {
                    let scheme = r.read_u64()?;
                    let start_code = (scheme >> 2) & 3;
                    let end_code = scheme & 3;
                    let hw = modal.path_halfwidth.unwrap_or(0);
                    match start_code {
                        1 => modal.path_start_ext = Some(PathExt::Flush),
                        2 => modal.path_start_ext = Some(PathExt::HalfWidth),
                        3 => modal.path_start_ext = Some(PathExt::Explicit(r.read_i64()?)),
                        _ => {}
                    }
                    match end_code {
                        1 => modal.path_end_ext = Some(PathExt::Flush),
                        2 => modal.path_end_ext = Some(PathExt::HalfWidth),
                        3 => modal.path_end_ext = Some(PathExt::Explicit(r.read_i64()?)),
                        _ => {}
                    }
                    let _ = hw;
                }
                if has_pl {
                    modal.path_pts = Some(r.read_point_list(false, limits)?);
                }
                if has_x {
                    let v = r.read_i64()?;
                    modal.geometry_x = if modal.xy_relative {
                        modal.geometry_x.saturating_add(v)
                    } else {
                        v
                    };
                }
                if has_y {
                    let v = r.read_i64()?;
                    modal.geometry_y = if modal.xy_relative {
                        modal.geometry_y.saturating_add(v)
                    } else {
                        v
                    };
                }
                let rep = if has_rep {
                    Some(r.read_repetition(&mut modal)?)
                } else {
                    None
                };

                if let (Some(cell), Some(layer), Some(dt), Some(rel_pts)) = (
                    current_cell.as_mut(),
                    modal.layer,
                    modal.datatype,
                    modal.path_pts.as_ref(),
                ) {
                    let hw = modal.path_halfwidth.unwrap_or(0);
                    let width = (hw * 2).clamp(0, i64::from(i32::MAX)) as i32;
                    let s_ext = modal.path_start_ext.unwrap_or(PathExt::Flush);
                    let e_ext = modal.path_end_ext.unwrap_or(PathExt::Flush);
                    let (pathtype, bgnextn, endextn) = match (s_ext, e_ext) {
                        (PathExt::Flush, PathExt::Flush) => (0u8, 0i32, 0i32),
                        (PathExt::HalfWidth, PathExt::HalfWidth) => (2u8, 0i32, 0i32),
                        (s, e) => (4u8, s.resolve(hw), e.resolve(hw)),
                    };

                    let lk = LayerKey::new(layer, dt);
                    let ls = cell.layers.entry(lk).or_default();
                    let mut pts = Vec::with_capacity(rel_pts.len());
                    for_each_rep_offset(rep.as_ref(), |dx, dy| {
                        pts.clear();
                        let ox = modal.geometry_x + dx;
                        let oy = modal.geometry_y + dy;
                        for &(rx, ry) in rel_pts {
                            let x =
                                (ox + rx).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                            let y =
                                (oy + ry).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                            pts.push(PointI32::new(x, y));
                        }
                        if !pts.is_empty() {
                            let vstart = ls.path_vertices.len() as u32;
                            let vlen = pts.len() as u32;
                            let bb = path_bbox(&pts, width, pathtype, bgnextn, endextn);
                            ls.path_vertices.extend_from_slice(&pts);
                            ls.paths.push(PathRecord {
                                vertex_start: vstart,
                                vertex_len: vlen,
                                width,
                                pathtype,
                                bgnextn,
                                endextn,
                                bbox: bb,
                            });
                            ls.bbox = ls.bbox.union(bb);
                        }
                    });
                }
            }
            23..=25 => {
                // TRAPEZOID (23 = delta_a & delta_b, 24 = delta_a only, 25 = delta_b only)
                let info = r.read_u8()?;
                let vertical = (info & 0x80) != 0;
                let has_w = (info & 0x40) != 0;
                let has_h = (info & 0x20) != 0;
                let has_x = (info & 0x10) != 0;
                let has_y = (info & 0x08) != 0;
                let has_rep = (info & 0x04) != 0;
                let has_dt = (info & 0x02) != 0;
                let has_layer = (info & 0x01) != 0;

                if has_layer {
                    modal.layer = Some(r.read_u64()? as u16);
                }
                if has_dt {
                    modal.datatype = Some(r.read_u64()? as u16);
                }
                if has_w {
                    modal.geometry_w = Some(r.read_u64()? as i64);
                }
                if has_h {
                    modal.geometry_h = Some(r.read_u64()? as i64);
                }
                let da = if rec_id == 23 || rec_id == 24 {
                    r.read_i64()?
                } else {
                    0
                };
                let db = if rec_id == 23 || rec_id == 25 {
                    r.read_i64()?
                } else {
                    0
                };
                if has_x {
                    let v = r.read_i64()?;
                    modal.geometry_x = if modal.xy_relative {
                        modal.geometry_x.saturating_add(v)
                    } else {
                        v
                    };
                }
                if has_y {
                    let v = r.read_i64()?;
                    modal.geometry_y = if modal.xy_relative {
                        modal.geometry_y.saturating_add(v)
                    } else {
                        v
                    };
                }
                let rep = if has_rep {
                    Some(r.read_repetition(&mut modal)?)
                } else {
                    None
                };

                if let (Some(cell), Some(layer), Some(dt), Some(w), Some(h)) = (
                    current_cell.as_mut(),
                    modal.layer,
                    modal.datatype,
                    modal.geometry_w,
                    modal.geometry_h,
                ) {
                    let lk = LayerKey::new(layer, dt);
                    let ls = cell.layers.entry(lk).or_default();
                    for_each_rep_offset(rep.as_ref(), |dx, dy| {
                        let ox = modal.geometry_x + dx;
                        let oy = modal.geometry_y + dy;
                        let pts = trapezoid_vertices(ox, oy, w, h, da, db, vertical);
                        push_polygon_or_rect(ls, &pts);
                    });
                }
            }
            26 => {
                // CTRAPEZOID (compact 45-degree / right-angle trapezoid types 0..=25)
                let info = r.read_u8()?;
                let has_t = (info & 0x80) != 0;
                let has_w = (info & 0x40) != 0;
                let has_h = (info & 0x20) != 0;
                let has_x = (info & 0x10) != 0;
                let has_y = (info & 0x08) != 0;
                let has_rep = (info & 0x04) != 0;
                let has_dt = (info & 0x02) != 0;
                let has_layer = (info & 0x01) != 0;

                if has_layer {
                    modal.layer = Some(r.read_u64()? as u16);
                }
                if has_dt {
                    modal.datatype = Some(r.read_u64()? as u16);
                }
                if has_t {
                    modal.ctrap_type = Some(r.read_u64()? as u8);
                }
                if has_w {
                    modal.geometry_w = Some(r.read_u64()? as i64);
                }
                if has_h {
                    modal.geometry_h = Some(r.read_u64()? as i64);
                }
                if has_x {
                    let v = r.read_i64()?;
                    modal.geometry_x = if modal.xy_relative {
                        modal.geometry_x.saturating_add(v)
                    } else {
                        v
                    };
                }
                if has_y {
                    let v = r.read_i64()?;
                    modal.geometry_y = if modal.xy_relative {
                        modal.geometry_y.saturating_add(v)
                    } else {
                        v
                    };
                }
                let rep = if has_rep {
                    Some(r.read_repetition(&mut modal)?)
                } else {
                    None
                };

                if let (Some(cell), Some(layer), Some(dt), Some(ct)) = (
                    current_cell.as_mut(),
                    modal.layer,
                    modal.datatype,
                    modal.ctrap_type,
                ) {
                    let w = modal.geometry_w.unwrap_or(0);
                    let h = modal.geometry_h.unwrap_or(0);
                    let lk = LayerKey::new(layer, dt);
                    let ls = cell.layers.entry(lk).or_default();
                    for_each_rep_offset(rep.as_ref(), |dx, dy| {
                        let ox = modal.geometry_x + dx;
                        let oy = modal.geometry_y + dy;
                        let pts = ctrapezoid_vertices(ox, oy, w, h, ct);
                        push_polygon_or_rect(ls, &pts);
                    });
                }
            }
            27 => {
                // CIRCLE -> 32-gon polygon
                let info = r.read_u8()?;
                let has_r = (info & 0x20) != 0;
                let has_x = (info & 0x10) != 0;
                let has_y = (info & 0x08) != 0;
                let has_rep = (info & 0x04) != 0;
                let has_dt = (info & 0x02) != 0;
                let has_layer = (info & 0x01) != 0;

                if has_layer {
                    modal.layer = Some(r.read_u64()? as u16);
                }
                if has_dt {
                    modal.datatype = Some(r.read_u64()? as u16);
                }
                if has_r {
                    modal.circle_radius = Some(r.read_u64()? as i64);
                }
                if has_x {
                    let v = r.read_i64()?;
                    modal.geometry_x = if modal.xy_relative {
                        modal.geometry_x.saturating_add(v)
                    } else {
                        v
                    };
                }
                if has_y {
                    let v = r.read_i64()?;
                    modal.geometry_y = if modal.xy_relative {
                        modal.geometry_y.saturating_add(v)
                    } else {
                        v
                    };
                }
                let rep = if has_rep {
                    Some(r.read_repetition(&mut modal)?)
                } else {
                    None
                };

                if let (Some(cell), Some(layer), Some(dt), Some(rad)) = (
                    current_cell.as_mut(),
                    modal.layer,
                    modal.datatype,
                    modal.circle_radius,
                ) {
                    let lk = LayerKey::new(layer, dt);
                    let ls = cell.layers.entry(lk).or_default();
                    let mut pts = Vec::with_capacity(32);
                    for_each_rep_offset(rep.as_ref(), |dx, dy| {
                        pts.clear();
                        let cx = (modal.geometry_x + dx) as f64;
                        let cy = (modal.geometry_y + dy) as f64;
                        let rf = rad as f64;
                        for k in 0..32 {
                            let ang = (f64::from(k) / 32.0) * std::f64::consts::TAU;
                            let x = (cx + rf * ang.cos())
                                .round()
                                .clamp(f64::from(i32::MIN), f64::from(i32::MAX))
                                as i32;
                            let y = (cy + rf * ang.sin())
                                .round()
                                .clamp(f64::from(i32::MIN), f64::from(i32::MAX))
                                as i32;
                            pts.push(PointI32::new(x, y));
                        }
                        push_polygon_or_rect(ls, &pts);
                    });
                }
            }
            28 => {
                // PROPERTY: bits 7..4=count, bit 3=U(reuse vals), bit 2=C(has name),
                // bit 1=N(1=ref_num, 0=n-string), bit 0=S(standard property)
                let info = r.read_u8()?;
                let val_count_nibble = (info >> 4) & 0x0F;
                let has_val_list = (info & 0x08) == 0;
                let has_name = (info & 0x04) != 0;
                let name_is_ref = (info & 0x02) != 0;
                if has_name {
                    if name_is_ref {
                        let _ = r.read_u64()?;
                    } else {
                        let _ = r.read_string()?;
                    }
                }
                if has_val_list {
                    let count = if val_count_nibble == 15 {
                        r.read_u64()?
                    } else {
                        u64::from(val_count_nibble)
                    };
                    for _ in 0..count {
                        r.skip_property_value()?;
                    }
                }
            }
            29 => {
                // PROPERTY reuse last property — 0 payload bytes!
            }
            30 => {
                // XNAME implicit
                let _attr = r.read_u64()?;
                let _s = r.read_bytes_string()?;
            }
            31 => {
                // XNAME explicit
                let _attr = r.read_u64()?;
                let _s = r.read_bytes_string()?;
                let _ref = r.read_u64()?;
            }
            32 => {
                // XELEMENT
                let _attr = r.read_u64()?;
                let _s = r.read_bytes_string()?;
            }
            33 => {
                // XGEOMETRY
                let info = r.read_u8()?;
                let has_x = (info & 0x10) != 0;
                let has_y = (info & 0x08) != 0;
                let has_rep = (info & 0x04) != 0;
                let has_dt = (info & 0x02) != 0;
                let has_layer = (info & 0x01) != 0;
                let _attr = r.read_u64()?;
                if has_layer {
                    modal.layer = Some(r.read_u64()? as u16);
                }
                if has_dt {
                    modal.datatype = Some(r.read_u64()? as u16);
                }
                let _data = r.read_bytes_string()?;
                if has_x {
                    let v = r.read_i64()?;
                    modal.geometry_x = if modal.xy_relative {
                        modal.geometry_x.saturating_add(v)
                    } else {
                        v
                    };
                }
                if has_y {
                    let v = r.read_i64()?;
                    modal.geometry_y = if modal.xy_relative {
                        modal.geometry_y.saturating_add(v)
                    } else {
                        v
                    };
                }
                if has_rep {
                    let _ = r.read_repetition(&mut modal)?;
                }
            }
            other => {
                return Err(r.err(format!("unexpected OASIS record id {other}")));
            }
        }
    }

    if let Some(last) = current_cell.take() {
        raw_cells.push(last);
    }

    // Resolve all cell names, build CellId table, resolve SREF/AREF targets & TEXTSTRING refs
    let resolve_cell_name = |t: &CellTarget| -> String {
        match t {
            CellTarget::Name(s) => s.clone(),
            CellTarget::Ref(id) => cellname_table
                .get(id)
                .cloned()
                .unwrap_or_else(|| format!("__OASIS_CELL_{id}")),
        }
    };

    let mut cells: Vec<ParsedCell> = Vec::with_capacity(raw_cells.len());
    let mut cell_by_name: BTreeMap<String, CellId> = BTreeMap::new();

    for rc in &raw_cells {
        let name = resolve_cell_name(&rc.name);
        let id = CellId(cells.len() as u32);
        cell_by_name.insert(name.clone(), id);
        cells.push(ParsedCell {
            id,
            name,
            ..ParsedCell::default()
        });
    }

    let get_or_create_placeholder =
        |name: String, cells: &mut Vec<ParsedCell>, map: &mut BTreeMap<String, CellId>| -> CellId {
            if let Some(&id) = map.get(&name) {
                return id;
            }
            let id = CellId(cells.len() as u32);
            let ph = ParsedCell {
                id,
                name: name.clone(),
                is_placeholder: true,
                ..ParsedCell::default()
            };
            cells.push(ph);
            map.insert(name, id);
            id
        };

    for (idx, rc) in raw_cells.into_iter().enumerate() {
        cells[idx].layers = rc.layers;
        for (lk, pos, txt_target) in rc.texts {
            let text = match txt_target {
                TextTarget::Literal(s) => s,
                TextTarget::Ref(id) => textstring_table.get(&id).cloned().unwrap_or_default(),
            };
            let ls = cells[idx].layers.entry(lk).or_default();
            ls.texts.push(TextRecord {
                position: pos,
                text,
                presentation: 0,
                strans: 0,
                mag: 1.0,
                angle_deg: 0.0,
            });
            ls.bbox = ls.bbox.union(RectI32::new(pos.x, pos.y, pos.x, pos.y));
        }
        for (target, tf) in rc.srefs {
            let target_name = resolve_cell_name(&target);
            let tid = get_or_create_placeholder(target_name, &mut cells, &mut cell_by_name);
            cells[idx].srefs.push(SrefRecord {
                target: tid,
                transform: tf,
            });
        }
        for (target, tf, cols, rows, col_vec, row_vec) in rc.arefs {
            let target_name = resolve_cell_name(&target);
            let tid = get_or_create_placeholder(target_name, &mut cells, &mut cell_by_name);
            cells[idx].arefs.push(ArefRecord {
                target: tid,
                transform: tf,
                cols,
                rows,
                col_vec,
                row_vec,
            });
        }
    }

    let decode_ms = t_decode.elapsed().as_secs_f64() * 1000.0;
    let t_hier = Instant::now();
    let top_cells = resolve_hierarchy_and_bboxes(&mut cells, limits)?;
    let layers = collect_library_layers(&cells);
    let hierarchy_ms = t_hier.elapsed().as_secs_f64() * 1000.0;

    Ok(ParsedLayout {
        lib_name: "OASIS".to_owned(),
        units,
        cells,
        cell_by_name,
        top_cells,
        layers,
        source_bytes: data.len() as u64,
        timings: ParseTimings {
            scan_ms,
            decode_ms,
            hierarchy_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
            chunks_processed: cblock_count.max(1),
        },
    })
}

/// Scans an OASIS file after the 13-byte magic header and inflates any `CBLOCK` (record 34)
/// chunks in parallel using pure-Rust `flate2::read::DeflateDecoder`!
fn expand_cblocks_parallel(data: &[u8], limits: &ResourceLimits) -> Result<(Vec<u8>, usize)> {
    // Fast scan to check if any CBLOCK exists at all.
    // Note: in OASIS, CBLOCKs (id 34) can appear anywhere between records. We scan record headers
    // carefully only when we detect CBLOCK, or simply walk record-by-record slicing raw spans vs CBLOCKs!
    enum Segment<'a> {
        Raw(&'a [u8]),
        Compressed {
            payload: &'a [u8],
            uncompressed_len: usize,
        },
    }

    let body = &data[OASIS_MAGIC.len()..];
    // Quick check: if byte 34 doesn't appear anywhere, zero work needed (just return body copy)!
    if !body.contains(&34u8) {
        return Ok((body.to_vec(), 0));
    }

    // Walk top-level OASIS records cleanly, splitting out CBLOCK payloads for parallel inflate!
    let mut r = OasisReader::new(body);
    let mut segments: Vec<Segment<'_>> = Vec::new();
    let mut raw_start = 0usize;
    let mut cblock_count = 0usize;
    let mut total_out_bytes = 0u64;
    let mut modal_dummy = ModalState::default();

    while !r.is_eof() {
        let rec_pos = r.pos;
        let rec_id = r.read_u8()?;
        if rec_id == 34 {
            // Flush preceding raw slice
            if rec_pos > raw_start {
                let slice = &body[raw_start..rec_pos];
                total_out_bytes = total_out_bytes.saturating_add(slice.len() as u64);
                segments.push(Segment::Raw(slice));
            }
            let comp_type = r.read_u64()?;
            if comp_type != 0 {
                return Err(r.err(format!("unsupported OASIS CBLOCK comp_type {comp_type}")));
            }
            let uncomp_len = r.read_u64()?;
            let comp_len = r.read_u64()?;
            total_out_bytes = total_out_bytes.saturating_add(uncomp_len);
            ResourceLimits::check_u64("max_file_bytes", total_out_bytes, limits.max_file_bytes)?;
            let payload = r.read_exact(comp_len as usize)?;
            segments.push(Segment::Compressed {
                payload,
                uncompressed_len: uncomp_len as usize,
            });
            cblock_count += 1;
            raw_start = r.pos;
            continue;
        }

        // Skip over non-CBLOCK record payload accurately so byte value 34 inside data isn't misread!
        match rec_id {
            0 | 15 | 16 | 29 => {}
            1 => {
                let _ = r.read_bytes_string()?;
                let _ = r.read_real()?;
                let offset_flag = r.read_u64()?;
                if offset_flag == 0 {
                    for _ in 0..12 {
                        let _ = r.read_u64()?;
                    }
                }
            }
            2 => {
                // END record terminates top-level stream (padded to 256 bytes)
                break;
            }
            3 | 5 | 7 | 9 | 14 => {
                let _ = r.read_bytes_string()?;
            }
            4 | 6 | 8 | 10 => {
                let _ = r.read_bytes_string()?;
                let _ = r.read_u64()?;
            }
            11 | 12 => {
                let _ = r.read_bytes_string()?;
                r.skip_interval()?;
                r.skip_interval()?;
            }
            13 => {
                let _ = r.read_u64()?;
            }
            17 | 18 => {
                let info = r.read_u8()?;
                if (info & 0x80) != 0 {
                    if (info & 0x40) != 0 {
                        let _ = r.read_u64()?;
                    } else {
                        let _ = r.read_bytes_string()?;
                    }
                }
                if rec_id == 18 {
                    if (info & 0x04) != 0 {
                        let _ = r.read_real()?;
                    }
                    if (info & 0x02) != 0 {
                        let _ = r.read_real()?;
                    }
                }
                if (info & 0x20) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x10) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x08) != 0 {
                    let _ = r.read_repetition(&mut modal_dummy)?;
                }
            }
            19 => {
                let info = r.read_u8()?;
                if (info & 0x40) != 0 {
                    if (info & 0x20) != 0 {
                        let _ = r.read_u64()?;
                    } else {
                        let _ = r.read_bytes_string()?;
                    }
                }
                if (info & 0x01) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x02) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x10) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x08) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x04) != 0 {
                    let _ = r.read_repetition(&mut modal_dummy)?;
                }
            }
            20 => {
                let info = r.read_u8()?;
                if (info & 0x01) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x02) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x40) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x20) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x10) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x08) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x04) != 0 {
                    let _ = r.read_repetition(&mut modal_dummy)?;
                }
            }
            21 => {
                let info = r.read_u8()?;
                if (info & 0x01) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x02) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x20) != 0 {
                    let _ = r.read_point_list(true, limits)?;
                }
                if (info & 0x10) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x08) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x04) != 0 {
                    let _ = r.read_repetition(&mut modal_dummy)?;
                }
            }
            22 => {
                let info = r.read_u8()?;
                if (info & 0x01) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x02) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x40) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x80) != 0 {
                    let scheme = r.read_u64()?;
                    if ((scheme >> 2) & 3) == 3 {
                        let _ = r.read_i64()?;
                    }
                    if (scheme & 3) == 3 {
                        let _ = r.read_i64()?;
                    }
                }
                if (info & 0x20) != 0 {
                    let _ = r.read_point_list(false, limits)?;
                }
                if (info & 0x10) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x08) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x04) != 0 {
                    let _ = r.read_repetition(&mut modal_dummy)?;
                }
            }
            23..=25 => {
                let info = r.read_u8()?;
                if (info & 0x01) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x02) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x40) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x20) != 0 {
                    let _ = r.read_u64()?;
                }
                if rec_id == 23 || rec_id == 24 {
                    let _ = r.read_i64()?;
                }
                if rec_id == 23 || rec_id == 25 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x10) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x08) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x04) != 0 {
                    let _ = r.read_repetition(&mut modal_dummy)?;
                }
            }
            26 => {
                let info = r.read_u8()?;
                if (info & 0x01) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x02) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x80) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x40) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x20) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x10) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x08) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x04) != 0 {
                    let _ = r.read_repetition(&mut modal_dummy)?;
                }
            }
            27 => {
                let info = r.read_u8()?;
                if (info & 0x01) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x02) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x20) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x10) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x08) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x04) != 0 {
                    let _ = r.read_repetition(&mut modal_dummy)?;
                }
            }
            28 => {
                let info = r.read_u8()?;
                let nibble = (info >> 4) & 0x0F;
                if (info & 0x04) != 0 {
                    if (info & 0x02) != 0 {
                        let _ = r.read_u64()?;
                    } else {
                        let _ = r.read_bytes_string()?;
                    }
                }
                if (info & 0x08) == 0 {
                    let count = if nibble == 15 {
                        r.read_u64()?
                    } else {
                        u64::from(nibble)
                    };
                    for _ in 0..count {
                        r.skip_property_value()?;
                    }
                }
            }
            30 | 32 => {
                let _ = r.read_u64()?;
                let _ = r.read_bytes_string()?;
            }
            31 => {
                let _ = r.read_u64()?;
                let _ = r.read_bytes_string()?;
                let _ = r.read_u64()?;
            }
            33 => {
                let info = r.read_u8()?;
                let _ = r.read_u64()?;
                if (info & 0x01) != 0 {
                    let _ = r.read_u64()?;
                }
                if (info & 0x02) != 0 {
                    let _ = r.read_u64()?;
                }
                let _ = r.read_bytes_string()?;
                if (info & 0x10) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x08) != 0 {
                    let _ = r.read_i64()?;
                }
                if (info & 0x04) != 0 {
                    let _ = r.read_repetition(&mut modal_dummy)?;
                }
            }
            other => {
                return Err(r.err(format!(
                    "unexpected OASIS record id {other} during CBLOCK scan"
                )));
            }
        }
    }

    if raw_start < r.pos {
        segments.push(Segment::Raw(&body[raw_start..r.pos]));
    }
    if cblock_count == 0 {
        return Ok((body.to_vec(), 0));
    }

    let inflate_seg = |seg: Segment<'_>| match seg {
        Segment::Raw(s) => Ok(s.to_vec()),
        Segment::Compressed {
            payload,
            uncompressed_len,
        } => {
            let dec = DeflateDecoder::new(payload);
            let mut buf = Vec::with_capacity(uncompressed_len);
            dec.take((uncompressed_len as u64).saturating_add(64))
                .read_to_end(&mut buf)
                .map_err(|e| LayoutError::InvalidOasisRecord {
                    offset: 0,
                    message: format!("OASIS CBLOCK deflate inflate failed: {e}"),
                })?;
            Ok(buf)
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let inflated: Vec<Vec<u8>> = segments
        .into_par_iter()
        .map(inflate_seg)
        .collect::<Result<Vec<_>>>()?;
    #[cfg(target_arch = "wasm32")]
    let inflated: Vec<Vec<u8>> = segments
        .into_iter()
        .map(inflate_seg)
        .collect::<Result<Vec<_>>>()?;

    let total: usize = inflated.iter().map(Vec::len).sum();
    let mut flat = Vec::with_capacity(total);
    for chunk in inflated {
        flat.extend_from_slice(&chunk);
    }
    Ok((flat, cblock_count))
}

#[derive(Debug, Clone)]
enum CellTarget {
    Name(String),
    Ref(u64),
}

#[derive(Debug, Clone)]
enum TextTarget {
    Literal(String),
    Ref(u64),
}

#[derive(Debug, Clone, Copy)]
enum PathExt {
    Flush,
    HalfWidth,
    Explicit(i64),
}

impl PathExt {
    fn resolve(self, half_width: i64) -> i32 {
        let v = match self {
            Self::Flush => 0,
            Self::HalfWidth => half_width,
            Self::Explicit(x) => x,
        };
        v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }
}

#[derive(Debug, Clone)]
enum Repetition {
    Grid2D {
        cols: u64,
        rows: u64,
        col_step: (i64, i64),
        row_step: (i64, i64),
    },
    Offsets(Vec<(i64, i64)>),
}

struct RawOasisCell {
    name: CellTarget,
    layers: BTreeMap<LayerKey, LayerShapes>,
    texts: Vec<(LayerKey, PointI32, TextTarget)>,
    srefs: Vec<(CellTarget, Affine2D)>,
    arefs: Vec<(CellTarget, Affine2D, u16, u16, PointI64, PointI64)>,
}

impl RawOasisCell {
    fn new(name: CellTarget) -> Self {
        Self {
            name,
            layers: BTreeMap::new(),
            texts: Vec::new(),
            srefs: Vec::new(),
            arefs: Vec::new(),
        }
    }
}

#[derive(Default)]
struct ModalState {
    xy_relative: bool,
    layer: Option<u16>,
    datatype: Option<u16>,
    text_layer: Option<u16>,
    text_type: Option<u16>,
    geometry_x: i64,
    geometry_y: i64,
    geometry_w: Option<i64>,
    geometry_h: Option<i64>,
    placement_x: i64,
    placement_y: i64,
    placement_cell: Option<CellTarget>,
    text_x: i64,
    text_y: i64,
    text_string: Option<TextTarget>,
    polygon_pts: Option<Vec<(i64, i64)>>,
    path_halfwidth: Option<i64>,
    path_start_ext: Option<PathExt>,
    path_end_ext: Option<PathExt>,
    path_pts: Option<Vec<(i64, i64)>>,
    ctrap_type: Option<u8>,
    circle_radius: Option<i64>,
    repetition: Option<Repetition>,
}

/// Maps OASIS regular placement repetitions directly to native unexpanded `AREF`!
fn emit_oasis_placement(
    cell: &mut RawOasisCell,
    target: CellTarget,
    tf: Affine2D,
    rep: Option<&Repetition>,
) {
    match rep {
        None => cell.srefs.push((target, tf)),
        Some(Repetition::Grid2D {
            cols,
            rows,
            col_step,
            row_step,
        }) if *cols <= u64::from(u16::MAX) && *rows <= u64::from(u16::MAX) => {
            let c = (*cols as u16).max(1);
            let r = (*rows as u16).max(1);
            let col_vec = PointI64::new(
                col_step.0.saturating_mul(i64::from(c)),
                col_step.1.saturating_mul(i64::from(c)),
            );
            let row_vec = PointI64::new(
                row_step.0.saturating_mul(i64::from(r)),
                row_step.1.saturating_mul(i64::from(r)),
            );
            cell.arefs.push((target, tf, c, r, col_vec, row_vec));
        }
        Some(other) => {
            for_each_rep_offset(Some(other), |dx, dy| {
                let inst_tf = Affine2D {
                    linear: tf.linear,
                    tx: tf.tx.saturating_add(dx),
                    ty: tf.ty.saturating_add(dy),
                };
                cell.srefs.push((target.clone(), inst_tf));
            });
        }
    }
}

fn for_each_rep_offset(rep: Option<&Repetition>, mut f: impl FnMut(i64, i64)) {
    match rep {
        None => f(0, 0),
        Some(Repetition::Grid2D {
            cols,
            rows,
            col_step,
            row_step,
        }) => {
            // Guard against hostile giant geometry-level repetition expansion
            let cap_c = (*cols).min(65_536);
            let cap_r = (*rows).min(65_536);
            for r in 0..cap_r {
                let ry = (r as i64).saturating_mul(row_step.1);
                let rx = (r as i64).saturating_mul(row_step.0);
                for c in 0..cap_c {
                    let dx = rx.saturating_add((c as i64).saturating_mul(col_step.0));
                    let dy = ry.saturating_add((c as i64).saturating_mul(col_step.1));
                    f(dx, dy);
                }
            }
        }
        Some(Repetition::Offsets(offs)) => {
            f(0, 0);
            for &(dx, dy) in offs {
                f(dx, dy);
            }
        }
    }
}

fn push_polygon_or_rect(ls: &mut LayerShapes, pts: &[PointI32]) {
    if pts.len() < 3 {
        return;
    }
    if pts.len() == 4 {
        let ring = [pts[0], pts[1], pts[2], pts[3], pts[0]];
        if let Some(rect) = detect_axis_aligned_rect(ring) {
            ls.rects.push(rect);
            ls.bbox = ls.bbox.union(rect);
            return;
        }
    }
    let vstart = ls.poly_vertices.len() as u32;
    let mut bb = RectI32::EMPTY;
    for &p in pts {
        bb = bb.union_point(p);
    }
    ls.poly_vertices.extend_from_slice(pts);
    ls.polys.push(PolygonRecord {
        vertex_start: vstart,
        vertex_len: pts.len() as u32,
        bbox: bb,
    });
    ls.bbox = ls.bbox.union(bb);
}

fn clamp_pt(x: i64, y: i64) -> PointI32 {
    PointI32::new(
        x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
    )
}

fn trapezoid_vertices(
    ox: i64,
    oy: i64,
    w: i64,
    h: i64,
    da: i64,
    db: i64,
    vertical: bool,
) -> Vec<PointI32> {
    let raw = if !vertical {
        [
            clamp_pt(ox + (-da).max(0), oy),
            clamp_pt(ox + w + (-db).min(0), oy),
            clamp_pt(ox + w + db.min(0), oy + h),
            clamp_pt(ox + da.max(0), oy + h),
        ]
    } else {
        [
            clamp_pt(ox, oy + (-da).max(0)),
            clamp_pt(ox + w, oy + da.max(0)),
            clamp_pt(ox + w, oy + h + db.min(0)),
            clamp_pt(ox, oy + h + (-db).min(0)),
        ]
    };
    dedup_ring(&raw)
}

fn ctrapezoid_vertices(ox: i64, oy: i64, w: i64, h: i64, ct: u8) -> Vec<PointI32> {
    // SEMI P39 Table 22: compact 45-degree / right-angle trapezoids 0..=25
    let raw: Vec<PointI32> = match ct {
        0 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w - h, oy + h),
            clamp_pt(ox, oy + h),
        ],
        1 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w - h, oy),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox, oy + h),
        ],
        2 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox + h, oy + h),
        ],
        3 => vec![
            clamp_pt(ox + h, oy),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox, oy + h),
        ],
        4 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w - h, oy + h),
            clamp_pt(ox + h, oy + h),
        ],
        5 => vec![
            clamp_pt(ox + h, oy),
            clamp_pt(ox + w - h, oy),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox, oy + h),
        ],
        6 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w - h, oy),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox + h, oy + h),
        ],
        7 => vec![
            clamp_pt(ox + h, oy),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w - h, oy + h),
            clamp_pt(ox, oy + h),
        ],
        8 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + h - w),
            clamp_pt(ox, oy + h),
        ],
        9 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy + w),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox, oy + h),
        ],
        10 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox, oy + h - w),
        ],
        11 => vec![
            clamp_pt(ox, oy + w),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox, oy + h),
        ],
        12 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy + w),
            clamp_pt(ox + w, oy + h - w),
            clamp_pt(ox, oy + h),
        ],
        13 => vec![
            clamp_pt(ox, oy + w),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox, oy + h - w),
        ],
        14 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy + w),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox, oy + h - w),
        ],
        15 => vec![
            clamp_pt(ox, oy + w),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + h - w),
            clamp_pt(ox, oy + h),
        ],
        16 => vec![clamp_pt(ox, oy), clamp_pt(ox + w, oy), clamp_pt(ox, oy + w)],
        17 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy + w),
            clamp_pt(ox, oy + w),
        ],
        18 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + w),
        ],
        19 => vec![
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + w),
            clamp_pt(ox, oy + w),
        ],
        20 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + 2 * h, oy),
            clamp_pt(ox + h, oy + h),
        ],
        21 => vec![
            clamp_pt(ox + h, oy),
            clamp_pt(ox + 2 * h, oy + h),
            clamp_pt(ox, oy + h),
        ],
        22 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy + w),
            clamp_pt(ox, oy + 2 * w),
        ],
        23 => vec![
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + 2 * w),
            clamp_pt(ox, oy + w),
        ],
        25 => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + w),
            clamp_pt(ox, oy + w),
        ],
        _ => vec![
            clamp_pt(ox, oy),
            clamp_pt(ox + w, oy),
            clamp_pt(ox + w, oy + h),
            clamp_pt(ox, oy + h),
        ],
    };
    dedup_ring(&raw)
}

fn dedup_ring(pts: &[PointI32]) -> Vec<PointI32> {
    let mut out: Vec<PointI32> = Vec::with_capacity(pts.len());
    for &p in pts {
        if out.last().copied() != Some(p) {
            out.push(p);
        }
    }
    if out.len() > 1 && out.first() == out.last() {
        out.pop();
    }
    out
}

struct OasisReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> OasisReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    const fn is_eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn err(&self, msg: String) -> LayoutError {
        LayoutError::InvalidOasisRecord {
            offset: self.pos as u64,
            message: format!("OASIS: {msg}"),
        }
    }

    fn read_u8(&mut self) -> Result<u8> {
        let b = *self
            .data
            .get(self.pos)
            .ok_or_else(|| self.err("unexpected EOF".to_owned()))?;
        self.pos += 1;
        Ok(b)
    }

    fn read_exact(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| self.err("length overflow".to_owned()))?;
        if end > self.data.len() {
            return Err(self.err(format!("unexpected EOF needing {n} bytes")));
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_u64(&mut self) -> Result<u64> {
        let mut val = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            if shift < 64 {
                val |= u64::from(b & 0x7F) << shift;
            }
            if (b & 0x80) == 0 {
                return Ok(val);
            }
            shift += 7;
            if shift > 70 {
                return Err(self.err("unsigned LEB128 overflow".to_owned()));
            }
        }
    }

    fn read_i64(&mut self) -> Result<i64> {
        let u = self.read_u64()?;
        let mag = (u >> 1) as i64;
        Ok(if (u & 1) != 0 { -mag } else { mag })
    }

    fn read_real(&mut self) -> Result<f64> {
        let tag = self.read_u64()?;
        match tag {
            0 => Ok(self.read_u64()? as f64),
            1 => Ok(-(self.read_u64()? as f64)),
            2 => {
                let d = self.read_u64()?;
                Ok(if d == 0 { 0.0 } else { 1.0 / (d as f64) })
            }
            3 => {
                let d = self.read_u64()?;
                Ok(if d == 0 { 0.0 } else { -1.0 / (d as f64) })
            }
            4 => {
                let n = self.read_u64()? as f64;
                let d = self.read_u64()? as f64;
                Ok(if d == 0.0 { 0.0 } else { n / d })
            }
            5 => {
                let n = self.read_u64()? as f64;
                let d = self.read_u64()? as f64;
                Ok(if d == 0.0 { 0.0 } else { -n / d })
            }
            6 => {
                let b = self.read_exact(4)?;
                Ok(f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]])))
            }
            7 => {
                let b = self.read_exact(8)?;
                Ok(f64::from_le_bytes([
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                ]))
            }
            other => Err(self.err(format!("invalid OASIS real type {other}"))),
        }
    }

    fn read_bytes_string(&mut self) -> Result<&'a [u8]> {
        let len = self.read_u64()? as usize;
        self.read_exact(len)
    }

    fn read_string(&mut self) -> Result<String> {
        let b = self.read_bytes_string()?;
        Ok(String::from_utf8_lossy(b).into_owned())
    }

    fn read_1delta(&mut self) -> Result<(i64, i64)> {
        let u = self.read_u64()?;
        let m = (u >> 2) as i64;
        Ok(match u & 3 {
            0 => (m, 0),
            1 => (0, m),
            2 => (-m, 0),
            _ => (0, -m),
        })
    }

    fn read_2delta(&mut self) -> Result<(i64, i64)> {
        let u = self.read_u64()?;
        let m = (u >> 3) as i64;
        Ok(dir8_delta((u & 7) as u8, m))
    }

    fn read_gdelta(&mut self) -> Result<(i64, i64)> {
        let u = self.read_u64()?;
        if (u & 1) == 0 {
            let dir = ((u >> 1) & 7) as u8;
            let m = (u >> 4) as i64;
            Ok(dir8_delta(dir, m))
        } else {
            let dx_mag = (u >> 2) as i64;
            let dx = if (u & 2) != 0 { -dx_mag } else { dx_mag };
            let dy = self.read_i64()?;
            Ok((dx, dy))
        }
    }

    fn read_point_list(
        &mut self,
        is_polygon: bool,
        limits: &ResourceLimits,
    ) -> Result<Vec<(i64, i64)>> {
        let kind = self.read_u64()?;
        let count = self.read_u64()?;
        ResourceLimits::check_u64(
            "max_vertices_per_shape",
            count,
            limits.max_vertices_per_shape as u64,
        )?;
        let n = count as usize;
        let mut pts = Vec::with_capacity(n + 2);
        let mut x = 0i64;
        let mut y = 0i64;
        pts.push((0, 0));

        match kind {
            0 | 1 => {
                // Manhattan alternating H/V (kind 0 starts H, kind 1 starts V)
                let mut horiz = kind == 0;
                for _ in 0..n {
                    let d = self.read_i64()?;
                    if horiz {
                        x = x.saturating_add(d);
                    } else {
                        y = y.saturating_add(d);
                    }
                    pts.push((x, y));
                    horiz = !horiz;
                }
                if is_polygon {
                    // Implicit closing orthogonal corner when returning to (0, 0)
                    if horiz {
                        // Next edge would be horizontal to x=0, then vertical to y=0
                        if x != 0 && y != 0 {
                            pts.push((0, y));
                        }
                    } else if x != 0 && y != 0 {
                        pts.push((x, 0));
                    }
                }
            }
            2 => {
                for _ in 0..n {
                    let (dx, dy) = self.read_1delta()?;
                    x = x.saturating_add(dx);
                    y = y.saturating_add(dy);
                    pts.push((x, y));
                }
            }
            3 => {
                for _ in 0..n {
                    let (dx, dy) = self.read_2delta()?;
                    x = x.saturating_add(dx);
                    y = y.saturating_add(dy);
                    pts.push((x, y));
                }
            }
            4 => {
                for _ in 0..n {
                    let (dx, dy) = self.read_gdelta()?;
                    x = x.saturating_add(dx);
                    y = y.saturating_add(dy);
                    pts.push((x, y));
                }
            }
            5 => {
                // Double-delta: each g-delta is relative to the previous delta!
                let mut px = 0i64;
                let mut py = 0i64;
                for _ in 0..n {
                    let (ddx, ddy) = self.read_gdelta()?;
                    px = px.saturating_add(ddx);
                    py = py.saturating_add(ddy);
                    x = x.saturating_add(px);
                    y = y.saturating_add(py);
                    pts.push((x, y));
                }
            }
            other => return Err(self.err(format!("invalid OASIS point-list type {other}"))),
        }

        if is_polygon && pts.len() > 1 && pts.first() == pts.last() {
            pts.pop();
        }
        Ok(pts)
    }

    fn read_repetition(&mut self, modal: &mut ModalState) -> Result<Repetition> {
        let kind = self.read_u64()?;
        let rep = match kind {
            0 => modal.repetition.clone().ok_or_else(|| {
                self.err("modal repetition type 0 without prior repetition".to_owned())
            })?,
            1 => {
                let x_dim = self.read_u64()?.saturating_add(2);
                let y_dim = self.read_u64()?.saturating_add(2);
                let x_sp = self.read_u64()? as i64;
                let y_sp = self.read_u64()? as i64;
                Repetition::Grid2D {
                    cols: x_dim,
                    rows: y_dim,
                    col_step: (x_sp, 0),
                    row_step: (0, y_sp),
                }
            }
            2 => {
                let x_dim = self.read_u64()?.saturating_add(2);
                let x_sp = self.read_u64()? as i64;
                Repetition::Grid2D {
                    cols: x_dim,
                    rows: 1,
                    col_step: (x_sp, 0),
                    row_step: (0, 0),
                }
            }
            3 => {
                let y_dim = self.read_u64()?.saturating_add(2);
                let y_sp = self.read_u64()? as i64;
                Repetition::Grid2D {
                    cols: 1,
                    rows: y_dim,
                    col_step: (0, 0),
                    row_step: (0, y_sp),
                }
            }
            4 | 5 => {
                let dim = self.read_u64()?.saturating_add(2);
                let grid = if kind == 5 {
                    self.read_u64()? as i64
                } else {
                    1
                };
                let count = dim.saturating_sub(1).min(1_000_000) as usize;
                let mut offs = Vec::with_capacity(count);
                let mut acc = 0i64;
                for _ in 0..count {
                    acc = acc.saturating_add((self.read_u64()? as i64).saturating_mul(grid));
                    offs.push((acc, 0));
                }
                Repetition::Offsets(offs)
            }
            6 | 7 => {
                let dim = self.read_u64()?.saturating_add(2);
                let grid = if kind == 7 {
                    self.read_u64()? as i64
                } else {
                    1
                };
                let count = dim.saturating_sub(1).min(1_000_000) as usize;
                let mut offs = Vec::with_capacity(count);
                let mut acc = 0i64;
                for _ in 0..count {
                    acc = acc.saturating_add((self.read_u64()? as i64).saturating_mul(grid));
                    offs.push((0, acc));
                }
                Repetition::Offsets(offs)
            }
            8 => {
                let n_dim = self.read_u64()?.saturating_add(2);
                let m_dim = self.read_u64()?.saturating_add(2);
                let n_disp = self.read_gdelta()?;
                let m_disp = self.read_gdelta()?;
                Repetition::Grid2D {
                    cols: n_dim,
                    rows: m_dim,
                    col_step: n_disp,
                    row_step: m_disp,
                }
            }
            9 => {
                let dim = self.read_u64()?.saturating_add(2);
                let disp = self.read_gdelta()?;
                Repetition::Grid2D {
                    cols: dim,
                    rows: 1,
                    col_step: disp,
                    row_step: (0, 0),
                }
            }
            10 | 11 => {
                let dim = self.read_u64()?.saturating_add(2);
                let grid = if kind == 11 {
                    self.read_u64()? as i64
                } else {
                    1
                };
                let count = dim.saturating_sub(1).min(1_000_000) as usize;
                let mut offs = Vec::with_capacity(count);
                let mut ax = 0i64;
                let mut ay = 0i64;
                for _ in 0..count {
                    let (dx, dy) = self.read_gdelta()?;
                    ax = ax.saturating_add(dx.saturating_mul(grid));
                    ay = ay.saturating_add(dy.saturating_mul(grid));
                    offs.push((ax, ay));
                }
                Repetition::Offsets(offs)
            }
            other => return Err(self.err(format!("invalid OASIS repetition type {other}"))),
        };
        modal.repetition = Some(rep.clone());
        Ok(rep)
    }

    fn skip_interval(&mut self) -> Result<()> {
        match self.read_u64()? {
            0 => Ok(()),
            1..=3 => {
                let _ = self.read_u64()?;
                Ok(())
            }
            4 => {
                let _ = self.read_u64()?;
                let _ = self.read_u64()?;
                Ok(())
            }
            other => Err(self.err(format!("invalid OASIS interval type {other}"))),
        }
    }

    fn skip_property_value(&mut self) -> Result<()> {
        match self.read_u64()? {
            0..=7 => {
                // Real type 0..7 is encoded directly as property value type 0..7!
                self.pos = self.pos.saturating_sub(1);
                let _ = self.read_real()?;
                Ok(())
            }
            8 => {
                let _ = self.read_u64()?;
                Ok(())
            }
            9 => {
                let _ = self.read_i64()?;
                Ok(())
            }
            10..=12 => {
                let _ = self.read_bytes_string()?;
                Ok(())
            }
            13..=15 => {
                let _ = self.read_u64()?;
                Ok(())
            }
            other => Err(self.err(format!("invalid OASIS property value type {other}"))),
        }
    }
}

#[inline]
const fn dir8_delta(dir: u8, m: i64) -> (i64, i64) {
    match dir {
        0 => (m, 0),
        1 => (0, m),
        2 => (-m, 0),
        3 => (0, -m),
        4 => (m, m),
        5 => (-m, m),
        6 => (-m, -m),
        _ => (m, -m),
    }
}
