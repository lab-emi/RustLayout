// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Plan-driven macro builder shared by agents (`rustlayout edit --ops`) and the GUI workbench.
//!
//! A [`MacroPlan`] (`rustlayout.sdl-build.v1`) names the netlist sources, an optional locked
//! contract (`abstract.json`), and per-block floorplans (outline, placement region or explicit
//! origins, sub-block instance origins, interface pins, net routing options). [`build_macro`]
//! turns it into **one** replayable `rustlayout.edit.v1` op list:
//!
//! 1. `create_cell` for every non-top block and `set_contract` for the top,
//! 2. per block (leaf blocks first): track-aligned `place_pcell`s of the PDK-bound devices,
//!    `place_instance`s of built sub-blocks (with pin-to-net `conns`), interface pins (drawing
//!    rectangle + labelled pin rectangle), and
//! 3. the primitive `add_route` / `add_via_stack` ops of a deterministic routing simulation
//!    (`rustlayout_route::route_plan`, rip-up rounds included) confined to the block outline.
//!
//! Routing is emitted as primitive ops (with named-terminal attachments, so ECO re-snapping
//! still works) instead of `route_net` requests: replaying the list through any session with
//! the PCell provider installed reproduces the simulated layout exactly.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use rustlayout_edit::{
    ApplyContext, EditBatch, EditSession, LayoutDoc, LayoutOp, PinDirection, PinUse, RouteOptions,
};
use rustlayout_route::{GridRouter, NetReport, RouteFailure, route_plan};
use rustlayout_tech::geom::Rect;
use serde::{Deserialize, Serialize};

use crate::bind::{BindOptions, Binding, ValueCheck, bind, bound_netlist};
use crate::netlist::{DevKind, Netlist, parse_spice};
use crate::place::{Placed, inst_name, inst_uid, master_bbox, pack_with, place_ops};

/// Build-plan schema id.
pub const BUILD_SCHEMA: &str = "rustlayout.sdl-build.v1";

/// Apply context with the RustLayout PCell library and router installed.
#[must_use]
pub fn providers() -> ApplyContext {
    ApplyContext {
        devices: Some(Arc::new(rustlayout_pcell::PcellProvider)),
        router: Some(Arc::new(GridRouter)),
        ..ApplyContext::default()
    }
}

/// Session over `doc` with the providers installed.
///
/// # Errors
/// Invalid document.
pub fn session(doc: LayoutDoc) -> Result<EditSession, String> {
    let mut s = EditSession::new(doc).map_err(|e| e.to_string())?;
    s.set_context(providers());
    Ok(s)
}

/// Applies `ops` to `doc` as one unlocked batch with the providers installed.
///
/// # Errors
/// Any op failure.
pub fn apply(doc: &LayoutDoc, ops: &[LayoutOp]) -> Result<LayoutDoc, String> {
    if ops.is_empty() {
        return Ok(doc.clone());
    }
    let mut s = session(doc.clone())?;
    s.apply_batch(EditBatch::new(String::new(), ops.to_vec()))
        .map_err(|e| e.to_string())?;
    Ok(s.doc().clone())
}

const fn default_rounds() -> usize {
    4
}

/// A macro build plan (`rustlayout.sdl-build.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroPlan {
    /// Schema id.
    pub schema: String,
    /// PDK id.
    pub pdk: String,
    /// SPICE / CDL sources (relative to the plan file), concatenated in order.
    pub sources: Vec<String>,
    /// Optional locked contract (`rusteda.macro-abstract.v1`) for the top block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<String>,
    /// Resistor width override (um) for device binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub res_w_um: Option<f64>,
    /// Per-device generator parameter overrides by reference designator (e.g. a resistor's
    /// `max_seg` or a capacitor's `w` to reshape it for the floorplan).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<String, BTreeMap<String, String>>,
    /// Rip-up rounds per block.
    #[serde(default = "default_rounds")]
    pub rounds: usize,
    /// Blocks in build order (sub-blocks first); the last one is the top cell.
    pub blocks: Vec<BlockPlan>,
}

