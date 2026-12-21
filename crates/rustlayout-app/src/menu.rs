// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Desktop CAD menu bar (`File`, `Edit`, `View`, `Layers`, `Tools`, `Diff`, `Window`, `Help`)
//! and companion informational modals (`Layout Info`, `Keyboard Shortcuts`, `About RustLayout`).

use egui::{Align2, Button, Color32, RichText, Ui, UiKind, Vec2};
use egui_dock::{DockState, NodeIndex};
use rustlayout_style::PdkPreset;

use crate::loader::LoadTarget;
use crate::panels::{DockTab, ViewportBridge, default_dock_state};
use crate::state::WorkbenchState;
use crate::theme::{SF_COPPER, SF_MINT, SF_PAPER, SF_SLATE};
use crate::tools::ActiveTool;

/// Host-level desktop actions queued by the menu bar, toolbar, or global shortcuts and executed
/// cleanly on the main event loop outside of `egui`'s immediate-mode pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    /// Open native OS file picker for a primary `.gds` / `.gds.gz` / `.oas` / `.rlay` layout.
    OpenLayoutDialog,
    /// Open native OS file picker for a secondary reference layout for real-time GPU XOR Diff.
    OpenDiffDialog,
    /// Open native OS file picker to load a KLayout `.lyp` layer properties file.
    LoadLypDialog,
    /// Open native OS save dialog to export the active layer styles to `.lyp` XML.
    SaveLypDialog,
    /// Open native OS file picker to attach a JSON cross-probe focus file (`--watch-focus`).
    WatchFocusDialog,
    /// Open native OS save dialog to export the current GPU viewport (or XOR Diff) as PNG.
    ExportPngDialog,
    /// Open native OS save dialog to write a zero-copy `.rlay` cache in the background.
    SaveRlayDialog,
    /// Create a new empty editable `.rlayout` document (native save dialog picks the path).
    NewRlayoutDialog,
    /// Save the editable document under a new `.rlayout` path.
    SaveRlayoutAsDialog,
    /// Export the editable document to deterministic `.gds`.
    ExportGdsDialog,
    /// Apply a `rustlayout.edit.v1` op batch (e.g. a reviewed `sdl sync --out-ops` ECO) to the
    /// editable document as one undoable edit.
    ApplyOpsDialog,
    /// Exit the desktop application cleanly.
    Quit,
}

/// Platform-appropriate primary command modifier label (`"Cmd"` on macOS, `"Ctrl"` elsewhere).
#[must_use]
pub const fn cmd_prefix() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        "Ctrl"
    }
}

fn cmd_shortcut(key: &str) -> String {
    format!("{}+{key}", cmd_prefix())
}

fn menu_item(ui: &mut Ui, label: &str, shortcut: &str, enabled: bool) -> bool {
    let mut btn = Button::new(label);
    if !shortcut.is_empty() {
        btn = btn.shortcut_text(shortcut);
    }
    let resp = ui.add_enabled(enabled, btn);
    if resp.clicked() {
        ui.close_kind(UiKind::Menu);
        true
    } else {
        false
    }
}

/// Toggles a side dock tab on or off, restoring it in its natural dock position when re-enabled.
pub fn toggle_dock_tab(dock_state: &mut DockState<DockTab>, tab: DockTab) {
    if tab == DockTab::Viewport {
        return;
    }
    if let Some(path) = dock_state.find_tab(&tab) {
        dock_state.remove_tab(path);
        return;
    }
    if let Some((vp_node, _)) = dock_state.find_main_surface_tab(&DockTab::Viewport) {
        let surface = dock_state.main_surface_mut();
        match tab {
            DockTab::Hierarchy | DockTab::Minimap => {
                surface.split_left(vp_node, 0.20, vec![tab]);
            }
            DockTab::Layers | DockTab::Inspector | DockTab::Parasitics | DockTab::Em => {
                surface.split_right(vp_node, 0.78, vec![tab]);
            }
            DockTab::Viewport => {}
        }
    } else {
        let surface = dock_state.main_surface_mut();
        surface.split_right(NodeIndex::root(), 0.75, vec![tab]);
    }
}

