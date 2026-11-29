//! Audited read-only memory-mapped file access for zero-copy GDSII ingestion.

use std::fs::File;
use std::path::Path;

use memmap2::{Mmap, MmapOptions};
use rustlayout_core::{LayoutError, ResourceLimits, Result};

/// Opens `path` as a read-only memory map with sequential read-ahead advice and file-size capping.
///
/// # Errors
/// Returns [`LayoutError::Io`] on open/stat/map errors or [`LayoutError::ResourceLimitExceeded`]
/// if the file exceeds `limits.max_file_bytes`.
#[expect(
    unsafe_code,
    reason = "Read-only mmap of an open file descriptor is required for zero-copy GB-scale ingestion"
)]
pub fn map_readonly_file(path: &Path, limits: &ResourceLimits) -> Result<Mmap> {
    let file = File::open(path).map_err(|err| LayoutError::io(path, err))?;
    let meta = file.metadata().map_err(|err| LayoutError::io(path, err))?;
    let len = meta.len();
    ResourceLimits::check_u64("max_file_bytes", len, limits.max_file_bytes)?;

    // SAFETY: The mapping is strictly read-only over an open regular file handle. We assume the
    // input layout file is not concurrently truncated by an external process while being parsed,
    // which is the standard precondition of memory-mapped file readers.
    let mmap =
        unsafe { MmapOptions::new().map(&file) }.map_err(|err| LayoutError::io(path, err))?;

    #[cfg(unix)]
    {
        // Best-effort OS read-ahead hint; failure is non-fatal.
        let _ = mmap.advise(memmap2::Advice::Sequential);
    }

    Ok(mmap)
}
