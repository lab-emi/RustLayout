// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `rustlayout-lef`: Tier 2 abstract export for RustLayout (ADR-05, Phase 6).
//!
//! - [`check_contract`] compares a layout's real outline, top-cell pins, and route-through
//!   layer usage against a locked `rusteda.macro-abstract.v1` contract. Every contract pin
//!   gets a green (`ok`) or amber (`moved` / `missing`) conformance marker; layout pins absent
//!   from the contract are `extra`.
//! - [`export`] produces the outcome: **conforming** (the contract interface is kept verbatim,
//!   so `interface_rev` is unchanged and the integrator re-runs only GDS merge + DRC/LVS) or
//!   **deviation** (the real interface with a structured diff and a new `interface_rev`).
//! - [`write_lef`] writes a `CLASS BLOCK` LEF macro: track-aligned pin ports and a blanket
//!   `OBS` per obstructed layer with spacing-grown pin cutouts.

#![deny(unsafe_code)]

pub mod abstract_doc;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use rustlayout_edit::LayoutDoc;
use rustlayout_tech::TechRules;
use rustlayout_tech::geom::{Rect, bbox_of, flatten};
use serde::Serialize;

pub use abstract_doc::{
    AbstractObs, AbstractPin, AbstractSource, AreaEstimatorInfo, ArtifactRef, CheckEvidence,
    ContractEvidence, MACRO_ABSTRACT_SCHEMA, MacroAbstractDoc, MacroEvidence, MacroInterface,
    MacroRevs, MacroTimingStub, MacroViews, PexEvidence, PinTimingStub, canonical_json,
    canonical_sha256, sha256_hex,
};

/// LEF layer name (process-stack conductor name) of a GDS pair on a metal.
#[must_use]
pub fn lef_layer_of(t: &TechRules, pair: (u16, u16)) -> Option<String> {
    t.metals
        .iter()
        .find(|m| m.gds == pair || m.pin == Some(pair) || m.label == Some(pair))
        .map(|m| m.stack_name.clone())
}

/// Bus-bit tolerant pin-name key (`dac_code[7]` == `dac_code_7`).
#[must_use]
pub fn pin_key(name: &str) -> String {
    name.replace('[', "_").replace(']', "")
}

/// A pin of the real layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LayoutPin {
    /// Pin name as drawn.
    pub name: String,
    /// LEF layer name.
    pub layer: String,
    /// Pin rectangles.
    pub rects: Vec<Rect>,
}

/// Real interface of a layout's top cell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LayoutInterface {
    /// Outline `[w, h]`: the contract outline when set and respected, else the real extent.
    pub size_dbu: [i64; 2],
    /// Pins (sorted by name, then layer).
    pub pins: Vec<LayoutPin>,
    /// LEF layers carrying any geometry.
    pub used_layers: BTreeSet<String>,
}

/// Extracts the real interface of `doc`'s top cell.
#[must_use]
pub fn layout_interface(doc: &LayoutDoc, t: &TechRules) -> LayoutInterface {
    let top = doc.top_cell.as_str();
    let flat = flatten(doc, top, None);
    let bb = bbox_of(flat.iter().map(|r| r.rect));
    // The contract outline when every shape lies inside it; otherwise the real extent (so
    // geometry spilling past the outline reports `outline_changed`).
    let size = match (doc.contract.as_ref().and_then(|c| c.size_dbu), bb) {
        (Some([w, h]), Some(b)) if b[0] < 0 || b[1] < 0 || b[2] > w || b[3] > h => {
            [b[2].max(w) - b[0].min(0), b[3].max(h) - b[1].min(0)]
        }
        (Some(s), _) => s,
        (None, Some(b)) => [b[2], b[3]],
        (None, None) => [0, 0],
    };
    let mut pins: BTreeMap<(String, String), Vec<Rect>> = BTreeMap::new();
    if let Some(c) = doc.cell(top) {
        for p in &c.pins {
            let Some(layer) = lef_layer_of(t, (p.layer, p.purpose)) else {
                continue;
            };
            pins.entry((p.name.clone(), layer))
                .or_default()
                .push(p.rect);
        }
    }
    let used_layers = flat
        .iter()
        .filter_map(|r| lef_layer_of(t, (r.layer, r.purpose)))
        .collect();
    LayoutInterface {
        size_dbu: size,
        pins: pins
            .into_iter()
            .map(|((name, layer), mut rects)| {
                rects.sort_unstable();
                rects.dedup();
                LayoutPin { name, layer, rects }
            })
            .collect(),
        used_layers,
    }
}

