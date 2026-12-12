// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `rustlayout check`: signoff of a `.rlayout` through the real RustDRC / RustLVS / RustRCX
//! binaries (always subprocesses; never linked in-process), plus RustLayout's own
//! connectivity audit (opens / shorts against the declared nets).
//!
//! LVS compares against a **layout-bound** netlist derived from the schematic: every R / C
//! takes the exact generator parameters of the PCell placed for it (matched by schematic
//! uid), so the comparison sees the drawn segments, while the bound value is checked against
//! the schematic value separately ([`ValueCheck`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rustlayout_edit::{LayoutDoc, PcellRef};
use rustlayout_tech::{LvsOptions, PexOptions, ToolPaths, run_drc, run_lvs_with, run_pex};
use serde::Serialize;

use crate::bind::{BindOptions, ValueCheck, bound_netlist};
use crate::netlist::{Netlist, read_sources};

/// Check report schema id.
pub const CHECK_SCHEMA: &str = "rustlayout.check.v1";

/// LVS request.
#[derive(Debug, Clone)]
pub struct LvsRequest {
    /// Schematic sources (one `.rschem`, or SPICE / CDL files concatenated).
    pub schematic: Vec<PathBuf>,
    /// Schematic top (default: the layout top when the source defines it, else the last
    /// subcircuit).
    pub top: Option<String>,
}

/// PEX request.
#[derive(Debug, Clone, Default)]
pub struct PexRequest {
    /// Strict port order (default: the top cell's pins in drawing order).
    pub expected_ports: Option<Vec<String>>,
    /// SPICE output.
    pub out_spice: Option<PathBuf>,
    /// SPEF output.
    pub out_spef: Option<PathBuf>,
}

/// What to check.
#[derive(Debug, Clone, Default)]
pub struct CheckRequest {
    /// PDK override (default: the document PDK).
    pub pdk: Option<String>,
    /// Run DRC (main suite).
    pub drc: bool,
    /// Run LVS.
    pub lvs: Option<LvsRequest>,
    /// Run PEX.
    pub pex: Option<PexRequest>,
}

/// DRC summary.
#[derive(Debug, Clone, Serialize)]
pub struct DrcSummary {
    /// `clean` / `violations`.
    pub status: String,
    /// Violations.
    pub total: u64,
    /// Per-rule counts.
    pub rule_counts: BTreeMap<String, u64>,
}

/// LVS summary.
#[derive(Debug, Clone, Serialize)]
pub struct LvsSummary {
    /// `pass` / `fail`.
    pub verdict: String,
    /// Matched.
    pub matched: bool,
    /// Layout devices.
    pub devices_layout: u64,
    /// Schematic devices.
    pub devices_schematic: u64,
    /// Layout nets.
    pub nets_layout: u64,
    /// Schematic nets.
    pub nets_schematic: u64,
    /// First mismatches.
    pub mismatches: Vec<String>,
    /// Bound-value checks (R / C targets vs drawn values).
    pub value_checks: Vec<ValueCheck>,
    /// Layout-bound netlist written for the comparison.
    pub netlist: String,
}

/// PEX summary.
#[derive(Debug, Clone, Serialize)]
pub struct PexSummary {
    /// `ok` on success.
    pub status: String,
    /// Strict port order.
    pub ports: Vec<String>,
    /// Summary counters.
    pub counts: BTreeMap<String, f64>,
    /// SPICE output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_spice: Option<String>,
    /// SPEF output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_spef: Option<String>,
}

/// Connectivity audit summary.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AuditSummary {
    /// Open nets `(net, islands)`.
    pub opens: Vec<(String, usize)>,
    /// Shorted net groups.
    pub shorts: Vec<Vec<String>>,
}

