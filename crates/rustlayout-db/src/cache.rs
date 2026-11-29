//! Zero-copy `.rlay` binary `mmap` snapshot format (`RLAY0001`).
//!
//! Layout on disk (all binary sections 64-byte aligned for direct `bytemuck` casting):
//! - `[0..128]`      : `RlayHeader` (`#[repr(C)]`, magic, endian marker, offsets, counts, xxHash3)
//! - `[meta..]`      : JSON metadata directory (cells, layers, spans, SREF/AREF)
//! - `[rects..]`     : 64-byte-aligned contiguous `[RectI32]`
//! - `[bvh..]`       : 64-byte-aligned contiguous `[BvhNode4]`
//! - `[points..]`    : 64-byte-aligned contiguous `[PointI32]`

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use bytemuck::{Pod, Zeroable};
use memmap2::MmapOptions;
use rustlayout_core::{
    LayerKey, LayoutError, LayoutUnits, PointI32, RectI32, ResourceLimits, Result,
};
use rustlayout_gds::CellId;
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

use crate::bvh::BvhNode4;
use crate::db::{BuildTimings, CellDb, LayoutDb};
use crate::store::SliceStore;

const RLAY_MAGIC: [u8; 8] = *b"RLAY0001";
const RLAY_ENDIAN: u32 = 0x0102_0304;
const SECTION_ALIGN: u64 = 64;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct RlayHeader {
    magic: [u8; 8],
    endian: u32,
    version: u32,
    source_bytes: u64,
    meta_offset: u64,
    meta_len: u64,
    rects_offset: u64,
    rects_count: u64,
    bvh_offset: u64,
    bvh_count: u64,
    points_offset: u64,
    points_count: u64,
    meta_xxh3: u64,
    header_xxh3: u64,
    _reserved: [u64; 3],
}

#[expect(
    unsafe_code,
    reason = "Plain #[repr(C)] fixed-size binary header with no padding holes"
)]
mod pod_hdr {
    use super::*;

    // SAFETY: RlayHeader is #[repr(C)] with exact 128 bytes of integer fields and no padding.
    unsafe impl Zeroable for RlayHeader {}
    unsafe impl Pod for RlayHeader {}
}

const _: () = {
    assert!(size_of::<RlayHeader>() == 128);
};

#[derive(Debug, Serialize, Deserialize)]
struct RlayMetadata {
    lib_name: String,
    units: LayoutUnits,
    cells: Vec<CellDb>,
    top_cells: Vec<CellId>,
    layers: Vec<LayerKey>,
}

const fn align_up(offset: u64, align: u64) -> u64 {
    (offset + (align - 1)) & !(align - 1)
}

/// Writes `db` to `path` as a 64-byte-aligned zero-copy `.rlay` cache file, returning bytes written.
///
/// # Errors
/// Propagates any I/O or serialization error.
pub fn write_rlay(db: &LayoutDb, path: &Path) -> Result<u64> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| LayoutError::io(path, e))?;
    }

    let meta = RlayMetadata {
        lib_name: db.lib_name.clone(),
        units: db.units,
        cells: db.cells.clone(),
        top_cells: db.top_cells.clone(),
        layers: db.layers.clone(),
    };
    let meta_bytes =
        serde_json::to_vec(&meta).map_err(|e| LayoutError::InvalidCache(e.to_string()))?;
    let meta_hash = xxh3_64(&meta_bytes);

    let rect_bytes: &[u8] = bytemuck::cast_slice(db.rects.as_slice());
    let bvh_bytes: &[u8] = bytemuck::cast_slice(db.bvh_nodes.as_slice());
    let point_bytes: &[u8] = bytemuck::cast_slice(db.points.as_slice());

    let meta_offset = size_of::<RlayHeader>() as u64;
    let rects_offset = align_up(meta_offset + meta_bytes.len() as u64, SECTION_ALIGN);
    let bvh_offset = align_up(rects_offset + rect_bytes.len() as u64, SECTION_ALIGN);
    let points_offset = align_up(bvh_offset + bvh_bytes.len() as u64, SECTION_ALIGN);
    let total_bytes = points_offset + point_bytes.len() as u64;

    let mut hdr = RlayHeader {
        magic: RLAY_MAGIC,
        endian: RLAY_ENDIAN,
        version: 1,
        source_bytes: db.source_bytes,
        meta_offset,
        meta_len: meta_bytes.len() as u64,
        rects_offset,
        rects_count: db.rects.len() as u64,
        bvh_offset,
        bvh_count: db.bvh_nodes.len() as u64,
        points_offset,
        points_count: db.points.len() as u64,
        meta_xxh3: meta_hash,
        header_xxh3: 0,
        _reserved: [0; 3],
    };
    // Compute integrity hash of the first 96 bytes of header (up to `header_xxh3`).
    hdr.header_xxh3 = xxh3_64(&bytemuck::bytes_of(&hdr)[..96]);

    let file = File::create(path).map_err(|e| LayoutError::io(path, e))?;
    let mut w = BufWriter::with_capacity(4 * 1024 * 1024, file);
    let mut written = 0u64;

    w.write_all(bytemuck::bytes_of(&hdr))
        .map_err(|e| LayoutError::io(path, e))?;
    written += size_of::<RlayHeader>() as u64;

    w.write_all(&meta_bytes)
        .map_err(|e| LayoutError::io(path, e))?;
    written += meta_bytes.len() as u64;

    write_pad(&mut w, &mut written, rects_offset, path)?;
    w.write_all(rect_bytes)
        .map_err(|e| LayoutError::io(path, e))?;
    written += rect_bytes.len() as u64;

    write_pad(&mut w, &mut written, bvh_offset, path)?;
    w.write_all(bvh_bytes)
        .map_err(|e| LayoutError::io(path, e))?;
    written += bvh_bytes.len() as u64;

    write_pad(&mut w, &mut written, points_offset, path)?;
    w.write_all(point_bytes)
        .map_err(|e| LayoutError::io(path, e))?;
    written += point_bytes.len() as u64;

    w.flush().map_err(|e| LayoutError::io(path, e))?;
    debug_assert_eq!(written, total_bytes);
    Ok(written)
}