/// One block (subcircuit) of a macro plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockPlan {
    /// Cell name (= subcircuit name).
    pub cell: String,
    /// Block outline; routing is confined to it.
    pub outline: Rect,
    /// Shelf-packing region for the block's devices (default: the outline).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<Rect>,
    /// Gap between packed devices (default: two routing tracks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<i64>,
    /// Gap between neighbouring PMOS devices and between rows of different classes
    /// (default: `gap`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub well_gap: Option<i64>,
    /// Place the flattened subcircuit (hierarchical reference designators such as
    /// `Xcmp/XM_n1`) directly in this cell instead of instantiating sub-blocks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flatten: bool,
    /// Placement groups: devices whose reference designator starts with one of a group's
    /// prefixes are packed into that group's region (first match wins).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<GroupPlan>,
    /// Explicit device origins by reference designator (these devices are not packed).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub place: BTreeMap<String, [i64; 2]>,
    /// Sub-block instance origins by reference designator.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub instances: BTreeMap<String, [i64; 2]>,
    /// Interface pins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<PinPlan>,
    /// Routing order and options (remaining nets follow, sorted, with default options).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<NetPlan>,
    /// Nets left unrouted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip: Vec<String>,
}

/// A placement group of a block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupPlan {
    /// Group name.
    pub name: String,
    /// Reference-designator prefixes.
    pub prefixes: Vec<String>,
    /// Shelf-packing region.
    pub region: Rect,
}

/// One interface pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinPlan {
    /// Pin name (label text).
    pub name: String,
    /// Net (defaults to the name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
    /// Deck metal (`m3`, `m4`, ...).
    pub metal: String,
    /// Pin rectangle.
    pub rect: Rect,
    /// Direction.
    #[serde(default)]
    pub direction: PinDirection,
    /// Use.
    #[serde(default, rename = "use")]
    pub pin_use: PinUse,
}

impl PinPlan {
    /// The pin's net.
    #[must_use]
    pub fn net(&self) -> &str {
        self.net.as_deref().unwrap_or(&self.name)
    }
}

/// Routing options of one net.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetPlan {
    /// Net.
    pub net: String,
    /// Options.
    #[serde(default)]
    pub options: RouteOptions,
}

/// Per-block build summary.
#[derive(Debug, Clone, Serialize)]
pub struct BlockReport {
    /// Cell.
    pub cell: String,
    /// Placed PDK devices.
    pub devices: usize,
    /// Placed sub-block instances.
    pub instances: usize,
    /// Interface pins.
    pub pins: usize,
    /// Routed nets.
    pub routed: Vec<NetReport>,
    /// Unroutable nets (empty on success).
    pub failed: Vec<RouteFailure>,
    /// Rip-up rounds used.
    pub rounds: usize,
    /// Ops emitted for this block.
    pub ops: usize,
}

/// A finished macro build.
#[derive(Debug, Clone)]
pub struct MacroBuild {
    /// The replayable op list (apply to `LayoutDoc::new(top, pdk, 1000)`).
    pub ops: Vec<LayoutOp>,
    /// The built document.
    pub doc: LayoutDoc,
    /// Per-block summaries.
    pub blocks: Vec<BlockReport>,
    /// Layout-bound LVS netlist (hierarchical) of the sources.
    pub lvs_netlist: String,
    /// R / C value checks of the bound devices.
    pub value_checks: Vec<ValueCheck>,
    /// Parsed sources.
    pub netlist: Netlist,
}

impl MacroPlan {
    /// Parses a plan.
    ///
    /// # Errors
    /// Invalid JSON or schema.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let p: Self = serde_json::from_str(text).map_err(|e| format!("build plan: {e}"))?;
        if p.schema != BUILD_SCHEMA {
            return Err(format!(
                "build plan schema '{}' is not {BUILD_SCHEMA}",
                p.schema
            ));
        }
        if p.blocks.is_empty() {
            return Err("build plan has no blocks".into());
        }
        Ok(p)
    }

    /// Top block.
    #[must_use]
    pub fn top(&self) -> &BlockPlan {
        &self.blocks[self.blocks.len() - 1]
    }

    /// Device binding options of the plan.
    #[must_use]
    pub fn bind_options(&self) -> BindOptions {
        BindOptions {
            res_w_um: self.res_w_um,
            overrides: self.overrides.clone(),
            ..BindOptions::default()
        }
    }
}