/// Conformance of one contract pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PinConformance {
    /// Contract pin name.
    pub name: String,
    /// `ok` (green), `moved` / `missing` (amber), or `extra` (layout-only).
    pub status: String,
    /// Contract layer.
    pub layer: String,
    /// Contract slot rectangles.
    pub slot: Vec<Rect>,
    /// Layout rectangles.
    pub layout: Vec<Rect>,
    /// Marker color for viewers (`green` / `amber`).
    pub marker: String,
}

/// Structured interface diff.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct InterfaceDiff {
    /// Real outline differs from the contract outline.
    pub outline_changed: bool,
    /// Contract outline.
    pub contract_size_dbu: [i64; 2],
    /// Real outline.
    pub layout_size_dbu: [i64; 2],
    /// Pins drawn outside their locked slot (or on another layer).
    pub moved_pins: Vec<String>,
    /// Contract pins not drawn.
    pub missing_pins: Vec<String>,
    /// Drawn pins not in the contract.
    pub extra_pins: Vec<String>,
    /// Route-through layers carrying macro geometry.
    pub route_through_violations: Vec<String>,
}

impl InterfaceDiff {
    /// No difference.
    #[must_use]
    pub fn conforming(&self) -> bool {
        !self.outline_changed
            && self.moved_pins.is_empty()
            && self.missing_pins.is_empty()
            && self.extra_pins.is_empty()
            && self.route_through_violations.is_empty()
    }
}

/// Contract check result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContractCheck {
    /// `conforming` or `deviation`.
    pub status: String,
    /// Diff.
    pub diff: InterfaceDiff,
    /// Per-pin markers (contract order, then extras).
    pub pins: Vec<PinConformance>,
}

fn inside(r: Rect, slot: Rect) -> bool {
    r[0] >= slot[0] && r[1] >= slot[1] && r[2] <= slot[2] && r[3] <= slot[3]
}

/// Checks a layout against a contract.
#[must_use]
pub fn check_contract(li: &LayoutInterface, contract: &MacroAbstractDoc) -> ContractCheck {
    let ci = &contract.interface;
    let mut diff = InterfaceDiff {
        outline_changed: li.size_dbu != ci.size_dbu,
        contract_size_dbu: ci.size_dbu,
        layout_size_dbu: li.size_dbu,
        ..InterfaceDiff::default()
    };
    let mut by_key: BTreeMap<String, Vec<&LayoutPin>> = BTreeMap::new();
    for p in &li.pins {
        by_key.entry(pin_key(&p.name)).or_default().push(p);
    }
    let mut seen = BTreeSet::new();
    let mut pins = Vec::new();
    for cp in &ci.pins {
        let key = pin_key(&cp.name);
        seen.insert(key.clone());
        let drawn = by_key.get(&key).cloned().unwrap_or_default();
        let layout: Vec<Rect> = drawn.iter().flat_map(|p| p.rects.clone()).collect();
        let status = if drawn.is_empty() {
            diff.missing_pins.push(cp.name.clone());
            "missing"
        } else if drawn.iter().all(|p| {
            p.layer == cp.layer
                && p.rects
                    .iter()
                    .all(|r| cp.rects_dbu.iter().any(|s| inside(*r, *s)))
        }) {
            "ok"
        } else {
            diff.moved_pins.push(cp.name.clone());
            "moved"
        };
        pins.push(PinConformance {
            name: cp.name.clone(),
            status: status.to_owned(),
            layer: cp.layer.clone(),
            slot: cp.rects_dbu.clone(),
            layout,
            marker: if status == "ok" { "green" } else { "amber" }.to_owned(),
        });
    }
    for (key, drawn) in &by_key {
        if seen.contains(key) {
            continue;
        }
        let name = drawn[0].name.clone();
        diff.extra_pins.push(name.clone());
        pins.push(PinConformance {
            name,
            status: "extra".into(),
            layer: drawn[0].layer.clone(),
            slot: Vec::new(),
            layout: drawn.iter().flat_map(|p| p.rects.clone()).collect(),
            marker: "amber".into(),
        });
    }
    diff.route_through_violations = ci
        .route_through
        .iter()
        .filter(|l| li.used_layers.contains(*l))
        .cloned()
        .collect();
    ContractCheck {
        status: if diff.conforming() {
            "conforming"
        } else {
            "deviation"
        }
        .into(),
        diff,
        pins,
    }
}

