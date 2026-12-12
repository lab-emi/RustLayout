// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Benchmark B gate: the IHP `sar_analog` macro (`sar_cmp_ihp` comparator + `sar_cdac_ihp`
//! R-2R / MIM DAC + top-level load caps) generated from source by the plan-driven builder
//! inside its locked 60 x 40 um contract, replayed from the committed op fixture, and signed
//! off with the real RustDRC (main suite), RustLVS (flat, layout-bound netlist), and RustRCX
//! (strict ports) binaries, then exported as a conforming Tier 2 abstract. Moving one pin out
//! of its slot must turn the export into a `deviation`.
//!
//! `RUSTLAYOUT_BLESS=1` regenerates `sar_analog.abstract.json` (contract locked from the plan
//! pins + `sar_analog_spec.json`) and `sar_analog.ops.json`. Tool-backed checks are skipped
//! when the binaries are absent unless `RUSTLAYOUT_REQUIRE_TOOLS` is set.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rustlayout_edit::{EditBatch, LayoutDoc, LayoutOp};
use rustlayout_lef::{
    AbstractObs, AbstractPin, AbstractSource, ExportViews, MacroAbstractDoc, MacroInterface,
    MacroTimingStub, PinTimingStub, export, write_lef,
};
use rustlayout_sdl::build::{MacroPlan, build_macro, load_plan_sources, session};
use rustlayout_sdl::check::{CheckRequest, LvsRequest, PexRequest, run_checks};
use rustlayout_sdl::netlist::Netlist;
use rustlayout_tech::ToolPaths;
use serde_json::Value;

const PDK: &str = "ihp-sg13g2";

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/bench_b")
}