/// Renders the top desktop menu bar (`File`, `Edit`, `View`, `Layers`, `Tools`, `Diff`, `Window`, `Help`).
pub fn draw_menu_bar(
    ui: &mut Ui,
    state: &mut WorkbenchState,
    dock_state: &mut DockState<DockTab>,
    bridge: &mut ViewportBridge,
) {
    egui::MenuBar::new().ui(ui, |ui| {
        draw_file_menu(ui, state, bridge);
        draw_edit_menu(ui, state, bridge);
        draw_view_menu(ui, state, bridge);
        draw_layers_menu(ui, state, bridge);
        draw_tools_menu(ui, state);
        draw_diff_menu(ui, state, bridge);
        draw_window_menu(ui, state, dock_state);
        draw_help_menu(ui, state);

        // Right-aligned compact document & top-cell status badge
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if state.diff_enabled && state.diff_db.is_some() {
                ui.label(
                    RichText::new("[XOR DIFF]")
                        .monospace()
                        .strong()
                        .size(11.0)
                        .color(SF_COPPER),
                );
                ui.separator();
            }
            if let (Some(db), Some(top_id)) = (state.db.as_ref(), state.top_cell) {
                if let Some(cell) = db.cells.get(top_id.index()) {
                    ui.label(
                        RichText::new(format!("Top: {}", cell.name))
                            .monospace()
                            .size(11.0)
                            .color(SF_MINT),
                    );
                }
            }
            if let Some(name) = state
                .primary_path
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
            {
                ui.label(
                    RichText::new(name)
                        .monospace()
                        .size(11.0)
                        .color(if state.dark_theme {
                            SF_SLATE
                        } else {
                            Color32::from_rgb(0x45, 0x55, 0x65)
                        }),
                );
            }
        });
    });
}

fn draw_file_menu(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let has_db = state.db.is_some();
    let has_primary_path = state.primary_path.is_some();
    let watching_focus = state.focus_watcher.is_some();

    ui.menu_button("File", |ui| {
        ui.set_min_width(235.0);

        if menu_item(ui, "Open Layout...", &cmd_shortcut("O"), true) {
            bridge.push_action(AppAction::OpenLayoutDialog);
        }
        if menu_item(ui, "New Layout Document (.rlayout)...", "", true) {
            bridge.push_action(AppAction::NewRlayoutDialog);
        }
        let editing = state.editor.is_some();
        if menu_item(ui, "Save Layout (.rlayout)", &cmd_shortcut("S"), editing) {
            if state.editor.as_ref().is_some_and(|ed| ed.path().is_some()) {
                state.edit_save();
            } else {
                bridge.push_action(AppAction::SaveRlayoutAsDialog);
            }
        }
        if menu_item(ui, "Save Layout As...", &cmd_shortcut("Shift+S"), editing) {
            bridge.push_action(AppAction::SaveRlayoutAsDialog);
        }

        ui.menu_button("Open Recent", |ui| {
            ui.set_min_width(240.0);
            if state.recent_files.is_empty() {
                ui.add_enabled(false, Button::new("(No recent layouts)"));
            } else {
                let mut open_path = None;
                for path in &state.recent_files {
                    let label = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map_or_else(|| path.display().to_string(), str::to_owned);
                    let resp = ui.button(label).on_hover_text(path.display().to_string());
                    if resp.clicked() {
                        open_path = Some(path.clone());
                        ui.close_kind(UiKind::Menu);
                    }
                }
                if let Some(p) = open_path {
                    state.open_file_async(p, LoadTarget::Primary);
                }
                ui.separator();
                if menu_item(ui, "Clear Recent", "", true) {
                    state.clear_recent_files();
                }
            }
        });

        if menu_item(ui, "Reload Layout", &cmd_shortcut("R"), has_primary_path) {
            state.reload_primary_layout();
        }
        if menu_item(ui, "Close Layout", &cmd_shortcut("W"), has_db) {
            state.close_primary_layout();
        }

        ui.separator();

        if menu_item(
            ui,
            "Load Layer Properties (.lyp)...",
            &cmd_shortcut("Shift+L"),
            true,
        ) {
            bridge.push_action(AppAction::LoadLypDialog);
        }
        if menu_item(ui, "Save Layer Properties (.lyp)...", "", true) {
            bridge.push_action(AppAction::SaveLypDialog);
        }

        ui.separator();

        if menu_item(
            ui,
            "Open XOR Diff Reference...",
            &cmd_shortcut("Shift+D"),
            true,
        ) {
            bridge.push_action(AppAction::OpenDiffDialog);
        }
        if menu_item(ui, "Watch Cross-Probe Focus JSON...", "", true) {
            bridge.push_action(AppAction::WatchFocusDialog);
        }
        if watching_focus && menu_item(ui, "Stop Watching Focus File", "", true) {
            state.set_focus_watch_path(None);
        }

        ui.separator();

        ui.menu_button("Export", |ui| {
            ui.set_min_width(220.0);
            if menu_item(ui, "Viewport Image (.png)...", &cmd_shortcut("E"), has_db) {
                bridge.push_action(AppAction::ExportPngDialog);
            }
            if menu_item(ui, "Zero-Copy Cache (.rlay)...", "", has_db) {
                bridge.push_action(AppAction::SaveRlayDialog);
            }
            if menu_item(
                ui,
                "Deterministic GDSII (.gds)...",
                &cmd_shortcut("Shift+G"),
                state.editor.is_some(),
            ) {
                bridge.push_action(AppAction::ExportGdsDialog);
            }
        });

        ui.separator();

        if menu_item(
            ui,
            "Layout Info / Statistics...",
            &cmd_shortcut("I"),
            has_db,
        ) {
            state.info_modal_open = true;
        }

        ui.separator();

        if menu_item(ui, "Quit RustLayout", &cmd_shortcut("Q"), true) {
            bridge.push_action(AppAction::Quit);
        }
    });
}

