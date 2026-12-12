// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 0 semantic cross-probing (`rusteda.focus.v1`) and portless-SPICE guard tests.
//!
//! - Wire format: the canonical message round-trips verbatim; legacy `rustlayout.focus.v1` DBU
//!   payloads keep working; unknown schemas are rejected.
//! - Incoming: instance / pin / net / bus-bit targets resolve against a real hierarchical
//!   `LayoutDb` (cell placements with rotation, text labels, block restriction) to exact DBU.
//! - Hints: only `layout:<open top>` hints are DBU; `schematic:` hints never move the camera.
//! - Echo / replay suppression, pending focus before a layout loads, the `--watch-focus` file,
//!   and outgoing `Focus Schematic` emission with a Lamport `seq`.

#![deny(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustlayout_app::{
    CrossProbeFocus, CrossProbeHighlight, FOCUS_SCHEMA_V1, FocusHint, FocusMessage, FocusPayload,
    FocusTarget, FocusTargetKind, FocusVerdict, LaunchConfig, PexRunConfig, SemanticFocusOutcome,
    SpicePortPolicy, WorkbenchState, layout_focus_message, layout_hint_rect, parse_focus_payload,
    pex_spice_subckt, read_focus_payload, resolve_focus, run_layout_pex, write_focus_message,
};
use rustlayout_core::{LayoutUnits, PointI32, PointI64, RectI32, RectI64, ResourceLimits};
use rustlayout_db::{LayoutDb, pick_point};
use rustlayout_gds::CellId;

/// Hierarchical `diff_amp` layout (1 DBU = 1 nm):
///
/// * `M1` at (10000, 0); `M2` at (20000, 0) rotated 90 degrees (device cells).
/// * Two `inv` placements (each with `MN` / `MP`) and one stray top-level `MN`.
/// * `vout` label on a 10/0 wire (with a smaller 10/0 pad under the label), a `VDD!` label on
///   10/1 over a 10/0 rail, and a shapeless `d[3]` label.
fn diff_amp_gds() -> Vec<u8> {
    let mut buf = Vec::new();
    let mut w = rustlayout_benchgen::GdsWriter::new(&mut buf);
    w.begin_library("XPROBE", LayoutUnits::NANOMETER).unwrap();
    for dev in ["M1", "M2"] {
        w.begin_structure(dev).unwrap();
        w.write_rect(1, 0, RectI32::new(0, 0, 1000, 2000)).unwrap();
        w.write_rect(5, 0, RectI32::new(-200, 800, 1200, 1200))
            .unwrap();
        w.end_structure().unwrap();
    }
    w.begin_structure("MN").unwrap();
    w.write_rect(1, 0, RectI32::new(0, 0, 500, 1000)).unwrap();
    w.end_structure().unwrap();
    w.begin_structure("MP").unwrap();
    w.write_rect(1, 0, RectI32::new(0, 0, 500, 1500)).unwrap();
    w.end_structure().unwrap();
    w.begin_structure("inv").unwrap();
    w.write_sref("MN", PointI32::new(0, 0), false, None, None)
        .unwrap();
    w.write_sref("MP", PointI32::new(0, 3000), false, None, None)
        .unwrap();
    w.end_structure().unwrap();

    w.begin_structure("diff_amp").unwrap();
    w.write_sref("M1", PointI32::new(10_000, 0), false, None, None)
        .unwrap();
    w.write_sref("M2", PointI32::new(20_000, 0), false, None, Some(90.0))
        .unwrap();
    w.write_sref("inv", PointI32::new(40_000, 0), false, None, None)
        .unwrap();
    w.write_sref("inv", PointI32::new(60_000, 0), false, None, None)
        .unwrap();
    w.write_sref("MN", PointI32::new(90_000, 0), false, None, None)
        .unwrap();
    w.write_rect(10, 0, RectI32::new(0, 5000, 30_000, 5400))
        .unwrap();
    w.write_rect(10, 0, RectI32::new(14_000, 5000, 16_000, 5400))
        .unwrap();
    w.write_text(10, 0, PointI32::new(15_000, 5200), "vout", None, None, None)
        .unwrap();
    w.write_rect(10, 0, RectI32::new(0, 9000, 30_000, 9400))
        .unwrap();
    w.write_text(10, 1, PointI32::new(100, 9200), "VDD!", None, None, None)
        .unwrap();
    w.write_text(
        10,
        0,
        PointI32::new(50_000, 20_000),
        "d[3]",
        None,
        None,
        None,
    )
    .unwrap();
    w.end_structure().unwrap();
    w.end_library().unwrap();
    buf
}

