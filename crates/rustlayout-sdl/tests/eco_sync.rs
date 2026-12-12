// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Non-destructive 3-way ECO (`sdl sync`, Case A): a routed IHP amplifier generated from
//! source receives a schematic ECO (`M1.w` 10u -> 20u plus a new compensation capacitor
//! `C_comp`). The sync plan must regenerate only `M1` in place (attached routes re-snap or
//! become targeted flylines), stage `C_comp` in the gutter, keep every unrelated record
//! byte-identical, and introduce no silent open and no short.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rustlayout_edit::{CellDoc, LayoutDoc, PinDirection, PinUse, RouteOptions};
use rustlayout_sdl::bind::BindOptions;
use rustlayout_sdl::build::{BUILD_SCHEMA, BlockPlan, MacroPlan, PinPlan, build_macro_with};
use rustlayout_sdl::netlist::{Netlist, parse_spice};
use rustlayout_sdl::sync::{Gutter, Ledger, apply_sync, plan};
use rustlayout_sdl::{bind_all, place::master_bbox};
use rustlayout_tech::ToolPaths;

const PDK: &str = "ihp-sg13g2";
const CELL: &str = "eco_amp";

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/eco_amp")
}

fn v1() -> String {
    std::fs::read_to_string(fixtures().join("eco_amp_v1.sp")).unwrap()
}

fn v2() -> String {
    std::fs::read_to_string(fixtures().join("eco_amp_v2.sp")).unwrap()
}

