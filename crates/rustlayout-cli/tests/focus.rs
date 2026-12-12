// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `rustlayout focus` (headless `rusteda.focus.v1` resolution) and `rustlayout pex`
//! portless-SPICE guard CLI tests.

#![deny(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rustlayout_benchgen::GdsWriter;
use rustlayout_core::{LayoutUnits, PointI32, RectI32};
use serde_json::Value;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "rustlayout-cli-focus-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rustlayout(args: &[&std::ffi::OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustlayout"))
        .args(args)
        .output()
        .unwrap()
}

fn amp_gds() -> Vec<u8> {
    let mut buf = Vec::new();
    let mut w = GdsWriter::new(&mut buf);
    w.begin_library("AMP", LayoutUnits::NANOMETER).unwrap();
    w.begin_structure("M1").unwrap();
    w.write_rect(1, 0, RectI32::new(0, 0, 1000, 2000)).unwrap();
    w.end_structure().unwrap();
    w.begin_structure("amp").unwrap();
    w.write_sref("M1", PointI32::new(10_000, 0), false, None, None)
        .unwrap();
    w.write_rect(10, 0, RectI32::new(0, 5000, 30_000, 5400))
        .unwrap();
    w.write_text(10, 0, PointI32::new(15_000, 5200), "vout", None, None, None)
        .unwrap();
    w.end_structure().unwrap();
    w.end_library().unwrap();
    buf
}

fn focus_json(path: &Path, args: &[&str]) -> (Output, Value) {
    let gds_dir = path.parent().unwrap();
    let gds = gds_dir.join("amp.gds");
    let mut argv: Vec<&std::ffi::OsStr> = vec![
        "focus".as_ref(),
        gds.as_os_str(),
        "--message".as_ref(),
        path.as_os_str(),
        "--json".as_ref(),
    ];
    argv.extend(args.iter().map(std::ffi::OsStr::new));
    let out = rustlayout(&argv);
    let json = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid focus report ({e}): {out:?}"));
    (out, json)
}

#[test]
fn focus_resolves_semantic_targets_and_ignores_schematic_hints() {
    let scratch = Scratch::new("semantic");
    scratch.file("amp.gds", &amp_gds());
    let msg = scratch.file(
        "focus.json",
        br#"{"schema":"rusteda.focus.v1","origin":"rustschem","seq":42,"targets":[
            {"kind":"instance","block":"amp","path":"/M1","uid":null,"net":null,"bit":null},
            {"kind":"net","block":"amp","path":null,"uid":null,"net":"vout","bit":null},
            {"kind":"net","block":"amp","path":null,"uid":null,"net":"ghost","bit":null}],
            "hint":{"space":"schematic:amp","bbox_units":[0,0,99999,99999]},"layers":["1/0"]}"#,
    );
    let (out, report) = focus_json(&msg, &[]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(report["schema"], "rusteda.focus.v1");
    assert_eq!(report["origin"], "rustschem");
    assert_eq!(report["seq"], 42);
    assert_eq!(report["top_cell"], "amp");
    assert_eq!(report["missing"], serde_json::json!(["net ghost"]));
    assert_eq!(
        report["highlights"][0]["bbox_dbu"],
        serde_json::json!([10000, 0, 11000, 2000])
    );
    assert_eq!(
        report["highlights"][1]["bbox_dbu"],
        serde_json::json!([0, 5000, 30000, 5400])
    );
    // Framed on real DBU geometry; the schematic mgu hint was never used as DBU.
    assert_eq!(report["bbox_dbu"], serde_json::json!([0, 0, 30000, 5400]));
    assert_eq!(report["layout_hint_applied"], false);

    let (strict, _) = focus_json(&msg, &["--fail-on-missing"]);
    assert_eq!(strict.status.code(), Some(1), "{strict:?}");
}

#[test]
fn focus_uses_layout_hints_and_reads_legacy_payloads() {
    let scratch = Scratch::new("hint");
    scratch.file("amp.gds", &amp_gds());
    let marker = scratch.file(
        "drc.json",
        br#"{"schema":"rusteda.focus.v1","origin":"rustroad","seq":3,
            "targets":[{"kind":"drc_marker","block":"amp"}],
            "hint":{"space":"layout:amp","bbox_units":[100,200,300,400]}}"#,
    );
    let (out, report) = focus_json(&marker, &["--fail-on-missing"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(report["bbox_dbu"], serde_json::json!([100, 200, 300, 400]));
    assert_eq!(report["layout_hint_applied"], true);

    let legacy = scratch.file(
        "legacy.json",
        br#"{"bbox_dbu":[1,2,3,4],"highlights":[{"bbox_dbu":[1,2,3,4],"label":"DRC"}],
            "message":"Cross-probed DRC violation"}"#,
    );
    let (out, report) = focus_json(&legacy, &[]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(report["schema"], "rustlayout.focus.v1");
    assert_eq!(report["bbox_dbu"], serde_json::json!([1, 2, 3, 4]));
    assert_eq!(
        report["found"],
        serde_json::json!(["Cross-probed DRC violation"])
    );

    let bad = scratch.file("bad.json", br#"{"schema":"rusteda.focus.v9"}"#);
    let out = rustlayout(&[
        "focus".as_ref(),
        scratch.0.join("amp.gds").as_os_str(),
        "--message".as_ref(),
        bad.as_os_str(),
    ]);
    assert_ne!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unsupported focus schema"));
}

fn met1_gds(label: Option<&str>) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut w = GdsWriter::new(&mut buf);
    w.begin_library("PEXPORT", LayoutUnits::NANOMETER).unwrap();
    w.begin_structure("wire").unwrap();
    w.write_rect(68, 20, RectI32::new(0, 0, 20_000, 500))
        .unwrap();
    if let Some(text) = label {
        w.write_text(68, 20, PointI32::new(100, 250), text, None, None, None)
            .unwrap();
    }
    w.end_structure().unwrap();
    w.end_library().unwrap();
    buf
}

fn pex_spice(gds: &Path, spice: &Path, extra: &[&str]) -> Output {
    let mut argv: Vec<&std::ffi::OsStr> = vec![
        "-q".as_ref(),
        "pex".as_ref(),
        gds.as_os_str(),
        "--pdk".as_ref(),
        "sky130A".as_ref(),
        "--out-spice".as_ref(),
        spice.as_os_str(),
    ];
    argv.extend(extra.iter().map(std::ffi::OsStr::new));
    rustlayout(&argv)
}

#[test]
fn pex_warns_on_or_refuses_the_portless_spice_fallback() {
    let scratch = Scratch::new("pex");
    let portless = scratch.file("portless.gds", &met1_gds(None));
    let spice = scratch.0.join("portless.spice");
    let out = pex_spice(&portless, &spice, &[]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning:") && stderr.contains("portless fallback"),
        "{stderr}"
    );
    assert!(spice.is_file());

    let refused = scratch.0.join("refused.spice");
    let out = pex_spice(&portless, &refused, &["--require-ports"]);
    assert_ne!(out.status.code(), Some(0), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("zero labeled external ports"));
    assert!(!refused.exists());

    let labeled = scratch.file("labeled.gds", &met1_gds(Some("a")));
    let strict = scratch.0.join("labeled.spice");
    let out = pex_spice(&labeled, &strict, &["--require-ports", "--ports", "A"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let text = fs::read_to_string(&strict).unwrap();
    assert!(
        text.lines()
            .any(|l| l.to_ascii_lowercase().starts_with(".subckt") && l.contains(" A")),
        "{text}"
    );
}
