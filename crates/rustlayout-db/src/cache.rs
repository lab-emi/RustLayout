//! Zero-copy `.rlay` binary `mmap` snapshot format (`RLAY0001`).
//!
//! Layout on disk (all binary sections 64-byte aligned for direct `bytemuck` casting):
//! - `[0..128]`      : `RlayHeader` (`#[repr(C)]`, magic, endian marker, offsets, counts, xxHash3)
//! - `[meta..]`      : JSON metadata directory (cells, layers, spans, SREF/AREF)
//! - `[rects..]`     : 64-byte-aligned contiguous `[RectI32]`
//! - `[bvh..]`       : 64-byte-aligned contiguous `[BvhNode4]`
//! - `[points..]`    : 64-byte-aligned contiguous `[PointI32]`

use std::collections::BTreeMap;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::{self, File};
#[cfg(not(target_arch = "wasm32"))]
use std::io::{BufWriter, Write};
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
#[cfg(not(target_arch = "wasm32"))]
use memmap2::MmapOptions;
use rustlayout_core::{
    LayerKey, LayoutError, LayoutUnits, PointI32, RectI32, ResourceLimits, Result,
};
use rustlayout_gds::CellId;
use serde::{Deserialize, Serialize};
use web_time::Instant;
use xxhash_rust::xxh3::xxh3_64;

use crate::bvh::BvhNode4;
use crate::db::{BuildTimings, CellDb, LayoutDb};
use crate::store::SliceStore;

const RLAY_MAGIC: [u8; 8] = *b"RLAY0001";
const RLAY_ENDIAN: u32 = 0x0102_0304;
#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
const fn align_up(offset: u64, align: u64) -> u64 {
    (offset + (align - 1)) & !(align - 1)
}

/// Writes `db` to `path` as a 64-byte-aligned zero-copy `.rlay` cache file, returning bytes written.
///
/// # Errors
/// Propagates any I/O or serialization error.
#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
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

fn parse_rlay_header_and_meta(data: &[u8]) -> Result<(RlayHeader, RlayMetadata)> {
    if data.len() < size_of::<RlayHeader>() {
        return Err(LayoutError::InvalidCache(
            "file smaller than 128-byte RLAY header".to_owned(),
        ));
    }

    let hdr: RlayHeader = bytemuck::pod_read_unaligned(&data[..size_of::<RlayHeader>()]);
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
    let expected_hdr_hash = xxh3_64(&data[..96]);
    if hdr.header_xxh3 != expected_hdr_hash {
        return Err(LayoutError::InvalidCache(
            "RLAY header checksum mismatch".to_owned(),
        ));
    }

    let meta_start = usize::try_from(hdr.meta_offset)
        .map_err(|_| LayoutError::InvalidCache("meta offset overflow".to_owned()))?;
    let meta_len = usize::try_from(hdr.meta_len)
        .map_err(|_| LayoutError::InvalidCache("meta length overflow".to_owned()))?;
    let meta_end = meta_start
        .checked_add(meta_len)
        .ok_or_else(|| LayoutError::InvalidCache("meta offset overflow".to_owned()))?;
    if meta_end > data.len() {
        return Err(LayoutError::InvalidCache(
            "meta section extends past EOF".to_owned(),
        ));
    }
    let meta_slice = &data[meta_start..meta_end];
    if xxh3_64(meta_slice) != hdr.meta_xxh3 {
        return Err(LayoutError::InvalidCache(
            "RLAY metadata xxHash3 checksum mismatch".to_owned(),
        ));
    }
    let meta: RlayMetadata =
        serde_json::from_slice(meta_slice).map_err(|e| LayoutError::InvalidCache(e.to_string()))?;
    Ok((hdr, meta))
}

fn read_owned_pod_section<T: Pod>(
    data: &[u8],
    offset: u64,
    count: u64,
    label: &str,
) -> Result<SliceStore<T>> {
    let start = usize::try_from(offset)
        .map_err(|_| LayoutError::InvalidCache(format!("{label} offset overflow")))?;
    let len = usize::try_from(count)
        .map_err(|_| LayoutError::InvalidCache(format!("{label} count overflow")))?;
    let byte_len = len
        .checked_mul(size_of::<T>())
        .ok_or_else(|| LayoutError::InvalidCache(format!("{label} byte length overflow")))?;
    let end = start
        .checked_add(byte_len)
        .ok_or_else(|| LayoutError::InvalidCache(format!("{label} range overflow")))?;
    if end > data.len() {
        return Err(LayoutError::InvalidCache(format!(
            "{label} section extends past EOF"
        )));
    }
    let mut vec = vec![T::zeroed(); len];
    if byte_len > 0 {
        bytemuck::cast_slice_mut(&mut vec).copy_from_slice(&data[start..end]);
    }
    Ok(SliceStore::owned(vec))
}

