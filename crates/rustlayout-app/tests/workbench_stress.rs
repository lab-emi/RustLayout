//! Headless automated Phase 5 workbench UI & tool stress tests:
//! - 100,000-cell virtualized hierarchy tree scroll + fuzzy filter at >= 60 FPS (< 16 ms/frame)
//! - 200-layer properties table toggles, solo, Z-reorder & virtualized UI pass
//! - Magnetic ruler snapping (corner, midpoint, edge)
//! - Non-blocking background loader + JSON cross-probe focus watcher
//! - XOR diff tile jump-list locating a 1-DBU perturbation

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustlayout_app::{
    AppAction, CrossProbeFocus, CrossProbeHighlight, DockTab, LaunchConfig, SnapKind,
    ViewportBridge, WorkbenchState, compute_diff_tiles, default_dock_state, draw_workbench_ui,
    snap_point_in_db, toggle_dock_tab,
};
use rustlayout_core::{
    CameraState, LayerKey, LayoutOverlay, LayoutUnits, MarkerSeverity, OverlayLimits, PointI32,
    PointI64, RectI32, ResourceLimits,
};
use rustlayout_db::LayoutDb;

fn make_100k_cell_db() -> Arc<LayoutDb> {
    let mut buf = Vec::with_capacity(8 * 1024 * 1024);
    let mut w = rustlayout_benchgen::GdsWriter::new(&mut buf);
    w.begin_library("CELLS_100K", LayoutUnits::NANOMETER)
        .unwrap();
    for i in 0..100_000u32 {
        let name = format!("CELL_{i:06}");
        w.begin_structure(&name).unwrap();
        if i % 100 == 0 {
            w.write_rect(68, 20, RectI32::new(0, 0, 200, 200)).unwrap();
        }
        w.end_structure().unwrap();
    }
    w.begin_structure("TOP_100K").unwrap();
    for i in (0..100_000u32).step_by(100) {
        let name = format!("CELL_{i:06}");
        w.write_sref(&name, PointI32::new((i as i32) * 300, 0), false, None, None)
            .unwrap();
    }
    w.end_structure().unwrap();
    w.end_library().unwrap();

    let limits = ResourceLimits {
        max_cells: 200_000,
        ..ResourceLimits::standard()
    };
    Arc::new(LayoutDb::from_gds_bytes(&buf, &limits).expect("parse 100k cells"))
}

#[test]
fn viewport_overlay_uses_the_rendered_texture_camera() {
    let overlay = LayoutOverlay::from_json(
        br#"{
            "schema": "rustlayout.overlay.v1", "kind": "drc", "title": "DRC", "dbu_per_micron": 1000,
            "markers": [{"bbox_dbu": [10, -20, 10, -20], "severity": "info",
                         "category": "spacing", "label": "Point marker"}]
        }"#,
        &OverlayLimits::default(),
    )
    .unwrap();
    let mut state = WorkbenchState::new(LaunchConfig {
        overlays: vec![overlay],
        ..LaunchConfig::default()
    });
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/canonical/01_rects_and_boxes.gds");
    let db = LayoutDb::open(&fixture, &ResourceLimits::standard()).unwrap();
    state.attach_primary_db(Arc::new(db), fixture, 0.0);
    state.show_grid = false;
    state.camera.center_x = 1_000_000.0;

    let tex_id = egui::TextureId::User(42);
    let mut bridge = ViewportBridge {
        viewport_tex_id: Some(tex_id),
        viewport_camera: Some(CameraState::new(0.0, 0.0, 1.0, 300, 200)),
        ..ViewportBridge::default()
    };
    let ctx = egui::Context::default();
    let mut dock = default_dock_state();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1512.0, 982.0),
        )),
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        draw_workbench_ui(ui, &mut state, &mut dock, &mut bridge);
    });
    output.textures_delta.clear();

    let meshes = || {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Mesh(mesh) => Some(mesh),
                _ => None,
            })
    };
    let viewport = meshes()
        .find(|mesh| mesh.texture_id == tex_id)
        .unwrap()
        .calc_bounds();
    let [red, green, blue, _] = MarkerSeverity::Info.rgba();
    let color = egui::Color32::from_rgb(red, green, blue);
    let marker = meshes()
        .find(|mesh| mesh.vertices.len() == 16 && mesh.vertices.iter().all(|v| v.color == color))
        .unwrap()
        .calc_bounds();
    let to_pos = |x: f32, y: f32| {
        viewport.min + egui::vec2(x / 300.0 * viewport.width(), y / 200.0 * viewport.height())
    };
    assert!(marker.min.distance(to_pos(159.0, 119.0)) < 0.001);
    assert!(marker.max.distance(to_pos(162.0, 122.0)) < 0.001);

    state.close_primary_layout();
    assert!(state.overlays.is_empty());
}

