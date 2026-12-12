// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Deterministic GDSII canonical fixture, hostile fuzz, and multi-GB stress generator.
//!
//! The GDSII writer itself lives in [`rustlayout_gds::writer`]; it is re-exported here (never
//! duplicated) so existing `rustlayout_benchgen::writer::GdsWriter` paths keep working.

pub mod fixtures;
pub mod stress;

pub use fixtures::{
    FixtureSummary, generate_canonical_suite, generate_hostile_suite, write_canonical_lyp,
};
pub use rustlayout_gds::writer;
pub use rustlayout_gds::writer::GdsWriter;
pub use stress::{StressProfile, StressReceipt, generate_stress_gds};
