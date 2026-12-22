// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Headless EM dock: the `AddEmPort` snap-to-edge tool (one undoable batch), the dock UI drawn
//! in a headless egui context, and an asynchronous `rustems` run (results summary, per-frequency
//! / per-layer overlay frames) plus cancellation. The `rustems` parts skip when the binary is
//! absent unless `RUSTLAYOUT_REQUIRE_TOOLS=1`.

#![deny(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustlayout_app::{
    DockTab, LaunchConfig, ViewportBridge, WorkbenchState, default_dock_state, draw_em_tab,
    draw_workbench_ui, nearest_conductor_edge,
};
use rustlayout_core::PointI64;
use rustlayout_edit::{ApplyContext, EditSession, LayoutDoc, LayoutOp};
use serde_json::json;

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rustlayout-em-dock-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch");
    d
}

fn rustems_present() -> bool {
    let found = rustlayout_pcell::em_run::rustems_bin().is_some();
    if !found && std::env::var("RUSTLAYOUT_REQUIRE_TOOLS").is_ok_and(|v| v == "1") {
        panic!("RUSTLAYOUT_REQUIRE_TOOLS=1 but rustems was not found");
    }
    found
}

/// IHP `.rlayout` with a default `inductor2` (`L1`) and `xfmr_stacked` (`X1`); returns the file
/// and the two master cell names.
fn rf_doc(dir: &std::path::Path) -> (PathBuf, String, String) {
    let doc = LayoutDoc::new("TOP", Some("ihp-sg13g2".to_owned()), 1000).expect("doc");
    let mut s = EditSession::new(doc).expect("session");
    s.set_context(ApplyContext {
        devices: Some(Arc::new(rustlayout_pcell::PcellProvider)),
        ..ApplyContext::default()
    });
    for (name, kind, x) in [("L1", "inductor2", 0), ("X1", "xfmr_stacked", 400_000)] {
        let op: LayoutOp = serde_json::from_value(json!({
            "op": "place_pcell", "cell": "TOP", "name": name, "kind": kind,
            "params": {}, "origin": [x, 0]
        }))
        .expect("op");
        s.apply_op(op).expect("place");
    }
    let doc = s.into_doc();
    let master = |p: &str| {
        doc.cells
            .keys()
            .find(|k| k.starts_with(p))
            .cloned()
            .expect("master")
    };
    let (l, x) = (master("inductor2__"), master("xfmr_stacked__"));
    let file = dir.join("rf.rlayout");
    doc.save(&file).expect("save");
    (file, l, x)
}

fn texts(shapes: &[egui::epaint::ClippedShape]) -> String {
    fn walk(s: &egui::Shape, out: &mut String) {
        match s {
            egui::Shape::Text(t) => {
                out.push_str(t.galley.text());
                out.push('\n');
            }
            egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut out = String::new();
    for c in shapes {
        walk(&c.shape, &mut out);
    }
    out
}

/// Draws only the EM dock tab; returns all rendered text.
fn draw_dock(ctx: &egui::Context, state: &mut WorkbenchState) -> String {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(480.0, 1400.0),
        )),
        ..Default::default()
    };
    let mut out = ctx.run_ui(input, |ui| draw_em_tab(ui, state));
    out.textures_delta.clear();
    texts(&out.shapes)
}

