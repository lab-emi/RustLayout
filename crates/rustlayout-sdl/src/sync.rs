// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Non-destructive 3-way ECO sync (Case A, schematic -> layout).
//!
//! The three sides are the **base** (the bindings recorded in the sync ledger at the last
//! sync), **theirs** (the bindings of the current source), and **ours** (the layout's PCell
//! instances, matched by `schem_uid`). A key changed only in the schematic is applied with
//! `set_pcell_params` (regenerating just that master in place; terminal-attached routes
//! re-snap or become targeted flylines); a key changed only in the layout is kept (and is a
//! Case B back-annotation candidate); a key changed on both sides is a conflict and the
//! layout wins. New devices are placed in a staging gutter beside the existing layout with
//! their connectivity (flylines); devices removed from the schematic are deleted. No other
//! record is touched, so every shape and route not attached to a changed instance stays
//! byte-identical.

use std::collections::{BTreeMap, BTreeSet};

use rustlayout_edit::{LayoutDoc, LayoutOp};
use rustlayout_tech::geom::{Rect, bbox_of, flatten};
use serde::{Deserialize, Serialize};

use crate::bind::Binding;
use crate::place::{pack, place_ops};

/// Sync ledger schema.
pub const LEDGER_SCHEMA: &str = "rustlayout.sdl-sync.v1";

/// Snapshot of one bound device at the last sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snap {
    /// Reference designator.
    pub refdes: String,
    /// PCell kind.
    pub kind: String,
    /// PCell parameters.
    pub params: BTreeMap<String, String>,
    /// Terminal -> net.
    pub conns: BTreeMap<String, String>,
}

/// Sync ledger (`<layout>.sdl.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// Always [`LEDGER_SCHEMA`].
    pub schema: String,
    /// Source path (as given).
    pub source: String,
    /// Source subcircuit.
    pub top: String,
    /// Electrical revision synced.
    pub elec_rev: String,
    /// Layout cell.
    pub cell: String,
    /// Devices by schematic uid.
    pub devices: BTreeMap<String, Snap>,
}

impl Ledger {
    /// Ledger of a set of bindings.
    #[must_use]
    pub fn of(source: &str, top: &str, elec_rev: &str, cell: &str, b: &[Binding]) -> Self {
        Self {
            schema: LEDGER_SCHEMA.into(),
            source: source.into(),
            top: top.into(),
            elec_rev: elec_rev.into(),
            cell: cell.into(),
            devices: b
                .iter()
                .map(|x| {
                    (
                        x.uid.clone(),
                        Snap {
                            refdes: x.refdes.clone(),
                            kind: x.kind.clone(),
                            params: x.params.clone(),
                            conns: x.conns.clone(),
                        },
                    )
                })
                .collect(),
        }
    }
}

/// One change of a sync plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    /// Schematic uid.
    pub uid: String,
    /// Reference designator.
    pub refdes: String,
    /// `added`, `removed`, `params_changed`, `conns_changed`, `layout_only`, `conflict`,
    /// `deleted_in_layout`.
    pub change: String,
    /// Detail.
    pub detail: String,
}

/// Sync plan.
#[derive(Debug, Clone, Serialize)]
pub struct SyncPlan {
    /// ECO ops (empty when in sync).
    pub ops: Vec<LayoutOp>,
    /// Changes.
    pub changes: Vec<Change>,
    /// Counts by change kind.
    pub counts: BTreeMap<String, usize>,
    /// Instance uids the ops modify (for byte-identity proofs).
    pub touched_instances: Vec<String>,
    /// Ledger after applying the plan.
    #[serde(skip)]
    pub ledger: Ledger,
    /// Banner text for viewers.
    pub banner: String,
}

/// Placement inputs for new devices.
#[derive(Debug, Clone)]
pub struct Gutter {
    /// Region for a first full generation (empty layout).
    pub region: Rect,
    /// Track pitch.
    pub pitch: i64,
    /// Gap between devices.
    pub gap: i64,
}

/// Layout side of one device: `(instance uid, params, kind, conns, locked)`.
type Ours = (
    String,
    BTreeMap<String, String>,
    String,
    BTreeMap<String, String>,
    bool,
);

