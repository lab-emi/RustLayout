// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Structured, machine-readable `.rlayout` / `rustlayout.edit.v1` errors.

use std::fmt;

use serde::{Serialize, Serializer};

/// Stable error code shared by the CLI JSON receipts and the GUI status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// `base_rev` does not match the document's current `revision_sha256`.
    RevMismatch,
    /// Wrong or missing `schema` string.
    Schema,
    /// Malformed JSON or a structurally invalid document / batch.
    Parse,
    /// File system failure.
    Io,
    /// Referenced cell does not exist.
    CellNotFound,
    /// Cell name already exists.
    CellExists,
    /// Referenced record `uid` does not exist in the cell.
    UidNotFound,
    /// Record `uid` already exists in the cell (or is malformed).
    UidConflict,
    /// Instance name already used in the cell.
    NameConflict,
    /// Target record is locked.
    Locked,
    /// Degenerate or otherwise invalid geometry.
    InvalidGeometry,
    /// Coordinate outside the GDSII signed 32-bit DBU range.
    CoordRange,
    /// Placement would create a cyclic cell hierarchy.
    HierarchyCycle,
    /// Operation is not applicable to the targeted record kind.
    InvalidTarget,
    /// Operation arguments are invalid.
    InvalidOp,
    /// `import_cell` could not import the requested GDSII hierarchy losslessly.
    Import,
    /// Imported GDSII database unit differs from the document `dbu_per_um`.
    DbuMismatch,
    /// Compilation to `ParsedLayout` / GDSII failed.
    Compile,
    /// Nothing to undo / redo.
    History,
    /// A high-level op needs a device generator / router that is not installed.
    NoProvider,
    /// The parametric generator rejected its parameters.
    Generator,
    /// The router could not complete a net.
    Route,
}

impl ErrorCode {
    /// Stable `RLAYOUT_*` identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RevMismatch => "RLAYOUT_REV_MISMATCH",
            Self::Schema => "RLAYOUT_SCHEMA",
            Self::Parse => "RLAYOUT_PARSE",
            Self::Io => "RLAYOUT_IO",
            Self::CellNotFound => "RLAYOUT_CELL_NOT_FOUND",
            Self::CellExists => "RLAYOUT_CELL_EXISTS",
            Self::UidNotFound => "RLAYOUT_UID_NOT_FOUND",
            Self::UidConflict => "RLAYOUT_UID_CONFLICT",
            Self::NameConflict => "RLAYOUT_NAME_CONFLICT",
            Self::Locked => "RLAYOUT_LOCKED",
            Self::InvalidGeometry => "RLAYOUT_INVALID_GEOMETRY",
            Self::CoordRange => "RLAYOUT_COORD_RANGE",
            Self::HierarchyCycle => "RLAYOUT_HIERARCHY_CYCLE",
            Self::InvalidTarget => "RLAYOUT_INVALID_TARGET",
            Self::InvalidOp => "RLAYOUT_INVALID_OP",
            Self::Import => "RLAYOUT_IMPORT",
            Self::DbuMismatch => "RLAYOUT_DBU_MISMATCH",
            Self::Compile => "RLAYOUT_COMPILE",
            Self::History => "RLAYOUT_HISTORY",
            Self::NoProvider => "RLAYOUT_NO_PROVIDER",
            Self::Generator => "RLAYOUT_GENERATOR",
            Self::Route => "RLAYOUT_ROUTE",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ErrorCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Structured edit / document error. A failed batch never modifies the document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EditError {
    /// Stable machine-readable code.
    pub code: ErrorCode,
    /// Human-readable explanation.
    pub message: String,
    /// Zero-based index of the failing op inside its batch, when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op_index: Option<usize>,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.op_index {
            Some(idx) => write!(f, "{} (op #{idx}): {}", self.code, self.message),
            None => write!(f, "{}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for EditError {}

impl EditError {
    /// Creates an error without an op index.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            op_index: None,
        }
    }

    /// Attaches the failing op index (keeps an existing one).
    #[must_use]
    pub fn at_op(mut self, idx: usize) -> Self {
        self.op_index.get_or_insert(idx);
        self
    }

    /// Wraps an I/O error with its path.
    #[must_use]
    pub fn io(path: &std::path::Path, err: &std::io::Error) -> Self {
        Self::new(ErrorCode::Io, format!("{}: {err}", path.display()))
    }
}

/// Crate result alias.
pub type EditResult<T> = Result<T, EditError>;
