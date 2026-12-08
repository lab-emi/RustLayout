//! Phase 1 parallel thread-local arena GDSII decoder and low-peak-RAM layer merger.

use std::collections::{BTreeMap, HashMap};
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
use std::io::Read;
use std::ops::Range;
use std::path::Path;

use flate2::read::GzDecoder;
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use rustlayout_core::{
    Affine2D, LayerKey, LayoutError, Linear2D, PointI32, PointI64, RectI32, ResourceLimits, Result,
    TransformD4, decode_ibm_real8,
};
use web_time::Instant;

use crate::geometry::{detect_axis_aligned_rect, path_bbox};
use crate::hierarchy::{collect_library_layers, resolve_hierarchy_and_bboxes};
#[cfg(not(target_arch = "wasm32"))]
use crate::mmap::map_readonly_file;
use crate::model::{
    ArefRecord, CellId, LayerShapes, ParseTimings, ParsedCell, ParsedLayout, PathRecord,
    PolygonRecord, PropertyRecord, SrefRecord, TextRecord,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::scanner::scan_gds_file_streaming;
use crate::scanner::{ScanIndex, decode_gds_string, is_canonical_rect64, op, scan_gds_structure};

/// File size threshold (`32 MiB`) above which Unix builds stream via `pread` instead of mapping
/// the whole file into process RSS.
#[cfg(not(target_arch = "wasm32"))]
const STREAMING_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

/// Parses a GDSII file from disk using two-phase parallel decoding.
///
/// Small files (`< 32 MiB`) use zero-copy read-only `mmap`; multi-GB files on Unix use
/// `4 MiB` sequential scanning + parallel `pread` chunk buffers so the OS page cache serves data
/// at full NVMe/RAM speed without inflating process RSS with the raw GDSII file!
///
/// # Errors
/// Returns a structured [`LayoutError`] on I/O, malformed syntax, cycle, or resource-cap failures.
#[cfg(not(target_arch = "wasm32"))]
pub fn parse_gds_file(path: &Path, limits: &ResourceLimits) -> Result<ParsedLayout> {
    let mut file = File::open(path).map_err(|err| LayoutError::io(path, err))?;
    let meta = file.metadata().map_err(|err| LayoutError::io(path, err))?;
    let file_len = meta.len();
    ResourceLimits::check_u64("max_file_bytes", file_len, limits.max_file_bytes)?;

    // Peek magic bytes for transparent gzip (.gds.gz / .oas.gz) and SEMI P39 OASIS (.oas) dispatch!
    let mut magic = [0u8; 16];
    let n_read = file
        .read(&mut magic)
        .map_err(|err| LayoutError::io(path, err))?;
    if n_read >= 2 && magic[0] == 0x1F && magic[1] == 0x8B {
        let reopened = File::open(path).map_err(|err| LayoutError::io(path, err))?;
        return parse_gzip_stream(reopened, path, limits);
    }
    if n_read >= crate::oasis::OASIS_MAGIC.len() && crate::oasis::is_oasis_bytes(&magic[..n_read]) {
        return crate::oasis::parse_oasis_file(path, limits);
    }

    #[cfg(unix)]
    if file_len >= STREAMING_THRESHOLD_BYTES {
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(0))
            .map_err(|err| LayoutError::io(path, err))?;
        return parse_gds_file_paged(&mut file, path, file_len, limits);
    }

    let mmap = map_readonly_file(path, limits)?;
    parse_gds_bytes(&mmap, limits)
}

fn parse_gzip_stream(
    reader: impl Read,
    path: &Path,
    limits: &ResourceLimits,
) -> Result<ParsedLayout> {
    let dec = GzDecoder::new(reader);
    let cap = limits.max_file_bytes.saturating_add(1);
    let mut decompressed = Vec::new();
    dec.take(cap)
        .read_to_end(&mut decompressed)
        .map_err(|err| LayoutError::io(path, err))?;
    ResourceLimits::check_u64(
        "max_file_bytes",
        decompressed.len() as u64,
        limits.max_file_bytes,
    )?;
    parse_gds_bytes(&decompressed, limits)
}