fn layout_index(doc: &LayoutDoc, cell: &str) -> BTreeMap<String, Ours> {
    let mut m = BTreeMap::new();
    if let Some(c) = doc.cell(cell) {
        for i in &c.instances {
            let Some(su) = &i.schem_uid else { continue };
            let (kind, params) = i
                .pcell
                .as_ref()
                .map(|p| (p.kind.clone(), p.params.clone()))
                .unwrap_or_default();
            m.insert(
                su.clone(),
                (i.uid.clone(), params, kind, i.conns.clone(), i.locked),
            );
        }
    }
    m
}

/// Plans a sync of `theirs` into `cell`.
///
/// # Errors
/// Placement failures for new devices.
#[allow(clippy::too_many_lines)]
pub fn plan(
    doc: &LayoutDoc,
    cell: &str,
    pdk: &str,
    theirs: &[Binding],
    base: Option<&Ledger>,
    ledger_meta: (&str, &str, &str),
    gutter: &Gutter,
) -> Result<SyncPlan, String> {
    let ours = layout_index(doc, cell);
    let mut ops = Vec::new();
    let mut changes = Vec::new();
    let mut touched = BTreeSet::new();
    let mut added: Vec<Binding> = Vec::new();
    let theirs_uids: BTreeSet<&str> = theirs.iter().map(|b| b.uid.as_str()).collect();
    for b in theirs {
        let base_snap = base.and_then(|l| l.devices.get(&b.uid));
        let Some((iuid, lparams, lkind, lconns, locked)) = ours.get(&b.uid) else {
            if base_snap.is_some() && !ours.is_empty() {
                changes.push(Change {
                    uid: b.uid.clone(),
                    refdes: b.refdes.clone(),
                    change: "deleted_in_layout".into(),
                    detail: "instance removed in the layout; not re-created".into(),
                });
            } else {
                added.push(b.clone());
            }
            continue;
        };
        // Parameters (3-way per key, compared in the generator's normalized space so number
        // formatting never reads as a change). Without a ledger the layout is the base.
        let norm_t = normalized(pdk, &b.kind, &b.params);
        let norm_b = base_snap.map(|s| normalized(pdk, &s.kind, &s.params));
        let norm_o = normalized(pdk, lkind, lparams);
        let bkeys: BTreeSet<&String> = b
            .params
            .keys()
            .chain(base_snap.into_iter().flat_map(|s| s.params.keys()))
            .collect();
        let mut upd: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut detail = Vec::new();
        for k in bkeys {
            let t = norm_t.get(k).or_else(|| b.params.get(k));
            let o = norm_o.get(k).or_else(|| lparams.get(k));
            let bv = match (&norm_b, base_snap) {
                (Some(nb), Some(snap)) => nb.get(k).or_else(|| snap.params.get(k)),
                _ => o,
            };
            if t == bv {
                if o != bv {
                    changes.push(Change {
                        uid: b.uid.clone(),
                        refdes: b.refdes.clone(),
                        change: "layout_only".into(),
                        detail: format!("{k}: {} -> {} (layout)", show(bv), show(o)),
                    });
                }
                continue;
            }
            if o == bv {
                if o != t {
                    upd.insert(k.clone(), b.params.get(k).cloned());
                    for d in derived_keys(k) {
                        if lparams.contains_key(*d) && !b.params.contains_key(*d) {
                            upd.insert((*d).to_owned(), None);
                        }
                    }
                    detail.push(format!("{k}: {} -> {}", show(o), show(t)));
                }
            } else if o != t {
                changes.push(Change {
                    uid: b.uid.clone(),
                    refdes: b.refdes.clone(),
                    change: "conflict".into(),
                    detail: format!(
                        "{k}: schematic {} -> {}, layout {} (layout kept)",
                        show(bv),
                        show(t),
                        show(o)
                    ),
                });
            }
        }
        let kind_change = (lkind != &b.kind && base_snap.is_none_or(|s| s.kind == *lkind))
            .then(|| b.kind.clone());
        if (!upd.is_empty() || kind_change.is_some()) && !locked {
            ops.push(LayoutOp::SetPcellParams {
                cell: cell.to_owned(),
                uid: iuid.clone(),
                kind: kind_change,
                params: upd,
            });
            touched.insert(iuid.clone());
            changes.push(Change {
                uid: b.uid.clone(),
                refdes: b.refdes.clone(),
                change: "params_changed".into(),
                detail: detail.join(", "),
            });
        }
        // Connectivity (3-way per terminal).
        let bc = base_snap.map_or(lconns, |s| &s.conns);
        let terms: BTreeSet<&String> = b.conns.keys().chain(bc.keys()).collect();
        let mut cupd: BTreeMap<String, Option<String>> = BTreeMap::new();
        for t in terms {
            let (tv, bv, o) = (b.conns.get(t), bc.get(t), lconns.get(t));
            if tv != bv && (o == bv || base_snap.is_none()) && o != tv {
                cupd.insert(t.clone(), tv.cloned());
            }
        }
        if !cupd.is_empty() {
            let detail = cupd
                .iter()
                .map(|(t, n)| format!("{t} -> {}", n.as_deref().unwrap_or("(none)")))
                .collect::<Vec<_>>()
                .join(", ");
            ops.push(LayoutOp::SetInstanceParams {
                cell: cell.to_owned(),
                uid: iuid.clone(),
                kind: None,
                params: BTreeMap::new(),
                schem_uid: None,
                name: None,
                conns: cupd,
            });
            touched.insert(iuid.clone());
            changes.push(Change {
                uid: b.uid.clone(),
                refdes: b.refdes.clone(),
                change: "conns_changed".into(),
                detail,
            });
        }
    }
    // Removed in the schematic.
    let mut removed = Vec::new();
    for (su, (iuid, _, _, _, locked)) in &ours {
        let all_gone = su.split(',').all(|u| !theirs_uids.contains(u));
        let in_base = base.is_none_or(|l| su.split(',').any(|u| l.devices.contains_key(u)));
        if all_gone && in_base && !locked {
            removed.push(iuid.clone());
            changes.push(Change {
                uid: su.clone(),
                refdes: iuid.clone(),
                change: "removed".into(),
                detail: "deleted from the schematic".into(),
            });
        }
    }
    if !removed.is_empty() {
        touched.extend(removed.iter().cloned());
        ops.push(LayoutOp::Delete {
            cell: cell.to_owned(),
            uids: removed,
        });
    }
    // Added: full generation into the region (empty layout) or the staging gutter.
    if !added.is_empty() {
        let region = if ours.is_empty() {
            gutter.region
        } else {
            let bb = bbox_of(flatten(doc, cell, None).into_iter().map(|r| r.rect))
                .unwrap_or(gutter.region);
            let x0 = bb[2] + 4 * gutter.pitch;
            [x0, bb[1], x0 + 1_000_000, bb[1] + 1_000_000]
        };
        let placed = pack(pdk, &added, region, gutter.pitch, gutter.gap)?;
        for p in &placed {
            touched.insert(p.uid.clone());
            changes.push(Change {
                uid: p.binding.uid.clone(),
                refdes: p.binding.refdes.clone(),
                change: "added".into(),
                detail: format!(
                    "{} {} at ({}, {}){}",
                    p.binding.kind,
                    p.name,
                    p.origin[0],
                    p.origin[1],
                    if ours.is_empty() {
                        ""
                    } else {
                        " in the staging gutter"
                    }
                ),
            });
        }
        ops.extend(place_ops(cell, &placed));
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for c in &changes {
        *counts.entry(c.change.clone()).or_default() += 1;
    }
    let (source, top, rev) = ledger_meta;
    let ledger = Ledger::of(source, top, rev, cell, theirs);
    let banner = banner_text(&counts);
    Ok(SyncPlan {
        ops,
        changes,
        counts,
        touched_instances: touched.into_iter().collect(),
        ledger,
        banner,
    })
}

/// Generator-normalized parameters of a binding (empty when the generator rejects them).
fn normalized(
    pdk: &str,
    kind: &str,
    params: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    rustlayout_pcell::generate(pdk, kind, params)
        .ok()
        .and_then(|g| g.cell.generator.map(|m| m.params))
        .unwrap_or_default()
}

/// Generator outputs derived from a schematic value: they are cleared when the value changes
/// so the generator re-derives the shape (`r` -> body length / segments, `c` -> plate size).
fn derived_keys(k: &str) -> &'static [&'static str] {
    match k {
        "r" => &["l", "segments", "seg_l"],
        "c" => &["w", "l"],
        _ => &[],
    }
}