/// Checks whether `data` starts with the `RLAY0001` binary snapshot magic header.
#[must_use]
pub fn is_rlay_bytes(data: &[u8]) -> bool {
    data.len() >= RLAY_MAGIC.len() && data[..RLAY_MAGIC.len()] == RLAY_MAGIC
}

/// Opens a `.rlay` binary snapshot directly from an in-memory byte slice (used on WebAssembly
/// and embedded hosts without filesystem `mmap`).
///
/// # Errors
/// Returns [`LayoutError::InvalidCache`] on corrupted magic/checksum/bounds or limit errors.
pub fn open_rlay_bytes(data: &[u8], limits: &ResourceLimits) -> Result<LayoutDb> {
    let t0 = Instant::now();
    ResourceLimits::check_u64("max_file_bytes", data.len() as u64, limits.max_file_bytes)?;
    let (hdr, meta) = parse_rlay_header_and_meta(data)?;

    let rects =
        read_owned_pod_section::<RectI32>(data, hdr.rects_offset, hdr.rects_count, "rects")?;
    let bvh_nodes = read_owned_pod_section::<BvhNode4>(data, hdr.bvh_offset, hdr.bvh_count, "BVH")?;
    let points =
        read_owned_pod_section::<PointI32>(data, hdr.points_offset, hdr.points_count, "points")?;

    let mut cell_by_name = BTreeMap::new();
    for cell in &meta.cells {
        cell_by_name.insert(cell.name.clone(), cell.id);
    }

    let mut db = LayoutDb {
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
            total_ms: 0.0,
            from_cache: true,
            ..BuildTimings::default()
        },
    };
    db.build_sref_indices();
    db.timings.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(db)
}

/// Opens a `.rlay` binary cache file via zero-copy read-only `mmap` in milliseconds.
///
/// # Errors
/// Returns [`LayoutError::InvalidCache`] on corrupted magic/checksum/bounds or I/O errors.
#[cfg(not(target_arch = "wasm32"))]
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

    let (hdr, meta) = parse_rlay_header_and_meta(&mmap)?;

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

    let mut db = LayoutDb {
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
            total_ms: 0.0,
            from_cache: true,
            ..BuildTimings::default()
        },
    };
    db.build_sref_indices();
    db.timings.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(db)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn open_rlay_bytes_matches_open_rlay_mmap_roundtrip() {
        let mut gds = Vec::new();
        {
            let mut w = rustlayout_benchgen::GdsWriter::new(&mut gds);
            w.begin_library("RLAY_BYTES_TEST", LayoutUnits::NANOMETER)
                .expect("begin lib");
            w.begin_structure("CELL_LEAF").expect("begin leaf");
            w.write_rect(1, 0, RectI32::new(0, 0, 500, 300))
                .expect("rect 1");
            w.write_rect(8, 0, RectI32::new(50, 50, 450, 250))
                .expect("rect 2");
            w.end_structure().expect("end leaf");

            w.begin_structure("TOP").expect("begin top");
            for iy in 0..20 {
                for ix in 0..20 {
                    w.write_sref(
                        "CELL_LEAF",
                        PointI32::new(ix * 600, iy * 400),
                        (iy & 1) == 1,
                        None,
                        None,
                    )
                    .expect("sref");
                }
            }
            w.end_structure().expect("end top");
            w.end_library().expect("end lib");
        }

        let limits = ResourceLimits::default();
        let src_db = LayoutDb::from_gds_bytes(&gds, &limits).expect("from_gds_bytes");
        let tmp_path = std::env::temp_dir().join(format!(
            "rustlayout_bytes_parity_{}.rlay",
            std::process::id()
        ));
        src_db.save_rlay(&tmp_path).expect("save_rlay");

        let mmap_db = open_rlay_mmap(&tmp_path, &limits).expect("open_rlay_mmap");
        let bytes = fs::read(&tmp_path).expect("read rlay bytes");
        let _ = fs::remove_file(&tmp_path);

        assert!(is_rlay_bytes(&bytes));
        let mem_db = open_rlay_bytes(&bytes, &limits).expect("open_rlay_bytes");

        assert_eq!(mmap_db.lib_name, mem_db.lib_name);
        assert_eq!(mmap_db.units, mem_db.units);
        assert_eq!(mmap_db.cells.len(), mem_db.cells.len());
        assert_eq!(mmap_db.top_cells, mem_db.top_cells);
        assert_eq!(mmap_db.layers, mem_db.layers);
        assert_eq!(mmap_db.rects.as_slice(), mem_db.rects.as_slice());
        assert_eq!(mmap_db.bvh_nodes.as_slice(), mem_db.bvh_nodes.as_slice());
        assert_eq!(mmap_db.points.as_slice(), mem_db.points.as_slice());
        for (mc, bc) in mmap_db.cells.iter().zip(&mem_db.cells) {
            assert_eq!(mc.sref_bvh, bc.sref_bvh);
            assert_eq!(mc.sref_order, bc.sref_order);
        }
    }
}