/// Pin ops: a drawing rectangle (the conductor) plus a pin on the metal's label purpose
/// (rectangle + port text), so DRC, extraction, and abstract export all see the pin.
///
/// # Errors
/// Unknown metal.
pub fn pin_ops(pdk: &str, cell: &str, pins: &[PinPlan]) -> Result<Vec<LayoutOp>, String> {
    let rc = rustlayout_pcell::recipe(pdk).map_err(|e| e.to_string())?;
    let mut ops = Vec::new();
    for p in pins {
        let m =
            rc.t.metal(&p.metal)
                .ok_or_else(|| format!("unknown pin metal '{}'", p.metal))?;
        let label = m.label.or(m.pin).unwrap_or(m.gds);
        ops.push(LayoutOp::AddRect {
            cell: cell.to_owned(),
            uid: Some(format!("pin.{}.m", p.name)),
            layer: m.gds.0,
            purpose: m.gds.1,
            rect: p.rect,
            net: Some(p.net().to_owned()),
        });
        ops.push(LayoutOp::AddPin {
            cell: cell.to_owned(),
            uid: Some(format!("pin.{}", p.name)),
            name: p.name.clone(),
            layer: label.0,
            purpose: label.1,
            rect: p.rect,
            direction: p.direction,
            pin_use: p.pin_use,
            net: (p.net() != p.name).then(|| p.net().to_owned()),
        });
    }
    Ok(ops)
}

/// Reads and concatenates the plan's sources (relative to `base`).
///
/// # Errors
/// Read / parse failures.
pub fn load_plan_sources(plan: &MacroPlan, base: &Path) -> Result<Netlist, String> {
    let mut text = String::new();
    for s in &plan.sources {
        let p = base.join(s);
        let t = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        text.push_str(&t);
        text.push('\n');
    }
    parse_spice(&text)
}

/// Loads the plan's contract, if any (relative to `base`).
///
/// # Errors
/// Read / schema failures.
pub fn load_plan_contract(
    plan: &MacroPlan,
    base: &Path,
) -> Result<Option<rustlayout_lef::MacroAbstractDoc>, String> {
    match &plan.contract {
        Some(c) => {
            let p = base.join(c);
            let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            Ok(Some(rustlayout_lef::MacroAbstractDoc::from_json(&text)?))
        }
        None => Ok(None),
    }
}

/// Builds the macro of `plan` (sources and contract resolved against `base`).
///
/// # Errors
/// Source, binding, placement, or op failures, and unroutable nets (listed).
pub fn build_macro(plan: &MacroPlan, base: &Path) -> Result<MacroBuild, String> {
    let nl = load_plan_sources(plan, base)?;
    let contract = load_plan_contract(plan, base)?;
    build_macro_with(plan, &nl, contract.as_ref(), plan.contract.clone())
}

/// [`build_macro`] over an already-parsed netlist and contract.
///
/// # Errors
/// See [`build_macro`].
pub fn build_macro_with(
    plan: &MacroPlan,
    nl: &Netlist,
    contract: Option<&rustlayout_lef::MacroAbstractDoc>,
    contract_source: Option<String>,
) -> Result<MacroBuild, String> {
    let rc = rustlayout_pcell::recipe(&plan.pdk).map_err(|e| e.to_string())?;
    let top = plan.top().cell.clone();
    let mut doc = LayoutDoc::new(&top, Some(plan.pdk.clone()), 1000).map_err(|e| e.to_string())?;
    let mut ops: Vec<LayoutOp> = Vec::new();
    let mut head: Vec<LayoutOp> = plan
        .blocks
        .iter()
        .filter(|b| b.cell != top)
        .map(|b| LayoutOp::CreateCell {
            name: b.cell.clone(),
        })
        .collect();
    if let Some(a) = contract {
        head.push(LayoutOp::SetContract {
            contract: Some(crate::contract::contract_meta(&rc.t, a, contract_source)),
        });
    }
    doc = apply(&doc, &head)?;
    ops.extend(head);
    let bo = plan.bind_options();
    let built: BTreeSet<&str> = plan.blocks.iter().map(|b| b.cell.as_str()).collect();
    let mut blocks = Vec::new();
    for b in &plan.blocks {
        let (block_ops, report, next) = build_block(plan, nl, &built, &bo, b, doc)?;
        doc = next;
        blocks.push(report);
        ops.extend(block_ops);
    }
    // Overrides are keyed by the reference designators the block uses, so a flattened top
    // gets a flat layout-bound netlist.
    let (lvs_netlist, value_checks) = if plan.top().flatten {
        let flat = nl.flatten(&top)?;
        let one = Netlist {
            subckts: [(top.clone(), flat)].into_iter().collect(),
            order: vec![top.clone()],
            pdk: nl.pdk.clone(),
        };
        bound_netlist(&plan.pdk, &one, &bo)?
    } else {
        bound_netlist(&plan.pdk, nl, &bo)?
    };
    Ok(MacroBuild {
        ops,
        doc,
        blocks,
        lvs_netlist,
        value_checks,
        netlist: nl.clone(),
    })
}