fn draw_edit_menu(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let has_sel = !state.selection.is_empty();
    let has_rulers = !state.rulers.is_empty() || state.active_ruler_start.is_some();
    let has_cross_probe = !state.cross_probe_highlights.is_empty();

    let editing = state.editor.is_some();
    let (can_undo, can_redo, has_edit_sel) =
        state.editor.as_ref().map_or((false, false, false), |ed| {
            (
                ed.session().undo_depth() > 0,
                ed.session().redo_depth() > 0,
                !ed.selection().is_empty(),
            )
        });
    ui.menu_button("Edit", |ui| {
        ui.set_min_width(215.0);

        if menu_item(ui, "Undo", &cmd_shortcut("Z"), can_undo) {
            state.edit_undo();
        }
        if menu_item(ui, "Redo", &cmd_shortcut("Shift+Z"), can_redo) {
            state.edit_redo();
        }
        if menu_item(ui, "Delete", "Del", has_edit_sel) {
            state.edit_delete();
        }
        if menu_item(ui, "Mirror Vertically (about X)", "X", has_edit_sel) {
            state.edit_mirror(rustlayout_edit::MirrorAxis::X);
        }
        if menu_item(ui, "Mirror Horizontally (about Y)", "Shift+X", has_edit_sel) {
            state.edit_mirror(rustlayout_edit::MirrorAxis::Y);
        }
        if menu_item(ui, "Rotate 90\u{b0}", "O", has_edit_sel) {
            state.edit_rotate(90);
        }
        if menu_item(ui, "Apply Op Batch\u{2026}", "", editing) {
            bridge.push_action(AppAction::ApplyOpsDialog);
        }
        if editing {
            ui.separator();
        }

        if menu_item(ui, "Select Shapes Mode", "S", true) {
            state.tool = ActiveTool::Select;
            state.active_ruler_start = None;
        }
        if menu_item(ui, "Zoom to Selection", "", has_sel) {
            state.zoom_to_selection();
        }
        if menu_item(ui, "Clear Selection", "", has_sel) {
            state.selection.clear();
            state.status_message = "Cleared selection".to_owned();
        }

        ui.separator();

        if menu_item(ui, "Clear All Rulers", "Shift+K", has_rulers) {
            state.rulers.clear();
            state.active_ruler_start = None;
            state.status_message = "Cleared all rulers".to_owned();
        }
        if menu_item(ui, "Clear Cross-Probe Highlights", "", has_cross_probe) {
            state.cross_probe_highlights.clear();
            state.status_message = "Cleared cross-probe highlights".to_owned();
        }
        if menu_item(ui, "Focus Schematic", "", has_sel && state.db.is_some()) {
            // Publishes `rusteda.focus.v1` (origin `rustlayout`); the banner reports the outcome.
            let _ = state.focus_schematic_from_selection();
        }

        ui.separator();

        if menu_item(
            ui,
            "Add Bookmark Here",
            &cmd_shortcut("B"),
            state.db.is_some(),
        ) {
            state.add_quick_bookmark();
        }
        if menu_item(ui, "Go To Coordinate...", "G", true) {
            state.goto_open = true;
        }
        if menu_item(ui, "Command Palette...", &cmd_shortcut("K"), true) {
            state.command_palette_open = true;
        }
    });
}