fn write_pad<W: Write>(w: &mut W, written: &mut u64, target: u64, path: &Path) -> Result<()> {
    let pad = (target - *written) as usize;
    if pad > 0 {
        let zeros = [0u8; 64];
        w.write_all(&zeros[..pad])
            .map_err(|e| LayoutError::io(path, e))?;
        *written += pad as u64;
    }
    Ok(())
}

/// Opens a `.rlay` binary cache file via zero-copy read-only `mmap` in milliseconds.
///
/// # Errors
/// Returns [`LayoutError::InvalidCache`] on corrupted magic/checksum/bounds or I/O errors.
#[expect(
    unsafe_code,
    reason = "Read-only mmap of validated .rlay cache file for zero-copy instant reopen"
)]
pub fn open_rlay_mmap(path: &Path, limits: &ResourceLimits) -> Result<LayoutDb> {
    let t0 = Instant::now();
    let file = File::open(path).map_err(|e| LayoutError::io(path, e))?;
    let meta_fs = file.metadata().map_err(|e| LayoutError::io(path, e))?;
    ResourceLimits::check_u64("max_file_bytes", meta_fs.len(), limits.max_file_bytes)?;

    // SAFETY: Strictly read-only mmap over an open file handle. Alignment and bounds of every
    // typed slice are explicitly verified before casting via `SliceStore::from_mmap`.
    let mmap =
        Arc::new(unsafe { MmapOptions::new().map(&file) }.map_err(|e| LayoutError::io(path, e))?);

    if mmap.len() < size_of::<RlayHeader>() {
        return Err(LayoutError::InvalidCache(
            "file smaller than 128-byte RLAY header".to_owned(),
        ));
    }

    let hdr: RlayHeader = bytemuck::pod_read_unaligned(&mmap[..size_of::<RlayHeader>()]);
    if hdr.magic != RLAY_MAGIC {
        return Err(LayoutError::InvalidCache(
            "invalid RLAY magic bytes".to_owned(),
        ));
    }
    if hdr.endian != RLAY_ENDIAN {
        return Err(LayoutError::InvalidCache(
            "endianness mismatch in RLAY cache".to_owned(),
        ));
    }
    if hdr.version != 1 {
        return Err(LayoutError::InvalidCache(format!(
            "unsupported RLAY version {}",
            hdr.version
        )));
    }
    let expected_hdr_hash = xxh3_64(&mmap[..96]);
    if hdr.header_xxh3 != expected_hdr_hash {
        return Err(LayoutError::InvalidCache(
            "RLAY header checksum mismatch".to_owned(),
        ));
    }

    let meta_start = hdr.meta_offset as usize;
    let meta_end = meta_start
        .checked_add(hdr.meta_len as usize)
        .ok_or_else(|| LayoutError::InvalidCache("meta offset overflow".to_owned()))?;
    if meta_end > mmap.len() {
        return Err(LayoutError::InvalidCache(
            "meta section extends past EOF".to_owned(),
        ));
    }
    let meta_slice = &mmap[meta_start..meta_end];
    if xxh3_64(meta_slice) != hdr.meta_xxh3 {
        return Err(LayoutError::InvalidCache(
            "RLAY metadata xxHash3 checksum mismatch".to_owned(),
        ));
    }
    let meta: RlayMetadata =
        serde_json::from_slice(meta_slice).map_err(|e| LayoutError::InvalidCache(e.to_string()))?;

    let rects = SliceStore::<RectI32>::from_mmap(
        Arc::clone(&mmap),
        hdr.rects_offset as usize,
        hdr.rects_count as usize,
    )
    .ok_or_else(|| LayoutError::InvalidCache("invalid or unaligned rects section".to_owned()))?;

    let bvh_nodes = SliceStore::<BvhNode4>::from_mmap(
        Arc::clone(&mmap),
        hdr.bvh_offset as usize,
        hdr.bvh_count as usize,
    )
    .ok_or_else(|| LayoutError::InvalidCache("invalid or unaligned BVH section".to_owned()))?;

    let points = SliceStore::<PointI32>::from_mmap(
        mmap,
        hdr.points_offset as usize,
        hdr.points_count as usize,
    )
    .ok_or_else(|| LayoutError::InvalidCache("invalid or unaligned points section".to_owned()))?;

    let mut cell_by_name = BTreeMap::new();
    for cell in &meta.cells {
        cell_by_name.insert(cell.name.clone(), cell.id);
    }

    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(LayoutDb {
        lib_name: meta.lib_name,
        units: meta.units,
        cells: meta.cells,
        cell_by_name,
        top_cells: meta.top_cells,
        layers: meta.layers,
        rects,
        bvh_nodes,
        points,
        source_bytes: hdr.source_bytes,
        timings: BuildTimings {
            total_ms,
            from_cache: true,
            ..BuildTimings::default()
        },
    })
}
