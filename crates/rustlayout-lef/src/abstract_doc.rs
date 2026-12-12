// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room reader/writer of the `rusteda.macro-abstract.v1` contract (`abstract.json`).
//!
//! The field set, optionality, and serialization mirror the published schema so the canonical
//! revisions computed here are byte-for-byte those of the flow:
//! `interface_rev = "sha256:" + hex(SHA-256(canonical({master, pdk, dbu_per_um, interface,
//! timing})))` and `body_rev` over `{gds_real, cdl, pex_spice, spef}`, where `canonical` sorts
//! every object's keys and emits compact JSON.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Schema id.
pub const MACRO_ABSTRACT_SCHEMA: &str = "rusteda.macro-abstract.v1";

const fn default_dbu() -> u32 {
    1000
}

/// Macro abstract document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroAbstractDoc {
    /// Always [`MACRO_ABSTRACT_SCHEMA`].
    pub schema: String,
    /// Master (macro) name.
    pub master: String,
    /// PDK id.
    pub pdk: String,
    /// Database units per micrometer.
    #[serde(default = "default_dbu")]
    pub dbu_per_um: u32,
    /// Source provenance.
    pub source: AbstractSource,
    /// Physical interface.
    pub interface: MacroInterface,
    /// Timing stub.
    pub timing: MacroTimingStub,
    /// Bound views.
    pub views: MacroViews,
    /// Verification evidence.
    pub evidence: MacroEvidence,
    /// Revisions.
    pub revs: MacroRevs,
}

/// Source provenance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbstractSource {
    /// Schematic path.
    pub schem: String,
    /// Electrical revision.
    pub elec_rev: String,
    /// Layout path.
    pub layout: Option<String>,
    /// Layout revision.
    pub layout_rev: Option<String>,
}

/// Physical interface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroInterface {
    /// Outline `[w, h]`.
    pub size_dbu: [i64; 2],
    /// Allowed orientations.
    pub orientations: Vec<String>,
    /// Halo `[l, b, r, t]`.
    pub halo_dbu: [i64; 4],
    /// Pins.
    pub pins: Vec<AbstractPin>,
    /// Obstructions.
    pub obs: Vec<AbstractObs>,
    /// Layers the integrator may route over the macro.
    pub route_through: Vec<String>,
    /// Area estimator provenance.
    pub estimator: Option<AreaEstimatorInfo>,
}

/// Interface pin (locked slot).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbstractPin {
    /// Name.
    pub name: String,
    /// `INPUT` / `OUTPUT` / `INOUT`.
    pub direction: String,
    /// `SIGNAL` / `ANALOG` / `POWER` / `GROUND` / `CLOCK`.
    #[serde(rename = "use")]
    pub pin_use: String,
    /// LEF layer name.
    pub layer: String,
    /// Slot rectangles.
    pub rects_dbu: Vec<[i64; 4]>,
    /// Edge `N`/`S`/`E`/`W`.
    pub edge: String,
    /// Locked by the integrator.
    pub locked: bool,
    /// Net class.
    pub net_class: String,
}

/// Obstruction policy of one layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbstractObs {
    /// LEF layer name.
    pub layer: String,
    /// `blanket` or `explicit`.
    pub policy: String,
    /// Explicit rectangles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rects_dbu: Vec<[i64; 4]>,
}

/// Area estimator provenance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AreaEstimatorInfo {
    /// Estimator kind.
    pub kind: String,
    /// Routing factor.
    pub k_route: f64,
    /// Confidence.
    pub confidence_pct: u8,
}

/// Timing stub.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroTimingStub {
    /// Model kind.
    pub model: String,
    /// Per-pin data.
    pub pins: BTreeMap<String, PinTimingStub>,
    /// SDC path.
    pub sdc: Option<String>,
}

/// Per-pin timing data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinTimingStub {
    /// Pin capacitance (fF).
    pub cap_ff: f64,
}

/// Bound views.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroViews {
    /// LEF.
    pub lef: Option<ArtifactRef>,
    /// Liberty per corner.
    pub lib: BTreeMap<String, ArtifactRef>,
    /// Verilog stub.
    pub verilog: Option<ArtifactRef>,
    /// Real GDSII.
    pub gds_real: Option<ArtifactRef>,
    /// Preview GDSII.
    pub gds_preview: Option<ArtifactRef>,
    /// CDL.
    pub cdl: Option<ArtifactRef>,
    /// Extracted SPICE.
    pub pex_spice: Option<ArtifactRef>,
    /// SPEF.
    pub spef: Option<ArtifactRef>,
}