fn draw_view_menu(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    ui.menu_button("View", |ui| {
        ui.set_min_width(225.0);

        if menu_item(ui, "Zoom Fit", "F", state.db.is_some()) {
            state.zoom_fit();
        }
        if menu_item(ui, "Zoom In", &cmd_shortcut("+"), state.db.is_some()) {
            state.zoom_in();
        }
        if menu_item(ui, "Zoom Out", &cmd_shortcut("-"), state.db.is_some()) {
            state.zoom_out();
        }

        ui.separator();

        if menu_item(ui, "History Back", "[", true) {
            if let Some((cx, cy, dpp)) = state.history.back() {
                state.target_camera.center_x = cx;
                state.target_camera.center_y = cy;
                state.target_camera.dbu_per_pixel = dpp;
                state.viewport_dirty = true;
            }
        }
        if menu_item(ui, "History Forward", "]", true) {
            if let Some((cx, cy, dpp)) = state.history.forward() {
                state.target_camera.center_x = cx;
                state.target_camera.center_y = cy;
                state.target_camera.dbu_per_pixel = dpp;
                state.viewport_dirty = true;
            }
        }

        ui.separator();

        ui.menu_button("Hierarchy Depth", |ui| {
            ui.set_min_width(175.0);
            let depths: [(&str, usize); 6] = [
                ("Full Hierarchy (*)", usize::MAX),
                ("Top Cell Only (0)", 0),
                ("Level 1 (1)", 1),
                ("Level 2 (2)", 2),
                ("Level 3 (3)", 3),
                ("Level 4 (4)", 4),
            ];
            for (label, d) in depths {
                if ui.radio(state.max_depth == d, label).clicked() {
                    state.max_depth = d;
                    state.viewport_dirty = true;
                    state.minimap_dirty = true;
                    ui.close_kind(UiKind::Menu);
                }
            }
            ui.separator();
            if menu_item(ui, "Increase Depth (+1)", "", state.max_depth != usize::MAX) {
                state.max_depth = state.max_depth.saturating_add(1);
                state.viewport_dirty = true;
                state.minimap_dirty = true;
            }
            if menu_item(ui, "Decrease Depth (-1)", "", state.max_depth > 0) {
                state.max_depth = if state.max_depth == usize::MAX {
                    4
                } else {
                    state.max_depth.saturating_sub(1)
                };
                state.viewport_dirty = true;
                state.minimap_dirty = true;
            }
        });

        ui.separator();

        ui.checkbox(&mut state.show_grid, "Coordinate Grid");
        ui.checkbox(&mut state.show_hud, "Telemetry HUD (H)");
        if ui
            .checkbox(&mut state.draw_stipples, "32x32 Stipple Fills")
            .changed()
        {
            state.viewport_dirty = true;
            state.minimap_dirty = true;
        }
        if ui
            .checkbox(&mut state.draw_borders, "1px Shape Borders")
            .changed()
        {
            state.viewport_dirty = true;
            state.minimap_dirty = true;
        }
        ui.checkbox(&mut state.show_cell_boxes, "Cell Instance Boxes");

        ui.separator();

        ui.menu_button("HLOD Motion Quality", |ui| {
            ui.set_min_width(185.0);
            for (label, val) in [
                ("Exact (0.0 px)", 0.0_f64),
                ("Fine (1.0 px)", 1.0),
                ("Balanced (2.0 px)", 2.0),
                ("Ultra-Fast (4.0 px)", 4.0),
            ] {
                let selected = (state.lod_px - val).abs() < 0.05;
                if ui.radio(selected, label).clicked() {
                    state.lod_px = val;
                    state.viewport_dirty = true;
                    ui.close_kind(UiKind::Menu);
                }
            }
        });

        ui.menu_button("Theme", |ui| {
            ui.set_min_width(170.0);
            if ui.radio(state.dark_theme, "Signal Forge Dark").clicked() {
                if !state.dark_theme {
                    state.use_dark_theme();
                    bridge.theme_changed = true;
                }
                ui.close_kind(UiKind::Menu);
            }
            if ui.radio(!state.dark_theme, "Signal Forge Light").clicked() {
                if state.dark_theme {
                    state.use_light_theme();
                    bridge.theme_changed = true;
                }
                ui.close_kind(UiKind::Menu);
            }
        });
    });
}