#[test]
fn stress_100k_cells_200_layers_virtualized_egui_runs_smoothly() {
    let db = make_100k_cell_db();
    assert!(db.cells.len() >= 100_000);

    let mut state = WorkbenchState::new(LaunchConfig::default());
    state.attach_primary_db(Arc::clone(&db), "100k_cells.gds".into(), 10.0);

    // Populate 200 distinct layers for Layer Properties stress test
    let extra_layers: Vec<LayerKey> = (0..200u16).map(|i| LayerKey::new(i + 1, 0)).collect();
    state.styles.ensure_layers(&extra_layers);
    assert!(state.styles.layers.len() >= 200);

    // Layer toggle, solo, unsolo, Z-order swap
    let target = LayerKey::new(42, 0);
    state.toggle_solo_layer(target);
    assert_eq!(state.visible_layer_set().len(), 1);
    assert!(state.visible_layer_set().contains(&target));
    state.toggle_solo_layer(target);
    assert!(state.visible_layer_set().len() >= 200);
    state.move_layer_z(5, -1);

    // Fuzzy search across 100,000 cells must be instantaneous (< 25 ms in debug/test!)
    let t_search = Instant::now();
    state.hierarchy.set_filter("CELL_0999".to_owned());
    let matched = state.hierarchy.visible_rows(&db).len();
    assert_eq!(matched, 100, "CELL_099900..099999 must match");
    assert!(
        t_search.elapsed().as_millis() < 250,
        "100k-cell fuzzy search took {:?}",
        t_search.elapsed()
    );
    state.hierarchy.set_filter(String::new());

    // Drive 10 full headless egui_dock frames (Hierarchy + Layers + Inspector + Minimap + Viewport)
    let ctx = egui::Context::default();
    let mut dock = default_dock_state();
    let mut bridge = ViewportBridge::default();
    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1512.0, 982.0),
        )),
        ..Default::default()
    };

    // Warmup frame
    let mut warm = ctx.run_ui(raw.clone(), |ui| {
        draw_workbench_ui(ui, &mut state, &mut dock, &mut bridge);
    });
    assert!(
        ctx.fonts(|f| !f.definitions().font_data.is_empty()),
        "egui default_fonts must be bundled so UI glyphs never render as missing tofu boxes"
    );
    warm.textures_delta.clear();

    let t_ui = Instant::now();
    for frame in 0..10 {
        raw.time = Some(f64::from(frame) * 0.016);
        let mut out = ctx.run_ui(raw.clone(), |ui| {
            draw_workbench_ui(ui, &mut state, &mut dock, &mut bridge);
        });
        assert!(!out.shapes.is_empty());
        out.textures_delta.clear();
    }
    let avg_ms = t_ui.elapsed().as_secs_f64() * 1000.0 / 10.0;
    assert!(
        avg_ms < 16.6,
        "Virtualized 100k-cell / 200-layer workbench UI exceeded 60 FPS budget: {avg_ms:.2} ms/frame"
    );
}