#[cfg(unix)]
fn parse_gds_file_paged(
    file: &mut File,
    path: &Path,
    file_len: u64,
    limits: &ResourceLimits,
) -> Result<ParsedLayout> {
    use std::os::unix::fs::FileExt;

    let t_total = Instant::now();
    let t_scan = Instant::now();
    let scan = scan_gds_file_streaming(file, file_len, limits)?;
    let scan_ms = t_scan.elapsed().as_secs_f64() * 1000.0;

    let t_decode = Instant::now();
    let tasks = collect_chunk_tasks(&scan);
    let chunks_processed = tasks.len();

    let decoded_chunks: Vec<(usize, DecodedChunk)> = tasks
        .into_par_iter()
        .map_init(
            || Vec::<u8>::with_capacity(8 * 1024 * 1024 + 4096),
            |buf, (cell_idx, range)| {
                let len = range.end - range.start;
                buf.resize(len, 0);
                file.read_exact_at(buf, range.start as u64)
                    .map_err(|err| LayoutError::io(path, err))?;
                let chunk = decode_chunk(buf, 0..len, range.start as u64, limits)?;
                Ok((cell_idx, chunk))
            },
        )
        .collect::<Result<Vec<_>>>()?;

    finish_parsed_layout(
        scan,
        decoded_chunks,
        file_len,
        limits,
        t_total,
        t_decode,
        scan_ms,
        chunks_processed,
    )
}

/// Parses a GDSII stream from an in-memory byte slice using two-phase parallel decoding.
///
/// # Errors
/// Returns a structured [`LayoutError`] on malformed syntax, cyclic hierarchy, or resource-cap failures.
pub fn parse_gds_bytes(data: &[u8], limits: &ResourceLimits) -> Result<ParsedLayout> {
    if data.len() >= 2 && data[0] == 0x1F && data[1] == 0x8B {
        return parse_gzip_stream(data, Path::new("<memory.gz>"), limits);
    }
    if crate::oasis::is_oasis_bytes(data) {
        return crate::oasis::parse_oasis_bytes(data, limits);
    }

    let t_total = Instant::now();

    let t_scan = Instant::now();
    let scan = scan_gds_structure(data, limits)?;
    let scan_ms = t_scan.elapsed().as_secs_f64() * 1000.0;

    let t_decode = Instant::now();
    let tasks = collect_chunk_tasks(&scan);
    let chunks_processed = tasks.len();

    #[cfg(not(target_arch = "wasm32"))]
    let decoded_chunks: Vec<(usize, DecodedChunk)> = tasks
        .into_par_iter()
        .map(|(cell_idx, range)| {
            let chunk = decode_chunk(data, range, 0, limits)?;
            Ok((cell_idx, chunk))
        })
        .collect::<Result<Vec<_>>>()?;
    #[cfg(target_arch = "wasm32")]
    let decoded_chunks: Vec<(usize, DecodedChunk)> = tasks
        .into_iter()
        .map(|(cell_idx, range)| {
            let chunk = decode_chunk(data, range, 0, limits)?;
            Ok((cell_idx, chunk))
        })
        .collect::<Result<Vec<_>>>()?;

    finish_parsed_layout(
        scan,
        decoded_chunks,
        data.len() as u64,
        limits,
        t_total,
        t_decode,
        scan_ms,
        chunks_processed,
    )
}

fn collect_chunk_tasks(scan: &ScanIndex) -> Vec<(usize, Range<usize>)> {
    let mut tasks: Vec<(usize, Range<usize>)> = Vec::with_capacity(scan.total_chunks);
    for (cell_idx, span) in scan.structures.iter().enumerate() {
        for range in &span.chunks {
            tasks.push((cell_idx, range.clone()));
        }
    }
    tasks
}