fn show(v: Option<&String>) -> String {
    v.cloned().unwrap_or_else(|| "(unset)".into())
}

/// Viewer banner, e.g. `Schematic updated (+1 device, 1 param changed) — [Review & Apply ECO]`.
#[must_use]
pub fn banner_text(counts: &BTreeMap<String, usize>) -> String {
    let n = |k: &str| counts.get(k).copied().unwrap_or(0);
    let mut parts = Vec::new();
    if n("added") > 0 {
        parts.push(format!(
            "+{} device{}",
            n("added"),
            if n("added") == 1 { "" } else { "s" }
        ));
    }
    if n("removed") > 0 {
        parts.push(format!(
            "-{} device{}",
            n("removed"),
            if n("removed") == 1 { "" } else { "s" }
        ));
    }
    if n("params_changed") > 0 {
        parts.push(format!(
            "{} param{} changed",
            n("params_changed"),
            if n("params_changed") == 1 { "" } else { "s" }
        ));
    }
    if n("conns_changed") > 0 {
        parts.push(format!("{} connection change(s)", n("conns_changed")));
    }
    if n("conflict") > 0 {
        parts.push(format!("{} conflict(s)", n("conflict")));
    }
    if parts.is_empty() {
        "Layout in sync with the schematic".into()
    } else {
        format!(
            "Schematic updated ({}) \u{2014} [Review & Apply ECO]",
            parts.join(", ")
        )
    }
}

