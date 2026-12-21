// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room parametric cells for RustLayout (ADR-05, Phase 6).
//!
//! Every generator is a pure function `(pdk, kind, params) -> GeneratedCell`: identical inputs
//! give byte-identical, content-addressed masters (`<kind>__<sha256[..12]>`) carrying named
//! terminals (exact track-aligned landing rectangles; metadata only, never streamed as GDSII
//! labels) and [`rustlayout_edit::GeneratorMeta`] provenance. Rule values come from the
//! RustDRC decks via `rustlayout-tech`; device recognition targets the RustRCX extractor.
//!
//! [`PcellProvider`] implements [`rustlayout_edit::DeviceProvider`] and is installed by both the
//! GUI workbench and `rustlayout edit --ops`, so both paths generate identical geometry.

#![deny(unsafe_code)]

pub mod builder;
pub mod em;
pub mod em_run;
pub mod hbt;
pub mod hbt_rf;
pub mod jacobian;
pub mod mos;
pub mod mos_rf;
pub mod params;
pub mod passive;
pub mod probe;
pub mod recipe;
pub mod rf;
pub mod rf_passive;
pub mod rf_tline;
pub mod varactor;
pub mod via;

use std::collections::BTreeMap;
use std::sync::OnceLock;

use rustlayout_edit::{DeviceProvider, EditError, EditResult, ErrorCode, GeneratedCell};
use rustlayout_tech::canonical_pdk;

pub use builder::GENERATOR_VERSION;
pub use recipe::Recipe;

static RECIPES: [OnceLock<Result<Recipe, String>>; 3] =
    [OnceLock::new(), OnceLock::new(), OnceLock::new()];

/// Cached recipe of a PDK alias.
///
/// # Errors
/// Unknown PDK.
pub fn recipe(pdk: &str) -> EditResult<&'static Recipe> {
    let canon = canonical_pdk(pdk)
        .ok_or_else(|| EditError::new(ErrorCode::InvalidOp, format!("unknown PDK '{pdk}'")))?;
    let slot = match canon {
        "ihp-sg13g2" => &RECIPES[0],
        "sky130A" => &RECIPES[1],
        _ => &RECIPES[2],
    };
    slot.get_or_init(|| Recipe::new(canon))
        .as_ref()
        .map_err(|e| EditError::new(ErrorCode::Generator, e.clone()))
}

/// Generator kinds offered on a PDK (canonical names; aliases `nmos`, `pmos`, `res_poly`,
/// `cap_mim` also resolve).
#[must_use]
pub fn kinds(pdk: &str) -> Vec<&'static str> {
    let mut v: Vec<&'static str> = match canonical_pdk(pdk) {
        Some("ihp-sg13g2") => vec![
            "sg13_lv_nmos",
            "sg13_lv_pmos",
            "sg13_hv_nmos",
            "sg13_hv_pmos",
            "rhigh",
            "rppd",
            "rsil",
            "cap_cmim",
            "npn13G2",
            "npn13G2l",
            "npn13G2v",
            "sg13_hv_svaricap",
            "inductor2",
            "inductor3",
            "xfmr_planar",
            "xfmr_stacked",
            "cap_rfcmim",
            "bondpad",
            "pad_gsg",
            "pgs",
            "cpw",
            "gcpw",
            "msline",
            "coupler_90",
            "wilkinson",
        ],
        Some("sky130A") => vec![
            "sky130_fd_pr__nfet_01v8",
            "sky130_fd_pr__pfet_01v8",
            "sky130_fd_pr__res_high_po",
            "sky130_fd_pr__cap_mim_m3_1",
        ],
        Some(_) => vec!["nfet_03v3", "pfet_03v3", "ppolyf_u", "cap_mim_2f0fF"],
        None => Vec::new(),
    };
    v.extend(["cap_mom", "via_stack", "guard_ring", "matched_array"]);
    v
}

/// The RustLayout PCell library as a [`DeviceProvider`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PcellProvider;

impl DeviceProvider for PcellProvider {
    fn generate(
        &self,
        pdk: &str,
        kind: &str,
        params: &BTreeMap<String, String>,
    ) -> EditResult<GeneratedCell> {
        generate(pdk, kind, params)
    }
}

/// Generates `kind` on `pdk` (pure function). RF passive masters additionally carry their
/// default [`rustlayout_edit::EmRegion`] and hint-derived [`rustlayout_edit::EmPort`]s
/// ([`em::attach_em`]); every other master is unchanged.
///
/// # Errors
/// Unknown kind / PDK or invalid parameters.
pub fn generate(
    pdk: &str,
    kind: &str,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    let mut g = generate_geometry(pdk, kind, params)?;
    let meta_kind = g.cell.generator.as_ref().map(|m| m.kind.clone());
    em::attach_em(pdk, meta_kind.as_deref().unwrap_or(kind), &mut g);
    Ok(g)
}

fn generate_geometry(
    pdk: &str,
    kind: &str,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    let rc = recipe(pdk)?;
    if let Some(pmos) = mos::mos_kind(rc.pdk, kind) {
        return mos::generate_mos(rc, kind, pmos, params);
    }
    match kind {
        "matched_array" => mos::generate_matched(rc, params),
        "via_stack" => via::via_stack(rc, params),
        "guard_ring" => via::guard_ring(rc, params),
        "cap_mom" => passive::mom(rc, params),
        "npn13G2" | "npn13g2" if rc.pdk == "ihp-sg13g2" => {
            if hbt_rf::wants_rf(params) {
                hbt_rf::npn_rf(rc, kind, params)
            } else {
                hbt::npn13g2(rc, params)
            }
        }
        "npn13G2l" | "npn13g2l" | "npn13G2v" | "npn13g2v" => hbt_rf::npn_rf(rc, kind, params),
        "sg13_hv_svaricap" | "svaricap" => varactor::svaricap(rc, params),
        "inductor2" | "ind2" => rf_passive::inductor2(rc, params),
        "inductor3" | "ind3" => rf_passive::inductor3(rc, params),
        "xfmr_planar" | "xfmr_stacked" => rf_passive::xfmr(rc, kind, params),
        "cap_rfcmim" | "rfcmim" => rf_passive::cap_rfcmim(rc, params),
        "bondpad" => rf_passive::bondpad(rc, params),
        "pad_gsg" => rf_passive::pad_gsg(rc, params),
        "pgs" => rf_passive::pgs(rc, params),
        "cpw" | "gcpw" | "msline" => rf_tline::tline(rc, kind, params),
        "coupler_90" => rf_tline::coupler_90(rc, params),
        "wilkinson" => rf_tline::wilkinson(rc, params),
        _ => {
            if let Some(model) = passive::res_model(rc.pdk, kind) {
                return passive::resistor(rc, kind, model, params);
            }
            if let Some(model) = passive::mim_model(rc.pdk, kind) {
                return passive::mim(rc, kind, model, params);
            }
            Err(EditError::new(
                ErrorCode::InvalidOp,
                format!(
                    "unknown PCell kind '{kind}' on {} (known: {})",
                    rc.pdk,
                    kinds(rc.pdk).join(", ")
                ),
            ))
        }
    }
}
