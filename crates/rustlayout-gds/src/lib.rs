// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room, zero-copy `mmap`, two-phase parallel GDSII, `.gds.gz`, and SEMI P39 OASIS parser,
//! plus the single deterministic GDSII [`GdsWriter`] shared across RustLayout.

pub mod geometry;
pub mod hierarchy;
pub mod mmap;
pub mod model;
pub mod oasis;
pub mod parser;
pub mod scanner;
pub mod writer;

pub use geometry::{path_bbox, path_to_polygon};
pub use model::{
    ArefRecord, CellId, LayerShapes, ParseTimings, ParsedCell, ParsedLayout, PathRecord,
    PolygonRecord, PropertyRecord, SrefRecord, TextRecord,
};
pub use oasis::{is_oasis_bytes, parse_oasis_bytes, parse_oasis_file};
pub use parser::{parse_gds_bytes, parse_gds_file};
pub use writer::{
    CANONICAL_TIMESTAMP, GdsWriter, canonical_cell_order, d4_from_gds, gds_strans_of,
    layout_units_from_dbu_per_um, parsed_layout_to_gds_bytes, write_parsed_layout,
};
