use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustlayout_core::{LayoutError, LayoutOverlay, MarkerSeverity, OverlayLimits, thermal_rgba};
use serde_json::Value;

const WIDTH: usize = 350;
const HEIGHT: usize = 225;
const IR_DROP: &str = r#"{
    "schema": "rustlayout.overlay.v1",
    "kind": "ir_drop",
    "title": "IR drop",
    "dbu_per_micron": 1000,
    "heatmap": {
        "unit": "mV",
        "min_value": 0.0,
        "max_value": 45.2,
        "tiles": [
            {"bbox_dbu": [-2400, -500, -1200, 300], "value": 12.3},
            {"bbox_dbu": [7000, 7000, 8000, 8000], "value": 9.0}
        ]
    },
    "markers": [{
        "bbox_dbu": [2600, 1000, 3000, 1600],
        "severity": "error",
        "category": "em_violation",
        "label": "Via current density",
        "value": 1.5
    }]
}"#;
const DRC: &str = r#"{
    "schema": "rustlayout.overlay.v1",
    "kind": "drc",
    "title": "DRC",
    "dbu_per_micron": 1000,
    "markers": [
        {"bbox_dbu": [3500, 2000, 3500, 2000], "severity": "warning",
         "category": "min_space", "label": "Point marker"},
        {"bbox_dbu": [-10000, -10000, 10000, 10000], "severity": "info",
         "category": "region", "label": "Outline outside the viewport"}
    ]
}"#;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = workspace_root()
            .join(".work")
            .join(format!("overlay-{}-{name}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, data: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, data).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> PathBuf {
    workspace_root().join("fixtures/canonical/01_rects_and_boxes.gds")
}

fn render(output: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustlayout"));
    command
        .arg("render")
        .arg(fixture())
        .args([
            "--bbox",
            "-3000,-1500,4000,3000",
            "--preset",
            "canonical",
            "--solid",
            "--no-borders",
            "--json",
            "--width",
        ])
        .arg(WIDTH.to_string())
        .arg("--height")
        .arg(HEIGHT.to_string())
        .arg("--out")
        .arg(output);
    command
}

fn run_render(output: &Path, overlays: &[PathBuf]) -> Value {
    let mut command = render(output);
    for path in overlays {
        command.arg("--overlay").arg(path);
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema"], "rusteda.v1");
    assert_eq!(report["width"], WIDTH);
    assert_eq!(report["height"], HEIGHT);
    report
}

fn decode_rgba(png: &[u8]) -> Vec<u8> {
    let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
    let mut bytes = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut bytes).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    assert_eq!((info.width as usize, info.height as usize), (WIDTH, HEIGHT));
    assert_eq!(info.buffer_size(), bytes.len());
    bytes
}

fn pixel(bytes: &[u8], x: usize, y: usize) -> [u8; 4] {
    let start = (y * WIDTH + x) * 4;
    bytes[start..start + 4].try_into().unwrap()
}

fn inside([left, top, right, bottom]: [usize; 4], x: usize, y: usize) -> bool {
    (left..right).contains(&x) && (top..bottom).contains(&y)
}

fn outline([left, top, right, bottom]: [usize; 4], x: usize, y: usize) -> bool {
    inside([left, top, right, bottom], x, y)
        && (x == left || x == right - 1 || y == top || y == bottom - 1)
}

#[test]
fn cli_overlay_png_changes_only_mapped_pixels_and_is_deterministic() {
    let scratch = Scratch::new("render");
    let overlays = [
        scratch.write("ir.json", IR_DROP),
        scratch.write("drc.json", DRC),
    ];
    let base_path = scratch.0.join("base.png");
    let composite_path = scratch.0.join("composite.png");
    let repeat_path = scratch.0.join("repeat.png");
    let base_report = run_render(&base_path, &[]);
    let overlay_report = run_render(&composite_path, &overlays);
    let repeat_report = run_render(&repeat_path, &overlays);
    assert!(base_report.get("overlay_tiles_drawn").is_none());
    assert!(base_report.get("overlay_markers_drawn").is_none());
    for report in [overlay_report, repeat_report] {
        assert_eq!(report["overlay_tiles_drawn"], 1);
        assert_eq!(report["overlay_markers_drawn"], 2);
    }

    let base = decode_rgba(&fs::read(base_path).unwrap());
    let png = fs::read(composite_path).unwrap();
    assert_eq!(png, fs::read(repeat_path).unwrap());
    let composite = decode_rgba(&png);
    let [red, green, blue, alpha] = thermal_rgba(12.3 / 45.2, 116).map(u16::from);
    let mut legend_pixels = 0;
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let before = pixel(&base, x, y);
            let after = pixel(&composite, x, y);
            // The chosen viewport maps one pixel to exactly 20 DBU, with Y inverted.
            if inside([30, 135, 90, 175], x, y) {
                for (i, source) in [red, green, blue].into_iter().enumerate() {
                    let weighted = source * alpha + u16::from(before[i]) * (255 - alpha);
                    assert_eq!(after[i], ((weighted + 127) / 255) as u8);
                }
                assert_eq!(after[3], 255);
                assert_ne!(before, after);
            } else if outline([280, 70, 300, 100], x, y) {
                assert_eq!(after, MarkerSeverity::Error.rgba());
                assert_ne!(before, after);
            } else if outline([324, 49, 327, 52], x, y) {
                assert_eq!(after, MarkerSeverity::Warning.rgba());
                assert_ne!(before, after);
            } else if inside([134, 175, 342, 217], x, y) {
                legend_pixels += usize::from(before != after);
            } else {
                assert_eq!(before, after, "unexpected overlay at ({x}, {y})");
            }
        }
    }
    assert!(legend_pixels > 2000);
    assert_eq!(pixel(&composite, 141, 193), thermal_rgba(0.0, 255));
    assert_eq!(pixel(&composite, 334, 193), thermal_rgba(1.0, 255));
}

