// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! PDK technology rules and verification hooks for RustLayout (ADR-05, Phase 6).
//!
//! - [`deck`]: clean-room reader of the `rustdrc.deck.v1` decks (the RustDRC fixtures are
//!   vendored byte-for-byte under `decks/` and kept synchronized by `tests/deck_sync.rs`).
//! - [`rules::TechRules`]: layer numbers, widths, spacings, areas, enclosures, cut rules, and
//!   track grids derived from the deck joined with `rustrcx_profile::builtin_stack`.
//! - [`local_drc::check_local_drc`]: Tier 1 sub-millisecond local DRC around a dirty box,
//!   returning `rustlayout.overlay.v1` markers.
//! - [`tools`]: Tier 2 signoff via the real `rustdrc`, `rustlvs`, and `rustrcx` binaries as
//!   subprocesses (RustDRC / RustLVS are never linked in-process).

#![deny(unsafe_code)]

pub mod deck;
pub mod geom;
pub mod local_drc;
pub mod rules;
pub mod tools;

pub use deck::{Check, Deck, LayerExpr, Rule};
pub use local_drc::{LocalDrcReport, check_local_drc};
pub use rules::{CutRule, Gds, MetalRule, TechRules, canonical_pdk};
pub use tools::{
    DrcReport, DrcViolation, LvsOptions, LvsReport, PexOptions, PexReport, SpiceDevice,
    SpiceNetlist, ToolPaths, coupling_ff, node_net, parse_extracted_spice, run_drc, run_lvs,
    run_lvs_with, run_pex, spice_number,
};
