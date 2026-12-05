use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rustlayout_benchgen::writer::GdsWriter;
use rustlayout_core::{LayoutUnits, RectI32};
use serde_json::Value;

fn module_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn diff(a: &Path, b: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustlayout"));
    command.arg("diff").arg(a).arg(b).arg("--json");
    command
}

fn receipt(output: &Output, code: i32) -> Value {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let json: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("invalid diff receipt ({e}): {output:?}"));
    assert_eq!(json["schema"], "rusteda.v1");
    json
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = module_root()
            .join(".work")
            .join(format!("diff-{}-{name}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn pair(&self) -> [PathBuf; 2] {
        let a = self.0.join("a.gds");
        let b = self.0.join("b.gds");
        write_layout(&a, "A_TOP", 0);
        write_layout(&b, "B_TOP", 1);
        [a, b]
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_layout(file: &Path, top: &str, extra: i32) {
    let mut w = GdsWriter::new(fs::File::create(file).unwrap());
    w.begin_library("DIFF", LayoutUnits::NANOMETER).unwrap();
    w.begin_structure(top).unwrap();
    w.write_rect(68, 20, RectI32::new(0, 0, 10, 10)).unwrap();
    if extra != 0 {
        w.write_rect(69, 20, RectI32::new(10, 0, 11, 1)).unwrap();
    }
    w.end_structure().unwrap();
    w.begin_structure("SECOND_TOP").unwrap();
    w.write_rect(68, 20, RectI32::new(20, 20, 22 + extra, 22))
        .unwrap();
    w.end_structure().unwrap();
    w.end_library().unwrap();
    w.into_inner().unwrap();
}

#[test]
fn exact_mode_reports_identical_and_differences_without_a_png() {
    let scratch = Scratch::new("exact");
    let [a, b] = scratch.pair();
    let same = diff(&a, &a)
        .args(["--exact-dbu", "--fail-on-diff"])
        .output()
        .unwrap();
    let json = receipt(&same, 0);
    assert_eq!(json["exact_dbu"]["identical"], true);
    assert_eq!(json["exact_dbu"]["status"], "verified");
    assert!(json["exact_elapsed_ms"].as_f64().unwrap() >= 0.0);
    assert!(json.get("out").is_none());

    let different = diff(&a, &b)
        .args(["--exact-dbu", "--fail-on-diff"])
        .output()
        .unwrap();
    let json = receipt(&different, 1);
    assert_eq!(json["exact_dbu"]["identical"], false);
    assert_eq!(json["exact_dbu"]["total_diff_area_dbu2"], 3);
    assert_eq!(
        json["exact_dbu"]["diff_layers"]["69/20"]["bbox_dbu"],
        serde_json::json!([10, 0, 11, 1])
    );
    receipt(&diff(&a, &b).arg("--exact-dbu").output().unwrap(), 0);
}

#[test]
fn top_and_layer_options_apply_to_exact_geometry() {
    let scratch = Scratch::new("filters");
    let [a, b] = scratch.pair();
    let mut command = diff(&a, &b);
    command.args([
        "--exact-dbu",
        "--fail-on-diff",
        "--top-a",
        "A_TOP",
        "--top-b",
        "B_TOP",
    ]);
    let json = receipt(&command.output().unwrap(), 1);
    assert_eq!(json["exact_dbu"]["total_diff_area_dbu2"], 1);
    assert_eq!(json["exact_dbu"]["total_diff_boxes"], 1);
    let json = receipt(
        &command.args(["--layers", "68/20,70/20"]).output().unwrap(),
        0,
    );
    assert_eq!(json["exact_dbu"]["identical"], true);
    assert_eq!(json["exact_dbu"]["layers_checked"], 1);
}

#[test]
fn visual_mode_requires_an_output_path() {
    let path = Path::new("not-opened.gds");
    let output = diff(path, path).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--out"));
}

#[test]
fn unsupported_transform_emits_an_unverified_receipt() {
    let path = module_root().join("fixtures/canonical/04_hierarchy_d4_sref.gds");
    let output = diff(&path, &path).arg("--exact-dbu").output().unwrap();
    let json = receipt(&output, 2);
    assert_eq!(json["exact_dbu"]["status"], "unverified");
    assert_eq!(json["exact_dbu"]["error"]["code"], "unsupported_transform");
    assert!(json["exact_dbu"].get("identical").is_none());
}

#[test]
fn exact_mode_writes_visual_png_when_requested() {
    if rustlayout_render::GpuContext::new_headless().is_err() {
        return;
    }
    let scratch = Scratch::new("gpu");
    let [a, b] = scratch.pair();
    let path = scratch.0.join("xor.png");
    let output = diff(&a, &b)
        .args([
            "--exact-dbu",
            "--top-a",
            "A_TOP",
            "--top-b",
            "B_TOP",
            "--layers",
            "69/20",
            "--width",
            "128",
            "--height",
            "128",
        ])
        .arg("--out")
        .arg(&path)
        .output()
        .unwrap();
    let json = receipt(&output, 0);
    assert_eq!(json["exact_dbu"]["total_diff_area_dbu2"], 1);
    assert!(json["diff_pixels"].as_u64().unwrap() > 0);
    assert_eq!(json["width"], 128);
    assert!(fs::read(path).unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));
}
