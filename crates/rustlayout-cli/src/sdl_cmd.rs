// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Schematic-driven layout subcommands: `sdl sync`, `check`, `abstract-export`,
//! `backannotate`.
//!
//! Every command reads the `.rlayout` once, computes in memory, and writes only on an explicit
//! request (`--apply`, `--out-*`). Exit codes: `0` ok / conforming / pass, `1` a reportable
//! negative result (deviation, failing check, rejected ECO), `2` an error.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rustlayout_edit::{EditBatch, LayoutDoc, LayoutOp, RouteOptions, sha256_tagged, write_atomic};
use rustlayout_lef::{ExportViews, MacroAbstractDoc, export, write_lef};
use rustlayout_sdl::backannotate::backannotate;
use rustlayout_sdl::bind::BindOptions;
use rustlayout_sdl::bind_all;
use rustlayout_sdl::build::{apply, name_route_ops_in};
use rustlayout_sdl::check::{CheckRequest, LvsRequest, PexRequest, run_checks};
use rustlayout_sdl::contract::{contract_meta, pin_markers, slot_pin_ops};
use rustlayout_sdl::netlist::{Netlist, read_sources};
use rustlayout_sdl::place::propose_matching;
use rustlayout_sdl::sync::{Gutter, Ledger, apply_sync, ledger_path, plan};
use rustlayout_tech::ToolPaths;
use serde_json::{Value, json};

use crate::edit_cmd::Output;

/// Schema of the `sdl sync` report.
pub const SYNC_REPORT_SCHEMA: &str = "rustlayout.sdl-sync-report.v1";

fn emit(out: Output, value: &Value, human: &str) {
    if out.json {
        let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
        #[expect(clippy::print_stdout, reason = "CLI stdout JSON receipt")]
        {
            println!("{text}");
        }
    } else if !out.quiet {
        #[expect(clippy::print_stdout, reason = "CLI human summary output")]
        {
            println!("{human}");
        }
    }
}

fn fail(out: Output, command: &str, file: &Path, err: &str) -> ExitCode {
    eprintln!("error: {err}");
    if out.json {
        emit(
            out,
            &json!({
                "schema": "rusteda.v1",
                "command": command,
                "status": "error",
                "file": file.display().to_string(),
                "error": err,
            }),
            "",
        );
    }
    ExitCode::from(2)
}

fn write_json(path: &Path, v: &impl serde::Serialize) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    text.push('\n');
    write_atomic(path, text.as_bytes()).map_err(|e| e.to_string())
}

fn load_doc(file: &Path) -> Result<LayoutDoc, String> {
    LayoutDoc::load(file).map_err(|e| e.to_string())
}

fn load_contract(path: &Path) -> Result<MacroAbstractDoc, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    MacroAbstractDoc::from_json(&text)
}