fn draw_layers_menu(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    ui.menu_button("Layers", |ui| {
        ui.set_min_width(220.0);

        if menu_item(ui, "Show All Layers", "", !state.styles.layers.is_empty()) {
            state.set_all_layers_visible(true);
        }
        if menu_item(ui, "Hide All Layers", "", !state.styles.layers.is_empty()) {
            state.set_all_layers_visible(false);
        }
        if menu_item(
            ui,
            "Invert Layer Visibility",
            "",
            !state.styles.layers.is_empty(),
        ) {
            state.invert_layer_visibility();
        }
        if menu_item(ui, "Exit Solo Mode", "", state.solo_layer.is_some()) {
            state.exit_solo_layer();
        }

        ui.separator();

        ui.menu_button("PDK Preset", |ui| {
            ui.set_min_width(160.0);
            for (preset, name) in [
                (PdkPreset::Auto, "Auto"),
                (PdkPreset::Sky130A, "SKY130A"),
                (PdkPreset::IhpSg13g2, "IHP SG13G2"),
                (PdkPreset::Gf180McuD, "GF180MCU D"),
                (PdkPreset::Canonical, "Canonical"),
            ] {
                if ui.radio(state.preset == preset, name).clicked() {
                    state.apply_preset(preset);
                    ui.close_kind(UiKind::Menu);
                }
            }
        });

        ui.separator();

        if menu_item(
            ui,
            "Load Layer Properties (.lyp)...",
            &cmd_shortcut("Shift+L"),
            true,
        ) {
            bridge.push_action(AppAction::LoadLypDialog);
        }
        if menu_item(ui, "Save Layer Properties (.lyp)...", "", true) {
            bridge.push_action(AppAction::SaveLypDialog);
        }
    });
}