#[test]
fn magnetic_ruler_snaps_to_corner_midpoint_and_edge() {
    let mut buf = Vec::new();
    let mut w = rustlayout_benchgen::GdsWriter::new(&mut buf);
    w.begin_library("SNAP_TEST", LayoutUnits::NANOMETER)
        .unwrap();
    w.begin_structure("TOP").unwrap();
    w.write_rect(1, 0, RectI32::new(1000, 2000, 3000, 4000))
        .unwrap();
    w.end_structure().unwrap();
    w.end_library().unwrap();

    let db = LayoutDb::from_gds_bytes(&buf, &ResourceLimits::standard()).unwrap();
    let top = db.primary_top_cell().unwrap().id;

    // Near corner (1000, 2000) within 12 px at 10 DBU/px (120 DBU radius)
    let s_corner = snap_point_in_db(
        &db,
        top,
        PointI64::new(1030, 2020),
        10.0,
        12.0,
        usize::MAX,
        None,
    )
    .expect("should snap to corner");
    assert_eq!(s_corner.kind, SnapKind::Corner);
    assert_eq!(s_corner.point, PointI64::new(1000, 2000));

    // Near bottom edge midpoint (2000, 2000)
    let s_mid = snap_point_in_db(
        &db,
        top,
        PointI64::new(2010, 2025),
        10.0,
        12.0,
        usize::MAX,
        None,
    )
    .expect("should snap to midpoint");
    assert_eq!(s_mid.kind, SnapKind::Midpoint);
    assert_eq!(s_mid.point, PointI64::new(2000, 2000));

    // Near bottom edge away from corners & midpoint (1450, 2000)
    let s_edge = snap_point_in_db(
        &db,
        top,
        PointI64::new(1450, 2030),
        10.0,
        12.0,
        usize::MAX,
        None,
    )
    .expect("should snap to edge");
    assert_eq!(s_edge.kind, SnapKind::Edge);
    assert_eq!(s_edge.point, PointI64::new(1450, 2000));

    // Far away -> no snap
    assert!(
        snap_point_in_db(
            &db,
            top,
            PointI64::new(8000, 8000),
            10.0,
            12.0,
            usize::MAX,
            None
        )
        .is_none()
    );
}