/// Export inputs that bind views.
#[derive(Debug, Clone, Default)]
pub struct ExportViews {
    /// Layout path recorded in `source.layout`.
    pub layout_path: Option<String>,
    /// Layout revision recorded in `source.layout_rev`.
    pub layout_rev: Option<String>,
    /// Written LEF `(path, bytes)`.
    pub lef: Option<(String, Vec<u8>)>,
    /// Written GDS `(path, bytes)`.
    pub gds: Option<(String, Vec<u8>)>,
}

/// Export outcome.
#[derive(Debug, Clone, Serialize)]
pub struct ExportReport {
    /// `conforming` or `deviation`.
    pub status: String,
    /// Interface revision stated by the contract.
    pub contract_interface_rev: String,
    /// The contract's stated revision equals its recomputed revision.
    pub contract_rev_valid: bool,
    /// Interface revision of the exported abstract.
    pub interface_rev: String,
    /// `interface_rev == contract_interface_rev`.
    pub interface_rev_unchanged: bool,
    /// Body revision of the exported abstract.
    pub body_rev: String,
    /// Diff.
    pub diff: InterfaceDiff,
    /// Pin markers.
    pub pins: Vec<PinConformance>,
    /// Updated abstract document.
    #[serde(skip)]
    pub abstract_doc: MacroAbstractDoc,
}

/// Exports the Tier 2 abstract of `doc` against `contract`.
///
/// # Errors
/// Serialization failure.
pub fn export(
    doc: &LayoutDoc,
    t: &TechRules,
    contract: &MacroAbstractDoc,
    views: &ExportViews,
) -> Result<ExportReport, String> {
    let li = layout_interface(doc, t);
    let check = check_contract(&li, contract);
    let computed = contract.compute_interface_rev()?;
    let mut out = contract.clone();
    if check.status != "conforming" {
        // Real interface: outline and drawn pins (contract metadata kept per name).
        let mut iface = contract.interface.clone();
        iface.size_dbu = li.size_dbu;
        let meta: BTreeMap<String, &AbstractPin> = contract
            .interface
            .pins
            .iter()
            .map(|p| (pin_key(&p.name), p))
            .collect();
        iface.pins = li
            .pins
            .iter()
            .map(|lp| {
                let m = meta.get(&pin_key(&lp.name));
                AbstractPin {
                    name: m.map_or_else(|| lp.name.clone(), |m| m.name.clone()),
                    direction: m.map_or_else(|| "INOUT".into(), |m| m.direction.clone()),
                    pin_use: m.map_or_else(|| "SIGNAL".into(), |m| m.pin_use.clone()),
                    layer: lp.layer.clone(),
                    rects_dbu: lp.rects.clone(),
                    edge: m.map_or_else(|| edge_of(lp, li.size_dbu), |m| m.edge.clone()),
                    locked: false,
                    net_class: m.map_or_else(|| "digital_signal".into(), |m| m.net_class.clone()),
                }
            })
            .collect();
        out.interface = iface;
    }
    out.source.layout = views.layout_path.clone().or(out.source.layout);
    out.source.layout_rev = views.layout_rev.clone().or(out.source.layout_rev);
    if let Some((p, b)) = &views.lef {
        out.views.lef = Some(ArtifactRef {
            path: p.clone(),
            sha256: sha256_hex(b),
        });
    }
    if let Some((p, b)) = &views.gds {
        out.views.gds_real = Some(ArtifactRef {
            path: p.clone(),
            sha256: sha256_hex(b),
        });
    }
    out.refresh_revs()?;
    out.evidence.contract.status.clone_from(&check.status);
    out.evidence.contract.interface_rev = Some(out.revs.interface_rev.clone());
    Ok(ExportReport {
        status: check.status,
        contract_interface_rev: contract.revs.interface_rev.clone(),
        contract_rev_valid: computed == contract.revs.interface_rev,
        interface_rev_unchanged: out.revs.interface_rev == contract.revs.interface_rev,
        interface_rev: out.revs.interface_rev.clone(),
        body_rev: out.revs.body_rev.clone(),
        diff: check.diff,
        pins: check.pins,
        abstract_doc: out,
    })
}