/// Source list recorded in the ledger: paths relative to the layout's directory when they
/// live under it (portable, and how viewers resolve them), else canonical absolute paths.
fn ledger_label(file: &Path, from: &[PathBuf]) -> String {
    let dir = file
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    from.iter()
        .map(|p| {
            let c = p.canonicalize().unwrap_or_else(|_| p.clone());
            c.strip_prefix(&dir)
                .map_or_else(|_| c.display().to_string(), |r| r.display().to_string())
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// `rustlayout sdl sync` arguments.
#[derive(Debug, Clone, Default)]
pub struct SyncArgs {
    /// Layout.
    pub file: PathBuf,
    /// Source schematic / netlist files.
    pub from: Vec<PathBuf>,
    /// Source subcircuit (default: the layout cell when defined, else the last subcircuit).
    pub top: Option<String>,
    /// Layout cell (default: the top cell).
    pub cell: Option<String>,
    /// Locked `abstract.json` contract (outline + pin slots).
    pub contract: Option<PathBuf>,
    /// Ledger path override.
    pub ledger: Option<PathBuf>,
    /// Placement region for a first full generation.
    pub region: Option<[i64; 4]>,
    /// Write the layout and ledger.
    pub apply: bool,
    /// Optimistic lock on the layout revision.
    pub base_rev: Option<String>,
    /// Write the reviewable `rustlayout.edit.v1` batch.
    pub out_ops: Option<PathBuf>,
    /// Route every open net after placement / regeneration.
    pub route: bool,
    /// Write the contract pin markers as a `rustlayout.overlay.v1` overlay.
    pub out_overlay: Option<PathBuf>,
}

fn parse_region(s: &str) -> Result<[i64; 4], String> {
    let v: Vec<i64> = s
        .split(',')
        .map(|x| {
            x.trim()
                .parse::<i64>()
                .map_err(|e| format!("--region '{s}': {e}"))
        })
        .collect::<Result<_, _>>()?;
    match v.as_slice() {
        [a, b, c, d] if a < c && b < d => Ok([*a, *b, *c, *d]),
        _ => Err(format!(
            "--region '{s}': expected x0,y0,x1,y1 with x0<x1, y0<y1"
        )),
    }
}

/// Parses `x0,y0,x1,y1` (DBU).
///
/// # Errors
/// Malformed region.
pub fn region_arg(s: &str) -> Result<[i64; 4], String> {
    parse_region(s)
}

/// `rustlayout sdl sync <file> --from <src>...`: non-destructive 3-way ECO (or Generate All
/// From Source on a layout without bound devices).
pub fn run_sync(out: Output, a: &SyncArgs) -> ExitCode {
    match sync(a) {
        Ok((report, code)) => {
            let human = format!(
                "{} ({}): {} op(s), {} -> {}",
                report["banner"].as_str().unwrap_or_default(),
                report["status"].as_str().unwrap_or_default(),
                report["ops"].as_u64().unwrap_or(0),
                report["base_rev"].as_str().unwrap_or_default(),
                report["revision"].as_str().unwrap_or_default()
            );
            emit(out, &report, &human);
            code
        }
        Err(e) => fail(out, "sdl sync", &a.file, &e),
    }
}

#[allow(clippy::too_many_lines)]
fn sync(a: &SyncArgs) -> Result<(Value, ExitCode), String> {
    if a.from.is_empty() {
        return Err("--from needs at least one schematic or netlist".into());
    }
    let doc0 = load_doc(&a.file)?;
    let rev0 = doc0.revision_sha256().map_err(|e| e.to_string())?;
    if let Some(b) = &a.base_rev
        && *b != rev0
    {
        return Err(format!("stale --base-rev {b}: the layout is at {rev0}"));
    }
    let pdk = doc0
        .pdk
        .clone()
        .ok_or("the layout has no PDK (create it with `rustlayout new --pdk`)")?;
    let rc = rustlayout_pcell::recipe(&pdk).map_err(|e| e.to_string())?;
    let cell = a.cell.clone().unwrap_or_else(|| doc0.top_cell.clone());
    if doc0.cell(&cell).is_none() {
        return Err(format!("unknown layout cell '{cell}'"));
    }
    let nl = read_sources(&a.from)?;
    let top = match &a.top {
        Some(t) => t.clone(),
        None if nl.subckts.contains_key(&cell) => cell.clone(),
        None => nl
            .default_top()
            .ok_or("the source defines no subcircuit")?
            .to_owned(),
    };
    let flat = nl.flatten(&top)?;
    let elec_rev = Netlist::elec_rev(&flat);
    let bindings = bind_all(&pdk, &flat, &BindOptions::default())?;
    let ledger_file = a.ledger.clone().unwrap_or_else(|| ledger_path(&a.file));
    let ledger: Option<Ledger> = match std::fs::read_to_string(&ledger_file) {
        Ok(t) => {
            let l: Ledger =
                serde_json::from_str(&t).map_err(|e| format!("{}: {e}", ledger_file.display()))?;
            (l.cell == cell).then_some(l)
        }
        Err(_) => None,
    };
    let source_label = ledger_label(&a.file, &a.from);

    // Contract shell first (outline + locked pin slots), when given and not already current.
    let contract = a.contract.as_deref().map(load_contract).transpose()?;
    let mut head = Vec::new();
    if let Some(c) = &contract {
        let meta = contract_meta(
            &rc.t,
            c,
            a.contract.as_ref().map(|p| p.display().to_string()),
        );
        if doc0.contract.as_ref() != Some(&meta) {
            head.push(LayoutOp::SetContract {
                contract: Some(meta),
            });
        }
    }
    if let Some(c) = &contract {
        let staged = apply(&doc0, &head)?;
        head.extend(slot_pin_ops(&pdk, &rc.t, c, &staged, &cell, &flat.ports)?);
    }
    let doc_c = apply(&doc0, &head)?;
    let outline = doc_c
        .contract
        .as_ref()
        .and_then(|c| c.size_dbu)
        .map(|[w, h]| [0, 0, w, h]);
    let pitch = rc.t.track_pitch;
    let region = a
        .region
        .or_else(|| {
            outline.map(|o| {
                [
                    o[0] + 2 * pitch,
                    o[1] + 2 * pitch,
                    o[2] - 2 * pitch,
                    o[3] - 2 * pitch,
                ]
            })
        })
        .unwrap_or([
            0,
            0,
            400 * i64::from(doc0.dbu_per_um),
            400 * i64::from(doc0.dbu_per_um),
        ]);
    let gutter = Gutter {
        region,
        pitch,
        gap: 2 * pitch,
    };
    let p = plan(
        &doc_c,
        &cell,
        &pdk,
        &bindings,
        ledger.as_ref(),
        (&source_label, &top, &elec_rev),
        &gutter,
    )?;
    let applied = apply_sync(&doc_c, &cell, &p)?;

    // Optional routing of every open net (new devices, detached ends).
    let mut route_ops = Vec::new();
    let mut routed = Vec::new();
    let mut route_failed = Vec::new();
    if a.route {
        let audit = rustlayout_route::audit(&applied.doc, &cell).map_err(|e| e.to_string())?;
        // Inside the contract outline, widened to reach devices staged in the ECO gutter
        // (those spill outside the outline until the designer moves them in).
        let extent = rustlayout_tech::geom::bbox_of(
            rustlayout_tech::geom::flatten(&applied.doc, &cell, None)
                .into_iter()
                .map(|r| r.rect),
        );
        let region = match (outline, extent) {
            (Some(o), Some(b)) if b[0] < o[0] || b[1] < o[1] || b[2] > o[2] || b[3] > o[3] => {
                let g = 3 * pitch;
                Some([
                    o[0].min(b[0] - g),
                    o[1].min(b[1] - g),
                    o[2].max(b[2] + g),
                    o[3].max(b[3] + g),
                ])
            }
            (o, _) => o,
        };
        let opts = RouteOptions {
            region,
            ..RouteOptions::default()
        };
        let nets: Vec<(String, RouteOptions)> = audit
            .opens
            .iter()
            .map(|(n, _)| (n.clone(), opts.clone()))
            .collect();
        if !nets.is_empty() {
            let mut r = rustlayout_route::route_plan(&applied.doc, &cell, &nets, 4)
                .map_err(|e| e.to_string())?;
            name_route_ops_in(Some(&applied.doc), &cell, &mut r.ops);
            routed = r.routed.iter().map(|n| n.net.clone()).collect();
            route_failed = r
                .failed
                .iter()
                .map(|f| json!({"net": f.net, "reason": f.reason, "from": f.from, "to": f.to}))
                .collect();
            route_ops = r.ops;
        }
    }

    // The reviewable batch: contract + ECO + routes, locked to the layout revision; the
    // written document is exactly this batch applied to the file as loaded.
    let mut ops = head;
    ops.extend(p.ops.iter().cloned());
    ops.extend(route_ops);
    let batch = EditBatch::new(rev0.clone(), ops.clone());
    let fin = if ops.is_empty() {
        doc0.clone()
    } else {
        let mut s = rustlayout_sdl::build::session(doc0.clone())?;
        s.apply_batch(batch.clone()).map_err(|e| e.to_string())?;
        s.doc().clone()
    };
    let revision = fin.revision_sha256().map_err(|e| e.to_string())?;
    let after = rustlayout_route::audit(&fin, &cell).map_err(|e| e.to_string())?;
    let before = rustlayout_route::audit(&doc0, &cell).map_err(|e| e.to_string())?;
    let new_shorts: Vec<Vec<String>> = after
        .shorts
        .iter()
        .filter(|g| !before.shorts.contains(g))
        .cloned()
        .collect();
    let ok = applied.silent_opens.is_empty() && new_shorts.is_empty();
    if let Some(path) = &a.out_ops {
        write_json(path, &batch)?;
    }
    let markers = contract.as_ref().map(|c| pin_markers(&fin, &rc.t, c));
    if let (Some(path), Some((overlay, _))) = (&a.out_overlay, &markers) {
        write_json(path, overlay)?;
    }
    let in_sync = ops.is_empty() && p.changes.is_empty();
    let status = if !ok {
        "rejected"
    } else if a.apply {
        "applied"
    } else if in_sync {
        "in_sync"
    } else {
        "planned"
    };
    if a.apply && ok {
        if !ops.is_empty() {
            fin.save(&a.file).map_err(|e| e.to_string())?;
        }
        write_json(&ledger_file, &p.ledger)?;
    }
    let affected: BTreeSet<&str> = p
        .changes
        .iter()
        .filter(|c| c.change == "added" || c.change == "params_changed")
        .map(|c| c.refdes.as_str())
        .collect();
    let matching: Vec<_> = propose_matching(&bindings)
        .into_iter()
        .filter(|g| ledger.is_none() || g.instances.iter().any(|i| affected.contains(i.as_str())))
        .collect();
    let report = json!({
        "schema": SYNC_REPORT_SCHEMA,
        "command": "sdl sync",
        "status": status,
        "ok": ok,
        "file": a.file.display().to_string(),
        "cell": cell,
        "source": source_label,
        "source_top": top,
        "elec_rev": elec_rev,
        "ledger": ledger_file.display().to_string(),
        "ledger_found": ledger.is_some(),
        "generate_all": ledger.is_none() && p.changes.iter().all(|c| c.change == "added") && !p.changes.is_empty(),
        "banner": p.banner,
        "counts": p.counts,
        "changes": p.changes,
        "touched_instances": p.touched_instances,
        "base_rev": rev0,
        "revision": revision,
        "ops": ops.len(),
        "out_ops": a.out_ops.as_ref().map(|p| p.display().to_string()),
        "detached": applied.detached,
        "new_opens": applied.new_opens,
        "silent_opens": applied.silent_opens,
        "new_shorts": new_shorts,
        "routed": routed,
        "route_failed": route_failed,
        "open_nets": after.opens.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
        "flylines": after.flylines,
        "matching_proposals": matching,
        "contract": markers.as_ref().map(|(o, pins)| json!({
            "title": o.title,
            "green": pins.iter().filter(|p| p.marker == "green").count(),
            "amber": pins.iter().filter(|p| p.marker != "green").count(),
            "pins": pins,
        })),
    });
    let code = if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    };
    Ok((report, code))
}

/// `rustlayout check` arguments.
#[derive(Debug, Clone, Default)]
pub struct CheckArgs {
    /// Layout.
    pub file: PathBuf,
    /// PDK override.
    pub pdk: Option<String>,
    /// Run DRC.
    pub drc: bool,
    /// Run LVS against `schematic`.
    pub lvs: bool,
    /// Schematic / netlist sources for LVS.
    pub schematic: Vec<PathBuf>,
    /// Schematic subcircuit.
    pub schematic_top: Option<String>,
    /// Run PEX.
    pub pex: bool,
    /// Strict PEX port list.
    pub expected_ports: Option<Vec<String>>,
    /// Extracted SPICE output.
    pub out_spice: Option<PathBuf>,
    /// SPEF output.
    pub out_spef: Option<PathBuf>,
    /// Artifact directory (default `<stem>.check/` next to the layout).
    pub work_dir: Option<PathBuf>,
}

/// `rustlayout check <file> [--drc] [--lvs --schematic ...] [--pex ...]`: runs the real
/// RustDRC / RustLVS / RustRCX binaries as subprocesses.
pub fn run_check(out: Output, a: &CheckArgs) -> ExitCode {
    let result = (|| -> Result<Value, String> {
        if a.lvs && a.schematic.is_empty() {
            return Err("--lvs needs --schematic <file>".into());
        }
        let doc = load_doc(&a.file)?;
        let work = a.work_dir.clone().unwrap_or_else(|| {
            let stem = a
                .file
                .file_stem()
                .map_or_else(|| "layout".into(), |s| s.to_string_lossy().into_owned());
            a.file
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(format!("{stem}.check"))
        });
        let req = CheckRequest {
            pdk: a.pdk.clone(),
            drc: a.drc,
            lvs: a.lvs.then(|| LvsRequest {
                schematic: a.schematic.clone(),
                top: a.schematic_top.clone(),
            }),
            pex: a.pex.then(|| PexRequest {
                expected_ports: a.expected_ports.clone(),
                out_spice: a.out_spice.clone(),
                out_spef: a.out_spef.clone(),
            }),
        };
        let tools = ToolPaths::discover(a.file.parent());
        let r = run_checks(&doc, &req, &tools, &work)?;
        serde_json::to_value(&r).map_err(|e| e.to_string())
    })();
    match result {
        Ok(v) => {
            let pass = v["status"] == "pass";
            let human = format!(
                "check {}: drc {} lvs {} pex {}{}",
                v["status"].as_str().unwrap_or_default(),
                v["drc"]["status"].as_str().unwrap_or("-"),
                v["lvs"]["verdict"].as_str().unwrap_or("-"),
                v["pex"]["status"].as_str().unwrap_or("-"),
                v["errors"]
                    .as_array()
                    .filter(|e| !e.is_empty())
                    .map(|e| format!(" errors {e:?}"))
                    .unwrap_or_default()
            );
            let mut payload = v;
            payload["command"] = json!("check");
            payload["file"] = json!(a.file.display().to_string());
            emit(out, &payload, &human);
            if pass {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => fail(out, "check", &a.file, &e),
    }
}

/// `rustlayout abstract-export` arguments.
#[derive(Debug, Clone, Default)]
pub struct ExportArgs {
    /// Layout.
    pub file: PathBuf,
    /// Locked contract (`rusteda.macro-abstract.v1`).
    pub contract: PathBuf,
    /// CLASS BLOCK LEF output.
    pub out_lef: Option<PathBuf>,
    /// GDSII output.
    pub out_gds: Option<PathBuf>,
    /// Updated `abstract.json` output.
    pub out_abstract: Option<PathBuf>,
}

/// `rustlayout abstract-export <file> --contract <abstract.json>`: Tier 2 abstract against the
/// locked contract (`conforming` keeps `interface_rev`; `deviation` reports the diff).
pub fn run_abstract_export(out: Output, a: &ExportArgs) -> ExitCode {
    let result = (|| -> Result<Value, String> {
        let doc = load_doc(&a.file)?;
        let contract = load_contract(&a.contract)?;
        let pdk = doc.pdk.clone().ok_or("the layout has no PDK")?;
        let rc = rustlayout_pcell::recipe(&pdk).map_err(|e| e.to_string())?;
        let rel = |p: &PathBuf| p.display().to_string();
        let mut views = ExportViews {
            layout_path: Some(a.file.display().to_string()),
            layout_rev: Some(doc.revision_sha256().map_err(|e| e.to_string())?),
            ..ExportViews::default()
        };
        if let Some(g) = &a.out_gds {
            let bytes = doc.to_gds_bytes().map_err(|e| e.to_string())?;
            write_atomic(g, &bytes).map_err(|e| e.to_string())?;
            views.gds = Some((rel(g), bytes));
        }
        let mut rep = export(&doc, &rc.t, &contract, &views)?;
        if let Some(l) = &a.out_lef {
            let lef = write_lef(&rep.abstract_doc, &rc.t);
            write_atomic(l, lef.as_bytes()).map_err(|e| e.to_string())?;
            views.lef = Some((rel(l), lef.into_bytes()));
            rep = export(&doc, &rc.t, &contract, &views)?;
        }
        if let Some(p) = &a.out_abstract {
            let text = rep.abstract_doc.to_pretty_json()?;
            write_atomic(p, text.as_bytes()).map_err(|e| e.to_string())?;
        }
        let mut v = serde_json::to_value(&rep).map_err(|e| e.to_string())?;
        v["schema"] = json!("rustlayout.abstract-export.v1");
        v["command"] = json!("abstract-export");
        v["file"] = json!(a.file.display().to_string());
        v["contract"] = json!(a.contract.display().to_string());
        v["out_lef"] = json!(a.out_lef.as_ref().map(rel));
        v["out_gds"] = json!(a.out_gds.as_ref().map(rel));
        v["out_abstract"] = json!(a.out_abstract.as_ref().map(rel));
        v["gds_sha256"] = json!(views.gds.as_ref().map(|(_, b)| sha256_tagged(b)));
        Ok(v)
    })();
    match result {
        Ok(v) => {
            let conforming = v["status"] == "conforming";
            let human = format!(
                "abstract-export {}: interface_rev {} ({})",
                v["status"].as_str().unwrap_or_default(),
                v["interface_rev"].as_str().unwrap_or_default(),
                if v["interface_rev_unchanged"] == true {
                    "unchanged"
                } else {
                    "changed"
                }
            );
            emit(out, &v, &human);
            if conforming {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => fail(out, "abstract-export", &a.file, &e),
    }
}

/// `rustlayout backannotate` arguments.
#[derive(Debug, Clone, Default)]
pub struct BackArgs {
    /// Layout.
    pub file: PathBuf,
    /// Target `.rschem` sheet.
    pub to_schem: PathBuf,
    /// Layout cell (default: top).
    pub cell: Option<String>,
    /// Sheet revision to lock the batches to.
    pub base_rev: Option<String>,
    /// `rustschem.edit.v2` batch output.
    pub out_ops: Option<PathBuf>,
    /// `rustschem.edit.v1` batch output.
    pub out_ops_v1: Option<PathBuf>,
}

/// `rustlayout backannotate <file> --to-schem <sheet.rschem>`: Case B layout -> schematic.
pub fn run_backannotate(out: Output, a: &BackArgs) -> ExitCode {
    let result = (|| -> Result<Value, String> {
        let doc = load_doc(&a.file)?;
        let text = std::fs::read_to_string(&a.to_schem)
            .map_err(|e| format!("{}: {e}", a.to_schem.display()))?;
        let cell = a.cell.clone().unwrap_or_else(|| doc.top_cell.clone());
        let ba = backannotate(
            &doc,
            &cell,
            &text,
            a.base_rev.as_deref().unwrap_or_default(),
        )?;
        if let Some(p) = &a.out_ops {
            write_json(p, &ba.batch_v2)?;
        }
        if let Some(p) = &a.out_ops_v1 {
            write_json(p, &ba.batch_v1)?;
        }
        let mut v = serde_json::to_value(&ba).map_err(|e| e.to_string())?;
        v["schema"] = json!("rustlayout.backannotate.v1");
        v["command"] = json!("backannotate");
        v["status"] = json!(if ba.changes.is_empty() {
            "in_sync"
        } else {
            "changes"
        });
        v["file"] = json!(a.file.display().to_string());
        v["to_schem"] = json!(a.to_schem.display().to_string());
        v["out_ops"] = json!(a.out_ops.as_ref().map(|p| p.display().to_string()));
        v["out_ops_v1"] = json!(a.out_ops_v1.as_ref().map(|p| p.display().to_string()));
        Ok(v)
    })();
    match result {
        Ok(v) => {
            let human = format!(
                "backannotate: {} change(s), {} dummy instance(s)",
                v["changes"].as_array().map_or(0, Vec::len),
                v["dummies_added"].as_u64().unwrap_or(0)
            );
            emit(out, &v, &human);
            ExitCode::SUCCESS
        }
        Err(e) => fail(out, "backannotate", &a.file, &e),
    }
}
