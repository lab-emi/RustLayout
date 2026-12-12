// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Case B back-annotation (layout -> schematic): finger splits, size edits and dummy stripes
//! made in the layout become reviewable schematic edit batches.
//!
//! * `batch_v2` is a `rustschem.edit.v2` batch containing only ops that schema accepts:
//!   `add_instance` for every layout dummy (marked `lvs_ignore`, because poly-only dummy
//!   stripes have no extracted device). `rustschem.edit.v2` has no parameter-update op, so
//!   parameter changes (e.g. `ng: 4 -> 8`) are listed in `param_updates` instead.
//! * `batch_v1` is the equivalent `rustschem.edit.v1` transaction (`set_param` per changed
//!   key, `place` + `connect` per dummy) for tools that apply the v1 transaction set.
//!
//! Nothing is written to the schematic: both batches are proposals for review.

use std::collections::BTreeMap;

use rustlayout_edit::LayoutDoc;
use rustlayout_tech::spice_number;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::netlist::{DevKind, parse_rschem};

/// `rustschem.edit.v2` schema id.
pub const SCHEM_EDIT_V2: &str = "rustschem.edit.v2";
/// `rustschem.edit.v1` schema id.
pub const SCHEM_EDIT_V1: &str = "rustschem.edit.v1";

/// One back-annotated change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackChange {
    /// Schematic uid.
    pub uid: String,
    /// Reference designator.
    pub refdes: String,
    /// Parameter key (or `dummies`).
    pub key: String,
    /// Schematic value.
    pub from: String,
    /// Layout value.
    pub to: String,
}

/// A parameter update `rustschem.edit.v2` cannot express (no `set_param` op in v2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParamUpdate {
    /// Schematic instance uid.
    pub uid: String,
    /// Reference designator.
    pub refdes: String,
    /// Parameter key, spelled as in the sheet.
    pub key: String,
    /// New value.
    pub value: String,
}

/// Back-annotation result.
#[derive(Debug, Clone, Serialize)]
pub struct BackAnnotation {
    /// Every difference found (parameters and dummies).
    pub changes: Vec<BackChange>,
    /// Parameter updates (carried by `batch_v1`; not expressible in `batch_v2`).
    pub param_updates: Vec<ParamUpdate>,
    /// Number of dummy instances proposed.
    pub dummies_added: usize,
    /// `rustschem.edit.v2` batch (`add_instance` ops only).
    pub batch_v2: Value,
    /// `rustschem.edit.v1` batch (`set_param` / `place` / `connect`).
    pub batch_v1: Value,
    /// Review notes.
    pub notes: Vec<String>,
}

fn close(a: &str, b: &str) -> bool {
    match (spice_number(a), spice_number(b)) {
        (Some(x), Some(y)) => (x - y).abs() <= 1e-9 * x.abs().max(y.abs()).max(1e-30),
        _ => a == b,
    }
}

/// Generator-normalized PCell parameters (raw parameters when the generator rejects them).
fn layout_params(
    pdk: &str,
    kind: &str,
    raw: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    rustlayout_pcell::generate(pdk, kind, raw)
        .ok()
        .and_then(|g| g.cell.generator.map(|m| m.params))
        .unwrap_or_else(|| raw.clone())
}

/// Formats micrometres as a SPICE length (`10u`, `0.13u`).
fn um(v: f64) -> String {
    let s = format!("{v:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    format!("{s}u")
}

/// Sheet-side view of one instance: symbol, raw parameter key spellings, pin-key spellings.
#[derive(Default)]
struct SheetInst {
    symbol: String,
    keys: BTreeMap<String, String>,
    pins: BTreeMap<String, String>,
}

fn sheet_instances(sheet: &Value) -> BTreeMap<String, SheetInst> {
    let lower = |v: Option<&Value>, f: fn(&str) -> String| -> BTreeMap<String, String> {
        v.and_then(Value::as_object)
            .map(|m| m.keys().map(|k| (f(k), k.clone())).collect())
            .unwrap_or_default()
    };
    sheet
        .get("instances")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|i| {
            Some((
                i.get("refdes")?.as_str()?.to_owned(),
                SheetInst {
                    symbol: i.get("symbol")?.as_str()?.to_owned(),
                    keys: lower(i.get("params"), str::to_ascii_lowercase),
                    pins: lower(i.get("pin_nets"), str::to_ascii_uppercase),
                },
            ))
        })
        .collect()
}