fn finish_parsed_layout(
    scan: ScanIndex,
    decoded_chunks: Vec<(usize, DecodedChunk)>,
    source_bytes: u64,
    limits: &ResourceLimits,
    t_total: Instant,
    t_decode: Instant,
    scan_ms: f64,
    chunks_processed: usize,
) -> Result<ParsedLayout> {
    let num_defined_cells = scan.structures.len();
    let mut cell_chunks: Vec<Vec<DecodedChunk>> =
        (0..num_defined_cells).map(|_| Vec::new()).collect();
    for (cell_idx, chunk) in decoded_chunks {
        cell_chunks[cell_idx].push(chunk);
    }

    let mut cell_by_name: BTreeMap<String, CellId> = BTreeMap::new();
    let mut cell_names: Vec<String> = Vec::with_capacity(num_defined_cells);
    for (idx, span) in scan.structures.into_iter().enumerate() {
        cell_by_name
            .entry(span.name.clone())
            .or_insert(CellId(idx as u32));
        cell_names.push(span.name);
    }

    let mut raw_refs: Vec<(Vec<RawSref>, Vec<RawAref>)> = Vec::with_capacity(num_defined_cells);
    let mut cells: Vec<ParsedCell> = Vec::with_capacity(num_defined_cells);

    for (idx, (name, mut chunks)) in cell_names.into_iter().zip(cell_chunks).enumerate() {
        let mut cell = ParsedCell {
            id: CellId(idx as u32),
            name,
            ..ParsedCell::default()
        };

        let (srefs, arefs) = if chunks.is_empty() {
            (Vec::new(), Vec::new())
        } else if chunks.len() == 1 {
            let single = chunks.pop().expect("len == 1");
            for (k, ls) in single.layers {
                cell.layers.insert(k, ls);
            }
            (single.srefs, single.arefs)
        } else {
            merge_multi_chunk_cell(&mut chunks, &mut cell, limits)?
        };

        let cell_shapes: u64 = cell.layers.values().map(LayerShapes::total_shapes).sum();
        ResourceLimits::check_u64(
            "max_shapes_per_cell",
            cell_shapes,
            limits.max_shapes_per_cell as u64,
        )?;

        cells.push(cell);
        raw_refs.push((srefs, arefs));
    }

    let decode_ms = t_decode.elapsed().as_secs_f64() * 1000.0;

    let t_hier = Instant::now();
    for (cell_idx, (srefs, arefs)) in raw_refs.into_iter().enumerate() {
        let mut resolved_srefs = Vec::with_capacity(srefs.len());
        for s in srefs {
            let target = resolve_or_create_cell(&s.sname, &mut cells, &mut cell_by_name, limits)?;
            resolved_srefs.push(SrefRecord {
                target,
                transform: s.transform,
            });
        }
        let mut resolved_arefs = Vec::with_capacity(arefs.len());
        for a in arefs {
            let target = resolve_or_create_cell(&a.sname, &mut cells, &mut cell_by_name, limits)?;
            resolved_arefs.push(ArefRecord {
                target,
                transform: a.transform,
                cols: a.cols,
                rows: a.rows,
                col_vec: a.col_vec,
                row_vec: a.row_vec,
            });
        }
        cells[cell_idx].srefs = resolved_srefs;
        cells[cell_idx].arefs = resolved_arefs;
    }

    let top_cells = resolve_hierarchy_and_bboxes(&mut cells, limits)?;
    let layers = collect_library_layers(&cells);
    let hierarchy_ms = t_hier.elapsed().as_secs_f64() * 1000.0;
    let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    Ok(ParsedLayout {
        lib_name: scan.lib_name,
        units: scan.units,
        cells,
        cell_by_name,
        top_cells,
        layers,
        source_bytes,
        timings: ParseTimings {
            scan_ms,
            decode_ms,
            hierarchy_ms,
            total_ms,
            chunks_processed,
        },
    })
}

fn resolve_or_create_cell(
    sname: &str,
    cells: &mut Vec<ParsedCell>,
    cell_by_name: &mut BTreeMap<String, CellId>,
    limits: &ResourceLimits,
) -> Result<CellId> {
    if let Some(&id) = cell_by_name.get(sname) {
        return Ok(id);
    }
    ResourceLimits::check_u64(
        "max_cells",
        (cells.len() + 1) as u64,
        limits.max_cells as u64,
    )?;
    let id = CellId(cells.len() as u32);
    cell_by_name.insert(sname.to_owned(), id);
    cells.push(ParsedCell {
        id,
        name: sname.to_owned(),
        is_placeholder: true,
        ..ParsedCell::default()
    });
    Ok(id)
}

#[derive(Debug)]
struct RawSref {
    sname: String,
    transform: Affine2D,
}

#[derive(Debug)]
struct RawAref {
    sname: String,
    transform: Affine2D,
    cols: u16,
    rows: u16,
    col_vec: PointI64,
    row_vec: PointI64,
}

#[derive(Debug, Default)]
struct DecodedChunk {
    layers: HashMap<LayerKey, LayerShapes>,
    srefs: Vec<RawSref>,
    arefs: Vec<RawAref>,
}

