// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room editable layout core for RustLayout (ADR-05, Phase 5).
//!
//! - [`LayoutDoc`]: the `.rlayout` source of truth (`rustlayout.design.v1`), canonical sorted
//!   JSON with a deterministic Merkle `revision_sha256`, per-cell `Arc<CellDoc>` copy-on-write.
//! - [`EditBatch`] / [`LayoutOp`]: the `rustlayout.edit.v1` transactional op set shared
//!   identically by GUI gestures and `rustlayout edit --ops`, with optimistic `base_rev`
//!   locking, all-or-nothing batches, and deterministic uid derivation.
//! - [`EditSession`]: 512-step undo/redo over `Arc` snapshots plus the effective op journal.
//! - [`IncrementalCompiler`]: `LayoutDoc -> ParsedLayout -> LayoutDb::from_parsed`, recompiling
//!   only edited cells, and byte-deterministic GDSII export through `rustlayout_gds::GdsWriter`.

#![deny(unsafe_code)]

pub mod apply;
mod apply_em;
mod apply_ext;
pub mod canonical;
pub mod compile;
pub mod em;
pub mod error;
pub mod import;
pub mod io;
pub mod model;
pub mod ops;
pub mod pick;
pub mod provider;
pub mod session;

pub use canonical::{RevisionCache, derive_uid, sha256_tagged};
pub use compile::{CompileStats, IncrementalCompiler, compile_cell_layers};
pub use em::{
    EM_PORT_SCHEMA, EmFillPolicy, EmPort, EmPortKind, EmRegion, EmRegionGeometry, EmSolverTier,
    EmTerminal, RUSTEMS_PORTS_SCHEMA, em_port_doc_json, rustems_ports_json, validate_cell_em,
};
pub use error::{EditError, EditResult, ErrorCode};
pub use io::{
    OpenLayoutError, RLAYOUT_EXTENSION, is_rlayout_path, open_layout_db, open_parsed_layout,
    write_atomic,
};
pub use model::{
    ArraySpec, CellDoc, CellOrigin, Constraint, ConstraintRec, ContractMeta, ContractPinSlot,
    DEFAULT_DBU_PER_UM, DESIGN_SCHEMA, GeneratorMeta, Geometry, InstanceRec, LayoutDoc,
    PathEndType, PcellRef, PinDirection, PinRec, PinUse, RecordKind, RouteEnd, ShapeRec,
    SymmetryAxis, TermRef, TerminalRec, TextRec,
};
pub use ops::{
    AlignEdge, ApplyContext, ApplyReport, CreatedRecord, CrossAlign, EDIT_SCHEMA, Edge, EditBatch,
    Flyline, LayoutOp, MatchedDevice, MirrorAxis, Side,
};
pub use pick::{cell_bboxes, geometry_bbox, nearest_edge, pick_record, record_bbox};
pub use provider::{DeviceProvider, GeneratedCell, RouteOptions, RouteProvider};
pub use session::{EditSession, UNDO_CAPACITY};
