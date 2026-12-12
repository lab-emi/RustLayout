// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 5 exit gates 3 and 4 through the real `rustlayout` binary:
//! - gate 4: stale `base_rev` and a batch whose op #3 fails exit with code 2 and leave the
//!   `.rlayout` byte-identical;
//! - gate 3: the same edits driven through the GUI edit handlers (`WorkbenchState::edit_*`)
//!   and replayed through `rustlayout edit --ops` produce byte-identical `.rlayout` and `.gds`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustlayout_app::{LaunchConfig, WorkbenchState};
use rustlayout_core::PointI64;
use rustlayout_db::{LayoutDb, XorConfig, XorLimits, exact_xor};
use rustlayout_edit::{LayoutDoc, MirrorAxis, record_bbox, sha256_tagged};
use serde_json::{Value, json};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("rustlayout-edit-cli-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch");
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn l_b_gds() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sibling = manifest.join("../../../RustEMS/examples/ihp_28ghz_lna_rsi/evolved/L_b.gds");
    if sibling.is_file() {
        sibling
    } else {
        manifest.join("../rustlayout-edit/tests/fixtures/L_b.gds")
    }
}

/// Runs `rustlayout <args> --format json`, returning `(exit code, stdout JSON)`.
fn cli(args: &[&str]) -> (i32, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_rustlayout"))
        .args(args)
        .args(["--format", "json"])
        .output()
        .expect("spawn rustlayout");
    let code = out.status.code().expect("exit code");
    let stdout = String::from_utf8(out.stdout).expect("utf8");
    let value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "non-JSON stdout for {args:?} ({e}): {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (code, value)
}

fn p(path: &Path) -> &str {
    path.to_str().expect("utf8 path")
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).expect("json")).expect("write ops");
}

/// Creates `file` via `rustlayout new` and seeds it with a sub-cell and the imported inductor.
fn seed_design(file: &Path, scratch: &Scratch) -> String {
    let (code, new) = cli(&["new", p(file), "--top", "TOP", "--pdk", "ihp-sg13g2"]);
    assert_eq!(code, 0, "{new}");
    assert_eq!(new["design_schema"], "rustlayout.design.v1");
    let rev0 = new["revision"].as_str().expect("rev").to_owned();
    let seed = scratch.path("seed_ops.json");
    write_json(
        &seed,
        &json!({
            "schema": "rustlayout.edit.v1",
            "base_rev": rev0,
            "ops": [
                {"op": "create_cell", "name": "UNIT"},
                {"op": "add_rect", "cell": "UNIT", "layer": 1, "rect": [0, 0, 1000, 500]},
                {"op": "add_polygon", "cell": "UNIT", "layer": 5,
                 "pts": [[0, 600], [800, 600], [800, 900], [300, 900], [300, 1200], [0, 1200]]},
                {"op": "import_cell", "path": p(&l_b_gds()), "as_name": "L_b"}
            ]
        }),
    );
    let (code, receipt) = cli(&["edit", p(file), "--ops", p(&seed)]);
    assert_eq!(code, 0, "{receipt}");
    assert_eq!(receipt["ops_applied"], 4);
    let rev1 = receipt["revision"].as_str().expect("rev").to_owned();
    assert_eq!(
        LayoutDoc::load(file)
            .expect("load")
            .revision_sha256()
            .expect("rev"),
        rev1
    );
    rev1
}