/// Bound PDK devices, sub-block instance ops, and the nets those instances touch.
type BlockDevices = (Vec<Binding>, Vec<LayoutOp>, BTreeSet<String>);

/// Devices of one block: bound PDK devices and sub-block instance ops.
fn block_devices(
    plan: &MacroPlan,
    nl: &Netlist,
    built: &BTreeSet<&str>,
    bo: &BindOptions,
    b: &BlockPlan,
) -> Result<BlockDevices, String> {
    let flat;
    let sub = if b.flatten {
        flat = nl.flatten(&b.cell)?;
        &flat
    } else {
        nl.subckts
            .get(&b.cell)
            .ok_or_else(|| format!("block '{}' is not a source subcircuit", b.cell))?
    };
    let mut bindings = Vec::new();
    let mut inst_ops = Vec::new();
    let mut nets = BTreeSet::new();
    for d in &sub.devices {
        match d.kind {
            DevKind::Inst => {
                let master = nl
                    .subckts
                    .get(&d.model)
                    .filter(|_| built.contains(d.model.as_str()))
                    .ok_or_else(|| {
                        format!(
                            "{}: sub-block '{}' is not built by the plan",
                            d.name, d.model
                        )
                    })?;
                let origin = *b.instances.get(&d.name).ok_or_else(|| {
                    format!("{}: no origin for sub-block instance {}", b.cell, d.name)
                })?;
                let conns: BTreeMap<String, String> = master
                    .ports
                    .iter()
                    .cloned()
                    .zip(d.nodes.iter().cloned())
                    .collect();
                nets.extend(conns.values().cloned());
                inst_ops.push(LayoutOp::PlaceInstance {
                    cell: b.cell.clone(),
                    uid: Some(inst_uid(&d.name)),
                    name: Some(inst_name(&d.name)),
                    master: d.model.clone(),
                    origin,
                    mirror_x: false,
                    angle_deg: 0,
                    schem_uid: Some(d.uid.clone()),
                    pcell: None,
                    array: None,
                    conns,
                });
            }
            DevKind::Diode => {}
            _ => {
                let bd = bind(&plan.pdk, d, bo)?;
                nets.extend(bd.conns.values().cloned());
                bindings.push(bd);
            }
        }
    }
    Ok((bindings, inst_ops, nets))
}