fn draw_tools_menu(ui: &mut Ui, state: &mut WorkbenchState) {
    ui.menu_button("Tools", |ui| {
        ui.set_min_width(205.0);

        for (tool, label, key) in [
            (ActiveTool::Navigate, "Navigate / Pan", "Esc"),
            (ActiveTool::Select, "Select Shapes", "S"),
            (ActiveTool::Ruler, "Magnetic Ruler", "R"),
            (ActiveTool::ZoomBox, "Zoom Box", "Z"),
        ] {
            let text = format!("{label}  ({key})");
            if ui.radio(state.tool == tool, text).clicked() {
                state.tool = tool;
                state.active_ruler_start = None;
                ui.close_kind(UiKind::Menu);
            }
        }
        if state.editor.is_some() {
            ui.separator();
            for (tool, label, key) in [
                (ActiveTool::DrawRect, "Draw Rectangle", "B"),
                (ActiveTool::DrawPath, "Draw Path", "P"),
                (ActiveTool::PlacePin, "Place Pin", "N"),
                (ActiveTool::Move, "Move", "V"),
                (ActiveTool::Stretch, "Stretch Edge", "T"),
                (ActiveTool::AddEmPort, "Add EM Port", "EM dock"),
            ] {
                let text = format!("{label}  ({key})");
                if ui.radio(state.tool == tool, text).clicked() {
                    state.tool = tool;
                    state.active_ruler_start = None;
                    state.edit_path_points.clear();
                    state.edit_drag_start = None;
                    ui.close_kind(UiKind::Menu);
                }
            }
        }

        ui.separator();

        if menu_item(
            ui,
            "Clear All Rulers",
            "Shift+K",
            !state.rulers.is_empty() || state.active_ruler_start.is_some(),
        ) {
            state.rulers.clear();
            state.active_ruler_start = None;
        }
    });
}

fn draw_diff_menu(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let has_diff = state.diff_db.is_some();
    let has_both = state.db.is_some() && has_diff;
    let has_tiles = !state.diff_tiles.is_empty();

    ui.menu_button("Diff", |ui| {
        ui.set_min_width(235.0);

        if menu_item(
            ui,
            "Open Reference Layout...",
            &cmd_shortcut("Shift+D"),
            true,
        ) {
            bridge.push_action(AppAction::OpenDiffDialog);
        }

        ui.add_enabled_ui(has_diff, |ui| {
            if ui
                .checkbox(&mut state.diff_enabled, "Enable GPU XOR Diff (D)")
                .changed()
            {
                state.viewport_dirty = true;
                state.window_title_dirty = true;
            }
        });

        ui.separator();

        if menu_item(ui, "Recompute Diff Tiles", "", has_both) {
            state.recompute_diff_tiles();
            state.status_message = format!("Found {} differing XOR tiles", state.diff_tiles.len());
        }
        if menu_item(ui, "Next Diff Tile", "", has_tiles) {
            state.jump_next_diff_tile();
        }
        if menu_item(ui, "Previous Diff Tile", "", has_tiles) {
            state.jump_prev_diff_tile();
        }

        ui.separator();

        if menu_item(ui, "Close Diff Reference", "", has_diff) {
            state.close_diff_layout();
        }
    });
}

fn draw_window_menu(ui: &mut Ui, state: &mut WorkbenchState, dock_state: &mut DockState<DockTab>) {
    ui.menu_button("Window", |ui| {
        ui.set_min_width(205.0);

        for (tab, label) in [
            (DockTab::Hierarchy, "Cell Hierarchy"),
            (DockTab::Layers, "Layers"),
            (DockTab::Inspector, "Inspector"),
            (DockTab::Parasitics, "Parasitics (RustRCX)"),
            (DockTab::Em, "EM (RustEMS)"),
            (DockTab::Minimap, "Minimap"),
        ] {
            let mut shown = dock_state.find_tab(&tab).is_some();
            if ui.checkbox(&mut shown, label).changed() {
                toggle_dock_tab(dock_state, tab);
            }
        }

        ui.separator();

        ui.checkbox(&mut state.show_toolbar, "Show CAD Toolbar");

        ui.separator();

        if menu_item(ui, "Reset Panel Layout", "", true) {
            *dock_state = default_dock_state();
            state.show_toolbar = true;
            state.status_message = "Reset panel layout to defaults".to_owned();
        }
    });
}

fn draw_help_menu(ui: &mut Ui, state: &mut WorkbenchState) {
    ui.menu_button("Help", |ui| {
        ui.set_min_width(205.0);

        if menu_item(ui, "Keyboard Shortcuts...", "F1", true) {
            state.shortcuts_modal_open = true;
        }
        ui.separator();
        if menu_item(ui, "About RustLayout...", "", true) {
            state.about_modal_open = true;
        }
    });
}

