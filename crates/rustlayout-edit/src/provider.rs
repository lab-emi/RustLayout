// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Pluggable generator and router back-ends for the high-level `rustlayout.edit.v1` ops.
//!
//! `rustlayout-edit` stays PDK-agnostic: parametric device generation (`place_pcell`,
//! `common_centroid`, `interdigitate`, `guard_ring`, `add_via_stack`) and net routing
//! (`route_net`) are delegated to providers registered in [`crate::ApplyContext`] by higher
//! crates (`rustlayout-pcell`, `rustlayout-route`). The same providers are installed by the GUI
//! workbench and by `rustlayout edit --ops`, so both paths produce identical documents.

use std::collections::BTreeMap;
use std::fmt::Debug;

use serde::{Deserialize, Serialize};

use crate::error::EditResult;
use crate::model::{CellDoc, LayoutDoc};
use crate::ops::LayoutOp;

/// A generated, content-addressed master cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedCell {
    /// Content-addressed master cell name (identical inputs => identical name and bytes).
    pub name: String,
    /// Master geometry, named terminals, and generator provenance.
    pub cell: CellDoc,
}

/// Parametric device generator back-end (implemented by `rustlayout-pcell`).
pub trait DeviceProvider: Send + Sync + Debug {
    /// Generates the master for `kind` with `params` on `pdk`.
    ///
    /// # Errors
    /// `RLAYOUT_INVALID_OP` for unknown kinds or out-of-range parameters.
    fn generate(
        &self,
        pdk: &str,
        kind: &str,
        params: &BTreeMap<String, String>,
    ) -> EditResult<GeneratedCell>;
}

/// Routing request options shared by GUI and CLI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteOptions {
    /// Allowed routing metal names (bottom-up); empty = the PDK default routing stack.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<String>,
    /// Wire width override in DBU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    /// Differential partner net routed symmetrically with this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<String>,
    /// Shield net whose wires flank this net on adjacent tracks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shield: Option<String>,
    /// Routing area `[x0, y0, x1, y1]` in DBU (default: the contract outline for the top cell,
    /// else the cell's bounding box grown by three tracks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<[i64; 4]>,
}

/// Net router back-end (implemented by `rustlayout-route`).
pub trait RouteProvider: Send + Sync + Debug {
    /// Routes `nets` inside `cell` and returns primitive `add_route` / `add_via_stack` ops.
    ///
    /// # Errors
    /// `RLAYOUT_ROUTE` when a net cannot be completed.
    fn route(
        &self,
        doc: &LayoutDoc,
        cell: &str,
        nets: &[String],
        options: &RouteOptions,
    ) -> EditResult<Vec<LayoutOp>>;
}