/// Merges multiple decoded chunks of a giant cell one layer at a time, immediately dropping each
/// chunk's layer buffers so peak RSS stays tightly bounded.
fn merge_multi_chunk_cell(
    chunks: &mut [DecodedChunk],
    cell: &mut ParsedCell,
    limits: &ResourceLimits,
) -> Result<(Vec<RawSref>, Vec<RawAref>)> {
    let mut keys: Vec<LayerKey> = Vec::new();
    for ch in chunks.iter() {
        for &k in ch.layers.keys() {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
    }
    keys.sort_unstable();

    for key in keys {
        let mut parts: Vec<LayerShapes> = Vec::with_capacity(chunks.len());
        let mut total_rects = 0usize;
        let mut total_polys = 0usize;
        let mut total_poly_verts = 0usize;
        let mut total_paths = 0usize;
        let mut total_path_verts = 0usize;
        let mut total_texts = 0usize;
        let mut total_nodes = 0u64;
        let mut merged_bbox = RectI32::EMPTY;

        for ch in chunks.iter_mut() {
            if let Some(ls) = ch.layers.remove(&key) {
                total_rects += ls.rects.len();
                total_polys += ls.polys.len();
                total_poly_verts += ls.poly_vertices.len();
                total_paths += ls.paths.len();
                total_path_verts += ls.path_vertices.len();
                total_texts += ls.texts.len();
                total_nodes += ls.node_count;
                merged_bbox = merged_bbox.union(ls.bbox);
                parts.push(ls);
            }
        }

        ResourceLimits::check_u64(
            "max_shapes_per_cell",
            (total_rects + total_polys + total_paths + total_texts) as u64,
            limits.max_shapes_per_cell as u64,
        )?;

        let mut merged = LayerShapes {
            rects: Vec::with_capacity(total_rects),
            polys: Vec::with_capacity(total_polys),
            poly_vertices: Vec::with_capacity(total_poly_verts),
            paths: Vec::with_capacity(total_paths),
            path_vertices: Vec::with_capacity(total_path_verts),
            texts: Vec::with_capacity(total_texts),
            node_count: total_nodes,
            properties: Vec::new(),
            bbox: merged_bbox,
        };

        if total_rects >= 262_144 {
            merged.rects.resize(total_rects, RectI32::EMPTY);
            let mut offsets = Vec::with_capacity(parts.len());
            let mut acc = 0usize;
            for p in &parts {
                offsets.push((acc, p.rects.len()));
                acc += p.rects.len();
            }
            let mut remaining = merged.rects.as_mut_slice();
            let mut dst_slices: Vec<&mut [RectI32]> = Vec::with_capacity(parts.len());
            for &(_, len) in &offsets {
                let (head, tail) = remaining.split_at_mut(len);
                dst_slices.push(head);
                remaining = tail;
            }
            #[cfg(not(target_arch = "wasm32"))]
            dst_slices
                .into_par_iter()
                .zip(parts.par_iter_mut())
                .for_each(|(dst, part)| {
                    dst.copy_from_slice(&part.rects);
                    part.rects = Vec::new();
                });
            #[cfg(target_arch = "wasm32")]
            dst_slices
                .into_iter()
                .zip(parts.iter_mut())
                .for_each(|(dst, part)| {
                    dst.copy_from_slice(&part.rects);
                    part.rects = Vec::new();
                });
        }

        for mut part in parts {
            if !part.rects.is_empty() {
                merged.rects.extend_from_slice(&part.rects);
                part.rects = Vec::new();
            }
            if !part.polys.is_empty() {
                let v_base = merged.poly_vertices.len() as u32;
                merged.poly_vertices.extend_from_slice(&part.poly_vertices);
                for mut poly in part.polys {
                    poly.vertex_start += v_base;
                    merged.polys.push(poly);
                }
            }
            if !part.paths.is_empty() {
                let v_base = merged.path_vertices.len() as u32;
                merged.path_vertices.extend_from_slice(&part.path_vertices);
                for mut path in part.paths {
                    path.vertex_start += v_base;
                    merged.paths.push(path);
                }
            }
            if !part.texts.is_empty() {
                merged.texts.extend(part.texts);
            }
            if !part.properties.is_empty() {
                merged.properties.extend(part.properties);
            }
        }

        cell.layers.insert(key, merged);
    }

    let total_srefs: usize = chunks.iter().map(|c| c.srefs.len()).sum();
    let total_arefs: usize = chunks.iter().map(|c| c.arefs.len()).sum();
    let mut srefs = Vec::with_capacity(total_srefs);
    let mut arefs = Vec::with_capacity(total_arefs);
    for ch in chunks.iter_mut() {
        srefs.append(&mut ch.srefs);
        arefs.append(&mut ch.arefs);
    }
    Ok((srefs, arefs))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ElemKind {
    None,
    Boundary,
    Path,
    Sref,
    Aref,
    Text,
    Node,
    Box,
}

/// Decodes a single verified `ENDEL`-aligned byte range inside a GDSII structure.
fn decode_chunk(
    data: &[u8],
    range: Range<usize>,
    base_offset: u64,
    limits: &ResourceLimits,
) -> Result<DecodedChunk> {
    let mut out = DecodedChunk::default();

    let mut kind = ElemKind::None;
    let mut layer: u16 = 0;
    let mut datatype: u16 = 0;
    let mut width: i32 = 0;
    let mut pathtype: u8 = 0;
    let mut bgnextn: i32 = 0;
    let mut endextn: i32 = 0;
    let mut presentation: u16 = 0;
    let mut strans: u16 = 0;
    let mut mag = IBM_ONE;
    let mut angle = [0; 8];
    let mut cols: u16 = 1;
    let mut rows: u16 = 1;
    let mut sname = String::new();
    let mut text_str = String::new();
    let mut cur_prop_attr: Option<u16> = None;
    let mut cur_props: Vec<PropertyRecord> = Vec::new();
    let mut xy_scratch: Vec<PointI32> = Vec::with_capacity(64);
    let mut fast_rect: Option<RectI32> = None;

    let mut pos = range.start;
    let end = range.end;

    while pos < end {
        // Ultra-fast straight-line path for canonical 64-byte axis-aligned BOUNDARY rects
        // (avoids 5x opcode match dispatch per rectangle!).
        if kind == ElemKind::None && pos + 64 <= end && is_canonical_rect64(&data[pos..]) {
            let pts = [
                read_pt(data, pos + 20),
                read_pt(data, pos + 28),
                read_pt(data, pos + 36),
                read_pt(data, pos + 44),
                read_pt(data, pos + 52),
            ];
            if let Some(r) = detect_axis_aligned_rect(pts) {
                let l = u16::from_be_bytes([data[pos + 8], data[pos + 9]]);
                let dt = u16::from_be_bytes([data[pos + 14], data[pos + 15]]);
                let entry = out.layers.entry(LayerKey::new(l, dt)).or_default();
                entry.rects.push(r);
                entry.bbox = entry.bbox.union(r);
                pos += 64;
                continue;
            }
        }

        let rec_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        let opcode = u16::from_be_bytes([data[pos + 2], data[pos + 3]]);
        let payload = &data[pos + 4..pos + rec_len];
        let rec_offset = base_offset + pos as u64;
        pos += rec_len;

        match opcode {
            op::BOUNDARY => {
                kind = ElemKind::Boundary;
                layer = 0;
                datatype = 0;
                xy_scratch.clear();
                fast_rect = None;
                cur_props.clear();
                cur_prop_attr = None;
            }
            op::BOX => {
                kind = ElemKind::Box;
                layer = 0;
                datatype = 0;
                xy_scratch.clear();
                fast_rect = None;
                cur_props.clear();
                cur_prop_attr = None;
            }
            op::PATH => {
                kind = ElemKind::Path;
                layer = 0;
                datatype = 0;
                width = 0;
                pathtype = 0;
                bgnextn = 0;
                endextn = 0;
                xy_scratch.clear();
                fast_rect = None;
                cur_props.clear();
                cur_prop_attr = None;
            }
            op::SREF => {
                kind = ElemKind::Sref;
                strans = 0;
                mag = IBM_ONE;
                angle = [0; 8];
                sname.clear();
                xy_scratch.clear();
                cur_props.clear();
                cur_prop_attr = None;
            }
            op::AREF => {
                kind = ElemKind::Aref;
                strans = 0;
                mag = IBM_ONE;
                angle = [0; 8];
                cols = 1;
                rows = 1;
                sname.clear();
                xy_scratch.clear();
                cur_props.clear();
                cur_prop_attr = None;
            }
            op::TEXT => {
                kind = ElemKind::Text;
                layer = 0;
                datatype = 0;
                presentation = 0;
                strans = 0;
                mag = IBM_ONE;
                angle = [0; 8];
                text_str.clear();
                xy_scratch.clear();
                cur_props.clear();
                cur_prop_attr = None;
            }
            op::NODE => {
                kind = ElemKind::Node;
                layer = 0;
                datatype = 0;
                xy_scratch.clear();
                cur_props.clear();
                cur_prop_attr = None;
            }
            op::LAYER => {
                if payload.len() != 2 {
                    return Err(bad_len(rec_offset, "LAYER", 2, payload.len()));
                }
                layer = u16::from_be_bytes([payload[0], payload[1]]);
            }
            op::DATATYPE | op::TEXTTYPE | op::BOXTYPE | op::NODETYPE => {
                if payload.len() != 2 {
                    return Err(bad_len(rec_offset, "DATATYPE", 2, payload.len()));
                }
                datatype = u16::from_be_bytes([payload[0], payload[1]]);
            }
            op::WIDTH => {
                if payload.len() != 4 {
                    return Err(bad_len(rec_offset, "WIDTH", 4, payload.len()));
                }
                width = i32::from_be_bytes(payload.try_into().expect("4 bytes"));
            }
            op::PATHTYPE => {
                if payload.len() != 2 {
                    return Err(bad_len(rec_offset, "PATHTYPE", 2, payload.len()));
                }
                pathtype =
                    u8::try_from(u16::from_be_bytes([payload[0], payload[1]])).unwrap_or(u8::MAX);
            }
            op::BGNEXTN => {
                if payload.len() != 4 {
                    return Err(bad_len(rec_offset, "BGNEXTN", 4, payload.len()));
                }
                bgnextn = i32::from_be_bytes(payload.try_into().expect("4 bytes"));
            }
            op::ENDEXTN => {
                if payload.len() != 4 {
                    return Err(bad_len(rec_offset, "ENDEXTN", 4, payload.len()));
                }
                endextn = i32::from_be_bytes(payload.try_into().expect("4 bytes"));
            }
            op::PRESENTATION => {
                if payload.len() != 2 {
                    return Err(bad_len(rec_offset, "PRESENTATION", 2, payload.len()));
                }
                presentation = u16::from_be_bytes([payload[0], payload[1]]);
            }
            op::STRANS => {
                if payload.len() != 2 {
                    return Err(bad_len(rec_offset, "STRANS", 2, payload.len()));
                }
                strans = u16::from_be_bytes([payload[0], payload[1]]);
            }
            op::MAG => {
                if payload.len() != 8 {
                    return Err(bad_len(rec_offset, "MAG", 8, payload.len()));
                }
                mag = payload.try_into().expect("8 bytes");
            }
            op::ANGLE => {
                if payload.len() != 8 {
                    return Err(bad_len(rec_offset, "ANGLE", 8, payload.len()));
                }
                angle = payload.try_into().expect("8 bytes");
            }
            op::COLROW => {
                if payload.len() != 4 {
                    return Err(bad_len(rec_offset, "COLROW", 4, payload.len()));
                }
                let raw_cols = i16::from_be_bytes([payload[0], payload[1]]);
                let raw_rows = i16::from_be_bytes([payload[2], payload[3]]);
                if raw_cols <= 0 || raw_rows <= 0 {
                    return Err(LayoutError::InvalidGdsRecord {
                        offset: rec_offset,
                        message: format!("invalid AREF COLROW ({raw_cols}, {raw_rows})"),
                    });
                }
                cols = raw_cols as u16;
                rows = raw_rows as u16;
                ResourceLimits::check_u64(
                    "max_aref_dim",
                    u64::from(cols.max(rows)),
                    u64::from(limits.max_aref_dim),
                )?;
            }
            op::SNAME => {
                sname = decode_gds_string(payload);
            }
            op::STRING => {
                text_str = decode_gds_string(payload);
            }
            op::PROPATTR => {
                if payload.len() != 2 {
                    return Err(bad_len(rec_offset, "PROPATTR", 2, payload.len()));
                }
                cur_prop_attr = Some(u16::from_be_bytes([payload[0], payload[1]]));
            }
            op::PROPVALUE => {
                if let Some(attr) = cur_prop_attr.take() {
                    cur_props.push(PropertyRecord {
                        attr,
                        value: decode_gds_string(payload),
                    });
                }
            }
            op::XY => {
                if (payload.len() & 7) != 0 {
                    return Err(LayoutError::InvalidGdsRecord {
                        offset: rec_offset,
                        message: format!(
                            "XY payload length {} is not a multiple of 8 bytes",
                            payload.len()
                        ),
                    });
                }
                if matches!(kind, ElemKind::Boundary | ElemKind::Box)
                    && xy_scratch.is_empty()
                    && fast_rect.is_none()
                    && payload.len() == 40
                {
                    let pts = [
                        read_pt(payload, 0),
                        read_pt(payload, 8),
                        read_pt(payload, 16),
                        read_pt(payload, 24),
                        read_pt(payload, 32),
                    ];
                    if let Some(r) = detect_axis_aligned_rect(pts) {
                        fast_rect = Some(r);
                        continue;
                    }
                    xy_scratch.extend_from_slice(&pts);
                    continue;
                }

                if let Some(r) = fast_rect.take() {
                    xy_scratch.extend_from_slice(&[
                        PointI32::new(r.min_x, r.min_y),
                        PointI32::new(r.max_x, r.min_y),
                        PointI32::new(r.max_x, r.max_y),
                        PointI32::new(r.min_x, r.max_y),
                        PointI32::new(r.min_x, r.min_y),
                    ]);
                }

                let n_pts = payload.len() / 8;
                ResourceLimits::check_u64(
                    "max_vertices_per_shape",
                    (xy_scratch.len() + n_pts) as u64,
                    limits.max_vertices_per_shape as u64,
                )?;
                xy_scratch.reserve(n_pts);
                for chunk8 in payload.as_chunks::<8>().0 {
                    let x = i32::from_be_bytes([chunk8[0], chunk8[1], chunk8[2], chunk8[3]]);
                    let y = i32::from_be_bytes([chunk8[4], chunk8[5], chunk8[6], chunk8[7]]);
                    xy_scratch.push(PointI32::new(x, y));
                }
            }
            op::ENDEL => {
                match kind {
                    ElemKind::Boundary | ElemKind::Box => {
                        let key = LayerKey::new(layer, datatype);
                        let entry = out.layers.entry(key).or_default();
                        if let Some(r) = fast_rect.take() {
                            let idx = entry.rects.len() as u32;
                            entry.rects.push(r);
                            entry.bbox = entry.bbox.union(r);
                            for prop in cur_props.drain(..) {
                                entry.properties.push((idx, prop));
                            }
                        } else if xy_scratch.len() >= 3 {
                            if xy_scratch.len() > 3 && xy_scratch.first() == xy_scratch.last() {
                                xy_scratch.pop();
                            }
                            if xy_scratch.len() == 4 {
                                let pts = [
                                    xy_scratch[0],
                                    xy_scratch[1],
                                    xy_scratch[2],
                                    xy_scratch[3],
                                    xy_scratch[0],
                                ];
                                if let Some(r) = detect_axis_aligned_rect(pts) {
                                    let idx = entry.rects.len() as u32;
                                    entry.rects.push(r);
                                    entry.bbox = entry.bbox.union(r);
                                    for prop in cur_props.drain(..) {
                                        entry.properties.push((idx, prop));
                                    }
                                    kind = ElemKind::None;
                                    continue;
                                }
                            }
                            let v_start = entry.poly_vertices.len() as u32;
                            let mut pb = RectI32::EMPTY;
                            for &pt in &xy_scratch {
                                pb = pb.union_point(pt);
                            }
                            entry.poly_vertices.extend_from_slice(&xy_scratch);
                            let idx = entry.polys.len() as u32;
                            entry.polys.push(PolygonRecord {
                                vertex_start: v_start,
                                vertex_len: xy_scratch.len() as u32,
                                bbox: pb,
                            });
                            entry.bbox = entry.bbox.union(pb);
                            for prop in cur_props.drain(..) {
                                entry.properties.push((idx, prop));
                            }
                        }
                    }
                    ElemKind::Path => {
                        if !xy_scratch.is_empty() {
                            let key = LayerKey::new(layer, datatype);
                            let entry = out.layers.entry(key).or_default();
                            let v_start = entry.path_vertices.len() as u32;
                            let pb = path_bbox(&xy_scratch, width, pathtype, bgnextn, endextn);
                            entry.path_vertices.extend_from_slice(&xy_scratch);
                            entry.paths.push(PathRecord {
                                vertex_start: v_start,
                                vertex_len: xy_scratch.len() as u32,
                                width,
                                pathtype,
                                bgnextn,
                                endextn,
                                bbox: pb,
                            });
                            entry.bbox = entry.bbox.union(pb);
                        }
                    }
                    ElemKind::Text => {
                        if let Some(&anchor) = xy_scratch.first() {
                            let key = LayerKey::new(layer, datatype);
                            let entry = out.layers.entry(key).or_default();
                            entry.bbox = entry.bbox.union_point(anchor);
                            entry.texts.push(TextRecord {
                                position: anchor,
                                text: std::mem::take(&mut text_str),
                                presentation,
                                strans,
                                mag: decode_ibm_real8(mag),
                                angle_deg: decode_ibm_real8(angle),
                            });
                        }
                    }
                    ElemKind::Node => {
                        let key = LayerKey::new(layer, datatype);
                        let entry = out.layers.entry(key).or_default();
                        entry.node_count += 1;
                    }
                    ElemKind::Sref => {
                        let Some(&origin) = xy_scratch.first() else {
                            return Err(LayoutError::InvalidGdsRecord {
                                offset: rec_offset,
                                message: "SREF missing XY origin".to_owned(),
                            });
                        };
                        let transform = reference_transform(strans, mag, angle, origin.to_i64());
                        out.srefs.push(RawSref {
                            sname: std::mem::take(&mut sname),
                            transform,
                        });
                    }
                    ElemKind::Aref => {
                        if xy_scratch.len() < 3 {
                            return Err(LayoutError::InvalidGdsRecord {
                                offset: rec_offset,
                                message: format!(
                                    "AREF requires 3 XY points, got {}",
                                    xy_scratch.len()
                                ),
                            });
                        }
                        let p0 = xy_scratch[0].to_i64();
                        let p1 = xy_scratch[1].to_i64();
                        let p2 = xy_scratch[2].to_i64();
                        let transform = reference_transform(strans, mag, angle, p0);
                        out.arefs.push(RawAref {
                            sname: std::mem::take(&mut sname),
                            transform,
                            cols,
                            rows,
                            col_vec: PointI64::new(p1.x - p0.x, p1.y - p0.y),
                            row_vec: PointI64::new(p2.x - p0.x, p2.y - p0.y),
                        });
                    }
                    ElemKind::None => {}
                }
                kind = ElemKind::None;
            }
            _ => {}
        }
    }

    // Trim excess geometric-growth slack on large chunks so peak RSS stays tightly bounded.
    for ls in out.layers.values_mut() {
        if ls.rects.capacity() > ls.rects.len() + ls.rects.len() / 8 {
            ls.rects.shrink_to_fit();
        }
    }

    Ok(out)
}

#[inline]
fn read_pt(buf: &[u8], off: usize) -> PointI32 {
    let x = i32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
    let y = i32::from_be_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]);
    PointI32::new(x, y)
}

