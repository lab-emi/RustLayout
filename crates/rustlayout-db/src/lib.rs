//! Compact hierarchical spatial database with Hilbert 4-wide flat BVH, HLOD density proxies,
//! sub-millisecond point/box picking, and zero-copy `.rlay` binary `mmap` snapshots.

pub mod bvh;
pub mod cache;
pub mod db;
pub mod hilbert;
pub mod picker;
pub mod query;
pub mod store;
pub mod xor;

pub use bvh::{BVH_LEAF_FLAG, BVH_LEAF_SIZE, BvhNode4};
pub use db::{BuildTimings, CellDb, LayerBucketMeta, LayoutDb};
pub use picker::{PickHit, PickShapeKind, pick_box, pick_point};
pub use query::{
    DrawItem, QueryBudget, QueryConfig, QueryStats, query_viewport, query_viewport_collect,
};
pub use store::SliceStore;
pub use xor::{
    ExactXorReport, LayerXorSummary, XorConfig, XorDiffRecord, XorError, XorLimits, exact_xor,
};
