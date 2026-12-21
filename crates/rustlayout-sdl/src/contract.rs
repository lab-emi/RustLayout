// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Locked Tier 1 contract shell: `abstract.json` -> `.rlayout` contract (outline + pin slots)
//! and live green / amber pin conformance markers as a `rustlayout.overlay.v1` overlay.

use rustlayout_core::{LayoutOverlay, MarkerSeverity, OverlayKind, OverlayMarker, OverlaySchema};
use rustlayout_edit::{ContractMeta, ContractPinSlot, LayoutDoc, LayoutOp, PinDirection, PinUse};
use rustlayout_lef::{MacroAbstractDoc, PinConformance, check_contract, layout_interface, pin_key};
use rustlayout_tech::TechRules;

use crate::build::{PinPlan, pin_ops};

/// Drawing pair of a LEF layer name.
#[must_use]
pub fn gds_of_lef_layer(t: &TechRules, layer: &str) -> Option<(u16, u16)> {
    t.metals
        .iter()
        .find(|m| m.stack_name.eq_ignore_ascii_case(layer) || m.name.eq_ignore_ascii_case(layer))
        .map(|m| m.gds)
}

/// The `.rlayout` contract of an abstract (outline + locked pin slots on drawing layers).
#[must_use]
pub fn contract_meta(t: &TechRules, a: &MacroAbstractDoc, source: Option<String>) -> ContractMeta {
    let mut pins = Vec::new();
    for p in &a.interface.pins {
        let Some((layer, purpose)) = gds_of_lef_layer(t, &p.layer) else {
            continue;
        };
        for r in &p.rects_dbu {
            pins.push(ContractPinSlot {
                name: p.name.clone(),
                layer,
                purpose,
                rect: *r,
                locked: p.locked,
                direction: Some(match p.direction.to_ascii_uppercase().as_str() {
                    "INPUT" => PinDirection::Input,
                    "OUTPUT" => PinDirection::Output,
                    _ => PinDirection::Inout,
                }),
            });
        }
    }
    ContractMeta {
        size_dbu: Some(a.interface.size_dbu),
        pins,
        interface_rev: Some(a.revs.interface_rev.clone()),
        source,
    }
}

/// Pin conformance markers (`green` = inside its locked slot, `amber` = moved / missing /
/// extra) as an overlay plus the per-pin list.
#[must_use]
pub fn pin_markers(
    doc: &LayoutDoc,
    t: &TechRules,
    a: &MacroAbstractDoc,
) -> (LayoutOverlay, Vec<PinConformance>) {
    let li = layout_interface(doc, t);
    let check = check_contract(&li, a);
    let mut markers = Vec::new();
    for p in &check.pins {
        let rects = if p.layout.is_empty() {
            &p.slot
        } else {
            &p.layout
        };
        for r in rects {
            markers.push(OverlayMarker {
                bbox_dbu: *r,
                severity: if p.marker == "green" {
                    MarkerSeverity::Info
                } else {
                    MarkerSeverity::Warning
                },
                category: format!("pin.{}", p.marker),
                label: format!("{} {} ({})", p.name, p.status, p.layer),
                value: None,
            });
        }
    }
    (
        LayoutOverlay {
            schema: OverlaySchema::V1,
            kind: OverlayKind::Generic,
            title: format!("Contract pins ({})", check.status),
            dbu_per_micron: f64::from(doc.dbu_per_um),
            heatmap: None,
            markers,
            frames: Vec::new(),
        },
        check.pins,
    )
}

/// Pin ops drawing every contract pin that is a port of the source (`ports`, matched by
/// [`pin_key`]) and not yet drawn in `cell` into its locked slot (drawing rectangle + label
/// pin, uids `pin.<key>.m` / `pin.<key>`), so a generated layout carries the contract
/// interface and the router attaches the port nets to it.
///
/// # Errors
/// Unknown PDK or a slot on an unknown metal.
pub fn slot_pin_ops(
    pdk: &str,
    t: &TechRules,
    a: &MacroAbstractDoc,
    doc: &LayoutDoc,
    cell: &str,
    ports: &[String],
) -> Result<Vec<LayoutOp>, String> {
    let drawn: std::collections::BTreeSet<String> = doc
        .cell(cell)
        .map(|c| c.pins.iter().map(|p| pin_key(&p.name)).collect())
        .unwrap_or_default();
    let ports: std::collections::BTreeMap<String, &String> =
        ports.iter().map(|p| (pin_key(p), p)).collect();
    let mut plans = Vec::new();
    for p in &a.interface.pins {
        let key = pin_key(&p.name);
        let (Some(net), false) = (ports.get(&key), drawn.contains(&key)) else {
            continue;
        };
        let Some(m) = t.metals.iter().find(|m| {
            m.stack_name.eq_ignore_ascii_case(&p.layer) || m.name.eq_ignore_ascii_case(&p.layer)
        }) else {
            return Err(format!(
                "contract pin '{}' on unknown layer '{}'",
                p.name, p.layer
            ));
        };
        let pin_use = match p.pin_use.to_ascii_uppercase().as_str() {
            "POWER" => PinUse::Power,
            "GROUND" => PinUse::Ground,
            "CLOCK" => PinUse::Clock,
            "ANALOG" => PinUse::Analog,
            _ if p.net_class.contains("analog") => PinUse::Analog,
            _ => PinUse::Signal,
        };
        let direction = match p.direction.to_ascii_uppercase().as_str() {
            "INPUT" => PinDirection::Input,
            "OUTPUT" => PinDirection::Output,
            _ => PinDirection::Inout,
        };
        if let Some(r) = p.rects_dbu.first() {
            plans.push(PinPlan {
                name: key.clone(),
                net: Some((*net).clone()),
                metal: m.name.clone(),
                rect: *r,
                direction,
                pin_use,
            });
        }
    }
    pin_ops(pdk, cell, &plans)
}
