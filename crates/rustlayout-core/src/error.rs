//! Structured error types for RustLayout crates.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Convenience result alias using [`LayoutError`].
pub type Result<T> = std::result::Result<T, LayoutError>;

/// Structured error returned by RustLayout parsing, indexing, styling, and rendering APIs.
#[derive(Debug, Error)]
pub enum LayoutError {
    /// Filesystem or stream I/O failure.
    #[error("I/O error on {path}: {source}")]
    Io {
        /// File path associated with the I/O operation.
        path: PathBuf,
        /// Underlying operating-system error.
        #[source]
        source: io::Error,
    },

    /// Generic I/O failure without an associated path.
    #[error("I/O error: {0}")]
    IoPlain(#[from] io::Error),

    /// Malformed or unsupported GDSII stream record.
    #[error("invalid GDSII record at byte offset {offset}: {message}")]
    InvalidGdsRecord {
        /// Byte offset from the start of the GDSII stream.
        offset: u64,
        /// Human-readable description of the violation.
        message: String,
    },

    /// Malformed or unsupported OASIS stream syntax.
    #[error("invalid OASIS record at byte offset {offset}: {message}")]
    InvalidOasisRecord {
        /// Byte offset from the start of the OASIS stream.
        offset: u64,
        /// Human-readable description of the violation.
        message: String,
    },

    /// Unexpected end of input stream before a closing marker or payload completed.
    #[error("unexpected end of stream at byte offset {offset}: {context}")]
    UnexpectedEof {
        /// Byte offset where the stream ended.
        offset: u64,
        /// Record or structure being parsed when EOF occurred.
        context: String,
    },

    /// Cell reference hierarchy contains a cycle (`A -> ... -> A`).
    #[error("cyclic cell hierarchy detected: {cycle}")]
    CyclicHierarchy {
        /// Cycle path description.
        cycle: String,
    },

    /// Configured safety limit exceeded while loading or indexing untrusted input.
    #[error("resource limit exceeded ({limit}): observed {observed}, maximum {maximum}")]
    ResourceLimitExceeded {
        /// Name of the exceeded resource limit.
        limit: &'static str,
        /// Observed quantity in the input.
        observed: u64,
        /// Configured cap.
        maximum: u64,
    },

    /// Invalid layer specification string (expected `layer/datatype`).
    #[error("invalid layer specification '{spec}': {reason}")]
    InvalidLayerSpec {
        /// Raw input specification string.
        spec: String,
        /// Parse failure detail.
        reason: String,
    },

    /// Invalid or incompatible `.rlay` binary cache file.
    #[error("invalid .rlay cache: {0}")]
    InvalidCache(String),

    /// Style or `.lyp` XML parse failure.
    #[error("style error: {0}")]
    Style(String),

    /// Invalid or incompatible RustLayout visual overlay.
    #[error("overlay error: {0}")]
    Overlay(String),

    /// Requested cell was not found in the loaded layout.
    #[error("cell not found: '{0}'")]
    CellNotFound(String),

    /// GPU initialization or rendering failure.
    #[error("render error: {0}")]
    Render(String),
}

impl LayoutError {
    /// Wraps an [`io::Error`] with the originating file path.
    #[must_use]
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync + 'static>() {}
    assert_send_sync::<LayoutError>();
};
