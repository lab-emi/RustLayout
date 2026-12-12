// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Crash-safe `.rlayout` persistence and format-agnostic layout opening.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rustlayout_core::{LayoutError, ResourceLimits};
use rustlayout_db::LayoutDb;
use rustlayout_gds::{ParsedLayout, parse_gds_file};

use crate::error::{EditError, EditResult, ErrorCode};
use crate::model::LayoutDoc;

/// `.rlayout` file extension.
pub const RLAYOUT_EXTENSION: &str = "rlayout";

/// Whether `path` names a `.rlayout` document (case-insensitive extension).
#[must_use]
pub fn is_rlayout_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(RLAYOUT_EXTENSION))
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically replaces `path` with `bytes`: write a sibling temp file, `fsync` it, `rename` it
/// over the target, then best-effort `fsync` the directory. On any failure the target is left
/// untouched and the temp file is removed.
///
/// # Errors
/// `RLAYOUT_IO` on any file system failure.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> EditResult<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| EditError::new(ErrorCode::Io, format!("invalid path {}", path.display())))?;
    let tmp = dir.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        if let Ok(d) = File::open(&dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(EditError::io(path, &e));
    }
    Ok(())
}

impl LayoutDoc {
    /// Parses, validates, and canonicalizes a document from JSON bytes.
    ///
    /// # Errors
    /// `RLAYOUT_PARSE`, `RLAYOUT_SCHEMA`, or any validation code.
    pub fn from_json_slice(bytes: &[u8]) -> EditResult<Self> {
        let mut doc: Self = serde_json::from_slice(bytes)
            .map_err(|e| EditError::new(ErrorCode::Parse, format!("invalid .rlayout JSON: {e}")))?;
        doc.canonicalize();
        doc.validate()?;
        Ok(doc)
    }

    /// Loads a `.rlayout` file.
    ///
    /// # Errors
    /// `RLAYOUT_IO` plus any [`Self::from_json_slice`] error.
    pub fn load(path: &Path) -> EditResult<Self> {
        let bytes = fs::read(path).map_err(|e| EditError::io(path, &e))?;
        Self::from_json_slice(&bytes)
    }

    /// Atomically saves the canonical `.rlayout` bytes. Returns the document revision.
    ///
    /// # Errors
    /// `RLAYOUT_IO` on write failure.
    pub fn save(&self, path: &Path) -> EditResult<String> {
        write_atomic(path, &self.to_canonical_bytes()?)?;
        self.revision_sha256()
    }
}

/// Error opening a layout of any supported format.
#[derive(Debug)]
pub enum OpenLayoutError {
    /// GDSII / OASIS / `.rlay` failure.
    Layout(LayoutError),
    /// `.rlayout` failure.
    Edit(EditError),
}

impl fmt::Display for OpenLayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Layout(e) => e.fmt(f),
            Self::Edit(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for OpenLayoutError {}

impl From<LayoutError> for OpenLayoutError {
    fn from(e: LayoutError) -> Self {
        Self::Layout(e)
    }
}

impl From<EditError> for OpenLayoutError {
    fn from(e: EditError) -> Self {
        Self::Edit(e)
    }
}

/// Opens `.rlayout` (compiled in memory) or any `LayoutDb::open` format (`.gds`, `.gds.gz`,
/// `.oas`, `.rlay`) as an indexed [`LayoutDb`].
///
/// # Errors
/// [`OpenLayoutError`] describing the failure.
pub fn open_layout_db(path: &Path, limits: &ResourceLimits) -> Result<LayoutDb, OpenLayoutError> {
    if is_rlayout_path(path) {
        let t0 = std::time::Instant::now();
        let mut db = LayoutDoc::load(path)?.to_layout_db()?;
        db.timings.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        return Ok(db);
    }
    Ok(LayoutDb::open(path, limits)?)
}

/// Opens `.rlayout` (compiled in memory) or any GDSII / OASIS stream as a [`ParsedLayout`].
///
/// # Errors
/// [`OpenLayoutError`] describing the failure.
pub fn open_parsed_layout(
    path: &Path,
    limits: &ResourceLimits,
) -> Result<ParsedLayout, OpenLayoutError> {
    if is_rlayout_path(path) {
        let doc = LayoutDoc::load(path)?;
        let mut parsed = doc.to_parsed_layout()?;
        parsed.source_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        return Ok(parsed);
    }
    Ok(parse_gds_file(path, limits)?)
}