const IBM_ONE: [u8; 8] = [0x41, 0x10, 0, 0, 0, 0, 0, 0];

fn reference_transform(strans: u16, mag: [u8; 8], angle: [u8; 8], origin: PointI64) -> Affine2D {
    let reflect_x = strans & 0x8000 != 0;
    let (negative, mantissa, shift) = ibm_real8_parts(mag);
    // Test the raw IBM values so a near-quarter-turn or near-unit magnification
    // rounded by the IEEE conversion cannot become an exact placement.
    if strans & 0x0006 == 0
        && !negative
        && mantissa.is_power_of_two()
        && shift == -(mantissa.trailing_zeros() as i32)
        && let Some(q) = exact_quarter_turns(angle)
    {
        return Affine2D::from_d4(
            TransformD4::from_reflect_and_quarters(reflect_x, q),
            origin.x,
            origin.y,
        );
    }

    let linear = Linear2D::from_gds(reflect_x, decode_ibm_real8(mag), decode_ibm_real8(angle));
    Affine2D {
        linear: Linear2D::General(linear.matrix_f64()),
        tx: origin.x,
        ty: origin.y,
    }
}

fn exact_quarter_turns(angle: [u8; 8]) -> Option<u8> {
    let (negative, mantissa, shift) = ibm_real8_parts(angle);
    if mantissa == 0 {
        return Some(0);
    }
    if shift >= 3 {
        // A multiple of 8 * 45 degrees is an entire number of turns.
        return mantissa.is_multiple_of(45).then_some(0);
    }
    let degrees = if shift >= 0 {
        mantissa << shift
    } else {
        if shift.unsigned_abs() > mantissa.trailing_zeros() {
            return None;
        }
        mantissa >> shift.unsigned_abs()
    };
    if !degrees.is_multiple_of(90) {
        return None;
    }
    let q = ((degrees / 90) % 4) as u8;
    Some(if negative { (4 - q) % 4 } else { q })
}

fn ibm_real8_parts(bytes: [u8; 8]) -> (bool, u64, i32) {
    let bits = u64::from_be_bytes(bytes);
    let mantissa = bits & ((1 << 56) - 1);
    let exponent = i32::from(bytes[0] & 0x7f) - 64;
    (bytes[0] & 0x80 != 0, mantissa, exponent * 4 - 56)
}

fn bad_len(offset: u64, name: &str, expected: usize, got: usize) -> LayoutError {
    LayoutError::InvalidGdsRecord {
        offset,
        message: format!("{name} payload must be {expected} bytes, got {got}"),
    }
}
