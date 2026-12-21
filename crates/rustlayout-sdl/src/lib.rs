// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `rustlayout-sdl`: schematic-driven layout for RustLayout (ADR-05 / ADR-06, Phases 6-8).
//!
//! - [`netlist`]: SPICE / CDL subcircuits and `.rschem` v1/v2 sheets -> one connectivity model
//!   keyed by stable uids (schematic uid, else hierarchical reference designator).
//! - [`mod@bind`]: PDK device binding to RustLayout PCells and the layout-bound LVS netlist with
//!   R / C value checks.
//! - [`place`]: Generate All From Source (track-aligned shelf placement), the ECO staging
//!   gutter, and matching-group proposals (`common_centroid` / `interdigitate`).
//! - [`sync`]: non-destructive 3-way ECO (`sdl sync`) with a sync ledger.
//! - [`backannotate`]: Case B layout -> `rustschem.edit.v2` back-annotation.
//! - [`contract`]: Tier 1 contract shell and green / amber pin markers.
//! - Flylines and open / short audits come from `rustlayout_route::audit`.

#![deny(unsafe_code)]

pub mod backannotate;
pub mod bind;
pub mod build;
pub mod check;
pub mod contract;
pub mod netlist;
pub mod place;
pub mod sync;

use std::path::Path;

use crate::bind::{BindOptions, Binding, bind};
use crate::netlist::{DevKind, Netlist, Subckt, read_source};

/// A loaded, flattened source.
#[derive(Debug, Clone)]
pub struct Source {
    /// Parsed netlist.
    pub netlist: Netlist,
    /// Top subcircuit.
    pub top: String,
    /// Flattened top.
    pub flat: Subckt,
    /// Electrical revision.
    pub elec_rev: String,
}

/// Loads and flattens a source (`top` defaults to the last subcircuit).
///
/// # Errors
/// Read / parse / flatten failures.
pub fn load_source(path: &Path, top: Option<&str>) -> Result<Source, String> {
    let netlist = read_source(path)?;
    let top = match top {
        Some(t) => t.to_owned(),
        None => netlist
            .default_top()
            .ok_or("source defines no subcircuit")?
            .to_owned(),
    };
    let flat = netlist.flatten(&top)?;
    let elec_rev = Netlist::elec_rev(&flat);
    Ok(Source {
        netlist,
        top,
        flat,
        elec_rev,
    })
}

/// Binds every layout device of a flattened source (subcircuit instances are expanded by
/// flattening; sources / grounds never reach here).
///
/// # Errors
/// Unbindable devices.
pub fn bind_all(pdk: &str, flat: &Subckt, o: &BindOptions) -> Result<Vec<Binding>, String> {
    flat.devices
        .iter()
        .filter(|d| d.kind != DevKind::Inst && d.kind != DevKind::Diode)
        .map(|d| bind(pdk, d, o))
        .collect()
}

/// Nets of a set of bindings (sorted, deduplicated).
#[must_use]
pub fn nets_of(bindings: &[Binding]) -> Vec<String> {
    let mut v: Vec<String> = bindings
        .iter()
        .flat_map(|b| b.conns.values().cloned())
        .collect();
    v.sort();
    v.dedup();
    v
}