fn tmp_leftovers(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .expect("dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect()
}

#[test]
fn gate4_stale_base_rev_and_failing_op_three_exit_2_byte_identical() {
    let scratch = Scratch::new("gate4");
    let file = scratch.path("cmp.rlayout");
    let rev1 = seed_design(&file, &scratch);
    let before = fs::read(&file).expect("read");

    // `new` refuses to clobber an existing design.
    let (code, err) = cli(&["new", p(&file), "--top", "OTHER"]);
    assert_eq!(code, 2, "{err}");
    assert_eq!(fs::read(&file).expect("read"), before);

    // A good edit to move the head past the revision a client last saw.
    let ok_ops = scratch.path("ok.json");
    write_json(
        &ok_ops,
        &json!([{"op": "add_rect", "cell": "TOP", "uid": "guard", "layer": 8, "rect": [0, 0, 10, 10]}]),
    );
    let (code, ok) = cli(&["edit", p(&file), "--ops", p(&ok_ops), "--base-rev", &rev1]);
    assert_eq!(code, 0, "{ok}");
    let rev2 = ok["revision"].as_str().expect("rev").to_owned();
    assert_eq!(ok["base_rev"], rev1.as_str());
    let head = fs::read(&file).expect("read");

    // Stale base_rev, embedded in the batch and via --base-rev.
    let stale = scratch.path("stale.json");
    write_json(
        &stale,
        &json!({"schema": "rustlayout.edit.v1", "base_rev": rev1,
                "ops": [{"op": "add_rect", "cell": "TOP", "layer": 8, "rect": [0, 0, 5, 5]}]}),
    );
    let (code, err) = cli(&["edit", p(&file), "--ops", p(&stale)]);
    assert_eq!(code, 2, "{err}");
    assert_eq!(err["status"], "error");
    assert_eq!(err["error"]["code"], "RLAYOUT_REV_MISMATCH");
    assert_eq!(err["revision"], rev2.as_str());
    assert_eq!(
        fs::read(&file).expect("read"),
        head,
        "stale base_rev must not touch the file"
    );
    let (code, err) = cli(&["edit", p(&file), "--ops", p(&ok_ops), "--base-rev", &rev1]);
    assert_eq!(code, 2, "{err}");
    assert_eq!(err["error"]["code"], "RLAYOUT_REV_MISMATCH");
    assert_eq!(fs::read(&file).expect("read"), head);

    // Op #3 fails (uid conflict) after three valid ops: nothing is committed.
    let mid = scratch.path("mid_fail.json");
    write_json(
        &mid,
        &json!({"schema": "rustlayout.edit.v1", "base_rev": rev2, "ops": [
            {"op": "create_cell", "name": "NEW_CELL"},
            {"op": "add_rect", "cell": "NEW_CELL", "layer": 1, "rect": [0, 0, 100, 100]},
            {"op": "move", "cell": "TOP", "uids": ["guard"], "dx": 50, "dy": 0},
            {"op": "add_rect", "cell": "TOP", "uid": "guard", "layer": 8, "rect": [1, 1, 2, 2]},
            {"op": "add_rect", "cell": "TOP", "layer": 8, "rect": [5, 5, 9, 9]}
        ]}),
    );
    let (code, err) = cli(&["edit", p(&file), "--ops", p(&mid)]);
    assert_eq!(code, 2, "{err}");
    assert_eq!(err["error"]["code"], "RLAYOUT_UID_CONFLICT");
    assert_eq!(err["error"]["op_index"], 3);
    assert_eq!(
        fs::read(&file).expect("read"),
        head,
        "failed batch must be all-or-nothing"
    );

    // Malformed ops and unknown op kinds are rejected the same way.
    let bad = scratch.path("bad.json");
    fs::write(
        &bad,
        br#"{"schema":"rustlayout.edit.v1","ops":[{"op":"teleport"}]}"#,
    )
    .expect("w");
    let (code, err) = cli(&["edit", p(&file), "--ops", p(&bad)]);
    assert_eq!(code, 2, "{err}");
    assert_eq!(err["error"]["code"], "RLAYOUT_PARSE");
    assert_eq!(fs::read(&file).expect("read"), head);
    assert!(
        tmp_leftovers(&scratch.0).is_empty(),
        "atomic writes left temp files"
    );

    // --dry-run validates and predicts the revision without writing.
    let (code, dry) = cli(&[
        "edit",
        p(&file),
        "--ops",
        p(&stale),
        "--base-rev",
        &rev2,
        "--dry-run",
    ]);
    assert!(
        code == 2 && dry["error"]["code"] == "RLAYOUT_REV_MISMATCH",
        "{dry}"
    );
    let fresh = scratch.path("fresh.json");
    write_json(
        &fresh,
        &json!([{"op": "add_text", "cell": "TOP", "text": "vin", "layer": 63, "pos": [0, 0]}]),
    );
    let (code, dry) = cli(&["edit", p(&file), "--ops", p(&fresh), "--dry-run"]);
    assert_eq!(code, 0, "{dry}");
    assert_eq!(dry["dry_run"], true);
    assert_eq!(fs::read(&file).expect("read"), head);
    let (code, real) = cli(&["edit", p(&file), "--ops", p(&fresh), "--base-rev", &rev2]);
    assert_eq!(code, 0, "{real}");
    assert_eq!(
        real["revision"], dry["revision"],
        "dry run must predict the committed revision"
    );

    // export-gds is deterministic and matches its receipt; viewer commands load .rlayout.
    let gds_a = scratch.path("a.gds");
    let gds_b = scratch.path("b.gds");
    let (code, ea) = cli(&["export-gds", p(&file), "--out", p(&gds_a)]);
    assert_eq!(code, 0, "{ea}");
    let (code, eb) = cli(&["export-gds", p(&file), "--out", p(&gds_b)]);
    assert_eq!(code, 0, "{eb}");
    let bytes = fs::read(&gds_a).expect("gds a");
    assert_eq!(bytes, fs::read(&gds_b).expect("gds b"));
    assert_eq!(ea["gds_sha256"], sha256_tagged(&bytes).as_str());
    assert_eq!(ea["gds_sha256"], eb["gds_sha256"]);
    let (code, info) = cli(&["info", p(&file)]);
    assert_eq!(code, 0, "{info}");
    let (code, info_gds) = cli(&["info", p(&gds_a)]);
    assert_eq!(code, 0, "{info_gds}");
    for key in [
        "lib_name",
        "dbu_um",
        "cell_count",
        "top_cells",
        "primary_top_cell",
        "top_bbox_dbu",
        "sref_count",
        "aref_count",
        "layers",
    ] {
        assert!(info.get(key).is_some(), "info.{key} missing: {info}");
        assert_eq!(
            info[key], info_gds[key],
            "info.{key} differs between .rlayout and .gds"
        );
    }
    assert_eq!(info["cell_count"], 3, "{info}");
    assert_eq!(info["lib_name"], "TOP");
    assert_eq!(
        info["primary_top_cell"], "TOP",
        "design top must stay primary after export"
    );
}

/// Uids of the `TOP` cell (to discover the record a gesture created).
fn top_uids(state: &WorkbenchState) -> BTreeSet<String> {
    let doc = state.editor.as_ref().expect("editor").doc();
    let c = doc.cell("TOP").expect("TOP");
    c.shapes
        .iter()
        .map(|r| r.uid.clone())
        .chain(c.pins.iter().map(|r| r.uid.clone()))
        .chain(c.texts.iter().map(|r| r.uid.clone()))
        .chain(c.instances.iter().map(|r| r.uid.clone()))
        .collect()
}

fn created(state: &WorkbenchState, before: &BTreeSet<String>) -> String {
    let now = top_uids(state);
    let mut fresh = now.difference(before);
    let uid = fresh.next().expect("gesture created a record").clone();
    assert!(fresh.next().is_none());
    uid
}

/// Center of a record's bounding box (where a user would click it).
fn center(state: &WorkbenchState, uid: &str) -> PointI64 {
    let doc = state.editor.as_ref().expect("editor").doc();
    let bb = record_bbox(doc, "TOP", uid).expect("bbox");
    PointI64::new((bb.min_x + bb.max_x) / 2, (bb.min_y + bb.max_y) / 2)
}

/// Runs one GUI edit handler and asserts it was accepted.
fn ok(state: &mut WorkbenchState, gesture: impl FnOnce(&mut WorkbenchState) -> bool, what: &str) {
    let done = gesture(state);
    assert!(done, "{what} failed: {}", state.status_message);
}

#[test]
fn gate3_gui_gestures_and_cli_ops_produce_identical_rlayout_and_gds() {
    let scratch = Scratch::new("gate3");
    let base = scratch.path("base.rlayout");
    seed_design(&base, &scratch);
    let gui_file = scratch.path("gui.rlayout");
    let cli_file = scratch.path("cli.rlayout");
    fs::copy(&base, &gui_file).expect("copy");
    fs::copy(&base, &cli_file).expect("copy");

    // ---- GUI: real WorkbenchState edit handlers (what the canvas / menus / shortcuts call).
    let mut state = WorkbenchState::new(LaunchConfig::default());
    state.open_rlayout(&gui_file);
    assert!(state.is_editing(), "{}", state.status_message);
    assert!(state.db.is_some());
    let pt = PointI64::new;

    // DrawRect (snapped to the 5 DBU grid).
    let b = top_uids(&state);
    ok(
        &mut state,
        |s| s.edit_draw_rect(pt(0, 0), pt(4003, 1998)),
        "draw rect",
    );
    let r1 = created(&state, &b);
    // DrawPath: three clicks, then double-click / Enter.
    let b = top_uids(&state);
    state.edit_path_click(pt(0, 6000));
    state.edit_path_click(pt(6001, 6000));
    state.edit_path_click(pt(6001, 12_000));
    ok(&mut state, |s| s.edit_finish_path(), "draw path");
    let path = created(&state, &b);
    // PlacePin rubber band.
    let b = top_uids(&state);
    ok(
        &mut state,
        |s| s.edit_place_pin(pt(-2000, 0), pt(-1600, 400)),
        "place pin",
    );
    let pin = created(&state, &b);
    // Layer switch in the toolbar, then a second rectangle.
    state.editor.as_mut().expect("editor").layer = 10;
    let b = top_uids(&state);
    ok(
        &mut state,
        |s| s.edit_draw_rect(pt(10_000, 0), pt(12_000, 500)),
        "draw rect 2",
    );
    let r2 = created(&state, &b);
    // Instances of the sub-cell and the imported inductor.
    let b = top_uids(&state);
    ok(
        &mut state,
        |s| s.edit_place_instance("UNIT", pt(20_000, 0)),
        "place UNIT",
    );
    let unit = created(&state, &b);
    ok(
        &mut state,
        |s| s.edit_place_instance("L_b", pt(300_000, 300_000)),
        "place L_b",
    );

    // Select + drag-move the first rectangle.
    let c = center(&state, &r1);
    assert_eq!(state.edit_select_at(c, false).as_deref(), Some(r1.as_str()));
    assert_eq!(state.edit_grab_at(c).as_deref(), Some(r1.as_str()));
    ok(
        &mut state,
        |s| s.edit_move(c, pt(c.x + 1002, c.y + 497)),
        "move",
    );
    // Shift-click the pin into the selection, mirror and rotate the pair.
    let c = center(&state, &pin);
    assert_eq!(state.edit_select_at(c, true).as_deref(), Some(pin.as_str()));
    assert_eq!(state.editor.as_ref().expect("editor").selection().len(), 2);
    ok(&mut state, |s| s.edit_mirror(MirrorAxis::X), "mirror X");
    ok(&mut state, |s| s.edit_rotate(90), "rotate 90");
    // Rotate + mirror an instance.
    let c = center(&state, &unit);
    assert_eq!(
        state.edit_select_at(c, false).as_deref(),
        Some(unit.as_str())
    );
    ok(&mut state, |s| s.edit_rotate(270), "rotate instance");
    ok(
        &mut state,
        |s| s.edit_mirror(MirrorAxis::Y),
        "mirror instance",
    );
    // Stretch the right edge of the second rectangle (click empty space first to deselect).
    assert!(
        state
            .edit_select_at(pt(-900_000, -900_000), false)
            .is_none()
    );
    ok(
        &mut state,
        |s| s.edit_stretch(pt(12_000, 250), pt(12_733, 260)),
        "stretch",
    );
    let r2_rect = state
        .editor
        .as_ref()
        .expect("editor")
        .doc()
        .cell("TOP")
        .expect("TOP")
        .shape(&r2)
        .expect("r2")
        .geom
        .clone();
    assert_eq!(
        r2_rect,
        rustlayout_edit::Geometry::Rect {
            x0: 10_000,
            y0: 0,
            x1: 12_735,
            y1: 500
        }
    );
    // Net assignment on the path.
    let pp = pt(6000, 11_000);
    assert_eq!(
        state.edit_select_at(pp, false).as_deref(),
        Some(path.as_str())
    );
    ok(&mut state, |s| s.edit_set_net(Some("VOUT")), "set net");
    // Delete, undo (Cmd+Z), redo (Cmd+Shift+Z), undo again; then a new edit truncates redo.
    let c = center(&state, &pin);
    assert_eq!(
        state.edit_select_at(c, false).as_deref(),
        Some(pin.as_str())
    );
    ok(&mut state, |s| s.edit_delete(), "delete");
    ok(&mut state, |s| s.edit_undo(), "undo");
    ok(&mut state, |s| s.edit_redo(), "redo");
    ok(&mut state, |s| s.edit_undo(), "undo again");
    ok(
        &mut state,
        |s| s.edit_draw_rect(pt(-5000, -5000), pt(-4000, -4500)),
        "draw rect 3",
    );
    assert!(!state.edit_redo(), "a new edit must clear the redo stack");
    // Save (Cmd+S) and Export GDS.
    ok(&mut state, |s| s.edit_save(), "save");
    let gui_gds = scratch.path("gui.gds");
    ok(&mut state, |s| s.edit_export_gds(&gui_gds), "export gds");
    let editor = state.editor.as_ref().expect("editor");
    assert!(!editor.is_dirty());
    let gui_rev = editor.revision().to_owned();
    let journal = editor.op_log().to_vec();
    assert_eq!(journal.len(), 14, "one batch per effective gesture");
    let gui_db = state.db.clone().expect("gui db");

    // ---- CLI: replay the GUI's op log through `rustlayout edit --ops` with base_rev locks.
    let mut expect_rev = LayoutDoc::load(&cli_file)
        .expect("load")
        .revision_sha256()
        .expect("rev");
    for (i, batch) in journal.iter().enumerate() {
        assert_eq!(batch.base_rev, expect_rev, "journal chain broken at {i}");
        let ops = scratch.path(&format!("gui_ops_{i:02}.json"));
        fs::write(&ops, batch.to_canonical_bytes().expect("batch")).expect("write ops");
        let (code, receipt) = cli(&[
            "edit",
            p(&cli_file),
            "--ops",
            p(&ops),
            "--base-rev",
            &expect_rev,
        ]);
        assert_eq!(code, 0, "batch {i}: {receipt}");
        expect_rev = receipt["revision"].as_str().expect("rev").to_owned();
    }
    assert_eq!(expect_rev, gui_rev);
    let cli_gds = scratch.path("cli.gds");
    let (code, export) = cli(&["export-gds", p(&cli_file), "--out", p(&cli_gds)]);
    assert_eq!(code, 0, "{export}");

    // ---- Zero divergence.
    let gui_bytes = fs::read(&gui_file).expect("gui rlayout");
    let cli_bytes = fs::read(&cli_file).expect("cli rlayout");
    assert_eq!(sha256_tagged(&gui_bytes), sha256_tagged(&cli_bytes));
    assert_eq!(gui_bytes, cli_bytes, ".rlayout differs between GUI and CLI");
    let gui_gds_bytes = fs::read(&gui_gds).expect("gui gds");
    let cli_gds_bytes = fs::read(&cli_gds).expect("cli gds");
    assert_eq!(
        gui_gds_bytes, cli_gds_bytes,
        ".gds differs between GUI and CLI"
    );
    assert_eq!(export["gds_sha256"], sha256_tagged(&cli_gds_bytes).as_str());

    // The GUI's live LayoutDb is exactly the exported geometry.
    let parsed = rustlayout_gds::parse_gds_bytes(
        &cli_gds_bytes,
        &rustlayout_core::ResourceLimits::standard(),
    )
    .expect("parse");
    let exported_db = LayoutDb::from_parsed(parsed);
    let config = XorConfig {
        top_a: gui_db.cell_id("TOP"),
        top_b: exported_db.cell_id("TOP"),
        layers: None,
    };
    let xor = exact_xor(&gui_db, &exported_db, &config, &XorLimits::default()).expect("xor");
    assert!(xor.identical, "{xor:?}");
    eprintln!(
        "gate3: rlayout {} rev {gui_rev} gds {} ({} batches)",
        sha256_tagged(&gui_bytes),
        sha256_tagged(&gui_gds_bytes),
        journal.len()
    );
}