/// Compares the layout's MOS PCell instances in `cell` with the sheet `rschem_text` (matched
/// by `schem_uid`) and builds the back-annotation batches. `base_rev` is the sheet revision
/// the batches are locked to (empty: unlocked).
///
/// # Errors
/// Malformed sheet or unknown cell.
pub fn backannotate(
    doc: &LayoutDoc,
    cell: &str,
    rschem_text: &str,
    base_rev: &str,
) -> Result<BackAnnotation, String> {
    let nl = parse_rschem(rschem_text)?;
    let sheet: Value = serde_json::from_str(rschem_text).map_err(|e| e.to_string())?;
    let sub = nl.subckts.values().next().ok_or("empty sheet")?;
    let by_uid: BTreeMap<&str, &crate::netlist::Device> =
        sub.devices.iter().map(|d| (d.uid.as_str(), d)).collect();
    let insts = sheet_instances(&sheet);
    let taken: std::collections::BTreeSet<&str> = insts.keys().map(String::as_str).collect();
    let pdk = doc.pdk.clone().unwrap_or_default();
    let Some(c) = doc.cell(cell) else {
        return Err(format!("unknown cell '{cell}'"));
    };
    let mut changes = Vec::new();
    let mut updates = Vec::new();
    let mut v2 = Vec::new();
    let mut v1 = Vec::new();
    let mut dummies_added = 0;
    let mut instances: Vec<_> = c.instances.iter().collect();
    instances.sort_by(|a, b| a.schem_uid.cmp(&b.schem_uid).then(a.uid.cmp(&b.uid)));
    for inst in instances {
        let (Some(su), Some(pc)) = (&inst.schem_uid, &inst.pcell) else {
            continue;
        };
        let Some(d) = by_uid.get(su.as_str()) else {
            continue;
        };
        if d.kind != DevKind::Mos {
            continue;
        }
        let si = insts
            .get(&d.name)
            .map_or_else(SheetInst::default, |s| SheetInst {
                symbol: s.symbol.clone(),
                keys: s.keys.clone(),
                pins: s.pins.clone(),
            });
        let lp = layout_params(&pdk, &pc.kind, &pc.params);
        let sch = |k: &str| d.params.get(k).cloned();
        // Sheet spelling of a key (`NG` stays `NG`); fingers default to `ng` unless the sheet
        // already uses `nf`.
        let spell = |k: &str| si.keys.get(k).cloned().unwrap_or_else(|| k.to_owned());
        let finger_key = if si.keys.contains_key("nf") {
            spell("nf")
        } else {
            spell("ng")
        };
        let mut push = |key: String, from: String, to: String| {
            changes.push(BackChange {
                uid: su.clone(),
                refdes: d.name.clone(),
                key: key.clone(),
                from,
                to: to.clone(),
            });
            updates.push(ParamUpdate {
                uid: su.clone(),
                refdes: d.name.clone(),
                key: key.clone(),
                value: to.clone(),
            });
            v1.push(json!({"op": "set_param", "refdes": d.name, "key": key, "value": to}));
        };
        let lnf = lp.get("nf").cloned().unwrap_or_else(|| "1".into());
        let snf = sch("nf")
            .or_else(|| sch("ng"))
            .unwrap_or_else(|| "1".into());
        if !close(&lnf, &snf) {
            push(finger_key.clone(), snf, lnf.clone());
        }
        for k in ["w", "l"] {
            let (Some(lv), Some(sv)) = (lp.get(k).and_then(|v| spice_number(v)), sch(k)) else {
                continue;
            };
            let lu = um(lv);
            if !close(&lu, &sv) {
                push(spell(k), sv, lu);
            }
        }
        if let Some(m) = lp.get("m") {
            let sm = sch("m").unwrap_or_else(|| "1".into());
            if !close(m, &sm) {
                push(spell("m"), sm, m.clone());
            }
        }
        let per_side: usize = lp.get("dummies").and_then(|v| v.parse().ok()).unwrap_or(0);
        if per_side == 0 {
            continue;
        }
        let existing = (0..2 * per_side)
            .filter(|k| taken.contains(format!("{}_DUM{k}", d.name).as_str()))
            .count();
        if existing == 2 * per_side {
            continue;
        }
        let bulk = d.nodes.get(3).cloned().unwrap_or_default();
        let nf: f64 = lnf.parse().unwrap_or(1.0);
        let w = lp.get("w").and_then(|v| spice_number(v)).unwrap_or(0.0);
        let l = lp.get("l").and_then(|v| spice_number(v)).unwrap_or(0.0);
        let symbol = if si.symbol.is_empty() {
            d.model.clone()
        } else {
            si.symbol.clone()
        };
        changes.push(BackChange {
            uid: su.clone(),
            refdes: d.name.clone(),
            key: "dummies".into(),
            from: existing.to_string(),
            to: (2 * per_side).to_string(),
        });
        for k in 0..2 * per_side {
            let refdes = format!("{}_DUM{k}", d.name);
            if taken.contains(refdes.as_str()) {
                continue;
            }
            dummies_added += 1;
            let mut params = Map::new();
            params.insert(spell("w"), json!(um(w / nf.max(1.0))));
            params.insert(spell("l"), json!(um(l)));
            params.insert(finger_key.clone(), json!("1"));
            let pin = |p: &str| si.pins.get(p).cloned().unwrap_or_else(|| p.to_owned());
            let pins: Map<String, Value> = ["D", "G", "S", "B"]
                .iter()
                .map(|p| (pin(p), json!(bulk)))
                .collect();
            v2.push(json!({"op": "add_instance", "instance": {
                "uid": "", "refdes": refdes, "symbol": symbol, "params": params,
                "pin_nets": pins, "lvs_ignore": true}}));
            v1.push(json!({"op": "place", "refdes": refdes, "symbol": symbol, "params": params}));
            let ends: Vec<String> = ["D", "G", "S", "B"]
                .iter()
                .map(|p| format!("{refdes}.{}", pin(p)))
                .collect();
            v1.push(json!({"op": "connect", "net": bulk, "pins": ends}));
        }
    }
    let mut notes = Vec::new();
    if !updates.is_empty() {
        notes.push(format!(
            "{} parameter update(s) are not expressible in {SCHEM_EDIT_V2} (no set_param op); \
             apply them with batch_v1 or RustSchem's property editor",
            updates.len()
        ));
    }
    if dummies_added > 0 {
        notes.push(format!(
            "{dummies_added} dummy instance(s) tied to bulk; lvs_ignore in batch_v2 (poly-only \
             stripes extract no device); {SCHEM_EDIT_V1} has no lvs_ignore flag"
        ));
    }
    let rev = (!base_rev.is_empty()).then(|| base_rev.to_owned());
    Ok(BackAnnotation {
        changes,
        param_updates: updates,
        dummies_added,
        batch_v2: json!({"schema": SCHEM_EDIT_V2, "base_rev": rev, "ops": v2}),
        batch_v1: json!({"schema": SCHEM_EDIT_V1, "base_rev": rev, "ops": v1}),
        notes,
    })
}