/// Renders the `File -> Layout Info / Statistics...` modal window.
pub fn draw_info_modal(ctx: &egui::Context, state: &mut WorkbenchState) {
    if !state.info_modal_open {
        return;
    }
    let mut open = true;
    egui::Window::new("Layout Information & Statistics")
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_size(Vec2::new(470.0, 380.0))
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            let Some(db) = state.db.as_ref() else {
                ui.label(RichText::new("No layout loaded.").color(SF_SLATE));
                return;
            };
            let um = db.units.micrometers_per_dbu();
            let total_rects = db.total_rects();
            let total_bvh = db.total_bvh_nodes();
            let mut total_polys = 0usize;
            let mut total_paths = 0usize;
            let mut total_texts = 0usize;
            let mut total_srefs = 0usize;
            let mut total_arefs = 0usize;
            for c in &db.cells {
                total_srefs += c.srefs.len();
                total_arefs += c.arefs.len();
                for b in &c.layers {
                    total_polys += b.polys.len();
                    total_paths += b.paths.len();
                    total_texts += b.texts.len();
                }
            }

            egui::Grid::new("layout-info-grid")
                .num_columns(2)
                .striped(true)
                .spacing(Vec2::new(14.0, 5.0))
                .show(ui, |ui| {
                    ui.label(RichText::new("File").strong());
                    ui.label(
                        RichText::new(
                            state
                                .primary_path
                                .as_deref()
                                .map_or_else(|| "<in-memory>".to_owned(), |p| p.display().to_string()),
                        )
                        .monospace()
                        .size(11.0),
                    );
                    ui.end_row();

                    ui.label(RichText::new("Library").strong());
                    ui.label(RichText::new(&db.lib_name).monospace());
                    ui.end_row();

                    ui.label(RichText::new("Units (DBU)").strong());
                    ui.label(
                        RichText::new(format!(
                            "{um:.6} um/DBU ({:.3} nm/DBU)",
                            um * 1000.0
                        ))
                        .monospace(),
                    );
                    ui.end_row();

                    if let Some(top_id) = state.top_cell {
                        if let Some(cell) = db.cells.get(top_id.index()) {
                            ui.label(RichText::new("Active Top Cell").strong());
                            ui.label(RichText::new(&cell.name).monospace().color(SF_COPPER));
                            ui.end_row();

                            if !cell.bbox.is_empty() {
                                let w_um = (cell.bbox.width() as f64) * um;
                                let h_um = (cell.bbox.height() as f64) * um;
                                ui.label(RichText::new("Top Bounding Box").strong());
                                ui.label(
                                    RichText::new(format!(
                                        "{w_um:.3} x {h_um:.3} um  [{}, {}, {}, {} DBU]",
                                        cell.bbox.min_x,
                                        cell.bbox.min_y,
                                        cell.bbox.max_x,
                                        cell.bbox.max_y,
                                    ))
                                    .monospace()
                                    .size(11.0),
                                );
                                ui.end_row();
                            }
                        }
                    }

                    ui.label(RichText::new("Cells / Instances").strong());
                    ui.label(
                        RichText::new(format!(
                            "{} cells | {} SREFs | {} AREFs",
                            db.cells.len(),
                            total_srefs,
                            total_arefs
                        ))
                        .monospace(),
                    );
                    ui.end_row();

                    ui.label(RichText::new("Geometry").strong());
                    ui.label(
                        RichText::new(format!(
                            "{total_rects} rects | {total_polys} polys | {total_paths} paths | {total_texts} texts"
                        ))
                        .monospace(),
                    );
                    ui.end_row();

                    ui.label(RichText::new("Spatial Index").strong());
                    ui.label(
                        RichText::new(format!(
                            "{total_bvh} 4-wide BVH nodes | {} layers",
                            db.layers.len()
                        ))
                        .monospace(),
                    );
                    ui.end_row();

                    ui.label(RichText::new("GPU Backend").strong());
                    ui.label(RichText::new(&state.gpu_info).monospace().color(SF_MINT));
                    ui.end_row();
                });

            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Close").clicked() {
                    state.info_modal_open = false;
                }
            });
        });
    if !open {
        state.info_modal_open = false;
    }
}