/// Result of applying a sync plan with connectivity verification.
#[derive(Debug, Clone, Serialize)]
pub struct SyncApplied {
    /// Revision before.
    pub base_rev: String,
    /// Revision after.
    pub revision: String,
    /// Route ends that could not re-snap (targeted flylines from the edit engine).
    pub detached: Vec<rustlayout_edit::Flyline>,
    /// Flylines of every open net after the ECO (minimum spanning connections).
    pub flylines: Vec<rustlayout_route::FlylineHint>,
    /// Nets open after the ECO that were connected before.
    pub new_opens: Vec<String>,
    /// Open nets not explained by a detached route end or a newly placed device (must be
    /// empty: no silent opens).
    pub silent_opens: Vec<String>,
    /// Shorts introduced by the ECO (must be empty).
    pub new_shorts: Vec<Vec<String>>,
    /// The ECO introduced no silent open and no short.
    pub ok: bool,
    /// The updated document.
    #[serde(skip)]
    pub doc: LayoutDoc,
}

/// Applies `plan` to `doc` (PCell + router providers installed) and proves the result: every
/// net that became open is reported (a detached route end or a device placed by the ECO) and
/// no short was introduced.
///
/// # Errors
/// Op failures or an unaudited cell.
pub fn apply_sync(doc: &LayoutDoc, cell: &str, plan: &SyncPlan) -> Result<SyncApplied, String> {
    let before = rustlayout_route::audit(doc, cell).map_err(|e| e.to_string())?;
    let mut s = crate::build::session(doc.clone())?;
    let base_rev = s.revision().to_owned();
    let report = if plan.ops.is_empty() {
        None
    } else {
        Some(
            s.apply_batch(rustlayout_edit::EditBatch::new(
                base_rev.clone(),
                plan.ops.clone(),
            ))
            .map_err(|e| e.to_string())?,
        )
    };
    let after = rustlayout_route::audit(s.doc(), cell).map_err(|e| e.to_string())?;
    let detached = report.map(|r| r.flylines).unwrap_or_default();
    let was_open: BTreeMap<&str, usize> =
        before.opens.iter().map(|(n, k)| (n.as_str(), *k)).collect();
    let new_opens: Vec<String> = after
        .opens
        .iter()
        .filter(|(n, k)| was_open.get(n.as_str()).is_none_or(|b| k > b))
        .map(|(n, _)| n.clone())
        .collect();
    let mut explained: BTreeSet<String> = detached.iter().map(|f| f.net.clone()).collect();
    let added: BTreeSet<&str> = plan
        .changes
        .iter()
        .filter(|c| c.change == "added")
        .map(|c| c.uid.as_str())
        .collect();
    for b in plan
        .ledger
        .devices
        .iter()
        .filter(|(u, _)| added.contains(u.as_str()))
    {
        explained.extend(b.1.conns.values().cloned());
    }
    for c in plan.changes.iter().filter(|c| c.change == "conns_changed") {
        if let Some(snap) = plan.ledger.devices.get(&c.uid) {
            explained.extend(snap.conns.values().cloned());
        }
    }
    let silent_opens: Vec<String> = new_opens
        .iter()
        .filter(|n| !explained.contains(*n))
        .cloned()
        .collect();
    let new_shorts: Vec<Vec<String>> = after
        .shorts
        .iter()
        .filter(|g| !before.shorts.contains(g))
        .cloned()
        .collect();
    Ok(SyncApplied {
        base_rev,
        revision: s.revision().to_owned(),
        detached,
        flylines: after.flylines,
        ok: silent_opens.is_empty() && new_shorts.is_empty(),
        new_opens,
        silent_opens,
        new_shorts,
        doc: s.doc().clone(),
    })
}

