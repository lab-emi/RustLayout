//! Clean-room, zero-copy `mmap`, two-phase parallel GDSII, `.gds.gz`, and SEMI P39 OASIS parser.

pub mod geometry;
pub mod hierarchy;
pub mod mmap;
pub mod model;
pub mod oasis;
pub mod parser;
pub mod scanner;

pub use geometry::{path_bbox, path_to_polygon};
pub use model::{
    ArefRecord, CellId, LayerShapes, ParseTimings, ParsedCell, ParsedLayout, PathRecord,
    PolygonRecord, PropertyRecord, SrefRecord, TextRecord,
};
pub use oasis::{is_oasis_bytes, parse_oasis_bytes, parse_oasis_file};
pub use parser::{parse_gds_bytes, parse_gds_file};