fn bless() -> bool {
    std::env::var_os("RUSTLAYOUT_BLESS").is_some()
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rustlayout-sdl-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn tools() -> Option<ToolPaths> {
    let t = ToolPaths::discover(Some(Path::new(env!("CARGO_MANIFEST_DIR"))));
    if t.rustdrc.is_some() && t.rustlvs.is_some() && t.rustrcx.is_some() {
        return Some(t);
    }
    assert!(
        std::env::var_os("RUSTLAYOUT_REQUIRE_TOOLS").is_none(),
        "rustdrc/rustlvs/rustrcx binaries required but not found: {t:?}"
    );
    eprintln!("SKIP tool checks: rustdrc/rustlvs/rustrcx not built (.work/target/.../release)");
    None
}

/// Op fixture text: one op per line, so fixture diffs stay reviewable.
fn ops_text(ops: &[LayoutOp]) -> String {
    let mut s =
        String::from("{\"schema\": \"rustlayout.edit.v1\", \"base_rev\": \"\", \"ops\": [\n");
    for (i, op) in ops.iter().enumerate() {
        s.push_str("  ");
        s.push_str(&serde_json::to_string(op).unwrap());
        if i + 1 < ops.len() {
            s.push(',');
        }
        s.push('\n');
    }
    s.push_str("]}\n");
    s
}

/// Locks the Tier 1 contract from the plan's pins and the benchmark port spec.
fn lock_contract(plan: &MacroPlan, nl: &Netlist) -> MacroAbstractDoc {
    let spec: Value = serde_json::from_str(
        &std::fs::read_to_string(fixtures().join("sar_analog_spec.json")).unwrap(),
    )
    .unwrap();
    let rc = rustlayout_pcell::recipe(PDK).unwrap();
    let top = plan.top();
    let flat = nl.flatten(&top.cell).unwrap();
    let mut pins = Vec::new();
    let mut timing = MacroTimingStub {
        model: "stub".into(),
        pins: BTreeMap::new(),
        sdc: None,
    };
    for port in spec["ports"].as_array().unwrap() {
        let name = port["name"].as_str().unwrap();
        let key = rustlayout_lef::pin_key(name);
        let p = top
            .pins
            .iter()
            .find(|p| p.name == key)
            .unwrap_or_else(|| panic!("plan has no pin for port {name}"));
        let usage = port["use"].as_str().unwrap();
        if !matches!(usage, "POWER" | "GROUND") {
            timing.pins.insert(
                name.to_owned(),
                PinTimingStub {
                    cap_ff: port["cap_ff"].as_f64().unwrap(),
                },
            );
        }
        pins.push(AbstractPin {
            name: name.to_owned(),
            direction: port["direction"].as_str().unwrap().to_owned(),
            pin_use: usage.to_owned(),
            layer: rc.t.metal(&p.metal).unwrap().stack_name.clone(),
            rects_dbu: vec![p.rect],
            edge: port["edge"].as_str().unwrap().to_owned(),
            locked: true,
            net_class: port["net_class"].as_str().unwrap().to_owned(),
        });
    }
    let halo = spec["halo_um"].as_array().unwrap();
    let um = |v: &Value| (v.as_f64().unwrap() * 1000.0).round() as i64;
    let size = spec["size_um"].as_array().unwrap();
    // MIM capacitors occupy Metal5 / TopMetal1: only TopMetal2 stays route-through.
    let obs = [
        "Metal1",
        "Metal2",
        "Metal3",
        "Metal4",
        "Metal5",
        "TopMetal1",
    ]
    .iter()
    .map(|l| AbstractObs {
        layer: (*l).to_owned(),
        policy: "blanket".into(),
        rects_dbu: Vec::new(),
    })
    .collect();
    let mut a = MacroAbstractDoc {
        schema: rustlayout_lef::MACRO_ABSTRACT_SCHEMA.into(),
        master: top.cell.clone(),
        pdk: PDK.into(),
        dbu_per_um: 1000,
        source: AbstractSource {
            schem: "sar_analog_macro.cdl".into(),
            elec_rev: Netlist::elec_rev(&flat),
            layout: None,
            layout_rev: None,
        },
        interface: MacroInterface {
            size_dbu: [um(&size[0]), um(&size[1])],
            orientations: vec!["N".into(), "FS".into()],
            halo_dbu: [um(&halo[0]), um(&halo[1]), um(&halo[2]), um(&halo[3])],
            pins,
            obs,
            route_through: vec!["TopMetal2".into()],
            estimator: None,
        },
        timing,
        views: rustlayout_lef::MacroViews::default(),
        evidence: rustlayout_lef::MacroEvidence::default(),
        revs: rustlayout_lef::MacroRevs::default(),
    };
    a.evidence.contract.status = "locked".into();
    a.evidence.drc.status = "unverified".into();
    a.evidence.lvs.status = "unverified".into();
    a.evidence.pex.status = "absent".into();
    a.refresh_revs().unwrap();
    a.evidence.contract.interface_rev = Some(a.revs.interface_rev.clone());
    a
}

#[test]
#[allow(clippy::too_many_lines)]
fn bench_b_sar_analog_macro() {
    let dir = fixtures();
    let plan =
        MacroPlan::from_json(&std::fs::read_to_string(dir.join("sar_analog.plan.json")).unwrap())
            .unwrap();
    let contract_path = dir.join("sar_analog.abstract.json");
    if bless() {
        let nl = load_plan_sources(&plan, &dir).unwrap();
        let a = lock_contract(&plan, &nl);
        std::fs::write(&contract_path, a.to_pretty_json().unwrap()).unwrap();
    }
    let contract =
        MacroAbstractDoc::from_json(&std::fs::read_to_string(&contract_path).unwrap()).unwrap();
    assert_eq!(
        contract.compute_interface_rev().unwrap(),
        contract.revs.interface_rev,
        "fixture contract interface_rev is stale"
    );

    // 1. Generate All From Source + routing simulation.
    let t0 = std::time::Instant::now();
    let built = build_macro(&plan, &dir).unwrap_or_else(|e| panic!("{e}"));
    let build_ms = t0.elapsed().as_millis();
    let top = &built.blocks[0];
    assert!(top.failed.is_empty(), "unrouted: {:?}", top.failed);
    assert_eq!(
        top.devices, 47,
        "25 MOS + 3 R + 1 C (comparator), 17 R + 1 C (DAC), 2 C"
    );
    for net in ["vin", "vref"] {
        let r = top.routed.iter().find(|r| r.net == net).unwrap();
        assert!(r.shield_segments > 0, "{net} is not shielded: {r:?}");
    }
    for c in &built.value_checks {
        assert!(c.ok, "bound value out of tolerance: {c:?}");
    }
    eprintln!(
        "bench_b: built in {build_ms} ms: {} ops, {} devices, {} nets routed in {} round(s), {} value checks",
        built.ops.len(),
        top.devices,
        top.routed.len(),
        top.rounds,
        built.value_checks.len()
    );

    // 2. The committed op fixture is exactly the builder output.
    let ops_path = dir.join("sar_analog.ops.json");
    let text = ops_text(&built.ops);
    if bless() {
        std::fs::write(&ops_path, &text).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(&ops_path).unwrap(),
        text,
        "fixtures/bench_b/sar_analog.ops.json is stale (RUSTLAYOUT_BLESS=1 regenerates it)"
    );

    // 3. Replaying the fixture as one batch (what `rustlayout edit --ops` and the workbench do)
    //    reproduces the built document byte-for-byte.
    let fresh = LayoutDoc::new("sar_analog", Some(PDK.into()), 1000).unwrap();
    let mut s = session(fresh).unwrap();
    let batch = EditBatch::from_json_slice(text.as_bytes()).unwrap();
    s.apply_batch(batch).unwrap();
    let doc = s.doc().clone();
    assert_eq!(
        doc.revision_sha256().unwrap(),
        built.doc.revision_sha256().unwrap(),
        "single-batch replay differs from the incremental build"
    );
    assert_eq!(
        doc.to_gds_bytes().unwrap(),
        built.doc.to_gds_bytes().unwrap()
    );

    // 4. No opens / shorts by RustLayout's own connectivity audit.
    let audit = rustlayout_route::audit(&doc, "sar_analog").unwrap();
    assert!(audit.opens.is_empty(), "opens: {:?}", audit.opens);
    assert!(audit.shorts.is_empty(), "shorts: {:?}", audit.shorts);

    // 5. Abstract export conforms to the locked contract (interface_rev unchanged).
    let rc = rustlayout_pcell::recipe(PDK).unwrap();
    let gds = doc.to_gds_bytes().unwrap();
    let rep = export(
        &doc,
        &rc.t,
        &contract,
        &ExportViews {
            layout_path: Some("sar_analog.rlayout".into()),
            layout_rev: Some(doc.revision_sha256().unwrap()),
            lef: None,
            gds: Some(("sar_analog.gds".into(), gds.clone())),
        },
    )
    .unwrap();
    assert_eq!(rep.status, "conforming", "{:?}", rep.diff);
    assert!(rep.contract_rev_valid);
    assert!(rep.interface_rev_unchanged);
    assert!(rep.pins.iter().all(|p| p.marker == "green"));
    let lef = write_lef(&rep.abstract_doc, &rc.t);
    for needle in [
        "CLASS BLOCK",
        "SIZE 60.000 BY 40.000",
        "PIN dac_code[7]",
        "PIN VDD",
        "USE POWER",
        "OBS",
        "LAYER TopMetal1",
    ] {
        assert!(lef.contains(needle), "LEF lacks '{needle}':\n{lef}");
    }
    assert!(
        !lef.contains("LAYER TopMetal2 ;\n      RECT"),
        "route-through layer obstructed"
    );

    // 6. Moving one pin out of its slot is a deviation.
    let mut moved = session(doc.clone()).unwrap();
    moved
        .apply_batch(EditBatch::new(
            String::new(),
            vec![LayoutOp::Move {
                cell: "sar_analog".into(),
                uids: vec!["pin.comp_out".into(), "pin.comp_out.m".into()],
                dx: 0,
                dy: 1200,
            }],
        ))
        .unwrap();
    let dev = export(moved.doc(), &rc.t, &contract, &ExportViews::default()).unwrap();
    assert_eq!(dev.status, "deviation");
    assert_eq!(dev.diff.moved_pins, vec!["comp_out".to_owned()]);
    assert!(!dev.interface_rev_unchanged);

    // 7. Real signoff tools (subprocesses).
    let Some(tools) = tools() else { return };
    let work = scratch("bench_b");
    let ports: Vec<String> = contract
        .interface
        .pins
        .iter()
        .map(|p| rustlayout_lef::pin_key(&p.name))
        .collect();
    let report = run_checks(
        &doc,
        &CheckRequest {
            pdk: None,
            drc: true,
            lvs: Some(LvsRequest {
                schematic: plan.sources.iter().map(|f| dir.join(f)).collect(),
                top: Some("sar_analog".into()),
            }),
            pex: Some(PexRequest {
                expected_ports: Some(ports),
                out_spice: Some(work.join("sar_analog.pex.sp")),
                out_spef: Some(work.join("sar_analog.spef")),
            }),
        },
        &tools,
        &work,
    )
    .unwrap();
    eprintln!("{}", serde_json::to_string_pretty(&report).unwrap());
    let drc = report.drc.as_ref().unwrap();
    assert_eq!(drc.total, 0, "DRC: {:?}", drc.rule_counts);
    let lvs = report.lvs.as_ref().unwrap();
    assert!(lvs.matched, "LVS: {:?}", lvs.mismatches);
    assert!(lvs.value_checks.iter().all(|c| c.ok));
    let pex = report.pex.as_ref().unwrap();
    assert_eq!(pex.status, "ok");
    assert!(pex.counts.get("rc_capacitors").copied().unwrap_or(0.0) > 0.0);
    assert_eq!(report.status, "pass", "{:?}", report.errors);
}
