// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Schematic-driven layout through the real `rustlayout` binary and the headless workbench:
//! - Benchmark B: `rustlayout edit --ops` and `WorkbenchState` build the same `sar_analog`
//!   macro byte for byte; `check` (real rustdrc / rustlvs / rustrcx subprocesses) passes;
//!   `abstract-export` is `conforming`, and a pin moved out of its slot is a `deviation`.
//! - `sdl sync`: Generate All From Source into a contract, a reviewable ECO batch that replays
//!   through `edit --ops`, `--apply --route`, the amber ECO banner, and an ECO that would short
//!   being refused with the layout left byte-identical.
//! - `backannotate`: a finger split + dummies made in the layout -> `rustschem.edit.v2` ops.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustlayout_app::{LaunchConfig, WorkbenchState};
use rustlayout_lef::MacroAbstractDoc;
use rustlayout_tech::ToolPaths;
use serde_json::{Value, json};

const PDK: &str = "ihp-sg13g2";

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("rustlayout-sdl-cli-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch");
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn s(&self, name: &str) -> String {
        self.path(name).display().to_string()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixtures(sub: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(sub)
}

/// Runs `rustlayout <args> --format json`, returning `(exit code, stdout JSON)`.
fn cli(args: &[&str]) -> (i32, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_rustlayout"))
        .args(args)
        .args(["--format", "json"])
        .output()
        .expect("spawn rustlayout");
    let code = out.status.code().expect("exit code");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "rustlayout {args:?}: non-JSON stdout ({e}):\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (code, v)
}

fn tools() -> bool {
    let t = ToolPaths::discover(Some(Path::new(env!("CARGO_MANIFEST_DIR"))));
    if t.rustdrc.is_some() && t.rustlvs.is_some() && t.rustrcx.is_some() {
        return true;
    }
    assert!(
        std::env::var_os("RUSTLAYOUT_REQUIRE_TOOLS").is_none(),
        "rustdrc/rustlvs/rustrcx binaries required but not found: {t:?}"
    );
    eprintln!("SKIP tool checks: rustdrc/rustlvs/rustrcx not built (.work/target/.../release)");
    false
}

fn workbench() -> WorkbenchState {
    WorkbenchState::new(LaunchConfig::default())
}

#[test]
#[allow(clippy::too_many_lines)]
fn bench_b_cli_and_workbench_build_the_same_macro() {
    let s = Scratch::new("bench_b");
    let fx = fixtures("bench_b");
    let ops = fx.join("sar_analog.ops.json").display().to_string();
    let contract = fx.join("sar_analog.abstract.json").display().to_string();

    // CLI: new + edit --ops (PCell provider and router installed by `edit`).
    let (code, v) = cli(&[
        "new",
        &s.s("sar.rlayout"),
        "--top",
        "sar_analog",
        "--pdk",
        PDK,
    ]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = cli(&["edit", &s.s("sar.rlayout"), "--ops", &ops]);
    assert_eq!(code, 0, "{v}");
    let rev = v["revision"].as_str().unwrap().to_owned();
    assert_eq!(v["ops_applied"], 503);

    // Headless workbench: same document, byte for byte.
    let mut wb = workbench();
    wb.new_rlayout(&s.path("gui.rlayout"), "sar_analog", Some(PDK.into()))
        .unwrap();
    assert!(wb.edit_apply_ops(Path::new(&ops)), "{}", wb.status_message);
    assert_eq!(wb.editor.as_ref().unwrap().revision(), rev);
    assert!(wb.edit_save(), "{}", wb.status_message);
    assert_eq!(
        fs::read(s.path("gui.rlayout")).unwrap(),
        fs::read(s.path("sar.rlayout")).unwrap()
    );
    assert!(wb.eco_banner.is_none(), "no ledger: no ECO banner");

    // Abstract export against the locked contract.
    let (code, v) = cli(&[
        "abstract-export",
        &s.s("sar.rlayout"),
        "--contract",
        &contract,
        "--out-lef",
        &s.s("sar.lef"),
        "--out-gds",
        &s.s("sar.gds"),
        "--out-abstract",
        &s.s("sar.abstract.json"),
    ]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["status"], "conforming");
    assert_eq!(v["interface_rev_unchanged"], true);
    assert_eq!(v["contract_rev_valid"], true);
    let lef = fs::read_to_string(s.path("sar.lef")).unwrap();
    assert!(lef.contains("CLASS BLOCK") && lef.contains("PIN comp_out") && lef.contains("OBS"));
    let abs =
        MacroAbstractDoc::from_json(&fs::read_to_string(s.path("sar.abstract.json")).unwrap())
            .unwrap();
    assert_eq!(abs.evidence.contract.status, "conforming");
    assert!(abs.views.lef.is_some() && abs.views.gds_real.is_some());

    // A pin moved out of its slot is a deviation (exit 1) naming the pin.
    fs::copy(s.path("sar.rlayout"), s.path("moved.rlayout")).unwrap();
    let mv = json!({"schema": "rustlayout.edit.v1", "base_rev": "", "ops": [
        {"op": "move", "cell": "sar_analog", "uids": ["pin.comp_out", "pin.comp_out.m"],
         "dx": 0, "dy": 1200}]});
    fs::write(s.path("move.json"), mv.to_string()).unwrap();
    let (code, v) = cli(&["edit", &s.s("moved.rlayout"), "--ops", &s.s("move.json")]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = cli(&[
        "abstract-export",
        &s.s("moved.rlayout"),
        "--contract",
        &contract,
    ]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["status"], "deviation");
    assert_eq!(v["diff"]["moved_pins"], json!(["comp_out"]));
    assert_eq!(v["interface_rev_unchanged"], false);

    // Real signoff tools, as subprocesses.
    if !tools() {
        return;
    }
    let ports: Vec<String> = MacroAbstractDoc::from_json(&fs::read_to_string(&contract).unwrap())
        .unwrap()
        .interface
        .pins
        .iter()
        .map(|p| rustlayout_lef::pin_key(&p.name))
        .collect();
    let ports = ports.join(",");
    let src = |f: &str| fx.join(f).display().to_string();
    let (code, v) = cli(&[
        "check",
        &s.s("sar.rlayout"),
        "--drc",
        "--lvs",
        "--schematic",
        &src("sar_cmp_ihp.sp"),
        "--schematic",
        &src("sar_cdac_ihp.sp"),
        "--schematic",
        &src("sar_analog_macro.cdl"),
        "--schematic-top",
        "sar_analog",
        "--pex",
        "--expected-ports",
        &ports,
        "--out-spice",
        &s.s("sar.pex.sp"),
        "--out-spef",
        &s.s("sar.spef"),
    ]);
    eprintln!(
        "bench B check: drc {} lvs {} ({} / {} nets) pex {} {:?}",
        v["drc"]["total"],
        v["lvs"]["verdict"],
        v["lvs"]["nets_layout"],
        v["lvs"]["nets_schematic"],
        v["pex"]["status"],
        v["pex"]["counts"]
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["status"], "pass");
    assert_eq!(v["drc"]["total"], 0);
    assert_eq!(v["lvs"]["matched"], true);
    assert_eq!(v["pex"]["status"], "ok");
    assert_eq!(v["pex"]["ports"].as_array().map(Vec::len), Some(15));
    assert!(s.path("sar.spef").is_file() && s.path("sar.pex.sp").is_file());
}

/// A locked contract for `eco_amp`: 40 x 36 um, ports on Metal3 (W / E) and Metal4 (N / S).
fn eco_contract() -> String {
    let pin = |n: &str, d: &str, u: &str, l: &str, r: [i64; 4], e: &str, nc: &str| {
        json!({"name": n, "direction": d, "use": u, "layer": l, "rects_dbu": [r], "edge": e,
               "locked": true, "net_class": nc})
    };
    let (w, h) = (40_000, 36_000);
    let obs: Vec<Value> = [
        "Metal1",
        "Metal2",
        "Metal3",
        "Metal4",
        "Metal5",
        "TopMetal1",
    ]
    .iter()
    .map(|l| json!({"layer": l, "policy": "blanket", "rects_dbu": []}))
    .collect();
    let doc = json!({
        "schema": "rusteda.macro-abstract.v1", "master": "eco_amp", "pdk": PDK, "dbu_per_um": 1000,
        "source": {"schem": "amp.sp", "elec_rev": "", "layout": null, "layout_rev": null},
        "interface": {
            "size_dbu": [w, h], "orientations": ["N", "FS"], "halo_dbu": [2000, 2000, 2000, 2000],
            "pins": [
                pin("inp", "INPUT", "SIGNAL", "Metal3", [0, 12000, 1200, 12600], "W", "analog_signal"),
                pin("inn", "INPUT", "SIGNAL", "Metal3", [0, 18000, 1200, 18600], "W", "analog_signal"),
                pin("out", "OUTPUT", "SIGNAL", "Metal3", [w - 1200, 15000, w, 15600], "E", "analog_signal"),
                pin("vdd", "INOUT", "POWER", "Metal4", [18000, h - 1200, 22000, h], "N", "power"),
                pin("vss", "INOUT", "GROUND", "Metal4", [18000, 0, 22000, 1200], "S", "ground"),
            ],
            "obs": obs,
            "route_through": ["TopMetal2"], "estimator": null
        },
        "timing": {"model": "stub", "pins": {"inp": {"cap_ff": 5.0}, "inn": {"cap_ff": 5.0},
                   "out": {"cap_ff": 5.0}}, "sdc": null},
        "views": serde_json::to_value(rustlayout_lef::MacroViews::default()).unwrap(),
        "evidence": serde_json::to_value(rustlayout_lef::MacroEvidence::default()).unwrap(),
        "revs": serde_json::to_value(rustlayout_lef::MacroRevs::default()).unwrap()
    });
    let mut a = MacroAbstractDoc::from_json(&doc.to_string()).unwrap();
    a.evidence.contract.status = "locked".into();
    a.refresh_revs().unwrap();
    a.evidence.contract.interface_rev = Some(a.revs.interface_rev.clone());
    a.to_pretty_json().unwrap()
}

#[test]
#[allow(clippy::too_many_lines)]
fn sdl_sync_cli_generate_eco_and_banner() {
    let s = Scratch::new("sync");
    let fx = fixtures("eco_amp");
    let v1 = fs::read_to_string(fx.join("eco_amp_v1.sp")).unwrap();
    let v2 = fs::read_to_string(fx.join("eco_amp_v2.sp")).unwrap();
    let tools = tools();
    let amp = s.s("amp.rlayout");
    let src = s.s("amp.sp");
    fs::write(&src, &v1).unwrap();

    // 1. Routed v1 layout from the reusable op fixture; first sync records the ledger.
    let ops = fx.join("eco_amp_v1.ops.json").display().to_string();
    assert_eq!(cli(&["new", &amp, "--top", "eco_amp", "--pdk", PDK]).0, 0);
    let (code, v) = cli(&["edit", &amp, "--ops", &ops]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = cli(&["sdl", "sync", &amp, "--from", &src]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["status"], "in_sync", "{v}");
    assert_eq!(v["ops"], 0);
    let (code, v) = cli(&["sdl", "sync", &amp, "--from", &src, "--apply"]);
    assert_eq!(code, 0, "{v}");
    let ledger: Value =
        serde_json::from_str(&fs::read_to_string(s.path("amp.sdl.json")).unwrap()).unwrap();
    assert_eq!(ledger["schema"], "rustlayout.sdl-sync.v1");
    assert_eq!(
        ledger["source"], "amp.sp",
        "sources are recorded relative to the layout"
    );
    let mut wb = workbench();
    wb.open_rlayout(s.path("amp.rlayout").as_path());
    assert!(wb.is_editing(), "{}", wb.status_message);
    assert_eq!(wb.eco_banner, None);

    // 2. Schematic ECO: the workbench raises the amber banner.
    fs::write(&src, &v2).unwrap();
    wb.open_rlayout(s.path("amp.rlayout").as_path());
    assert_eq!(
        wb.eco_banner.as_deref(),
        Some("Schematic updated (+1 device, 1 param changed) \u{2014} [Review & Apply ECO]")
    );

    // 3. Dry run: a reviewable batch, the layout untouched.
    let before = fs::read(&amp).unwrap();
    let (code, v) = cli(&[
        "sdl",
        "sync",
        &amp,
        "--from",
        &src,
        "--out-ops",
        &s.s("eco.json"),
    ]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["status"], "planned");
    assert_eq!(v["counts"], json!({"added": 1, "params_changed": 1}));
    assert_eq!(v["touched_instances"], json!(["sdl.C_comp", "sdl.M1"]));
    assert_eq!(v["silent_opens"], json!([]));
    assert_eq!(v["new_shorts"], json!([]));
    assert_eq!(fs::read(&amp).unwrap(), before, "a dry run never writes");
    let planned = v["revision"].as_str().unwrap().to_owned();
    // ... which `edit --ops` replays to exactly the planned revision.
    fs::copy(&amp, s.path("replay.rlayout")).unwrap();
    let (code, v) = cli(&["edit", &s.s("replay.rlayout"), "--ops", &s.s("eco.json")]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["revision"], planned.as_str());
    // A stale lock is refused.
    let (code, _) = cli(&["sdl", "sync", &amp, "--from", &src, "--base-rev", &planned]);
    assert_eq!(code, 2);

    // 4. Apply + route the ECO: connected, short-free, banner cleared.
    let (code, v) = cli(&["sdl", "sync", &amp, "--from", &src, "--apply", "--route"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["status"], "applied");
    assert_eq!(v["open_nets"], json!([]));
    assert_eq!(v["route_failed"], json!([]));
    wb.open_rlayout(s.path("amp.rlayout").as_path());
    assert_eq!(wb.eco_banner, None);
    if tools {
        let (code, v) = cli(&["check", &amp, "--drc", "--lvs", "--schematic", &src]);
        eprintln!(
            "ECO check: drc {} lvs {}",
            v["drc"]["total"], v["lvs"]["verdict"]
        );
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["drc"]["total"], 0);
        assert_eq!(v["lvs"]["matched"], true);
    }

    // 5. Generate All From Source into a locked contract (pins drawn in their slots).
    let gen_path = s.s("gen.rlayout");
    let gsrc = s.s("gen.sp");
    fs::write(&gsrc, &v1).unwrap();
    fs::write(s.path("gen.abstract.json"), eco_contract()).unwrap();
    assert_eq!(
        cli(&["new", &gen_path, "--top", "eco_amp", "--pdk", PDK]).0,
        0
    );
    let (code, v) = cli(&[
        "sdl",
        "sync",
        &gen_path,
        "--from",
        &gsrc,
        "--contract",
        &s.s("gen.abstract.json"),
        "--apply",
        "--route",
        "--out-overlay",
        &s.s("pins.overlay.json"),
    ]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["generate_all"], true);
    assert_eq!(v["counts"], json!({"added": 6}));
    assert_eq!(v["open_nets"], json!([]));
    assert_eq!(v["contract"]["green"], 5);
    assert_eq!(v["contract"]["amber"], 0);
    assert!(
        v["matching_proposals"]
            .as_array()
            .is_some_and(|m| m.iter().any(|g| g["instances"] == json!(["M1", "M2"])))
    );
    let overlay: Value =
        serde_json::from_str(&fs::read_to_string(s.path("pins.overlay.json")).unwrap()).unwrap();
    assert_eq!(overlay["markers"].as_array().map(Vec::len), Some(5));
    let (code, v) = cli(&[
        "abstract-export",
        &gen_path,
        "--contract",
        &s.s("gen.abstract.json"),
    ]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["status"], "conforming");
    if tools {
        let (code, v) = cli(&["check", &gen_path, "--drc", "--lvs", "--schematic", &gsrc]);
        eprintln!(
            "Generate All check: drc {} lvs {}",
            v["drc"]["total"], v["lvs"]["verdict"]
        );
        assert_eq!(code, 0, "{v}");
    }

    // 6. On this tightly packed layout M1 cannot double in place: the ECO would short, so
    //    `--apply` is refused (exit 1) and the layout and ledger stay byte-identical.
    fs::write(&gsrc, &v2).unwrap();
    let before = fs::read(&gen_path).unwrap();
    let ledger_before = fs::read(s.path("gen.sdl.json")).unwrap();
    let (code, v) = cli(&["sdl", "sync", &gen_path, "--from", &gsrc, "--apply"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["status"], "rejected");
    assert_eq!(v["ok"], false);
    assert!(
        v["new_shorts"].as_array().is_some_and(|x| !x.is_empty()),
        "{v}"
    );
    assert_eq!(fs::read(&gen_path).unwrap(), before);
    assert_eq!(fs::read(s.path("gen.sdl.json")).unwrap(), ledger_before);
}

#[test]
fn backannotate_cli_and_case_b_banner() {
    let s = Scratch::new("back");
    let sheet = json!({
        "schema": "rustschem.sheet.v2", "name": "pair", "pdk": PDK,
        "instances": [
            {"uid": "u-m1", "refdes": "M1", "symbol": "ihp:sg13_lv_nmos",
             "params": {"w": "8u", "l": "0.13u", "ng": "4"},
             "pin_nets": {"D": "o", "G": "i", "S": "vss", "B": "vss"}},
            {"uid": "u-m2", "refdes": "M2", "symbol": "ihp:sg13_lv_nmos",
             "params": {"w": "2u", "l": "0.13u", "ng": "2"},
             "pin_nets": {"D": "o", "G": "o", "S": "vss", "B": "vss"}}],
        "ports": [{"name": "i"}, {"name": "o"}, {"name": "vss"}]
    });
    fs::write(
        s.path("pair.rschem"),
        serde_json::to_string_pretty(&sheet).unwrap(),
    )
    .unwrap();
    let file = s.s("pair.rlayout");
    assert_eq!(cli(&["new", &file, "--top", "pair", "--pdk", PDK]).0, 0);
    // Generate All From Source (records the ledger), then split M1's fingers in the layout.
    let (code, v) = cli(&[
        "sdl",
        "sync",
        &file,
        "--from",
        &s.s("pair.rschem"),
        "--apply",
    ]);
    assert_eq!(code, 0, "{v}");
    let split = json!({"schema": "rustlayout.edit.v1", "base_rev": "", "ops": [
        {"op": "set_pcell_params", "cell": "pair", "uid": "sdl.M1",
         "params": {"nf": "8", "dummies": "1"}}]});
    fs::write(s.path("split.json"), split.to_string()).unwrap();
    let (code, v) = cli(&["edit", &file, "--ops", &s.s("split.json")]);
    assert_eq!(code, 0, "{v}");

    // The schematic did not change: the layout-only edit is kept (no ECO ops), and the
    // workbench offers the Case B back-annotation.
    let (code, v) = cli(&["sdl", "sync", &file, "--from", &s.s("pair.rschem")]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["ops"], 0);
    assert_eq!(v["counts"]["layout_only"], 1, "{v}");
    let mut wb = workbench();
    wb.open_rlayout(s.path("pair.rlayout").as_path());
    assert_eq!(
        wb.eco_banner.as_deref(),
        Some(
            "Layout differs from the schematic (2 back-annotation changes) \u{2014} [Sync Back / Annotate Schematic]"
        )
    );

    let (code, v) = cli(&[
        "backannotate",
        &file,
        "--to-schem",
        &s.s("pair.rschem"),
        "--out-ops",
        &s.s("ba.v2.json"),
        "--out-ops-v1",
        &s.s("ba.v1.json"),
    ]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["status"], "changes");
    assert_eq!(
        v["param_updates"],
        json!([{"uid": "u-m1", "refdes": "M1", "key": "ng", "value": "8"}])
    );
    let v2: Value =
        serde_json::from_str(&fs::read_to_string(s.path("ba.v2.json")).unwrap()).unwrap();
    assert_eq!(v2["schema"], "rustschem.edit.v2");
    let ops = v2["ops"].as_array().unwrap();
    assert_eq!(ops.len(), 2);
    assert!(
        ops.iter()
            .all(|o| o["op"] == "add_instance" && o["instance"]["lvs_ignore"] == true)
    );
    let v1: Value =
        serde_json::from_str(&fs::read_to_string(s.path("ba.v1.json")).unwrap()).unwrap();
    assert_eq!(
        v1["ops"][0],
        json!({"op": "set_param", "refdes": "M1", "key": "ng", "value": "8"})
    );
}