/// Renders the `Help -> Keyboard Shortcuts...` modal window.
pub fn draw_shortcuts_modal(ctx: &egui::Context, state: &mut WorkbenchState) {
    if !state.shortcuts_modal_open {
        return;
    }
    let mut open = true;
    let c = cmd_prefix();
    egui::Window::new("Keyboard Shortcuts & Mouse Controls")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            let rows = [
                (format!("{c}+O"), "Open layout (.gds, .gds.gz, .oas, .rlay)"),
                (format!("{c}+Shift+D"), "Open XOR Diff reference layout"),
                (format!("{c}+Shift+L"), "Load KLayout .lyp layer properties"),
                (format!("{c}+R / {c}+W"), "Reload / Close active layout"),
                (format!("{c}+E"), "Export current viewport as PNG"),
                (format!("{c}+I"), "Show layout info & statistics"),
                (format!("{c}+K"), "Open Command Palette"),
                (format!("{c}+B"), "Save current view as bookmark"),
                (format!("{c}+Q"), "Quit RustLayout"),
                ("F / F2".to_owned(), "Zoom Fit to active top cell"),
                (format!("{c}++ / {c}+-"), "Zoom In / Zoom Out"),
                ("[ / ]".to_owned(), "View history Back / Forward"),
                ("G".to_owned(), "Go To exact (X, Y) coordinate in um"),
                (
                    "Esc / S / R / Z".to_owned(),
                    "Tools: Pan / Select / Magnetic Ruler / ZoomBox",
                ),
                ("Shift+K".to_owned(), "Clear all rulers"),
                (
                    "0..9 / *".to_owned(),
                    "Set hierarchy depth (0=Top .. *=Full)",
                ),
                ("H / D".to_owned(), "Toggle Telemetry HUD / GPU XOR Diff"),
                (
                    "Left/Mid/Right Drag".to_owned(),
                    "Pan viewport (Shift+Drag = Zoom Box)",
                ),
                (
                    "Scroll / Trackpad Pinch".to_owned(),
                    "Zoom smoothly around cursor",
                ),
            ];
            egui::Grid::new("shortcuts-grid")
                .num_columns(2)
                .striped(true)
                .spacing(Vec2::new(18.0, 4.0))
                .show(ui, |ui| {
                    for (keys, desc) in rows {
                        ui.label(RichText::new(keys).monospace().strong().color(SF_COPPER));
                        ui.label(desc);
                        ui.end_row();
                    }
                });
            ui.separator();
            if ui.button("Close").clicked() {
                state.shortcuts_modal_open = false;
            }
        });
    if !open {
        state.shortcuts_modal_open = false;
    }
}

/// Renders the `Help -> About RustLayout...` modal window.
pub fn draw_about_modal(ctx: &egui::Context, state: &mut WorkbenchState) {
    if !state.about_modal_open {
        return;
    }
    let mut open = true;
    egui::Window::new("About RustLayout")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(
                RichText::new(format!("RustLayout v{}", env!("CARGO_PKG_VERSION")))
                    .strong()
                    .size(16.0)
                    .color(SF_COPPER),
            );
            ui.label(
                RichText::new("Pure-Rust, GPU-Accelerated GB-Scale IC Layout Viewer").color(
                    if state.dark_theme {
                        SF_PAPER
                    } else {
                        Color32::DARK_GRAY
                    },
                ),
            );
            ui.add_space(6.0);
            ui.label("Supported formats: GDSII (.gds), gzipped GDSII (.gds.gz),");
            ui.label("SEMI P39 OASIS (.oas), Zero-Copy Cache (.rlay), KLayout (.lyp).");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Active GPU:").strong());
                ui.label(RichText::new(&state.gpu_info).monospace().color(SF_MINT));
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("License:").strong());
                ui.label("Apache-2.0 | RustEDA Workspace");
            });
            ui.separator();
            if ui.button("Close").clicked() {
                state.about_modal_open = false;
            }
        });
    if !open {
        state.about_modal_open = false;
    }
}