fn wait(state: &mut WorkbenchState, limit: Duration) {
    let t0 = Instant::now();
    while state.em.is_running() {
        assert!(t0.elapsed() < limit, "EM run timed out");
        state.em_poll();
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn em_port_tool_snaps_to_conductor_edges_and_undoes() {
    let dir = scratch("tool");
    let (file, ind, _) = rf_doc(&dir);
    let mut state = WorkbenchState::new(LaunchConfig::default());
    state.open_rlayout(&file);
    assert!(state.is_editing(), "{}", state.status_message);
    // The dock is part of the default layout.
    let dock = default_dock_state();
    assert!(dock.find_tab(&DockTab::Em).is_some());

    state
        .editor
        .as_mut()
        .expect("editor")
        .set_cell(&ind)
        .expect("cell");
    let doc = state.editor.as_ref().expect("editor").doc().clone();
    let cell = doc.cell(&ind).expect("master");
    let names: Vec<&str> = cell.em_ports.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["P1", "P2"], "auto ports from the PCell hints");
    // Snap: 1.2 um above the upper lead's top edge (y = 6 um) on TopMetal2.
    let (layer, edge, dir_deg) =
        nearest_conductor_edge("ihp-sg13g2", cell, PointI64::new(-62_000, 7_200), 2_000)
            .expect("edge");
    assert_eq!(layer, "TopMetal2");
    assert_eq!(edge[1], 6_000);
    assert_eq!(edge[3], 6_000);
    assert!((dir_deg - 90.0).abs() < 1e-9, "{dir_deg}");
    assert!(
        nearest_conductor_edge("ihp-sg13g2", cell, PointI64::new(-500_000, 0), 2_000).is_none()
    );

    let rev0 = state.editor.as_ref().expect("editor").revision().to_owned();
    state.camera.dbu_per_pixel = 100.0;
    assert!(state.em_add_port_at(PointI64::new(-62_000, 7_200)));
    let ed = state.editor.as_ref().expect("editor");
    let rev1 = ed.revision().to_owned();
    assert_ne!(rev0, rev1);
    let p3 = ed
        .doc()
        .cell(&ind)
        .and_then(|c| c.em_port("P3"))
        .cloned()
        .expect("P3");
    assert_eq!(p3.positive.layer, "TopMetal2");
    assert_eq!(p3.region_id, "default");
    assert!((p3.positive.dir_deg - 90.0).abs() < 1e-9);
    // Missing the conductors: nothing changes.
    assert!(!state.em_add_port_at(PointI64::new(-900_000, 0)));
    assert_eq!(state.editor.as_ref().expect("editor").revision(), rev1);
    // Z0 edit, delete, then undo x3 restores the exact original revision; redo restores P3.
    assert!(state.em_set_port_z0("P3", 25.0));
    assert!(state.em_delete_port("P3"));
    for _ in 0..3 {
        assert!(state.edit_undo());
    }
    assert_eq!(state.editor.as_ref().expect("editor").revision(), rev0);
    assert!(state.edit_redo());
    assert_eq!(state.editor.as_ref().expect("editor").revision(), rev1);

    // Headless dock rendering: regions, the port list (with P3), and the run button.
    let ctx = egui::Context::default();
    let text = draw_dock(&ctx, &mut state);
    for needle in ["Regions (1)", "default", "P1", "P2", "P3", "Run EM"] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
    // The full workbench (default dock with the EM tab) draws without panicking.
    let mut dock = default_dock_state();
    let mut bridge = ViewportBridge::default();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1512.0, 982.0),
        )),
        ..Default::default()
    };
    let mut out = ctx.run_ui(input, |ui| {
        draw_workbench_ui(ui, &mut state, &mut dock, &mut bridge);
    });
    out.textures_delta.clear();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn em_dock_runs_rustems_asynchronously_and_cancels() {
    if !rustems_present() {
        eprintln!("skipping: rustems not found");
        return;
    }
    let dir = scratch("run");
    let (file, ind, xfmr) = rf_doc(&dir);
    let mut state = WorkbenchState::new(LaunchConfig::default());
    state.open_rlayout(&file);
    state
        .editor
        .as_mut()
        .expect("editor")
        .set_cell(&ind)
        .expect("cell");
    state.em.points = 5;
    state.em.f_start_ghz = 1.0;
    state.em.f_stop_ghz = 30.0;
    state.em.overlay_freqs = "14,28".to_owned();
    state.em.per_layer = true;
    state.em.report_freq_ghz = 28.0;
    state.em.out_dir = Some(dir.join("ind"));
    let t0 = Instant::now();
    state.em_start_run().expect("start");
    assert!(state.em.is_running());
    assert!(state.em_start_run().is_err(), "one job at a time");
    // The UI keeps drawing while the solve runs.
    let ctx = egui::Context::default();
    let running = draw_dock(&ctx, &mut state);
    assert!(
        running.contains("Cancel") || !state.em.is_running(),
        "{running}"
    );
    wait(&mut state, Duration::from_secs(120));
    assert!(state.em.error.is_none(), "{:?}", state.em.error);
    let r = state.em.result.as_ref().expect("result");
    let s = &r.summary;
    let l = s.l_eff_nh.expect("L");
    eprintln!(
        "dock run {:.2} s: L = {l:.4} nH, Q = {:?}, |S21| = {:?} dB @ {:?} GHz",
        t0.elapsed().as_secs_f64(),
        s.q_peak,
        s.s21_db,
        s.report_freq_ghz
    );
    assert!((0.45..0.65).contains(&l), "L = {l}");
    assert_eq!(s.passive, Some(true));
    assert_eq!(r.ports, ["P1", "P2"]);
    let ov = r.overlay.as_ref().expect("overlay");
    assert_eq!(ov.frame_freqs(), [14.0, 28.0]);
    assert!(ov.frame_layers().iter().any(|l| l == "TopMetal2"));
    // The first frame is shown on completion; switch to 28 GHz / TopMetal2.
    assert_eq!(state.overlays.len(), 1);
    state.em.frame_freq_ghz = Some(28.0);
    state.em.frame_layer = Some("TopMetal2".to_owned());
    assert!(state.em_apply_frame());
    assert!(
        state.overlays[0].title.contains("28"),
        "{}",
        state.overlays[0].title
    );
    assert!(state.overlays[0].tile_count() > 0);
    state.em.frame_layer = Some("Metal9".to_owned());
    assert!(!state.em_apply_frame());
    let done = draw_dock(&ctx, &mut state);
    for needle in ["L_eff", "passive + reciprocal", "|S21|", "Overlay frame"] {
        assert!(done.contains(needle), "missing {needle:?} in:\n{done}");
    }

    // Cancellation: the 4-port transformer at 31 points takes seconds; cancel at once.
    state
        .editor
        .as_mut()
        .expect("editor")
        .set_cell(&xfmr)
        .expect("cell");
    state.em.points = 31;
    state.em.f_stop_ghz = 60.0;
    state.em.overlay_freqs.clear();
    state.em.per_layer = false;
    state.em.out_dir = Some(dir.join("xfmr"));
    state.em.result = None;
    state.em_start_run().expect("start");
    let t1 = Instant::now();
    state.em_cancel();
    wait(&mut state, Duration::from_secs(10));
    eprintln!("cancelled after {:.3} s", t1.elapsed().as_secs_f64());
    assert_eq!(state.em.error.as_deref(), Some("cancelled"));
    assert!(state.em.result.is_none());
    assert!(t1.elapsed() < Duration::from_secs(3));
    let _ = std::fs::remove_dir_all(dir);
}