fn edge_of(p: &LayoutPin, size: [i64; 2]) -> String {
    let Some(r) = p.rects.first() else {
        return String::new();
    };
    let d = [r[0], r[1], size[0] - r[2], size[1] - r[3]];
    let i = (0..4).min_by_key(|&i| (d[i], i)).unwrap_or(0);
    ["W", "S", "E", "N"][i].into()
}

fn um(v: i64, dbu: u32) -> String {
    let d = i64::from(dbu.max(1));
    let sign = if v < 0 { "-" } else { "" };
    let a = v.abs();
    format!("{sign}{}.{:03}", a / d, (a % d) * 1000 / d)
}

/// Outline minus `holes`, as deterministic rectangles (vertical slabs, merged).
fn subtract(outline: Rect, holes: &[Rect]) -> Vec<Rect> {
    let holes: Vec<Rect> = holes
        .iter()
        .filter_map(|h| {
            let c = [
                h[0].max(outline[0]),
                h[1].max(outline[1]),
                h[2].min(outline[2]),
                h[3].min(outline[3]),
            ];
            (c[0] < c[2] && c[1] < c[3]).then_some(c)
        })
        .collect();
    let mut xs: Vec<i64> = vec![outline[0], outline[2]];
    for h in &holes {
        xs.push(h[0]);
        xs.push(h[2]);
    }
    xs.sort_unstable();
    xs.dedup();
    let mut out: Vec<Rect> = Vec::new();
    for w in xs.windows(2) {
        let (x0, x1) = (w[0], w[1]);
        let mut cuts: Vec<(i64, i64)> = holes
            .iter()
            .filter(|h| h[0] < x1 && h[2] > x0)
            .map(|h| (h[1], h[3]))
            .collect();
        cuts.sort_unstable();
        let mut y = outline[1];
        let mut spans = Vec::new();
        for (a, b) in cuts {
            if a > y {
                spans.push((y, a));
            }
            y = y.max(b);
        }
        if y < outline[3] {
            spans.push((y, outline[3]));
        }
        for (a, b) in spans {
            if let Some(prev) = out
                .iter_mut()
                .find(|r| r[2] == x0 && r[1] == a && r[3] == b)
            {
                prev[2] = x1;
            } else {
                out.push([x0, a, x1, b]);
            }
        }
    }
    out.sort_unstable();
    out
}