fn build_block(
    plan: &MacroPlan,
    nl: &Netlist,
    built: &BTreeSet<&str>,
    bo: &BindOptions,
    b: &BlockPlan,
    doc: LayoutDoc,
) -> Result<(Vec<LayoutOp>, BlockReport, LayoutDoc), String> {
    let rc = rustlayout_pcell::recipe(&plan.pdk).map_err(|e| e.to_string())?;
    let (bindings, inst_ops, mut nets) = block_devices(plan, nl, built, bo, b)?;
    let (fixed, packed): (Vec<Binding>, Vec<Binding>) = bindings
        .into_iter()
        .partition(|x| b.place.contains_key(&x.refdes));
    let mut placed: Vec<Placed> = Vec::new();
    for x in fixed {
        let origin = b.place[&x.refdes];
        let bb = master_bbox(&plan.pdk, &x)?;
        placed.push(Placed {
            uid: inst_uid(&x.refdes),
            name: inst_name(&x.refdes),
            origin,
            bbox: [
                bb[0] + origin[0],
                bb[1] + origin[1],
                bb[2] + origin[0],
                bb[3] + origin[1],
            ],
            binding: x,
        });
    }
    let gap = b.gap.unwrap_or(2 * rc.t.track_pitch);
    let gaps = [gap, b.well_gap.unwrap_or(gap)];
    let mut buckets: Vec<(Rect, Vec<Binding>)> =
        b.groups.iter().map(|g| (g.region, Vec::new())).collect();
    let mut rest = Vec::new();
    for x in packed {
        match b
            .groups
            .iter()
            .position(|g| g.prefixes.iter().any(|p| x.refdes.starts_with(p.as_str())))
        {
            Some(i) => buckets[i].1.push(x),
            None => rest.push(x),
        }
    }
    buckets.push((b.region.unwrap_or(b.outline), rest));
    for (region, items) in buckets {
        if !items.is_empty() {
            placed.extend(pack_with(
                &plan.pdk,
                &items,
                region,
                rc.t.track_pitch,
                gaps,
            )?);
        }
    }
    let mut block_ops = place_ops(&b.cell, &placed);
    let instances = inst_ops.len();
    block_ops.extend(inst_ops);
    block_ops.extend(pin_ops(&plan.pdk, &b.cell, &b.pins)?);
    nets.extend(b.pins.iter().map(|p| p.net().to_owned()));
    let doc = apply(&doc, &block_ops)?;
    // Routing: listed nets first (in order, with their options), then the rest sorted.
    let mut route: Vec<(String, RouteOptions)> = Vec::new();
    let mut listed = BTreeSet::new();
    for n in &b.nets {
        let mut o = n.options.clone();
        o.region.get_or_insert(b.outline);
        listed.insert(n.net.clone());
        route.push((n.net.clone(), o));
    }
    for n in &nets {
        if !listed.contains(n) && !b.skip.contains(n) {
            route.push((
                n.clone(),
                RouteOptions {
                    region: Some(b.outline),
                    ..RouteOptions::default()
                },
            ));
        }
    }
    let mut out = route_plan(&doc, &b.cell, &route, plan.rounds).map_err(|e| e.to_string())?;
    name_route_ops(&b.cell, &mut out.ops);
    if !out.failed.is_empty() {
        let list: Vec<String> = out
            .failed
            .iter()
            .map(|f| format!("{} ({}) {:?}->{:?}", f.net, f.reason, f.from, f.to))
            .collect();
        return Err(format!(
            "block '{}': {} net(s) unroutable after {} round(s): {}",
            b.cell,
            out.failed.len(),
            out.rounds,
            list.join("; ")
        ));
    }
    let doc = apply(&doc, &out.ops)?;
    block_ops.extend(out.ops);
    let report = BlockReport {
        cell: b.cell.clone(),
        devices: placed.len(),
        instances,
        pins: b.pins.len(),
        routed: out.routed,
        failed: out.failed,
        rounds: out.rounds,
        ops: block_ops.len(),
    };
    Ok((block_ops, report, doc))
}

/// Gives every routed primitive a stable explicit uid (`<cell>.rt.<net>.<k>` /
/// `<cell>.via.<net>.<k>`), so replaying the op list as one batch yields the same document as
/// the incremental build (implicit uids derive from the revision at apply time).
fn name_route_ops(cell: &str, ops: &mut [LayoutOp]) {
    name_route_ops_in(None, cell, ops);
}

/// Assigns deterministic route uids like `name_route_ops`, skipping every uid already used in `doc`'s `cell` (ECO routes added to
/// a routed layout continue the per-net sequence instead of colliding).
pub fn name_route_ops_in(doc: Option<&LayoutDoc>, cell: &str, ops: &mut [LayoutOp]) {
    let used: BTreeSet<String> = doc
        .and_then(|d| d.cell(cell))
        .map(|c| {
            c.shapes
                .iter()
                .map(|s| s.uid.clone())
                .chain(c.pins.iter().map(|p| p.uid.clone()))
                .chain(c.texts.iter().map(|t| t.uid.clone()))
                .chain(c.instances.iter().map(|i| i.uid.clone()))
                .collect()
        })
        .unwrap_or_default();
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let mut seq: BTreeMap<(bool, String), usize> = BTreeMap::new();
    for op in ops {
        let (is_via, net, uid) = match op {
            LayoutOp::AddRoute { net, uid, .. } => (false, net.clone(), uid),
            LayoutOp::AddViaStack { net, uid, .. } => (true, net.clone().unwrap_or_default(), uid),
            _ => continue,
        };
        if uid.is_some() {
            continue;
        }
        let k = seq.entry((is_via, net.clone())).or_insert(0);
        let tag = if is_via { "via" } else { "rt" };
        let id = loop {
            let mut id = format!("{}.{tag}.{}.{k}", clean(cell), clean(&net));
            id.truncate(128);
            *k += 1;
            if !used.contains(&id) {
                break id;
            }
        };
        *uid = Some(id);
    }
}