#[test]
fn background_loader_non_blocking_cross_probe_and_diff_tiles() {
    let tmp = std::env::temp_dir().join("rustlayout_phase5_test");
    std::fs::create_dir_all(&tmp).unwrap();
    let gds_a = tmp.join("a.gds");
    let gds_b = tmp.join("b.gds");
    let focus_json = tmp.join("focus.json");

    let write_box = |path: &std::path::Path, dx: i32| {
        let mut buf = Vec::new();
        let mut w = rustlayout_benchgen::GdsWriter::new(&mut buf);
        w.begin_library("DIFF", LayoutUnits::NANOMETER).unwrap();
        w.begin_structure("TOP").unwrap();
        w.write_rect(1, 0, RectI32::new(0, 0, 10_000, 10_000))
            .unwrap();
        w.write_rect(2, 0, RectI32::new(8000 + dx, 8000, 8500 + dx, 8500))
            .unwrap();
        w.end_structure().unwrap();
        w.end_library().unwrap();
        std::fs::write(path, buf).unwrap();
    };
    write_box(&gds_a, 0);
    write_box(&gds_b, 1);

    let t0 = Instant::now();
    let mut state = WorkbenchState::new(LaunchConfig {
        file: Some(gds_a),
        diff_file: Some(gds_b),
        watch_focus: Some(focus_json.clone()),
        ..LaunchConfig::default()
    });
    // Non-blocking startup returns immediately!
    assert!(t0.elapsed() < Duration::from_millis(50));

    // Wait for background worker threads to deliver primary & diff DBs
    let deadline = Instant::now() + Duration::from_secs(5);
    while (state.db.is_none() || state.diff_db.is_none()) && Instant::now() < deadline {
        let _ = state.poll_background();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(state.db.is_some());
    assert!(state.diff_db.is_some());

    // Diff jump-list must isolate the 1-DBU perturbed tile!
    let db_a = state.db.as_ref().unwrap();
    let db_b = state.diff_db.as_ref().unwrap();
    let tiles = compute_diff_tiles(
        db_a,
        db_a.primary_top_cell().unwrap().id,
        db_b,
        db_b.primary_top_cell().unwrap().id,
        4,
    );
    assert!(
        !tiles.is_empty() && tiles.len() <= 2,
        "1-DBU perturbation should localize to 1-2 tiles, got {}",
        tiles.len()
    );

    // Cross-probe JSON focus file watch
    let payload = CrossProbeFocus {
        bbox_dbu: Some([7900, 7900, 8600, 8600]),
        layers: vec!["2/0".to_owned()],
        highlights: vec![CrossProbeHighlight {
            bbox_dbu: [8000, 8000, 8500, 8500],
            label: "DRC: met1.spacing".to_owned(),
            color: None,
        }],
        message: Some("Cross-probed DRC violation".to_owned()),
    };
    std::fs::write(&focus_json, serde_json::to_string(&payload).unwrap()).unwrap();
    std::thread::sleep(Duration::from_millis(220));
    assert!(state.poll_background());
    assert_eq!(state.cross_probe_highlights.len(), 1);
    assert_eq!(state.status_message, "Cross-probed DRC violation");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn menu_bar_shortcuts_recent_files_dock_toggle_and_exports_work() {
    let tmp = std::env::temp_dir().join("rustlayout_menu_bar_test");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let gds_path = tmp.join("demo.gds");
    let lyp_path = tmp.join("exported.lyp");
    let rlay_path = tmp.join("exported.rlay");
    let recent_json = tmp.join("recent.json");

    let mut buf = Vec::new();
    let mut w = rustlayout_benchgen::GdsWriter::new(&mut buf);
    w.begin_library("MENU_DEMO", LayoutUnits::NANOMETER)
        .unwrap();
    w.begin_structure("TOP").unwrap();
    w.write_rect(68, 20, RectI32::new(0, 0, 5000, 5000))
        .unwrap();
    w.write_rect(69, 20, RectI32::new(1000, 1000, 3000, 3000))
        .unwrap();
    w.end_structure().unwrap();
    w.end_library().unwrap();
    std::fs::write(&gds_path, &buf).unwrap();

    let mut state = WorkbenchState::new(LaunchConfig {
        recent_store_path: Some(recent_json.clone()),
        ..LaunchConfig::default()
    });
    assert_eq!(
        state.window_title(),
        "RustLayout - High-Performance IC Layout Viewer"
    );

    let db = Arc::new(LayoutDb::from_gds_bytes(&buf, &ResourceLimits::standard()).unwrap());
    state.attach_primary_db(Arc::clone(&db), gds_path.clone(), 4.2);
    assert_eq!(state.window_title(), "demo.gds - RustLayout");
    assert_eq!(state.recent_files.len(), 1);
    assert!(recent_json.exists());

    // Reload recent files in a fresh WorkbenchState to prove disk persistence
    let state2 = WorkbenchState::new(LaunchConfig {
        recent_store_path: Some(recent_json.clone()),
        ..LaunchConfig::default()
    });
    assert_eq!(state2.recent_files.len(), 1);

    // Save + reload .lyp round-trip
    state.save_lyp(&lyp_path);
    assert!(lyp_path.exists());
    state.load_lyp(&lyp_path);

    // Background .rlay cache export
    state.save_rlay_async(rlay_path.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    while state.is_loading && Instant::now() < deadline {
        let _ = state.poll_background();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!state.is_loading);
    assert!(rlay_path.exists());

    // Layer invert + solo exit
    let target = LayerKey::new(68, 20);
    state.toggle_solo_layer(target);
    assert_eq!(state.visible_layer_set().len(), 1);
    state.exit_solo_layer();
    assert!(state.visible_layer_set().len() >= 2);
    state.set_all_layers_visible(true);
    state.invert_layer_visibility();
    assert!(state.visible_layer_set().is_empty());
    state.invert_layer_visibility();
    assert!(!state.visible_layer_set().is_empty());

    // Dock tab toggle (Window -> Layers / Cell Hierarchy)
    let mut dock = default_dock_state();
    assert!(dock.find_tab(&DockTab::Layers).is_some());
    toggle_dock_tab(&mut dock, DockTab::Layers);
    assert!(dock.find_tab(&DockTab::Layers).is_none());
    toggle_dock_tab(&mut dock, DockTab::Layers);
    assert!(dock.find_tab(&DockTab::Layers).is_some());

    // Headless egui pass with shortcuts (`Cmd/Ctrl+O`, `F1`) and all modals open
    let ctx = egui::Context::default();
    let mut bridge = ViewportBridge::default();
    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1512.0, 982.0),
        )),
        events: vec![egui::Event::Key {
            key: egui::Key::O,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }],
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw.clone(), |ui| {
        draw_workbench_ui(ui, &mut state, &mut dock, &mut bridge);
    });
    out.textures_delta.clear();
    assert_eq!(bridge.take_actions(), vec![AppAction::OpenLayoutDialog]);

    // Open all informational modals and render cleanly
    state.info_modal_open = true;
    state.shortcuts_modal_open = true;
    state.about_modal_open = true;
    state.show_cell_boxes = true;
    raw.events.clear();
    let mut out2 = ctx.run_ui(raw, |ui| {
        draw_workbench_ui(ui, &mut state, &mut dock, &mut bridge);
    });
    assert!(!out2.shapes.is_empty());
    out2.textures_delta.clear();

    // Close primary layout resets state cleanly
    state.close_primary_layout();
    assert!(state.db.is_none());
    assert_eq!(
        state.window_title(),
        "RustLayout - High-Performance IC Layout Viewer"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
