// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RustLayout <-> RustEMS bridge end to end (`rustlayout em ...`, `rustems` as a subprocess):
//! auto EM ports on RF passive PCells and PEEC solves, coupled passive export with active
//! devices stripped, multi-frame overlays, and PCell Jacobians verified against central finite
//! differences. Tests needing `rustems` skip when it is absent unless
//! `RUSTLAYOUT_REQUIRE_TOOLS=1`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

fn rustems() -> Option<PathBuf> {
    let bin = rustlayout_pcell::em_run::rustems_bin();
    if bin.is_none() && std::env::var("RUSTLAYOUT_REQUIRE_TOOLS").is_ok_and(|v| v == "1") {
        panic!("RUSTLAYOUT_REQUIRE_TOOLS=1 but rustems was not found");
    }
    if bin.is_none() {
        eprintln!("skipping: rustems not found");
    }
    bin
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rustlayout-em-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

/// Runs `rustlayout --format json <args>` in `dir`: `(exit code, stdout JSON)`.
fn rl(dir: &Path, args: &[&str]) -> (i32, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_rustlayout"))
        .current_dir(dir)
        .arg("--format")
        .arg("json")
        .args(args)
        .output()
        .expect("run rustlayout");
    let v = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    if !out.status.success() {
        eprintln!(
            "rustlayout {args:?}: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    (out.status.code().unwrap_or(-1), v)
}

fn ok(dir: &Path, args: &[&str]) -> Value {
    let (code, v) = rl(dir, args);
    assert_eq!(code, 0, "rustlayout {args:?} failed: {v}");
    assert_eq!(v["status"], "ok", "{v}");
    v
}

/// New IHP `.rlayout` with `ops` applied.
fn layout(dir: &Path, ops: &Value) -> PathBuf {
    let file = dir.join("t.rlayout");
    ok(
        dir,
        &[
            "new",
            "t.rlayout",
            "--top",
            "TOP",
            "--pdk",
            "ihp-sg13g2",
            "--force",
        ],
    );
    let batch = json!({ "schema": "rustlayout.edit.v1", "ops": ops });
    std::fs::write(dir.join("ops.json"), batch.to_string()).expect("ops");
    ok(dir, &["edit", "t.rlayout", "--ops", "ops.json"]);
    file
}

fn place(name: &str, kind: &str, params: Value, at: [i64; 2]) -> Value {
    json!({"op": "place_pcell", "cell": "TOP", "name": name, "kind": kind,
           "params": params, "origin": at})
}

fn master_of(file: &Path, inst: &str) -> String {
    let doc: Value = serde_json::from_slice(&std::fs::read(file).expect("read")).expect("json");
    doc["cells"]["TOP"]["instances"]
        .as_array()
        .expect("instances")
        .iter()
        .find(|i| i["name"] == inst)
        .and_then(|i| i["cell"].as_str())
        .expect("instance")
        .to_owned()
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

#[test]
fn auto_ports_on_rf_passives_solve_with_peec() {
    let dir = scratch("auto");
    let file = layout(
        &dir,
        &json!([
            place("L1", "inductor2", json!({}), [0, 0]),
            place("T1", "cpw", json!({"variant": "straight"}), [300_000, 0]),
            place("X1", "xfmr_stacked", json!({}), [600_000, 0]),
            place(
                "M1",
                "sg13_lv_nmos",
                json!({"w": "1", "l": "0.13"}),
                [0, 400_000]
            ),
        ]),
    );
    let doc: Value = serde_json::from_slice(&std::fs::read(&file).expect("read")).expect("json");
    // Legacy (non-RF) masters carry no EM data at all.
    let nmos = master_of(&file, "M1");
    let nm = &doc["cells"][&nmos];
    assert!(nm.get("em_ports").is_none() && nm.get("em_regions").is_none());
    let mut expect_ports = Vec::new();
    for (inst, ports) in [
        ("L1", vec!["P1", "P2"]),
        ("T1", vec!["P1", "P2"]),
        ("X1", vec!["P1", "P2", "P3", "P4"]),
    ] {
        let m = master_of(&file, inst);
        let c = &doc["cells"][&m];
        assert_eq!(c["em_regions"][0]["id"], "default", "{inst}");
        assert_eq!(c["em_regions"][0]["tier"], "peec");
        assert_eq!(c["em_regions"][0]["points"], 31);
        let names: Vec<&str> = c["em_ports"]
            .as_array()
            .expect("ports")
            .iter()
            .filter_map(|p| p["name"].as_str())
            .collect();
        assert_eq!(names, ports, "{inst}");
        let v = ok(
            &dir,
            &[
                "em",
                "export-ports",
                "t.rlayout",
                "--cell",
                &m,
                "--out",
                &format!("{inst}.ports.json"),
                "--out-contract",
                &format!("{inst}.em-port.json"),
            ],
        );
        assert_eq!(v["ports"], json!(ports));
        let rp: Value = serde_json::from_slice(
            &std::fs::read(dir.join(format!("{inst}.ports.json"))).expect("ports"),
        )
        .expect("json");
        assert_eq!(rp["schema"], "rustems.ports.v1");
        let cp: Value = serde_json::from_slice(
            &std::fs::read(dir.join(format!("{inst}.em-port.json"))).expect("contract"),
        )
        .expect("json");
        assert_eq!(cp["schema"], "rusteda.em-port.v1");
        expect_ports.push((inst, m));
    }
    // The cpw ports reference the coplanar ground edge on the port's side.
    let t1 = &doc["cells"][master_of(&file, "T1")]["em_ports"][0];
    assert_eq!(t1["negative"]["net"], "GND");
    assert_eq!(t1["negative"]["dir_deg"], 180.0);
    // Zero ports fail closed.
    let (code, _) = rl(
        &dir,
        &[
            "em",
            "export-ports",
            "t.rlayout",
            "--cell",
            &nmos,
            "--out",
            "x.json",
        ],
    );
    assert_eq!(code, 2);
    if rustems().is_none() {
        return;
    }
    for (inst, m) in &expect_ports {
        let out = format!("solve_{inst}");
        let v = ok(
            &dir,
            &[
                "em",
                "solve",
                "t.rlayout",
                "--cell",
                m,
                "--tier",
                "peec",
                "--f-start-ghz",
                "1",
                "--f-stop-ghz",
                "60",
                "--points",
                "11",
                "--no-afs",
                "--report-freq-ghz",
                "28",
                "--out-dir",
                &out,
            ],
        );
        let s = &v["summary"];
        eprintln!(
            "{inst}: L={} nH R={} ohm Q={} @ {} GHz SRF={} GHz k={} |S21|={} dB passive={} reciprocal={}",
            s["l_eff_nh"],
            s["r_eff_ohm"],
            s["q_peak"],
            s["q_peak_freq_ghz"],
            s["srf_ghz"],
            s["k_coupling"],
            s["s21_db"],
            s["passive"],
            s["reciprocal"]
        );
        assert_eq!(s["passive"], true, "{inst}");
        assert_eq!(s["reciprocal"], true, "{inst}");
        match *inst {
            "L1" => {
                // Modified-Wheeler estimate of the generator: 0.4999 nH.
                let l = f(&s["l_eff_nh"]);
                assert!((0.45..0.65).contains(&l), "inductor2 L = {l} nH");
                assert!(f(&s["q_peak"]) > 10.0);
                assert!(f(&s["srf_ghz"]) > 30.0);
                assert_eq!(v["conductors"], 20, "spiral band split into exact quads");
            }
            "T1" => assert!(f(&s["s21_db"]) > -1.0, "cpw |S21| {}", s["s21_db"]),
            _ => {
                let k = f(&s["k_coupling"]);
                assert!(k > 0.5 && k < 1.0, "xfmr k = {k}");
            }
        }
    }
}

#[test]
fn coupled_export_strips_active_devices_and_couples_regions() {
    let dir = scratch("coupled");
    // Two inductors with a 40 um spiral-to-spiral gap plus an RF HBT dummy.
    layout(
        &dir,
        &json!([
            place("L1", "inductor2", json!({}), [0, 0]),
            place("L2", "inductor2", json!({}), [0, 140_000]),
            place("Q1", "npn13G2", json!({"rf": "1"}), [300_000, 0]),
        ]),
    );
    let args = [
        "em",
        "export-coupled-gds",
        "t.rlayout",
        "--cell",
        "TOP",
        "--regions",
        "L1,L2",
        "--out-cell",
        "TOP_PASSIVE",
        "--out",
        "passive.gds",
        "--out-ports",
        "passive.ports.json",
    ];
    let v = ok(&dir, &args);
    assert_eq!(v["ports"], json!(["L1_P1", "L1_P2", "L2_P1", "L2_P2"]));
    assert_eq!(v["stripped_active_instances"], json!(["Q1"]));
    let layers: Vec<&str> = v["layers"]
        .as_array()
        .expect("layers")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for active in ["1/0", "5/0", "6/0", "26/0"] {
        assert!(
            !layers.contains(&active),
            "active layer {active} leaked: {layers:?}"
        );
    }
    // Deterministic bytes.
    let sha = v["gds_sha256"].clone();
    let again = ok(&dir, &args);
    assert_eq!(again["gds_sha256"], sha);
    // Unresolved regions fail closed without output.
    let (code, _) = rl(
        &dir,
        &[
            "em",
            "export-coupled-gds",
            "t.rlayout",
            "--cell",
            "TOP",
            "--regions",
            "L1,NOPE",
            "--out-cell",
            "X",
            "--out",
            "bad.gds",
            "--out-ports",
            "bad.ports.json",
        ],
    );
    assert_eq!(code, 2);
    assert!(!dir.join("bad.gds").exists() && !dir.join("bad.ports.json").exists());
    let Some(bin) = rustems() else { return };
    let out = Command::new(bin)
        .current_dir(&dir)
        .args([
            "--format",
            "json",
            "solve",
            "passive.gds",
            "--top-cell",
            "TOP_PASSIVE",
            "--stackup",
            "ihp-sg13g2",
            "--ports",
            "passive.ports.json",
            "--tier",
            "peec",
            "--f-start-ghz",
            "1",
            "--f-stop-ghz",
            "28",
            "--points",
            "2",
            "--out",
            "passive.s4p",
        ])
        .output()
        .expect("rustems");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let env: Value = serde_json::from_slice(&out.stdout).expect("json");
    let text = std::fs::read_to_string(dir.join("passive.s4p")).expect("s4p");
    let ts = rustlayout_pcell::em_run::Touchstone::parse(&text, 4).expect("touchstone");
    let fi = ts.nearest(28.0);
    let (re, im) = ts.s[fi][2 * 4];
    let s31 = re.hypot(im);
    eprintln!(
        "coupled L1/L2 40 um: |S31| @ {} GHz = {s31:.6} ({:.2} dB), k = {}",
        ts.freqs_ghz[fi],
        20.0 * s31.log10(),
        env["payload"]["k_coupling"]
    );
    assert!(s31 > 1e-4, "|S31| = {s31}");
}

#[test]
fn multi_frame_overlay_selects_a_frame_and_fails_closed() {
    if rustems().is_none() {
        return;
    }
    let dir = scratch("overlay");
    let file = layout(&dir, &json!([place("L1", "inductor2", json!({}), [0, 0])]));
    let m = master_of(&file, "L1");
    let v = ok(
        &dir,
        &[
            "em",
            "solve",
            "t.rlayout",
            "--cell",
            &m,
            "--f-start-ghz",
            "1",
            "--f-stop-ghz",
            "30",
            "--points",
            "4",
            "--no-afs",
            "--overlay-freqs",
            "14,28",
            "--per-layer",
            "--out-dir",
            "ov",
        ],
    );
    assert!(v["overlay"].is_string());
    let o = ok(
        &dir,
        &[
            "em",
            "overlay",
            "t.rlayout",
            "--overlay",
            "ov/overlay.json",
            "--cell",
            &m,
            "--freq-ghz",
            "28",
            "--layer",
            "TopMetal2",
            "--preset",
            "ihp-sg13g2",
            "--width",
            "400",
            "--out",
            "ov28.png",
        ],
    );
    assert!(o["tiles"].as_u64().unwrap_or(0) > 0, "{o}");
    assert_eq!(o["frame_freqs_ghz"], json!([14.0, 28.0]));
    let png = std::fs::read(dir.join("ov28.png")).expect("png");
    assert!(png.len() > 1000 && png.starts_with(b"\x89PNG"));
    for bad in [["99", "TopMetal2"], ["28", "Metal9"]] {
        let (code, _) = rl(
            &dir,
            &[
                "em",
                "overlay",
                "t.rlayout",
                "--overlay",
                "ov/overlay.json",
                "--cell",
                &m,
                "--freq-ghz",
                bad[0],
                "--layer",
                bad[1],
                "--out",
                "bad.png",
            ],
        );
        assert_eq!(code, 2, "{bad:?}");
        assert!(!dir.join("bad.png").exists());
    }
}

/// Strict mirror of the contract's `PcellJacobianDoc` (`deny_unknown_fields`) and `validate()`.
fn check_jacobian_schema(j: &Value) {
    let keys = |v: &Value| -> Vec<String> {
        let mut k: Vec<String> = v.as_object().expect("object").keys().cloned().collect();
        k.sort();
        k
    };
    assert_eq!(
        keys(j),
        [
            "cell_name",
            "dbu_per_micron",
            "mappings",
            "params",
            "pcell_kind",
            "schema"
        ]
    );
    assert_eq!(j["schema"], "rusteda.pcell-jacobian.v1");
    assert!(j["dbu_per_micron"].as_i64().unwrap_or(0) > 0);
    let mut seen = std::collections::BTreeSet::new();
    for m in j["mappings"].as_array().expect("mappings") {
        assert_eq!(
            keys(m),
            [
                "bounds",
                "discrete_only",
                "grid_snap_dbu",
                "pcell_param",
                "terms",
                "unit"
            ]
        );
        assert!(seen.insert(m["pcell_param"].as_str().expect("name").to_owned()));
        let (lo, hi) = (f(&m["bounds"][0]), f(&m["bounds"][1]));
        assert!(lo.is_finite() && hi.is_finite() && hi >= lo, "{m}");
        assert!(m["grid_snap_dbu"].as_i64().unwrap_or(0) > 0);
        let terms = m["terms"].as_array().expect("terms");
        if m["discrete_only"] == true {
            assert!(terms.is_empty(), "{m}");
        } else {
            assert_eq!(m["unit"], "m");
            assert!(!terms.is_empty());
        }
        for t in terms {
            assert_eq!(keys(t), ["adjoint_param_kind", "weight"]);
            assert!(f(&t["weight"]).is_finite());
            let k = &t["adjoint_param_kind"];
            let want: &[&str] = match k["kind"].as_str().expect("kind") {
                "shape_shift" => &["dir_xy", "kind", "shape_ids"],
                "shape_width" => &["axis", "kind", "shape_ids"],
                "scene_pair" => &["delta", "kind", "minus_scene", "plus_scene"],
                "semi_analytic_perturb" => &["delta_dbu", "kind"],
                other => panic!("unexpected kind {other}"),
            };
            assert_eq!(keys(k), want);
        }
    }
}

/// The contract's `to_rustems_params_json` recomputed from the Jacobian JSON.
fn expected_params(j: &Value) -> Value {
    let cell = j["cell_name"].as_str().expect("cell");
    let mut out = Vec::new();
    for m in j["mappings"].as_array().expect("mappings") {
        if m["discrete_only"] == true {
            continue;
        }
        for (ti, t) in m["terms"].as_array().expect("terms").iter().enumerate() {
            let k = &t["adjoint_param_kind"];
            let mut o = serde_json::Map::new();
            match k["kind"].as_str().expect("kind") {
                "semi_analytic_perturb" => continue,
                "shape_shift" | "shape_width" => {
                    let ids: Vec<u32> = k["shape_ids"]
                        .as_array()
                        .expect("ids")
                        .iter()
                        .map(|s| s.as_str().expect("id").parse().expect("u32"))
                        .collect();
                    o.insert("kind".into(), k["kind"].clone());
                    o.insert("shape_ids".into(), json!(ids));
                    for f in ["dir_xy", "axis"] {
                        if let Some(v) = k.get(f) {
                            o.insert(f.into(), v.clone());
                        }
                    }
                }
                _ => {
                    for f in ["kind", "plus_scene", "minus_scene", "delta"] {
                        o.insert(f.into(), k[f].clone());
                    }
                }
            }
            o.insert(
                "name".into(),
                json!(format!(
                    "{cell}__{}__t{ti}",
                    m["pcell_param"].as_str().expect("p")
                )),
            );
            out.push(Value::Object(o));
        }
    }
    json!({ "schema": "rustems.params.v1", "parameters": out })
}

fn method_of<'a>(v: &'a Value, p: &str) -> &'a str {
    v["params"]
        .as_array()
        .expect("params")
        .iter()
        .find(|x| x["param"] == p)
        .and_then(|x| x["method"].as_str())
        .unwrap_or("")
}

#[test]
fn pcell_jacobians_match_central_finite_differences() {
    let dir = scratch("jac");
    layout(
        &dir,
        &json!([
            place("L1", "inductor2", json!({}), [0, 0]),
            place("T1", "cpw", json!({"variant": "straight"}), [300_000, 0]),
        ]),
    );
    // Without scenes: analytic straight-cpw terms, semi-analytic placeholders elsewhere.
    let v = ok(
        &dir,
        &[
            "em",
            "export-jacobian",
            "t.rlayout",
            "--cell",
            "TOP",
            "--pcell",
            "T1",
            "--out",
            "noscene/jac.json",
            "--out-params",
            "noscene/params.json",
        ],
    );
    assert_eq!(method_of(&v, "w"), "analytic");
    assert_eq!(method_of(&v, "gap"), "analytic");
    assert_eq!(method_of(&v, "len"), "semi_analytic");
    let j: Value = serde_json::from_slice(&std::fs::read(dir.join("noscene/jac.json")).expect("j"))
        .expect("json");
    check_jacobian_schema(&j);
    let w = j["mappings"]
        .as_array()
        .expect("m")
        .iter()
        .find(|m| m["pcell_param"] == "w")
        .expect("w");
    let weights: Vec<f64> = w["terms"]
        .as_array()
        .expect("t")
        .iter()
        .map(|t| f(&t["weight"]))
        .collect();
    assert_eq!(weights, [1.0, 0.5, 0.5]);
    let p: Value =
        serde_json::from_slice(&std::fs::read(dir.join("noscene/params.json")).expect("p"))
            .expect("json");
    assert_eq!(p, expected_params(&j));

    let Some(bin) = rustems() else { return };
    for inst in ["T1", "L1"] {
        let sub = format!("fd_{inst}");
        let v = ok(
            &dir,
            &[
                "em",
                "export-jacobian",
                "t.rlayout",
                "--cell",
                "TOP",
                "--pcell",
                inst,
                "--out",
                &format!("{sub}/jac.json"),
                "--out-params",
                &format!("{sub}/params.json"),
                "--out-scenes-dir",
                &format!("{sub}/scenes"),
            ],
        );
        let j: Value =
            serde_json::from_slice(&std::fs::read(dir.join(&sub).join("jac.json")).expect("j"))
                .expect("json");
        check_jacobian_schema(&j);
        let p: Value =
            serde_json::from_slice(&std::fs::read(dir.join(&sub).join("params.json")).expect("p"))
                .expect("json");
        assert_eq!(p, expected_params(&j));
        if inst == "L1" {
            let turns = j["mappings"]
                .as_array()
                .expect("m")
                .iter()
                .find(|m| m["pcell_param"] == "turns")
                .expect("turns");
            assert_eq!(turns["discrete_only"], true);
            assert_eq!(turns["terms"], json!([]));
            for param in ["w", "s", "d_out", "lead_len"] {
                assert!(
                    method_of(&v, param).starts_with("scene_pair"),
                    "{param}: {}",
                    method_of(&v, param)
                );
            }
        } else {
            assert_eq!(method_of(&v, "len"), "scene_pair");
        }
        let out = Command::new(&bin)
            .current_dir(dir.join(&sub))
            .args([
                "--format",
                "json",
                "adjoint",
                "scenes/nominal.scene.json",
                "--tier",
                "peec",
                "--params",
                "params.json",
                "--f-start-ghz",
                "10",
                "--f-stop-ghz",
                "40",
                "--points",
                "3",
                "--out",
                "grads.json",
                "--out-touchstone",
                "fwd.s2p",
                "--verify-fd",
                "--fd-tol",
                "1e-4",
            ])
            .output()
            .expect("rustems adjoint");
        let env: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        assert!(
            out.status.success(),
            "{inst}: {} {}",
            env,
            String::from_utf8_lossy(&out.stderr)
        );
        let fd = env["payload"]["fd_verification"].as_array().expect("fd");
        let raw = p["parameters"].as_array().expect("raw").len();
        assert_eq!(fd.len(), raw);
        for e in fd {
            eprintln!(
                "{inst} {}: max_s_rel_err = {:.3e} sign_match = {}",
                e["name"],
                f(&e["max_s_rel_err"]),
                e["sign_match"]
            );
            assert_eq!(e["passed"], true, "{e}");
            assert!(f(&e["max_s_rel_err"]) <= 1e-4);
        }
    }
}