fn diff_amp_db() -> (Arc<LayoutDb>, CellId) {
    let db = LayoutDb::from_gds_bytes(&diff_amp_gds(), &ResourceLimits::standard()).unwrap();
    let top = db.cell_id("diff_amp").unwrap();
    assert_eq!(db.primary_top_cell().map(|c| c.id), Some(top));
    (Arc::new(db), top)
}

fn loaded_state() -> WorkbenchState {
    let (db, _) = diff_amp_db();
    let mut state = WorkbenchState::new(LaunchConfig::default());
    state.attach_primary_db(db, PathBuf::from("diff_amp.gds"), 1.0);
    state
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustlayout_semantic_focus_{}_{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn schem_msg(seq: u64, targets: Vec<FocusTarget>) -> FocusMessage {
    let mut msg = FocusMessage::new("rustschem", seq);
    msg.targets = targets;
    msg
}

fn bbox(h: &CrossProbeHighlight) -> [i64; 4] {
    h.bbox_dbu
}

fn wait_for_layout(state: &mut WorkbenchState) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.db.is_none() && Instant::now() < deadline {
        let _ = state.poll_background();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(state.db.is_some(), "layout did not load");
}

/// The focus watcher throttles to 200 ms and detects `(mtime, len)` changes.
fn poll_after_write(state: &mut WorkbenchState) -> bool {
    std::thread::sleep(Duration::from_millis(220));
    state.poll_background()
}

#[test]
fn canonical_wire_format_round_trips_and_legacy_still_parses() {
    let spec = r#"{"schema":"rusteda.focus.v1","origin":"rustschem","seq":42,"targets":[{"kind":"instance","block":"diff_amp","path":"/M1","uid":null,"net":null,"bit":null},{"kind":"net","block":"diff_amp","path":null,"uid":null,"net":"vout","bit":null}],"hint":{"space":"schematic:diff_amp","bbox_units":[0,0,10000,10000]},"layers":["1/0","5/0"]}"#;
    let FocusPayload::Semantic(msg) = parse_focus_payload(spec).unwrap() else {
        panic!("expected a semantic message");
    };
    assert_eq!(msg.schema, FOCUS_SCHEMA_V1);
    assert_eq!((msg.origin.as_str(), msg.seq), ("rustschem", 42));
    assert_eq!(msg.targets[0], FocusTarget::instance("diff_amp", "/M1"));
    assert_eq!(msg.targets[1], FocusTarget::net("diff_amp", "vout"));
    assert_eq!(msg.layers, ["1/0", "5/0"]);
    let back: serde_json::Value = serde_json::to_value(&msg).unwrap();
    let want: serde_json::Value = serde_json::from_str(spec).unwrap();
    assert_eq!(back, want, "serialization must be the canonical wire shape");

    for (kind, wire) in [
        (FocusTargetKind::Instance, "instance"),
        (FocusTargetKind::Net, "net"),
        (FocusTargetKind::Pin, "pin"),
        (FocusTargetKind::DrcMarker, "drc_marker"),
        (FocusTargetKind::LvsMismatch, "lvs_mismatch"),
        (FocusTargetKind::TimingPath, "timing_path"),
    ] {
        assert_eq!(serde_json::to_value(kind).unwrap(), wire);
        assert_eq!(kind.as_str(), wire);
    }

    // Minimal producers may omit / null optional fields.
    let lean = r#"{"schema":"rusteda.focus.v1","origin":"ruststa","seq":1,
        "targets":[{"kind":"timing_path","block":null,"net":"clk"}]}"#;
    let FocusPayload::Semantic(lean) = parse_focus_payload(lean).unwrap() else {
        panic!("expected a semantic message");
    };
    assert_eq!(lean.targets[0].block, "");
    assert!(lean.hint.is_none() && lean.layers.is_empty());

    // Legacy payloads: no schema, or the explicit legacy schema name.
    let legacy = r#"{"bbox_dbu":[1,2,3,4],"layers":["2/0"],"message":"DRC"}"#;
    let FocusPayload::Legacy(focus) = parse_focus_payload(legacy).unwrap() else {
        panic!("expected legacy");
    };
    assert_eq!(focus.bbox_dbu, Some([1, 2, 3, 4]));
    assert!(matches!(
        parse_focus_payload(r#"{"schema":"rustlayout.focus.v1","highlights":[]}"#).unwrap(),
        FocusPayload::Legacy(_)
    ));
    let err = parse_focus_payload(r#"{"schema":"rusteda.focus.v9"}"#).unwrap_err();
    assert!(err.contains("unsupported focus schema"), "{err}");
    assert!(parse_focus_payload("{not json").is_err());
}

#[test]
fn instance_pin_and_net_targets_resolve_to_exact_dbu() {
    let (db, top) = diff_amp_db();
    let mut msg = schem_msg(
        1,
        vec![
            FocusTarget::instance("diff_amp", "/M1"),
            FocusTarget::net("diff_amp", "vout"),
        ],
    );
    let res = resolve_focus(&db, top, &msg);
    assert!(res.missing.is_empty(), "{:?}", res.missing);
    assert_eq!(res.found.len(), 2, "{:?}", res.found);
    assert_eq!(res.highlights.len(), 2);
    // M1 hierarchical bbox (-200,0)-(1200,2000) placed at (10000, 0).
    assert_eq!(bbox(&res.highlights[0]), [9800, 0, 11_200, 2000]);
    assert_eq!(res.highlights[0].label, "INST: /M1");
    // The smallest 10/0 shape under the `vout` label, not the whole wire.
    assert_eq!(bbox(&res.highlights[1]), [14_000, 5000, 16_000, 5400]);
    assert_eq!(res.highlights[1].label, "NET: vout");
    assert_eq!(res.bbox, Some(RectI64::from_corners(9800, 0, 16_000, 5400)));

    // Rotated placement: R90 maps local (-200,0)-(1200,2000) to (-2000,-200)-(0,1200).
    msg.targets = vec![FocusTarget {
        kind: FocusTargetKind::LvsMismatch,
        ..FocusTarget::instance("diff_amp", "/M2")
    }];
    let res = resolve_focus(&db, top, &msg);
    assert_eq!(bbox(&res.highlights[0]), [18_000, -200, 20_000, 1200]);
    assert!(res.found[0].starts_with("lvs_mismatch /M2 -> cell"));

    // A pin falls back to its instance; supply names normalize (`VDD!` on 10/1 over a 10/0
    // rail); a bus bit without a shape gets a 0.25 um halo around the label.
    msg.targets = vec![
        FocusTarget {
            kind: FocusTargetKind::Pin,
            ..FocusTarget::instance("diff_amp", "/M1/D")
        },
        FocusTarget::net("diff_amp", "vdd"),
        FocusTarget {
            bit: Some(3),
            ..FocusTarget::net("diff_amp", "d")
        },
    ];
    let res = resolve_focus(&db, top, &msg);
    assert!(res.missing.is_empty(), "{:?}", res.missing);
    assert_eq!(bbox(&res.highlights[0]), [9800, 0, 11_200, 2000]);
    assert_eq!(bbox(&res.highlights[1]), [0, 9000, 30_000, 9400]);
    assert_eq!(bbox(&res.highlights[2]), [49_750, 19_750, 50_250, 20_250]);
    assert_eq!(res.highlights[2].label, "NET: d[3]");

    // Nothing is guessed.
    msg.targets = vec![
        FocusTarget::instance("diff_amp", "/M99"),
        FocusTarget::net("diff_amp", "nope"),
    ];
    let res = resolve_focus(&db, top, &msg);
    assert!(res.found.is_empty() && res.highlights.is_empty() && res.bbox.is_none());
    assert_eq!(res.missing, ["instance /M99", "net nope"]);
}

#[test]
fn block_cells_scope_hierarchical_matches() {
    let (db, top) = diff_amp_db();
    let boxes = |block: &str| {
        let msg = schem_msg(1, vec![FocusTarget::instance(block, "/MN")]);
        let mut b: Vec<[i64; 4]> = resolve_focus(&db, top, &msg)
            .highlights
            .iter()
            .map(bbox)
            .collect();
        b.sort_unstable();
        b
    };
    // Inside the `inv` block: only the two `MN` placed under `inv` instances.
    assert_eq!(
        boxes("inv"),
        [[40_000, 0, 40_500, 1000], [60_000, 0, 60_500, 1000]]
    );
    // From the top block (or an unknown block): every `MN`, including the stray one.
    assert_eq!(boxes("diff_amp").len(), 3);
    assert_eq!(boxes("not_a_cell").len(), 3);
    // Hierarchical `/X1/MN` uses its leaf (GDS placements carry no instance names).
    let msg = schem_msg(1, vec![FocusTarget::instance("inv", "/X1/MN")]);
    assert_eq!(resolve_focus(&db, top, &msg).highlights.len(), 2);
}

#[test]
fn only_layout_space_hints_are_dbu() {
    let mut msg = schem_msg(1, Vec::new());
    let hint = |space: &str| FocusHint {
        space: space.to_owned(),
        bbox_units: Some([0, 0, 10_000, 10_000]),
    };
    msg.hint = Some(hint("schematic:diff_amp"));
    assert_eq!(layout_hint_rect(&msg, "diff_amp"), None);
    msg.hint = Some(hint("layout:other_top"));
    assert_eq!(layout_hint_rect(&msg, "diff_amp"), None);
    msg.hint = Some(hint("layout:DIFF_AMP"));
    assert_eq!(
        layout_hint_rect(&msg, "diff_amp"),
        Some(RectI64::from_corners(0, 0, 10_000, 10_000))
    );
    msg.hint = Some(FocusHint {
        space: "layout:diff_amp".to_owned(),
        bbox_units: None,
    });
    assert_eq!(layout_hint_rect(&msg, "diff_amp"), None);
}

#[test]
fn schematic_hints_never_move_the_layout_camera() {
    let mut state = loaded_state();
    let before = state.target_camera;
    state.cross_probe_highlights.clear();

    // Unresolvable target + schematic-space mgu hint: no camera move, no highlight, a banner.
    let mut msg = schem_msg(5, vec![FocusTarget::instance("diff_amp", "/M99")]);
    msg.hint = Some(FocusHint {
        space: "schematic:diff_amp".to_owned(),
        bbox_units: Some([0, 0, 90_000, 90_000]),
    });
    let SemanticFocusOutcome::Applied {
        resolution,
        used_layout_hint,
    } = state.apply_semantic_focus(msg)
    else {
        panic!("expected applied");
    };
    assert!(!used_layout_hint && resolution.found.is_empty());
    assert_eq!(state.target_camera, before);
    assert!(state.cross_probe_highlights.is_empty());
    assert!(
        state
            .status_message
            .contains("not found in layout `diff_amp`"),
        "{}",
        state.status_message
    );

    // A resolvable target with the same schematic hint frames the real DBU bbox instead.
    let mut msg = schem_msg(6, vec![FocusTarget::instance("diff_amp", "/M1")]);
    msg.hint = Some(FocusHint {
        space: "schematic:diff_amp".to_owned(),
        bbox_units: Some([0, 0, 90_000, 90_000]),
    });
    state.apply_semantic_focus(msg);
    let cam = state.target_camera;
    assert!((cam.center_x - 10_500.0).abs() < 1.0, "{cam:?}");
    assert!((cam.center_y - 1000.0).abs() < 1.0, "{cam:?}");
    assert!(
        state
            .status_message
            .starts_with("\u{2190} rustschem #6: instance /M1 -> cell x1")
    );

    // A DRC marker carried only by a `layout:<top>` hint is framed and boxed.
    let mut msg = FocusMessage::new("rustroad", 1);
    msg.targets = vec![FocusTarget {
        kind: FocusTargetKind::DrcMarker,
        ..FocusTarget::net("diff_amp", "")
    }];
    msg.hint = Some(FocusHint {
        space: "layout:diff_amp".to_owned(),
        bbox_units: Some([29_000, 9000, 31_000, 9400]),
    });
    msg.layers = vec!["10/0".to_owned()];
    let SemanticFocusOutcome::Applied {
        used_layout_hint, ..
    } = state.apply_semantic_focus(msg)
    else {
        panic!("expected applied");
    };
    assert!(used_layout_hint);
    assert_eq!(state.cross_probe_highlights.len(), 1);
    assert_eq!(
        bbox(&state.cross_probe_highlights[0]),
        [29_000, 9000, 31_000, 9400]
    );
    assert!((state.target_camera.center_x - 30_000.0).abs() < 1.0);
    assert!(state.status_message.contains("(layout hint)"));
}

#[test]
fn echoes_and_replays_are_ignored() {
    let mut state = loaded_state();
    let accepted = state.apply_semantic_focus(schem_msg(
        10,
        vec![FocusTarget::instance("diff_amp", "/M1")],
    ));
    assert!(matches!(accepted, SemanticFocusOutcome::Applied { .. }));
    let status = state.status_message.clone();
    let highlights = state.cross_probe_highlights.len();

    let mut own = schem_msg(11, vec![FocusTarget::net("diff_amp", "vout")]);
    own.origin = "RustLayout".to_owned();
    assert!(matches!(
        state.apply_semantic_focus(own),
        SemanticFocusOutcome::Ignored(FocusVerdict::Echo)
    ));
    assert!(matches!(
        state.apply_semantic_focus(schem_msg(10, vec![FocusTarget::net("diff_amp", "vout")])),
        SemanticFocusOutcome::Ignored(FocusVerdict::Stale { last_seen: 10 })
    ));
    assert_eq!(state.status_message, status);
    assert_eq!(state.cross_probe_highlights.len(), highlights);

    // Sequence numbers are tracked per origin.
    let mut sta = FocusMessage::new("ruststa", 3);
    sta.targets = vec![FocusTarget::net("diff_amp", "vout")];
    assert!(matches!(
        state.apply_semantic_focus(sta),
        SemanticFocusOutcome::Applied { .. }
    ));
}

#[test]
fn focus_before_a_layout_loads_is_applied_on_load() {
    let mut state = WorkbenchState::new(LaunchConfig::default());
    let outcome =
        state.apply_semantic_focus(schem_msg(7, vec![FocusTarget::net("diff_amp", "vout")]));
    assert!(matches!(outcome, SemanticFocusOutcome::Pending));
    assert!(state.status_message.contains("queued"));
    let (db, _) = diff_amp_db();
    state.attach_primary_db(db, PathBuf::from("diff_amp.gds"), 1.0);
    assert!(state.pending_focus.is_none());
    assert_eq!(state.cross_probe_highlights.len(), 1);
    assert_eq!(
        bbox(&state.cross_probe_highlights[0]),
        [14_000, 5000, 16_000, 5400]
    );
    assert!(state.status_message.starts_with("Loaded diff_amp.gds"));
    assert!(
        state
            .status_message
            .contains("\u{2190} rustschem #7: net vout -> label x1")
    );
}

#[test]
fn watched_file_accepts_semantic_and_legacy_payloads() {
    let dir = scratch_dir("watch");
    let gds = dir.join("diff_amp.gds");
    std::fs::write(&gds, diff_amp_gds()).unwrap();
    let bus = dir.join("focus.json");
    let mut state = WorkbenchState::new(LaunchConfig {
        file: Some(gds),
        watch_focus: Some(bus.clone()),
        ..LaunchConfig::default()
    });
    wait_for_layout(&mut state);

    let mut msg = schem_msg(
        42,
        vec![
            FocusTarget::instance("diff_amp", "/M1"),
            FocusTarget::net("diff_amp", "vout"),
        ],
    );
    msg.hint = Some(FocusHint {
        space: "schematic:diff_amp".to_owned(),
        bbox_units: Some([0, 0, 10_000, 10_000]),
    });
    msg.layers = vec!["1/0".to_owned(), "5/0".to_owned()];
    write_focus_message(&bus, &msg).unwrap();
    assert!(poll_after_write(&mut state));
    assert_eq!(state.cross_probe_highlights.len(), 2);
    assert!(
        state.status_message.starts_with("\u{2190} rustschem #42: "),
        "{}",
        state.status_message
    );

    // Rewriting the same message (a replay) changes nothing.
    state.cross_probe_highlights.truncate(1);
    write_focus_message(&bus, &msg).unwrap();
    std::thread::sleep(Duration::from_millis(220));
    assert!(!state.poll_background());
    assert_eq!(state.cross_probe_highlights.len(), 1);

    // Legacy DBU payloads still drive the viewport directly.
    let legacy = CrossProbeFocus {
        bbox_dbu: Some([0, 0, 1000, 1000]),
        layers: vec!["10/0".to_owned()],
        highlights: vec![CrossProbeHighlight {
            bbox_dbu: [100, 100, 200, 200],
            label: "DRC: m1.spacing".to_owned(),
            color: None,
        }],
        message: Some("Cross-probed DRC violation".to_owned()),
    };
    std::fs::write(&bus, serde_json::to_string(&legacy).unwrap()).unwrap();
    assert!(poll_after_write(&mut state));
    assert_eq!(state.cross_probe_highlights.len(), 1);
    assert_eq!(state.status_message, "Cross-probed DRC violation");
    let _ = std::fs::remove_dir_all(&dir);
}

fn pick(state: &WorkbenchState, x: i64, y: i64) -> Vec<rustlayout_db::PickHit> {
    let db = state.db.as_ref().unwrap();
    pick_point(
        db,
        state.top_cell.unwrap(),
        PointI64::new(x, y),
        0,
        usize::MAX,
        None,
        16,
    )
}

#[test]
fn outgoing_message_is_semantic_with_a_layout_hint() {
    let state = loaded_state();
    let db = state.db.as_ref().unwrap();
    let top = state.top_cell.unwrap();
    let mut selection = pick(&state, 15_000, 5200);
    selection.extend(pick(&state, 10_500, 1500));
    selection.extend(pick(&state, 40_200, 3200)); // MP inside the first `inv`
    let msg = layout_focus_message(db, top, &selection);
    assert_eq!(msg.schema, FOCUS_SCHEMA_V1);
    assert_eq!(msg.origin, "rustlayout");
    assert!(
        msg.targets.contains(&FocusTarget::net("diff_amp", "vout")),
        "{:?}",
        msg.targets
    );
    assert!(
        msg.targets
            .contains(&FocusTarget::instance("diff_amp", "/M1"))
    );
    assert!(
        msg.targets
            .contains(&FocusTarget::instance("diff_amp", "/inv/MP"))
    );
    let hint = msg.hint.as_ref().unwrap();
    assert_eq!(hint.space, "layout:diff_amp");
    let [x0, y0, x1, y1] = hint.bbox_units.unwrap();
    assert!(x0 <= 10_000 && y0 <= 0 && x1 >= 40_500 && y1 >= 5400);
    assert!(msg.layers.contains(&"10/0".to_owned()));
    let json = serde_json::to_value(&msg).unwrap();
    assert!(json.get("bbox_dbu").is_none() && json.get("highlights").is_none());
}

#[test]
fn focus_schematic_publishes_with_a_lamport_seq_and_ignores_its_echo() {
    let dir = scratch_dir("publish");
    let gds = dir.join("diff_amp.gds");
    std::fs::write(&gds, diff_amp_gds()).unwrap();
    let bus = dir.join("bus").join("focus.json");
    let mut state = WorkbenchState::new(LaunchConfig {
        file: Some(gds),
        watch_focus: Some(bus.clone()),
        ..LaunchConfig::default()
    });
    wait_for_layout(&mut state);

    // Nothing selected: an explanatory banner, no file.
    assert!(state.focus_schematic_from_selection().is_err());
    assert!(state.status_message.starts_with("Focus Schematic: select"));
    assert!(!bus.exists());

    // RustSchem spoke last with seq 41.
    write_focus_message(
        &bus,
        &schem_msg(41, vec![FocusTarget::instance("diff_amp", "/M1")]),
    )
    .unwrap();
    assert!(poll_after_write(&mut state));

    state.selection = pick(&state, 15_000, 5200);
    let sent = state.focus_schematic_from_selection().unwrap();
    assert_eq!(sent.seq, 42, "Lamport clock continues after the bus");
    assert_eq!(sent.targets, [FocusTarget::net("diff_amp", "vout")]);
    assert_eq!(state.status_message, "\u{2192} schematic #42: net vout");
    let FocusPayload::Semantic(on_disk) = read_focus_payload(&bus).unwrap() else {
        panic!("expected a semantic message on the bus");
    };
    assert_eq!(on_disk, sent);
    assert_eq!(on_disk.origin, "rustlayout");
    assert_eq!(state.schematic_focus_path(), bus);

    // Our own message read back from the shared bus is ignored.
    let status = state.status_message.clone();
    std::thread::sleep(Duration::from_millis(220));
    assert!(!state.poll_background());
    assert_eq!(state.status_message, status);

    // A shape carrying a same-layer-number label publishes that label as its net.
    state.selection = pick(&state, 25_000, 9200);
    assert!(
        state
            .selection
            .iter()
            .all(|h| h.instance_path == "diff_amp")
    );
    let sent = state.focus_schematic_from_selection().unwrap();
    assert_eq!(sent.seq, 43);
    assert_eq!(sent.targets, [FocusTarget::net("diff_amp", "VDD!")]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bidirectional_round_trip_with_a_schematic_peer_over_one_file() {
    let dir = scratch_dir("roundtrip");
    let bus = dir.join("focus.json");
    let mut layout = loaded_state();
    layout.set_focus_watch_path(Some(bus.clone()));
    let mut schem = rustlayout_app::FocusSession::new("rustschem");

    // RustSchem -> RustLayout: the canonical message, stamped by the peer's own session.
    let mut msg = FocusMessage::new("", 0);
    msg.targets = vec![
        FocusTarget::instance("diff_amp", "/M1"),
        FocusTarget::net("diff_amp", "vout"),
    ];
    msg.hint = Some(FocusHint {
        space: "schematic:diff_amp".to_owned(),
        bbox_units: Some([0, 0, 10_000, 10_000]),
    });
    schem.stamp(&mut msg, Some(&bus));
    assert_eq!((msg.origin.as_str(), msg.seq), ("rustschem", 1));
    write_focus_message(&bus, &msg).unwrap();
    let t0 = Instant::now();
    assert!(poll_after_write(&mut layout));
    assert_eq!(layout.cross_probe_highlights.len(), 2);

    // RustLayout -> RustSchem on the same file: newer seq, peer accepts; the peer's own
    // earlier message is its echo.
    layout.selection = pick(&layout, 10_500, 1500);
    let back = layout.focus_schematic_from_selection().unwrap();
    assert_eq!(back.seq, 2);
    let FocusPayload::Semantic(seen) = read_focus_payload(&bus).unwrap() else {
        panic!("semantic expected");
    };
    assert_eq!(schem.observe(&seen), FocusVerdict::Accept);
    assert_eq!(seen.targets, [FocusTarget::instance("diff_amp", "/M1")]);
    assert_eq!(schem.observe(&msg), FocusVerdict::Echo);
    assert_eq!(schem.observe(&seen), FocusVerdict::Stale { last_seen: 2 });
    assert!(t0.elapsed() < Duration::from_secs(2));
    let _ = std::fs::remove_dir_all(&dir);
}

fn met1_gds(label: Option<&str>) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut w = rustlayout_benchgen::GdsWriter::new(&mut buf);
    w.begin_library("PEXPORT", LayoutUnits::NANOMETER).unwrap();
    w.begin_structure("wire").unwrap();
    w.write_rect(68, 20, RectI32::new(0, 0, 20_000, 500))
        .unwrap();
    w.write_rect(68, 20, RectI32::new(0, 2000, 20_000, 2500))
        .unwrap();
    if let Some(text) = label {
        w.write_text(68, 20, PointI32::new(100, 250), text, None, None, None)
            .unwrap();
    }
    w.end_structure().unwrap();
    w.end_library().unwrap();
    buf
}

fn pex(gds: &[u8]) -> rustlayout_app::PexRunOutput {
    let db = LayoutDb::from_gds_bytes(gds, &ResourceLimits::standard()).unwrap();
    let top = db.cell_id("wire").unwrap();
    let cfg = PexRunConfig {
        pdk: "sky130A".to_owned(),
        ..PexRunConfig::default()
    };
    run_layout_pex(&db, top, &cfg).unwrap()
}

#[test]
fn portless_spice_fallback_is_reported_or_refused() {
    let out = pex(&met1_gds(None));
    let legacy = out.extraction.to_spice_subckt("gnd");
    let allowed = pex_spice_subckt(
        &out.extraction,
        "gnd",
        SpicePortPolicy::AllowPortlessFallback,
        None,
    )
    .unwrap();
    assert_eq!(
        allowed.subckt, legacy,
        "default output must stay byte-identical"
    );
    let warning = allowed
        .portless_fallback_warning
        .expect("fallback must be reported");
    assert!(warning.contains("no labeled external ports"), "{warning}");
    assert_eq!(allowed.subckt.ports.len(), out.extraction.layout.nets.len());

    let err = pex_spice_subckt(
        &out.extraction,
        "gnd",
        SpicePortPolicy::RequireLabeledPorts,
        None,
    )
    .unwrap_err();
    assert!(err.contains("zero labeled external ports"), "{err}");

    let labeled = pex(&met1_gds(Some("a")));
    let ok = pex_spice_subckt(
        &labeled.extraction,
        "gnd",
        SpicePortPolicy::AllowPortlessFallback,
        None,
    )
    .unwrap();
    assert!(ok.portless_fallback_warning.is_none());
    assert_eq!(ok.subckt.ports, ["a"]);
    let strict = pex_spice_subckt(
        &labeled.extraction,
        "gnd",
        SpicePortPolicy::RequireLabeledPorts,
        Some(&["A".to_owned()]),
    )
    .unwrap();
    assert_eq!(strict.subckt.ports, ["A"]);
    assert!(
        pex_spice_subckt(
            &labeled.extraction,
            "gnd",
            SpicePortPolicy::AllowPortlessFallback,
            Some(&["zz".to_owned()]),
        )
        .is_err(),
        "explicit port lists are always strict"
    );
}