#[test]
fn cli_render_and_view_reject_invalid_overlays_before_gpu_initialization() {
    let scratch = Scratch::new("invalid");
    let valid = scratch.write("ir.json", IR_DROP);
    let invalid = scratch.write("bad.json", "{}");
    let png = scratch.0.join("unused.png");
    let mut view = Command::new(env!("CARGO_BIN_EXE_rustlayout"));
    view.arg("view").arg(fixture());
    for mut command in [render(&png), view] {
        let output = command
            .arg("--overlay")
            .arg(&valid)
            .arg("--overlay")
            .arg(&invalid)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("bad.json") && error.contains("schema"),
            "{error}"
        );
    }
    assert!(!png.exists());
}

#[test]
fn overlay_files_share_a_resource_budget() {
    let scratch = Scratch::new("limits");
    let path = scratch.write("ir.json", IR_DROP);
    let paths = [path.clone(), path];
    let limits = OverlayLimits {
        max_bytes: IR_DROP.len() * 2,
        max_tiles: 4,
        max_markers: 2,
    };
    assert_eq!(LayoutOverlay::load_files(&paths, &limits).unwrap().len(), 2);
    for (caps, expected) in [
        (
            OverlayLimits {
                max_bytes: limits.max_bytes - 1,
                ..limits
            },
            "overlay.max_bytes",
        ),
        (
            OverlayLimits {
                max_tiles: 3,
                ..limits
            },
            "overlay.max_tiles",
        ),
        (
            OverlayLimits {
                max_markers: 1,
                ..limits
            },
            "overlay.max_markers",
        ),
    ] {
        assert!(matches!(
            LayoutOverlay::load_files(&paths, &caps),
            Err(LayoutError::ResourceLimitExceeded { limit, .. }) if limit == expected
        ));
    }
}