/// Content-addressed artifact reference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    /// Path.
    pub path: String,
    /// `sha256:<hex>` of the bytes.
    pub sha256: String,
}

/// Verification evidence.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroEvidence {
    /// Contract status.
    pub contract: ContractEvidence,
    /// DRC.
    pub drc: CheckEvidence,
    /// LVS.
    pub lvs: CheckEvidence,
    /// PEX.
    pub pex: PexEvidence,
}

/// Contract status evidence.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractEvidence {
    /// `unlocked` / `locked` / `conforming` / `deviation`.
    pub status: String,
    /// Interface revision the status refers to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface_rev: Option<String>,
}

/// DRC / LVS evidence.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckEvidence {
    /// `unverified` / `failing` / `clean` / `pass`.
    pub status: String,
    /// Layout revision checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout_rev: Option<String>,
    /// Electrical revision checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elec_rev: Option<String>,
}

/// PEX evidence.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PexEvidence {
    /// `absent` / `unverified` / `failing` / `verified`.
    pub status: String,
    /// Layout revision extracted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout_rev: Option<String>,
}

/// Revisions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroRevs {
    /// Interface revision.
    pub interface_rev: String,
    /// Body revision.
    pub body_rev: String,
}

/// Canonical JSON (every object's keys sorted, compact).
///
/// # Errors
/// Serialization failure.
pub fn canonical_json(value: &impl Serialize) -> Result<Vec<u8>, String> {
    let mut v = serde_json::to_value(value).map_err(|e| e.to_string())?;
    v.sort_all_objects();
    serde_json::to_vec(&v).map_err(|e| e.to_string())
}

/// `sha256:<hex>` of the canonical JSON.
///
/// # Errors
/// Serialization failure.
pub fn canonical_sha256(value: &impl Serialize) -> Result<String, String> {
    Ok(sha256_hex(&canonical_json(value)?))
}

/// `sha256:<hex>` of raw bytes.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

impl MacroAbstractDoc {
    /// Parses and validates the schema id.
    ///
    /// # Errors
    /// Malformed JSON or a wrong schema id.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let d: Self =
            serde_json::from_str(text).map_err(|e| format!("invalid abstract.json: {e}"))?;
        if d.schema != MACRO_ABSTRACT_SCHEMA {
            return Err(format!(
                "unsupported abstract schema '{}' (expected '{MACRO_ABSTRACT_SCHEMA}')",
                d.schema
            ));
        }
        Ok(d)
    }

    /// Pretty JSON with a trailing newline.
    ///
    /// # Errors
    /// Serialization failure.
    pub fn to_pretty_json(&self) -> Result<String, String> {
        let mut s = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        s.push('\n');
        Ok(s)
    }

    /// Interface revision of an interface + timing under this document's identity.
    ///
    /// # Errors
    /// Serialization failure.
    pub fn interface_rev_of(
        &self,
        interface: &MacroInterface,
        timing: &MacroTimingStub,
    ) -> Result<String, String> {
        canonical_sha256(&serde_json::json!({
            "master": self.master, "pdk": self.pdk, "dbu_per_um": self.dbu_per_um,
            "interface": interface, "timing": timing
        }))
    }

    /// Interface revision of this document.
    ///
    /// # Errors
    /// Serialization failure.
    pub fn compute_interface_rev(&self) -> Result<String, String> {
        self.interface_rev_of(&self.interface, &self.timing)
    }

    /// Body revision of this document.
    ///
    /// # Errors
    /// Serialization failure.
    pub fn compute_body_rev(&self) -> Result<String, String> {
        canonical_sha256(&serde_json::json!({
            "gds_real": self.views.gds_real, "cdl": self.views.cdl,
            "pex_spice": self.views.pex_spice, "spef": self.views.spef
        }))
    }

    /// Recomputes both revisions.
    ///
    /// # Errors
    /// Serialization failure.
    pub fn refresh_revs(&mut self) -> Result<(), String> {
        self.revs.interface_rev = self.compute_interface_rev()?;
        self.revs.body_rev = self.compute_body_rev()?;
        Ok(())
    }
}
