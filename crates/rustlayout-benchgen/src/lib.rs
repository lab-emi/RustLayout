//! Deterministic GDSII canonical fixture, hostile fuzz, and multi-GB stress generator.

pub mod fixtures;
pub mod stress;
pub mod writer;

pub use fixtures::{
    FixtureSummary, generate_canonical_suite, generate_hostile_suite, write_canonical_lyp,
};
pub use stress::{StressProfile, StressReceipt, generate_stress_gds};
pub use writer::GdsWriter;