/// Writes a `CLASS BLOCK` LEF macro for `abs` (pins from its interface; one blanket `OBS` per
/// obstructed layer with pin cutouts grown by the layer spacing).
#[must_use]
pub fn write_lef(abs: &MacroAbstractDoc, t: &TechRules) -> String {
    let i = &abs.interface;
    let dbu = abs.dbu_per_um;
    let [w, h] = i.size_dbu;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "VERSION 5.8 ;\nBUSBITCHARS \"[]\" ;\nDIVIDERCHAR \"/\" ;\n\nUNITS\n  DATABASE MICRONS {dbu} ;\nEND UNITS\n"
    );
    let _ = writeln!(s, "MACRO {}", abs.master);
    let _ = writeln!(s, "  CLASS BLOCK ;");
    let _ = writeln!(s, "  ORIGIN 0 0 ;");
    let _ = writeln!(s, "  FOREIGN {} 0 0 ;", abs.master);
    let _ = writeln!(s, "  SIZE {} BY {} ;", um(w, dbu), um(h, dbu));
    let mut sym = Vec::new();
    for o in &i.orientations {
        match o.as_str() {
            "FS" | "S" => sym.push("X"),
            "FN" => sym.push("Y"),
            _ => {}
        }
        if o == "S" {
            sym.push("Y");
        }
    }
    sym.sort_unstable();
    sym.dedup();
    if !sym.is_empty() {
        let _ = writeln!(s, "  SYMMETRY {} ;", sym.join(" "));
    }
    for p in &i.pins {
        let _ = writeln!(s, "  PIN {}", p.name);
        let _ = writeln!(s, "    DIRECTION {} ;", p.direction.to_ascii_uppercase());
        let _ = writeln!(s, "    USE {} ;", p.pin_use.to_ascii_uppercase());
        let _ = writeln!(s, "    PORT\n      LAYER {} ;", p.layer);
        for r in &p.rects_dbu {
            let _ = writeln!(
                s,
                "        RECT {} {} {} {} ;",
                um(r[0], dbu),
                um(r[1], dbu),
                um(r[2], dbu),
                um(r[3], dbu)
            );
        }
        let _ = writeln!(s, "    END\n  END {}", p.name);
    }
    if !i.obs.is_empty() {
        let _ = writeln!(s, "  OBS");
        for o in &i.obs {
            let space = t
                .metals
                .iter()
                .find(|m| m.stack_name == o.layer)
                .map_or(0, |m| m.space);
            let rects = if o.policy == "blanket" {
                let holes: Vec<Rect> = i
                    .pins
                    .iter()
                    .filter(|p| p.layer == o.layer)
                    .flat_map(|p| p.rects_dbu.iter().copied())
                    .map(|r| [r[0] - space, r[1] - space, r[2] + space, r[3] + space])
                    .collect();
                subtract([0, 0, w, h], &holes)
            } else {
                o.rects_dbu.clone()
            };
            let _ = writeln!(s, "    LAYER {} ;", o.layer);
            for r in rects {
                let _ = writeln!(
                    s,
                    "      RECT {} {} {} {} ;",
                    um(r[0], dbu),
                    um(r[1], dbu),
                    um(r[2], dbu),
                    um(r[3], dbu)
                );
            }
        }
        let _ = writeln!(s, "  END");
    }
    let _ = writeln!(s, "END {}\n\nEND LIBRARY", abs.master);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtract_cuts_holes() {
        let r = subtract([0, 0, 100, 100], &[[90, 40, 110, 60]]);
        let area: i64 = r.iter().map(|r| (r[2] - r[0]) * (r[3] - r[1])).sum();
        assert_eq!(area, 100 * 100 - 10 * 20);
        assert!(
            r.iter()
                .all(|x| !(x[0] < 100 && x[2] > 90 && x[1] < 60 && x[3] > 40))
        );
    }

    #[test]
    fn microns_are_exact() {
        assert_eq!(um(60_000, 1000), "60.000");
        assert_eq!(um(-150, 1000), "-0.150");
        assert_eq!(pin_key("dac_code[7]"), "dac_code_7");
    }
}