/// Sync ledger path of a layout: `<stem>.sdl.json` next to it.
#[must_use]
pub fn ledger_path(layout: &std::path::Path) -> std::path::PathBuf {
    layout.with_extension("sdl.json")
}

/// ECO status of an open layout against its sync ledger, for viewers (amber ECO banner).
#[derive(Debug, Clone, Serialize)]
pub struct EcoStatus {
    /// Ledger file.
    pub ledger: String,
    /// Layout cell.
    pub cell: String,
    /// Electrical revision recorded at the last sync.
    pub synced_elec_rev: String,
    /// Electrical revision of the source now.
    pub source_elec_rev: String,
    /// Case A: the schematic changed since the last sync.
    pub schematic_changed: bool,
    /// Case A change counts (dry-run plan).
    pub counts: BTreeMap<String, usize>,
    /// Case B: layout-side changes a back-annotation would propose (`.rschem` sources).
    pub back_changes: usize,
    /// Banner text (empty when nothing is pending).
    pub banner: String,
}

impl EcoStatus {
    /// Something is pending in either direction.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.schematic_changed || self.back_changes > 0
    }
}

/// Resolves ledger source entries: absolute paths as-is, relative ones against the layout's
/// directory.
fn ledger_sources(l: &Ledger, layout: &std::path::Path) -> Vec<std::path::PathBuf> {
    let dir = layout
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    l.source
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| {
            let p = std::path::Path::new(s.trim());
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                dir.join(p)
            }
        })
        .collect()
}

/// Reads the sync ledger of `layout` (if any) and compares it with the current source:
/// Case A (schematic changed since the last sync: dry-run plan counts) and Case B (layout
/// changes a back-annotation to a `.rschem` source would propose). `Ok(None)` without a
/// ledger.
///
/// # Errors
/// Unreadable ledger or source.
pub fn eco_status(doc: &LayoutDoc, layout: &std::path::Path) -> Result<Option<EcoStatus>, String> {
    let lp = ledger_path(layout);
    let Ok(text) = std::fs::read_to_string(&lp) else {
        return Ok(None);
    };
    let l: Ledger = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", lp.display()))?;
    let srcs = ledger_sources(&l, layout);
    let nl = crate::netlist::read_sources(&srcs)?;
    let flat = nl.flatten(&l.top)?;
    let rev = crate::netlist::Netlist::elec_rev(&flat);
    let pdk = doc.pdk.clone().unwrap_or_default();
    let mut counts = BTreeMap::new();
    let changed = rev != l.elec_rev;
    if changed {
        let theirs = crate::bind_all(&pdk, &flat, &crate::bind::BindOptions::default())?;
        let gutter = Gutter {
            region: [0, 0, 10_000_000, 10_000_000],
            pitch: 1,
            gap: 0,
        };
        let p = plan(
            doc,
            &l.cell,
            &pdk,
            &theirs,
            Some(&l),
            (&l.source, &l.top, &rev),
            &gutter,
        )?;
        counts = p.counts;
    }
    let back_changes = match srcs.as_slice() {
        [one]
            if one
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("rschem")) =>
        {
            let sheet =
                std::fs::read_to_string(one).map_err(|e| format!("{}: {e}", one.display()))?;
            crate::backannotate::backannotate(doc, &l.cell, &sheet, "")?
                .changes
                .len()
        }
        _ => 0,
    };
    let mut parts = Vec::new();
    if changed {
        parts.push(banner_text(&counts));
    }
    if back_changes > 0 {
        parts.push(format!(
            "Layout differs from the schematic ({back_changes} back-annotation change{}) \u{2014} [Sync Back / Annotate Schematic]",
            if back_changes == 1 { "" } else { "s" }
        ));
    }
    Ok(Some(EcoStatus {
        ledger: lp.display().to_string(),
        cell: l.cell.clone(),
        synced_elec_rev: l.elec_rev.clone(),
        source_elec_rev: rev,
        schematic_changed: changed,
        counts,
        back_changes,
        banner: parts.join(" \u{00b7} "),
    }))
}