/// Op fixture text: one op per line, so fixture diffs stay reviewable.
fn ops_text(ops: &[rustlayout_edit::LayoutOp]) -> String {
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

fn canon(v: &impl serde::Serialize) -> Vec<u8> {
    rustlayout_lef::canonical_json(v).unwrap()
}

/// Every uid-keyed record of a cell as canonical JSON.
fn records(c: &CellDoc) -> BTreeMap<String, Vec<u8>> {
    let mut m = BTreeMap::new();
    for s in &c.shapes {
        m.insert(format!("shape:{}", s.uid), canon(s));
    }
    for p in &c.pins {
        m.insert(format!("pin:{}", p.uid), canon(p));
    }
    for t in &c.texts {
        m.insert(format!("text:{}", t.uid), canon(t));
    }
    for i in &c.instances {
        m.insert(format!("inst:{}", i.uid), canon(i));
    }
    m
}

fn pin(name: &str, metal: &str, rect: [i64; 4], pin_use: PinUse) -> PinPlan {
    PinPlan {
        name: name.into(),
        net: None,
        metal: metal.into(),
        rect,
        direction: PinDirection::Inout,
        pin_use,
    }
}

/// Floorplan: PMOS row at the bottom, NMOS row above it with headroom over `M1` (it doubles in
/// height), the bias resistor on the right.
fn eco_plan(nl: &Netlist) -> MacroPlan {
    let flat = nl.flatten(CELL).unwrap();
    let bindings = bind_all(PDK, &flat, &BindOptions::default()).unwrap();
    let bb: BTreeMap<String, [i64; 4]> = bindings
        .iter()
        .map(|b| (b.refdes.clone(), master_bbox(PDK, b).unwrap()))
        .collect();
    let up = |v: i64| (v + 599).div_euclid(600) * 600;
    let mut place = BTreeMap::new();
    let mut x = 2400;
    for r in ["M3", "M4"] {
        let o = [up(x - bb[r][0]), up(2400 - bb[r][1])];
        x = o[0] + bb[r][2] + 1800;
        place.insert(r.to_owned(), o);
    }
    let mut x = 2400;
    for r in ["M5", "M2", "M1"] {
        let o = [up(x - bb[r][0]), up(12000 - bb[r][1])];
        x = o[0] + bb[r][2] + 1800;
        place.insert(r.to_owned(), o);
    }
    place.insert(
        "R1".into(),
        [up(26400 - bb["R1"][0]), up(2400 - bb["R1"][1])],
    );
    MacroPlan {
        schema: BUILD_SCHEMA.into(),
        pdk: PDK.into(),
        sources: Vec::new(),
        contract: None,
        res_w_um: None,
        overrides: BTreeMap::new(),
        rounds: 4,
        blocks: vec![BlockPlan {
            cell: CELL.into(),
            outline: [0, 0, 36000, 36000],
            region: None,
            gap: None,
            well_gap: None,
            flatten: true,
            groups: Vec::new(),
            place,
            instances: BTreeMap::new(),
            pins: vec![
                pin("inp", "m3", [0, 17700, 1200, 18300], PinUse::Analog),
                pin("inn", "m3", [0, 20700, 1200, 21300], PinUse::Analog),
                pin("out", "m3", [34800, 17700, 36000, 18300], PinUse::Analog),
                pin("vdd", "m4", [15000, 34800, 21000, 36000], PinUse::Power),
                pin("vss", "m4", [15000, 0, 21000, 1200], PinUse::Ground),
            ],
            nets: vec![rustlayout_sdl::build::NetPlan {
                net: "inp".into(),
                options: RouteOptions::default(),
            }],
            skip: Vec::new(),
        }],
    }
}

fn tools() -> Option<ToolPaths> {
    let t = ToolPaths::discover(Some(Path::new(env!("CARGO_MANIFEST_DIR"))));
    if t.rustdrc.is_some() {
        return Some(t);
    }
    assert!(
        std::env::var_os("RUSTLAYOUT_REQUIRE_TOOLS").is_none(),
        "rustdrc binary required but not found"
    );
    None
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rustlayout-sdl-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
#[allow(clippy::too_many_lines)]
fn eco_sync_regenerates_only_m1_and_stages_c_comp() {
    // Generate All From Source (v1), routed.
    let nl1 = parse_spice(&v1()).unwrap();
    let p = eco_plan(&nl1);
    let built = build_macro_with(&p, &nl1, None, None).unwrap_or_else(|e| panic!("{e}"));
    let doc1 = built.doc.clone();
    // Reusable op fixture of the routed v1 layout (`rustlayout edit --ops` replays it).
    let ops_path = fixtures().join("eco_amp_v1.ops.json");
    let text = ops_text(&built.ops);
    if std::env::var_os("RUSTLAYOUT_BLESS").is_some() {
        std::fs::write(&ops_path, &text).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(&ops_path).unwrap(),
        text,
        "eco_amp_v1.ops.json is stale (re-run with RUSTLAYOUT_BLESS=1)"
    );
    let a1 = rustlayout_route::audit(&doc1, CELL).unwrap();
    assert!(a1.opens.is_empty() && a1.shorts.is_empty(), "{a1:?}");
    let flat1 = nl1.flatten(CELL).unwrap();
    let b1 = bind_all(PDK, &flat1, &BindOptions::default()).unwrap();
    let ledger = Ledger::of("eco_amp.sp", CELL, &Netlist::elec_rev(&flat1), CELL, &b1);

    // In sync: v1 against its own ledger plans nothing.
    let gutter = Gutter {
        region: [0, 0, 36000, 36000],
        pitch: 600,
        gap: 1200,
    };
    let same = plan(
        &doc1,
        CELL,
        PDK,
        &b1,
        Some(&ledger),
        ("eco_amp.sp", CELL, "r1"),
        &gutter,
    )
    .unwrap();
    assert!(same.ops.is_empty(), "{:?}", same.changes);
    // ... and without a ledger (layout as base) too: no spurious formatting diffs.
    let none = plan(
        &doc1,
        CELL,
        PDK,
        &b1,
        None,
        ("eco_amp.sp", CELL, "r1"),
        &gutter,
    )
    .unwrap();
    assert!(none.ops.is_empty(), "{:?}", none.changes);

    // Schematic ECO (v2).
    let nl2 = parse_spice(&v2()).unwrap();
    let flat2 = nl2.flatten(CELL).unwrap();
    let b2 = bind_all(PDK, &flat2, &BindOptions::default()).unwrap();
    let rev2 = Netlist::elec_rev(&flat2);
    assert_ne!(rev2, ledger.elec_rev);
    let eco = plan(
        &doc1,
        CELL,
        PDK,
        &b2,
        Some(&ledger),
        ("eco_amp.sp", CELL, &rev2),
        &gutter,
    )
    .unwrap();
    eprintln!("{}", serde_json::to_string_pretty(&eco).unwrap());
    assert_eq!(eco.counts.get("params_changed"), Some(&1));
    assert_eq!(eco.counts.get("added"), Some(&1));
    assert_eq!(eco.counts.len(), 2, "{:?}", eco.counts);
    assert_eq!(
        eco.banner,
        "Schematic updated (+1 device, 1 param changed) \u{2014} [Review & Apply ECO]"
    );
    assert_eq!(eco.ops.len(), 2);
    assert_eq!(
        eco.touched_instances,
        vec!["sdl.C_comp".to_owned(), "sdl.M1".to_owned()]
    );

    let applied = apply_sync(&doc1, CELL, &eco).unwrap();
    eprintln!(
        "ECO applied: detached {:?}, new opens {:?}, silent {:?}, new shorts {:?}",
        applied.detached, applied.new_opens, applied.silent_opens, applied.new_shorts
    );
    assert!(applied.ok);
    assert!(applied.silent_opens.is_empty());
    assert!(applied.new_shorts.is_empty());
    let doc2 = applied.doc.clone();

    // M1 regenerated in place (same origin, new content-addressed master, w = 20).
    let c1 = doc1.cell(CELL).unwrap();
    let c2 = doc2.cell(CELL).unwrap();
    let m1a = c1.instance("sdl.M1").unwrap();
    let m1b = c2.instance("sdl.M1").unwrap();
    assert_eq!(m1a.origin, m1b.origin);
    assert_ne!(m1a.cell, m1b.cell);
    assert_eq!(m1b.pcell.as_ref().unwrap().params["w"], "20");

    // C_comp staged in the gutter right of the existing layout.
    let cc = c2.instance("sdl.C_comp").unwrap();
    let bb1 = rustlayout_tech::geom::bbox_of(
        rustlayout_tech::geom::flatten(&doc1, CELL, None)
            .into_iter()
            .map(|r| r.rect),
    )
    .unwrap();
    assert!(
        cc.origin[0] >= bb1[2] + 4 * 600,
        "{:?} vs {bb1:?}",
        cc.origin
    );

    // Byte identity: every record not attached to M1 (and not the new C_comp) is unchanged.
    let attached = |uid: &str, c: &CellDoc| -> bool {
        uid == "inst:sdl.M1"
            || c.shapes.iter().any(|s| {
                format!("shape:{}", s.uid) == uid && s.attach.iter().any(|a| a.inst == "sdl.M1")
            })
            || c.instances.iter().any(|i| {
                format!("inst:{}", i.uid) == uid
                    && i.attach.as_ref().is_some_and(|a| a.inst == "sdl.M1")
            })
    };
    let r1 = records(c1);
    let r2 = records(c2);
    let mut same_n = 0;
    let mut changed = BTreeSet::new();
    for (k, v) in &r1 {
        let now = r2.get(k).expect("no record may disappear");
        if attached(k, c1) {
            if now != v {
                changed.insert(k.clone());
            }
            continue;
        }
        assert_eq!(now, v, "unrelated record {k} changed");
        same_n += 1;
    }
    let new: Vec<&String> = r2.keys().filter(|k| !r1.contains_key(*k)).collect();
    assert_eq!(new, vec!["inst:sdl.C_comp"]);
    // Masters other than M1's are untouched too.
    for (name, cell) in &doc1.cells {
        if *name != m1a.cell && name != CELL {
            assert_eq!(
                canon(&**doc2.cells.get(name).unwrap()),
                canon(&**cell),
                "{name}"
            );
        }
    }
    eprintln!(
        "byte identity: {same_n}/{} unrelated records identical; {} M1-attached record(s) re-snapped: {changed:?}; {} detached end(s) -> flylines",
        r1.len() - r1.keys().filter(|k| attached(k, c1)).count(),
        changed.len(),
        applied.detached.len()
    );

    // Closing the ECO: route the open nets; the result is connected and short-free.
    let open: Vec<(String, RouteOptions)> = applied
        .new_opens
        .iter()
        .map(|n| (n.clone(), RouteOptions::default()))
        .collect();
    if !open.is_empty() {
        let out = rustlayout_route::route_plan(&doc2, CELL, &open, 4).unwrap();
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        let doc3 = rustlayout_sdl::build::apply(&doc2, &out.ops).unwrap();
        let a3 = rustlayout_route::audit(&doc3, CELL).unwrap();
        assert!(a3.opens.is_empty() && a3.shorts.is_empty(), "{a3:?}");
        if let Some(t) = tools() {
            let dir = scratch("eco");
            for (tag, d) in [("v1", &doc1), ("eco", &doc3)] {
                let gds = dir.join(format!("{tag}.gds"));
                std::fs::write(&gds, d.to_gds_bytes().unwrap()).unwrap();
                let r = rustlayout_tech::run_drc(&t, &gds, PDK, Some(CELL), None).unwrap();
                eprintln!("DRC {tag}: {} violation(s) {:?}", r.total, r.rule_counts);
                assert!(r.clean, "DRC {tag}: {:?}", r.rule_counts);
            }
        }
    }
    let _: &LayoutDoc = &doc2;
}