/// Check report (`rustlayout.check.v1`).
#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    /// Schema.
    pub schema: &'static str,
    /// `pass` when every requested check passed.
    pub status: String,
    /// Top cell.
    pub top: String,
    /// PDK.
    pub pdk: String,
    /// Document revision.
    pub layout_rev: String,
    /// Streamed GDSII.
    pub gds: String,
    /// GDSII digest.
    pub gds_sha256: String,
    /// Connectivity audit.
    pub audit: AuditSummary,
    /// DRC.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drc: Option<DrcSummary>,
    /// LVS.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lvs: Option<LvsSummary>,
    /// PEX.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pex: Option<PexSummary>,
    /// Tool / setup errors.
    pub errors: Vec<String>,
}

/// Placed PCells by schematic uid, with hierarchical uids for sub-block instances
/// (`ref:<inst>/<refdes>`).
fn pcells_by_uid(doc: &LayoutDoc) -> BTreeMap<String, PcellRef> {
    fn walk(
        doc: &LayoutDoc,
        cell: &str,
        prefix: &str,
        depth: usize,
        out: &mut BTreeMap<String, PcellRef>,
    ) {
        let Some(c) = doc.cell(cell) else { return };
        if depth > 32 {
            return;
        }
        for i in &c.instances {
            let Some(uid) = i.schem_uid.as_deref() else {
                continue;
            };
            let local = uid.strip_prefix("ref:").unwrap_or(uid);
            if let Some(p) = &i.pcell {
                out.insert(format!("ref:{prefix}{local}"), p.clone());
            } else {
                walk(doc, &i.cell, &format!("{prefix}{local}/"), depth + 1, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(doc, &doc.top_cell, "", 0, &mut out);
    out
}

/// Layout-bound LVS netlist of `nl` flattened at `top`: R / C devices use the generator
/// parameters of the PCell placed for them; others the plan / default binding.
///
/// # Errors
/// Flattening or binding failures.
pub fn layout_bound_netlist(
    pdk: &str,
    nl: &Netlist,
    top: &str,
    doc: &LayoutDoc,
) -> Result<(String, Vec<ValueCheck>), String> {
    let flat = nl.flatten(top)?;
    let placed = pcells_by_uid(doc);
    let mut overrides = BTreeMap::new();
    for d in &flat.devices {
        if let Some(p) = placed.get(&d.uid) {
            overrides.insert(d.name.clone(), p.params.clone());
        }
    }
    let one = Netlist {
        subckts: [(top.to_owned(), flat)].into_iter().collect(),
        order: vec![top.to_owned()],
        pdk: nl.pdk.clone(),
    };
    bound_netlist(
        pdk,
        &one,
        &BindOptions {
            overrides,
            ..BindOptions::default()
        },
    )
}

/// Runs the requested checks on `doc`, writing artifacts (GDSII, bound netlist) into
/// `work_dir`.
///
/// # Errors
/// Missing PDK, unwritable work directory, or GDSII export failure (tool failures are
/// reported in [`CheckReport::errors`] and fail the status).
pub fn run_checks(
    doc: &LayoutDoc,
    req: &CheckRequest,
    tools: &ToolPaths,
    work_dir: &Path,
) -> Result<CheckReport, String> {
    let pdk = req
        .pdk
        .clone()
        .or_else(|| doc.pdk.clone())
        .ok_or("the document has no PDK (pass --pdk)")?;
    let top = doc.top_cell.clone();
    std::fs::create_dir_all(work_dir).map_err(|e| format!("{}: {e}", work_dir.display()))?;
    let gds = work_dir.join(format!("{top}.gds"));
    let bytes = doc.to_gds_bytes().map_err(|e| e.to_string())?;
    rustlayout_edit::write_atomic(&gds, &bytes).map_err(|e| e.to_string())?;
    let mut errors = Vec::new();
    let audit = match rustlayout_route::audit(doc, &top) {
        Ok(a) => AuditSummary {
            opens: a.opens,
            shorts: a.shorts,
        },
        Err(e) => {
            errors.push(format!("audit: {e}"));
            AuditSummary::default()
        }
    };
    let mut ok = audit.opens.is_empty() && audit.shorts.is_empty();
    let drc = if req.drc {
        match run_drc(tools, &gds, &pdk, Some(&top), None) {
            Ok(r) => {
                ok &= r.clean;
                Some(DrcSummary {
                    status: if r.clean { "clean" } else { "violations" }.into(),
                    total: r.total,
                    rule_counts: r.rule_counts,
                })
            }
            Err(e) => {
                errors.push(format!("drc: {e}"));
                None
            }
        }
    } else {
        None
    };
    let lvs = match &req.lvs {
        Some(l) => match lvs(doc, &pdk, &top, l, tools, &gds, work_dir) {
            Ok(s) => {
                ok &= s.matched && s.value_checks.iter().all(|c| c.ok);
                Some(s)
            }
            Err(e) => {
                errors.push(format!("lvs: {e}"));
                None
            }
        },
        None => None,
    };
    let pex = match &req.pex {
        Some(p) => {
            let ports = p.expected_ports.clone().unwrap_or_else(|| {
                doc.cell(&top)
                    .map(|c| c.pins.iter().map(|p| p.name.clone()).collect())
                    .unwrap_or_default()
            });
            let opts = PexOptions {
                cell: Some(&top),
                expected_ports: Some(&ports),
                mode: None,
                out_spice: p.out_spice.as_deref(),
                out_spef: p.out_spef.as_deref(),
            };
            match run_pex(tools, &gds, &pdk, &opts) {
                Ok(r) => {
                    ok &= r.status == "ok";
                    Some(PexSummary {
                        status: r.status,
                        ports,
                        counts: r.counts,
                        out_spice: p.out_spice.as_ref().map(|x| x.display().to_string()),
                        out_spef: p.out_spef.as_ref().map(|x| x.display().to_string()),
                    })
                }
                Err(e) => {
                    errors.push(format!("pex: {e}"));
                    None
                }
            }
        }
        None => None,
    };
    ok &= errors.is_empty();
    Ok(CheckReport {
        schema: CHECK_SCHEMA,
        status: if ok { "pass" } else { "fail" }.into(),
        top,
        pdk,
        layout_rev: doc.revision_sha256().map_err(|e| e.to_string())?,
        gds: gds.display().to_string(),
        gds_sha256: rustlayout_edit::sha256_tagged(&bytes),
        audit,
        drc,
        lvs,
        pex,
        errors,
    })
}

fn lvs(
    doc: &LayoutDoc,
    pdk: &str,
    top: &str,
    l: &LvsRequest,
    tools: &ToolPaths,
    gds: &Path,
    work_dir: &Path,
) -> Result<LvsSummary, String> {
    let nl = read_sources(&l.schematic)?;
    let stop = match &l.top {
        Some(t) => t.clone(),
        None if nl.subckts.contains_key(top) => top.to_owned(),
        None => nl
            .default_top()
            .ok_or("the schematic defines no subcircuit")?
            .to_owned(),
    };
    let (text, value_checks) = layout_bound_netlist(pdk, &nl, &stop, doc)?;
    let path = work_dir.join(format!("{top}.lvs.sp"));
    rustlayout_edit::write_atomic(&path, text.as_bytes()).map_err(|e| e.to_string())?;
    let r = run_lvs_with(
        tools,
        gds,
        &path,
        pdk,
        &LvsOptions {
            top: Some(top),
            schematic_top: Some(&stop),
            overlay: None,
            flat: true,
        },
    )?;
    Ok(LvsSummary {
        verdict: r.verdict,
        matched: r.matched,
        devices_layout: r.devices_layout,
        devices_schematic: r.devices_schematic,
        nets_layout: r.nets_layout,
        nets_schematic: r.nets_schematic,
        mismatches: r.mismatches.into_iter().take(50).collect(),
        value_checks,
        netlist: path.display().to_string(),
    })
}
