// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `egui_dock` Signal Forge v2 workbench panels, CAD overlays, and KLayout keyboard shortcuts.

use std::path::PathBuf;

use egui::{
    Align2, Color32, FontId, Key, Modifiers, Pos2, Rect, RichText, Sense, Stroke, TextureId, Ui,
    Vec2,
};
use egui_dock::{DockArea, DockState, NodeIndex, TabViewer};
use egui_extras::{Column, TableBuilder};
use rustlayout_core::{CameraState, PointI64, RectI64};
use rustlayout_db::PickShapeKind;
use rustlayout_render::paint_overlays;
use rustlayout_style::{PdkPreset, Rgba8};
use rustrcx_formats::spice::ExtractionMode;
use rustrcx_profile::Corner;
use rustrcx_solver::SolverEngine;

use crate::menu::{
    AppAction, cmd_prefix, draw_about_modal, draw_info_modal, draw_menu_bar, draw_shortcuts_modal,
};
use crate::state::WorkbenchState;
use crate::theme::{
    SF_AMBER, SF_BORDER, SF_COPPER, SF_INK, SF_MINT, SF_PAPER, SF_SLATE, dock_style,
};
use crate::tools::{ActiveTool, Bookmark, SnapKind};

/// Dockable panel tabs in the RustLayout workbench.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockTab {
    /// Central zero-copy GPU IC layout viewport.
    Viewport,
    /// Virtualized Layer Properties panel (`.lyp` colors, stipples, solo, Z-order).
    Layers,
    /// Virtualized 100k+ Cell Hierarchy browser.
    Hierarchy,
    /// Selected shape properties, rulers, bookmarks, and XOR diff jump-list.
    Inspector,
    /// Interactive `RustRCX` parasitic extraction & coupling hotspot explorer.
    Parasitics,
    /// EM (`RustEMS`) regions, ports, asynchronous solves, and current-density frames.
    Em,
    /// Bird's-eye top-cell thumbnail navigator.
    Minimap,
}

/// Creates the default docked layout: Left (Hierarchy + Minimap), Center (Viewport), Right (Layers + Inspector/Parasitics).
#[must_use]
pub fn default_dock_state() -> DockState<DockTab> {
    let mut dock = DockState::new(vec![DockTab::Viewport]);
    let surface = dock.main_surface_mut();
    let [center, left] = surface.split_left(NodeIndex::root(), 0.19, vec![DockTab::Hierarchy]);
    let [_hier, _mini] = surface.split_below(left, 0.70, vec![DockTab::Minimap]);
    let [_center, right] = surface.split_right(center, 0.77, vec![DockTab::Layers]);
    let [_layers, _insp] = surface.split_below(
        right,
        0.60,
        vec![DockTab::Inspector, DockTab::Parasitics, DockTab::Em],
    );
    dock
}

/// Per-frame GPU texture handles & requested viewport size exchanged between `panels` and `runner`.
#[derive(Debug, Default)]
pub struct ViewportBridge {
    /// Registered `egui::TextureId` for the main offscreen GPU layout texture (`Rgba8Unorm`).
    pub viewport_tex_id: Option<TextureId>,
    /// Physical pixel size of the currently rendered viewport texture.
    pub viewport_tex_size: [u32; 2],
    /// Camera used for the currently rendered viewport texture.
    pub viewport_camera: Option<CameraState>,
    /// Desired physical pixel size requested by the central viewport widget this frame.
    pub desired_viewport_px: [u32; 2],
    /// Registered `egui::TextureId` for the `256x256` minimap thumbnail.
    pub minimap_tex_id: Option<TextureId>,
    /// Path input buffer for loading a `.lyp` file.
    pub lyp_input: String,
    /// Theme toggle flag noticed by runner.
    pub theme_changed: bool,
    /// Cursor position inside viewport (physical pixels) for trackpad pinch gestures.
    pub last_viewport_cursor_px: Option<(f64, f64)>,
    /// Queued host-level desktop actions (native file dialogs, export, quit) drained by `runner`.
    pub pending_actions: Vec<AppAction>,
}

impl ViewportBridge {
    /// Enqueues a host-level desktop action to execute cleanly outside `egui`'s render pass.
    pub fn push_action(&mut self, action: AppAction) {
        self.pending_actions.push(action);
    }

    /// Drains all queued host-level desktop actions in FIFO order.
    pub fn take_actions(&mut self) -> Vec<AppAction> {
        std::mem::take(&mut self.pending_actions)
    }
}

/// Renders the entire RustLayout workbench UI inside `egui`'s root `Ui` (`egui 0.37` `run_ui`).
pub fn draw_workbench_ui(
    ui: &mut Ui,
    state: &mut WorkbenchState,
    dock_state: &mut DockState<DockTab>,
    bridge: &mut ViewportBridge,
) {
    handle_global_shortcuts(ui, state, bridge);
    // Background EM job: poll every frame (the EM tab may be hidden) and keep repainting.
    if state.em_poll() || state.em.is_running() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
    }

    // Top desktop Menu Bar (`File | Edit | View | Layers | Tools | Diff | Window | Help`)
    egui::Panel::top("rustlayout-menubar")
        .exact_size(25.0)
        .show(ui, |ui| {
            draw_menu_bar(ui, state, dock_state, bridge);
        });

    // Optional quick-access CAD toolbar
    if state.show_toolbar {
        egui::Panel::top("rustlayout-toolbar")
            .exact_size(32.0)
            .show(ui, |ui| {
                draw_toolbar(ui, state, bridge);
            });
    }

    // Bottom status & coordinate bar
    egui::Panel::bottom("rustlayout-statusbar")
        .exact_size(24.0)
        .show(ui, |ui| {
            draw_status_bar(ui, state);
        });

    // Main docked workbench area
    let dstyle = dock_style(ui.style(), state.dark_theme);
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(if state.dark_theme {
            SF_INK
        } else {
            ui.visuals().panel_fill
        }))
        .show(ui, |ui| {
            let mut viewer = WorkbenchTabViewer { state, bridge };
            DockArea::new(dock_state)
                .style(dstyle)
                .show_close_buttons(true)
                .show_inside(ui, &mut viewer);
        });

    // Floating modals: Command Palette, Go To, Layout Info, Shortcuts, About
    draw_command_palette(ui.ctx(), state, dock_state, bridge);
    draw_goto_modal(ui.ctx(), state);
    draw_info_modal(ui.ctx(), state);
    draw_shortcuts_modal(ui.ctx(), state);
    draw_about_modal(ui.ctx(), state);
}

fn draw_toolbar(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    ui.horizontal_centered(|ui| {
        if ui
            .button("Open...")
            .on_hover_text(format!("Open layout ({}+O)", cmd_prefix()))
            .clicked()
        {
            bridge.push_action(AppAction::OpenLayoutDialog);
        }
        ui.separator();

        for (tool, label, tip) in [
            (ActiveTool::Navigate, "Pan", "Navigate / Pan (Esc)"),
            (ActiveTool::Select, "Select", "Click/Box Select (S)"),
            (ActiveTool::Ruler, "Ruler", "Magnetic Ruler (R)"),
            (ActiveTool::ZoomBox, "ZoomBox", "Drag Zoom Box (Z)"),
        ] {
            let active = state.tool == tool;
            if ui
                .selectable_label(active, label)
                .on_hover_text(tip)
                .clicked()
            {
                state.tool = tool;
                state.active_ruler_start = None;
            }
        }
        ui.separator();

        if state.editor.is_some() {
            draw_edit_toolbar(ui, state);
            ui.separator();
        }

        if ui
            .button("Fit [F]")
            .on_hover_text("Zoom to full top cell (F / F2)")
            .clicked()
        {
            state.zoom_fit();
        }
        if ui
            .button("<")
            .on_hover_text("View history back ([)")
            .clicked()
        {
            if let Some((cx, cy, dpp)) = state.history.back() {
                state.target_camera.center_x = cx;
                state.target_camera.center_y = cy;
                state.target_camera.dbu_per_pixel = dpp;
                state.viewport_dirty = true;
            }
        }
        if ui
            .button(">")
            .on_hover_text("View history forward (])")
            .clicked()
        {
            if let Some((cx, cy, dpp)) = state.history.forward() {
                state.target_camera.center_x = cx;
                state.target_camera.center_y = cy;
                state.target_camera.dbu_per_pixel = dpp;
                state.viewport_dirty = true;
            }
        }
        ui.separator();

        // Hierarchy quick depth buttons
        let full = state.max_depth == usize::MAX;
        if ui
            .selectable_label(full, "Full [*]")
            .on_hover_text("Show full hierarchy (*)")
            .clicked()
        {
            state.max_depth = usize::MAX;
            state.viewport_dirty = true;
            state.minimap_dirty = true;
        }
        if ui
            .selectable_label(state.max_depth == 0, "Top [0]")
            .on_hover_text("Show top cell only (0)")
            .clicked()
        {
            state.max_depth = 0;
            state.viewport_dirty = true;
            state.minimap_dirty = true;
        }
        ui.separator();

        ui.toggle_value(&mut state.show_grid, "Grid");
        ui.toggle_value(&mut state.show_hud, "HUD");
        if ui
            .toggle_value(&mut state.draw_stipples, "Stipple")
            .changed()
        {
            state.viewport_dirty = true;
        }
        if ui.toggle_value(&mut state.draw_borders, "Border").changed() {
            state.viewport_dirty = true;
        }
        if state.diff_db.is_some() {
            if ui
                .toggle_value(&mut state.diff_enabled, "XOR Diff [D]")
                .changed()
            {
                state.viewport_dirty = true;
                state.window_title_dirty = true;
            }
        }
        ui.separator();

        if ui.button("Go To [G]").clicked() {
            state.goto_open = true;
        }
        if ui.button(format!("Cmd [{}+K]", cmd_prefix())).clicked() {
            state.command_palette_open = true;
        }
        if !state.rulers.is_empty() && ui.button("Clear Rulers").clicked() {
            state.rulers.clear();
            state.active_ruler_start = None;
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let theme_lbl = if state.dark_theme { "Light" } else { "Dark" };
            if ui.button(theme_lbl).clicked() {
                state.toggle_theme();
                bridge.theme_changed = true;
            }
        });
    });
}

fn draw_status_bar(ui: &mut Ui, state: &WorkbenchState) {
    ui.horizontal_centered(|ui| {
        if state.is_loading {
            ui.spinner();
        }
        if let Some(banner) = &state.eco_banner {
            ui.label(
                RichText::new(format!("\u{26a0} {banner}"))
                    .size(11.5)
                    .strong()
                    .color(SF_AMBER),
            );
            ui.separator();
        }
        ui.label(
            RichText::new(&state.status_message)
                .size(11.5)
                .color(SF_SLATE),
        );

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let um_per_dbu = state.um_per_dbu();
            if let Some(pt) = state.cursor_world {
                let x_um = (pt.x as f64) * um_per_dbu;
                let y_um = (pt.y as f64) * um_per_dbu;
                ui.label(
                    RichText::new(format!(
                        "({x_um:.3}, {y_um:.3}) um  [{} , {} DBU]",
                        pt.x, pt.y
                    ))
                    .monospace()
                    .size(11.5)
                    .color(SF_PAPER),
                );
                ui.separator();
            }
            let scale_nm = state.camera.dbu_per_pixel * um_per_dbu * 1000.0;
            let scale_str = if scale_nm >= 1000.0 {
                format!("{:.2} um/px", scale_nm / 1000.0)
            } else {
                format!("{scale_nm:.1} nm/px")
            };
            ui.label(
                RichText::new(scale_str)
                    .monospace()
                    .size(11.5)
                    .color(SF_MINT),
            );
        });
    });
}

fn draw_edit_toolbar(ui: &mut Ui, state: &mut WorkbenchState) {
    for (tool, label, tip) in [
        (
            ActiveTool::DrawRect,
            "Rect",
            "Draw rectangle on the active layer (B)",
        ),
        (
            ActiveTool::DrawPath,
            "Path",
            "Draw path: click vertices, double-click / Enter to finish (P)",
        ),
        (
            ActiveTool::PlacePin,
            "Pin",
            "Place pin rectangle + label (N)",
        ),
        (
            ActiveTool::Move,
            "Move",
            "Click to select, drag to move (V)",
        ),
        (ActiveTool::Stretch, "Stretch", "Drag the nearest edge (T)"),
        (
            ActiveTool::AddEmPort,
            "EM Port",
            "Click a conductor edge to add a snapped EM port",
        ),
    ] {
        if ui
            .selectable_label(state.tool == tool, label)
            .on_hover_text(tip)
            .clicked()
        {
            state.tool = tool;
            state.active_ruler_start = None;
            state.edit_path_points.clear();
            state.edit_drag_start = None;
        }
    }
    let undo_tip = format!("Undo ({}+Z)", cmd_prefix());
    let redo_tip = format!("Redo ({}+Shift+Z)", cmd_prefix());
    let (can_undo, can_redo) = state.editor.as_ref().map_or((false, false), |ed| {
        (ed.session().undo_depth() > 0, ed.session().redo_depth() > 0)
    });
    if ui
        .add_enabled(can_undo, egui::Button::new("Undo"))
        .on_hover_text(undo_tip)
        .clicked()
    {
        state.edit_undo();
    }
    if ui
        .add_enabled(can_redo, egui::Button::new("Redo"))
        .on_hover_text(redo_tip)
        .clicked()
    {
        state.edit_redo();
    }
    if let Some(ed) = state.editor.as_mut() {
        ui.label(RichText::new("L/P").monospace().size(11.0))
            .on_hover_text("Active drawing layer / purpose (datatype)");
        ui.add(egui::DragValue::new(&mut ed.layer).speed(0.2));
        ui.add(egui::DragValue::new(&mut ed.purpose).speed(0.2));
        ui.label(RichText::new("W").monospace().size(11.0))
            .on_hover_text("Path width (DBU)");
        ui.add(
            egui::DragValue::new(&mut ed.path_width)
                .speed(5.0)
                .range(1..=10_000_000),
        );
    }
}

fn handle_global_shortcuts(ui: &Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let ctx = ui.ctx();
    let cmd = Modifiers::COMMAND;
    let cmd_shift = Modifiers::COMMAND | Modifiers::SHIFT;

    // Global menu & modal shortcuts that should work even while a search/filter input is focused
    let mut handled_global = false;
    let editing = state.editor.is_some();
    ctx.input_mut(|i| {
        if editing && i.consume_key(cmd_shift, Key::Z) {
            state.edit_redo();
            handled_global = true;
        } else if editing && i.consume_key(cmd, Key::Z) {
            state.edit_undo();
            handled_global = true;
        } else if editing && i.consume_key(cmd_shift, Key::S) {
            bridge.push_action(AppAction::SaveRlayoutAsDialog);
            handled_global = true;
        } else if editing && i.consume_key(cmd, Key::S) {
            if state.editor.as_ref().is_some_and(|ed| ed.path().is_some()) {
                state.edit_save();
            } else {
                bridge.push_action(AppAction::SaveRlayoutAsDialog);
            }
            handled_global = true;
        } else if editing && i.consume_key(cmd_shift, Key::G) {
            bridge.push_action(AppAction::ExportGdsDialog);
            handled_global = true;
        } else if i.consume_key(cmd_shift, Key::D) {
            bridge.push_action(AppAction::OpenDiffDialog);
            handled_global = true;
        } else if i.consume_key(cmd_shift, Key::L) {
            bridge.push_action(AppAction::LoadLypDialog);
            handled_global = true;
        } else if i.consume_key(cmd, Key::O) {
            bridge.push_action(AppAction::OpenLayoutDialog);
            handled_global = true;
        } else if i.consume_key(cmd, Key::Q) {
            bridge.push_action(AppAction::Quit);
            handled_global = true;
        } else if i.consume_key(cmd, Key::K) {
            state.command_palette_open = !state.command_palette_open;
            handled_global = true;
        } else if i.consume_key(cmd, Key::R) && state.primary_path.is_some() {
            state.reload_primary_layout();
            handled_global = true;
        } else if i.consume_key(cmd, Key::W) && state.db.is_some() {
            state.close_primary_layout();
            handled_global = true;
        } else if i.consume_key(cmd, Key::E) && state.db.is_some() {
            bridge.push_action(AppAction::ExportPngDialog);
            handled_global = true;
        } else if i.consume_key(cmd, Key::I) && state.db.is_some() {
            state.info_modal_open = !state.info_modal_open;
            handled_global = true;
        } else if i.consume_key(cmd, Key::B) && state.db.is_some() {
            state.add_quick_bookmark();
            handled_global = true;
        } else if i.consume_key(cmd, Key::Equals) || i.consume_key(cmd, Key::Plus) {
            state.zoom_in();
            handled_global = true;
        } else if i.consume_key(cmd, Key::Minus) {
            state.zoom_out();
            handled_global = true;
        }
    });
    if handled_global {
        return;
    }

    if ctx.egui_wants_keyboard_input() {
        // Still allow Escape to close modals!
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            state.command_palette_open = false;
            state.goto_open = false;
            state.info_modal_open = false;
            state.shortcuts_modal_open = false;
            state.about_modal_open = false;
        }
        return;
    }

    ctx.input(|i| {
        if i.key_pressed(Key::F1) {
            state.shortcuts_modal_open = !state.shortcuts_modal_open;
        }
        if i.key_pressed(Key::F) || i.key_pressed(Key::F2) {
            state.zoom_fit();
        }
        if i.key_pressed(Key::Escape) {
            state.tool = ActiveTool::Navigate;
            state.active_ruler_start = None;
            state.drag_box_world = None;
            state.edit_path_points.clear();
            state.edit_drag_start = None;
            state.command_palette_open = false;
            state.goto_open = false;
            state.info_modal_open = false;
            state.shortcuts_modal_open = false;
            state.about_modal_open = false;
        }
        if i.key_pressed(Key::R) && !i.modifiers.any() {
            state.tool = ActiveTool::Ruler;
        }
        if i.key_pressed(Key::S) && !i.modifiers.any() {
            state.tool = ActiveTool::Select;
        }
        if i.key_pressed(Key::Z) && !i.modifiers.any() {
            state.tool = ActiveTool::ZoomBox;
        }
        if editing {
            handle_edit_keys(i, state);
        }
        if i.key_pressed(Key::K) && i.modifiers.shift {
            state.rulers.clear();
            state.active_ruler_start = None;
        }
        if i.key_pressed(Key::G) && !i.modifiers.any() {
            state.goto_open = true;
        }
        if i.key_pressed(Key::H) && !i.modifiers.any() {
            state.show_hud = !state.show_hud;
        }
        if i.key_pressed(Key::D) && !i.modifiers.any() && state.diff_db.is_some() {
            state.diff_enabled = !state.diff_enabled;
            state.viewport_dirty = true;
            state.window_title_dirty = true;
        }
        if i.key_pressed(Key::OpenBracket) {
            if let Some((cx, cy, dpp)) = state.history.back() {
                state.target_camera.center_x = cx;
                state.target_camera.center_y = cy;
                state.target_camera.dbu_per_pixel = dpp;
                state.viewport_dirty = true;
            }
        }
        if i.key_pressed(Key::CloseBracket) {
            if let Some((cx, cy, dpp)) = state.history.forward() {
                state.target_camera.center_x = cx;
                state.target_camera.center_y = cy;
                state.target_camera.dbu_per_pixel = dpp;
                state.viewport_dirty = true;
            }
        }
        // `*` -> Full hierarchy, `0..9` -> exact hierarchy depth
        if i.modifiers.shift && i.key_pressed(Key::Num8) {
            state.max_depth = usize::MAX;
            state.viewport_dirty = true;
            state.minimap_dirty = true;
        } else {
            let depth_keys = [
                (Key::Num0, 0usize),
                (Key::Num1, 1),
                (Key::Num2, 2),
                (Key::Num3, 3),
                (Key::Num4, 4),
                (Key::Num5, 5),
                (Key::Num6, 6),
                (Key::Num7, 7),
                (Key::Num8, 8),
                (Key::Num9, 9),
            ];
            for (k, d) in depth_keys {
                if !i.modifiers.any() && i.key_pressed(k) {
                    state.max_depth = d;
                    state.viewport_dirty = true;
                    state.minimap_dirty = true;
                }
            }
        }
    });
}

/// Plain-key editing shortcuts (only while an editable `.rlayout` is open).
fn handle_edit_keys(i: &egui::InputState, state: &mut WorkbenchState) {
    let plain = !i.modifiers.any();
    for (key, tool) in [
        (Key::B, ActiveTool::DrawRect),
        (Key::P, ActiveTool::DrawPath),
        (Key::N, ActiveTool::PlacePin),
        (Key::V, ActiveTool::Move),
        (Key::T, ActiveTool::Stretch),
    ] {
        if plain && i.key_pressed(key) {
            state.tool = tool;
            state.active_ruler_start = None;
            state.edit_path_points.clear();
            state.edit_drag_start = None;
        }
    }
    if i.key_pressed(Key::Enter) && state.tool == ActiveTool::DrawPath {
        state.edit_finish_path();
    }
    if plain && (i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace)) {
        state.edit_delete();
    }
    if i.key_pressed(Key::X) && plain {
        state.edit_mirror(rustlayout_edit::MirrorAxis::X);
    } else if i.key_pressed(Key::X) && i.modifiers.shift_only() {
        state.edit_mirror(rustlayout_edit::MirrorAxis::Y);
    }
    if i.key_pressed(Key::O) && plain {
        state.edit_rotate(90);
    }
}

struct WorkbenchTabViewer<'a> {
    state: &'a mut WorkbenchState,
    bridge: &'a mut ViewportBridge,
}

impl TabViewer for WorkbenchTabViewer<'_> {
    type Tab = DockTab;

    fn id(&mut self, tab: &mut Self::Tab) -> egui::Id {
        egui::Id::unique(*tab)
    }

    fn title(&mut self, tab: &mut Self::Tab) -> egui::WidgetText {
        match tab {
            DockTab::Viewport => "Layout Viewport".into(),
            DockTab::Layers => "Layers".into(),
            DockTab::Hierarchy => "Cell Hierarchy".into(),
            DockTab::Inspector => "Inspector".into(),
            DockTab::Parasitics => "Parasitics".into(),
            DockTab::Em => "EM".into(),
            DockTab::Minimap => "Minimap".into(),
        }
    }

    fn is_closeable(&self, tab: &Self::Tab) -> bool {
        *tab != DockTab::Viewport
    }

    fn ui(&mut self, ui: &mut Ui, tab: &mut Self::Tab) {
        match tab {
            DockTab::Viewport => draw_viewport_tab(ui, self.state, self.bridge),
            DockTab::Layers => draw_layers_tab(ui, self.state, self.bridge),
            DockTab::Hierarchy => draw_hierarchy_tab(ui, self.state),
            DockTab::Inspector => draw_inspector_tab(ui, self.state),
            DockTab::Parasitics => draw_parasitics_tab(ui, self.state),
            DockTab::Em => crate::em::draw_em_tab(ui, self.state),
            DockTab::Minimap => draw_minimap_tab(ui, self.state, self.bridge),
        }
    }
}

fn draw_viewport_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let avail = ui.available_size();
    let (rect, response) = ui.allocate_exact_size(avail, Sense::click_and_drag());
    let ppp = f64::from(ui.ctx().pixels_per_point());
    let phys_w = ((f64::from(rect.width()) * ppp).round() as u32).max(1);
    let phys_h = ((f64::from(rect.height()) * ppp).round() as u32).max(1);
    bridge.desired_viewport_px = [phys_w, phys_h];
    state.resize_viewport(phys_w, phys_h);

    let painter = ui.painter_at(rect);
    let bg_col = Color32::from_rgba_unmultiplied(
        state.styles.background.r,
        state.styles.background.g,
        state.styles.background.b,
        255,
    );
    painter.rect_filled(rect, 0.0, bg_col);

    // Draw zero-copy GPU viewport texture
    if let Some(tex_id) = bridge.viewport_tex_id {
        painter.image(
            tex_id,
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        if let Some(camera) = bridge
            .viewport_camera
            .as_ref()
            .filter(|_| !state.overlays.is_empty())
        {
            let px_to_points = Vec2::new(
                rect.width() / camera.viewport_width as f32,
                rect.height() / camera.viewport_height as f32,
            );
            let to_pos = |x: u32, y: u32| {
                rect.min + Vec2::new(x as f32 * px_to_points.x, y as f32 * px_to_points.y)
            };
            let mut mesh = egui::Mesh::default();
            paint_overlays(camera, &state.overlays, |[x0, y0, x1, y1], [r, g, b, a]| {
                mesh.add_colored_rect(
                    Rect::from_min_max(to_pos(x0, y0), to_pos(x1, y1)),
                    Color32::from_rgba_unmultiplied(r, g, b, a),
                );
            });
            if !mesh.is_empty() {
                painter.add(egui::Shape::mesh(mesh));
            }
        }
    }

    let pos_to_phys = |p: Pos2| -> (f64, f64) {
        (
            f64::from(p.x - rect.min.x) * ppp,
            f64::from(p.y - rect.min.y) * ppp,
        )
    };

    // Press origin of the current primary drag in exact world DBU (edit-tool anchors).
    let press_world = ui.input(|i| i.pointer.press_origin()).map(|p| {
        let (px, py) = pos_to_phys(p);
        let (wx, wy) = state.camera.screen_to_world(px, py);
        PointI64::new(wx.round() as i64, wy.round() as i64)
    });

    // Pointer hover -> update exact DBU world cursor + magnetic ruler snap
    if let Some(hover_pos) = response.hover_pos() {
        let (px, py) = pos_to_phys(hover_pos);
        bridge.last_viewport_cursor_px = Some((px, py));
        let (wx, wy) = state.camera.screen_to_world(px, py);
        let wpt = PointI64::new(wx.round() as i64, wy.round() as i64);
        state.cursor_world = Some(wpt);
        if state.tool == ActiveTool::Ruler {
            state.update_ruler_snap(wpt);
        } else {
            state.snap_point = None;
        }
    }

    // Mouse wheel / trackpad zoom-to-cursor
    if response.hovered() {
        let (scroll_y, zoom_delta, shift_held) =
            ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta(), i.modifiers.shift));
        let cursor_phys = bridge
            .last_viewport_cursor_px
            .unwrap_or((f64::from(phys_w) * 0.5, f64::from(phys_h) * 0.5));
        if (zoom_delta - 1.0).abs() > 1e-4 {
            state.zoom_at_pixel(cursor_phys.0, cursor_phys.1, 1.0 / f64::from(zoom_delta));
        } else if scroll_y.abs() > 0.1 {
            let factor = (-f64::from(scroll_y) * 0.0025).exp();
            state.zoom_at_pixel(cursor_phys.0, cursor_phys.1, factor);
        }

        // Handle drag pan (middle, right, or primary in Navigate mode without Shift)
        let pan_drag = response.dragged_by(egui::PointerButton::Middle)
            || response.dragged_by(egui::PointerButton::Secondary)
            || (response.dragged_by(egui::PointerButton::Primary)
                && state.tool == ActiveTool::Navigate
                && !shift_held);
        if pan_drag {
            let delta = response.drag_delta();
            if delta.x.abs() > 0.0 || delta.y.abs() > 0.0 {
                state.pan_by_pixels(f64::from(delta.x) * ppp, f64::from(delta.y) * ppp);
            }
        }

        // Rubber-band ZoomBox (`Shift+Drag` or ZoomBox tool) or Box-Select (`Select` tool)
        let edit_box = matches!(state.tool, ActiveTool::DrawRect | ActiveTool::PlacePin);
        let box_drag = response.dragged_by(egui::PointerButton::Primary)
            && (state.tool == ActiveTool::ZoomBox
                || state.tool == ActiveTool::Select
                || edit_box
                || (state.tool == ActiveTool::Navigate && shift_held));
        if box_drag {
            if let Some(cur) = state.cursor_world {
                match state.drag_box_world {
                    Some((start, _)) => state.drag_box_world = Some((start, cur)),
                    None if edit_box => {
                        state.drag_box_world = Some((press_world.unwrap_or(cur), cur));
                    }
                    None => state.drag_box_world = Some((cur, cur)),
                }
            }
        } else if response.drag_stopped_by(egui::PointerButton::Primary) {
            if let Some((a, b)) = state.drag_box_world.take() {
                let r = RectI64::from_corners(a.x, a.y, b.x, b.y);
                match state.tool {
                    // Edit gestures dispatch `rustlayout.edit.v1` ops through the session.
                    ActiveTool::DrawRect => {
                        state.edit_draw_rect(a, b);
                    }
                    ActiveTool::PlacePin => {
                        state.edit_place_pin(a, b);
                    }
                    _ if r.width() > 0 && r.height() > 0 => {
                        if state.tool == ActiveTool::Select {
                            state.pick_in_box(r);
                        } else {
                            state.zoom_to_rect(r, 0.02);
                        }
                    }
                    _ => {}
                }
            } else if state.in_motion {
                state.in_motion = false;
                state.history.push(&state.camera);
                state.viewport_dirty = true;
            }
        }
    }

    // Edit drags: `Move` grabs the record under the press point, `Stretch` grabs an edge; both
    // dispatch a single op on release.
    let edit_drag_tool = matches!(state.tool, ActiveTool::Move | ActiveTool::Stretch);
    if edit_drag_tool && response.dragged_by(egui::PointerButton::Primary) {
        if state.edit_drag_start.is_none() {
            if let Some(start) = press_world.or(state.cursor_world) {
                state.edit_drag_start = Some(start);
                if state.tool == ActiveTool::Move {
                    state.edit_grab_at(start);
                }
            }
        }
    } else if edit_drag_tool && response.drag_stopped_by(egui::PointerButton::Primary) {
        if let (Some(from), Some(to)) = (state.edit_drag_start.take(), state.cursor_world) {
            if state.tool == ActiveTool::Move {
                state.edit_move(from, to);
            } else {
                state.edit_stretch(from, to);
            }
        }
    }

    // Primary click actions (Ruler / Select / edit tools)
    if response.clicked_by(egui::PointerButton::Primary) {
        if let Some(wpt) = state.cursor_world {
            let additive = ui.input(|i| i.modifiers.shift);
            match state.tool {
                ActiveTool::Ruler => state.click_ruler(wpt),
                ActiveTool::Select | ActiveTool::Navigate => state.pick_at_world(wpt),
                ActiveTool::DrawPath => state.edit_path_click(wpt),
                ActiveTool::Move | ActiveTool::Stretch => {
                    state.edit_select_at(wpt, additive);
                }
                ActiveTool::AddEmPort => {
                    state.em_add_port_at(wpt);
                }
                ActiveTool::ZoomBox | ActiveTool::DrawRect | ActiveTool::PlacePin => {}
            }
        }
    }
    if state.tool == ActiveTool::DrawPath
        && response.double_clicked_by(egui::PointerButton::Primary)
    {
        state.edit_finish_path();
    }

    let cam_snapshot = state.camera;
    let world_to_screen = |wx: f64, wy: f64| -> Pos2 {
        let (px, py) = cam_snapshot.world_to_screen(wx, wy);
        Pos2::new(
            rect.min.x + (px / ppp) as f32,
            rect.min.y + (py / ppp) as f32,
        )
    };

    // 1. Adaptive Coordinate Grid & Scale Bar
    if state.show_grid {
        draw_coordinate_grid(&painter, rect, state, &world_to_screen);
    }

    // 1b. Optional top-level cell instance bounding boxes (`View -> Cell Instance Boxes`)
    if state.show_cell_boxes {
        if let (Some(db), Some(top_id)) = (state.db.as_ref(), state.top_cell) {
            if let Some(top_cell) = db.cells.get(top_id.index()) {
                let vp_world = state.camera.visible_world_rect();
                let box_stroke =
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(0xF0, 0x8A, 0x4B, 170));
                let mut drawn = 0usize;
                for sref in &top_cell.srefs {
                    if drawn >= 512 {
                        break;
                    }
                    let Some(child) = db.cells.get(sref.target.index()) else {
                        continue;
                    };
                    if child.bbox.is_empty() {
                        continue;
                    }
                    let world_box = sref.transform.transform_rect_i64(child.bbox);
                    if !world_box.intersects(vp_world) {
                        continue;
                    }
                    let p0 = world_to_screen(world_box.min_x as f64, world_box.max_y as f64);
                    let p1 = world_to_screen(world_box.max_x as f64, world_box.min_y as f64);
                    let r = Rect::from_two_pos(p0, p1);
                    if r.width() < 4.0 && r.height() < 4.0 {
                        continue;
                    }
                    painter.rect_stroke(r, 0.0, box_stroke, egui::StrokeKind::Inside);
                    if r.width() >= 48.0 && r.height() >= 18.0 {
                        painter.text(
                            Pos2::new(r.min.x + 3.0, r.min.y + 2.0),
                            Align2::LEFT_TOP,
                            &child.name,
                            FontId::monospace(10.0),
                            SF_COPPER,
                        );
                    }
                    drawn += 1;
                }
            }
        }
    }

    // 2. Selection highlights
    for (i, hit) in state.selection.iter().enumerate().take(32) {
        let p0 = world_to_screen(hit.world_bbox.min_x as f64, hit.world_bbox.max_y as f64);
        let p1 = world_to_screen(hit.world_bbox.max_x as f64, hit.world_bbox.min_y as f64);
        let r = Rect::from_two_pos(p0, p1);
        let stroke_col = if i == 0 { SF_COPPER } else { SF_MINT };
        painter.rect_stroke(
            r,
            0.0,
            Stroke::new(1.8, stroke_col),
            egui::StrokeKind::Outside,
        );
    }

    // 2b. Editable-document selection, in-progress path, and edit-drag previews
    if let Some(ed) = state.editor.as_ref() {
        for uid in ed.selection() {
            if let Some(bb) = rustlayout_edit::record_bbox(ed.doc(), ed.cell(), uid) {
                let p0 = world_to_screen(bb.min_x as f64, bb.max_y as f64);
                let p1 = world_to_screen(bb.max_x as f64, bb.min_y as f64);
                painter.rect_stroke(
                    Rect::from_two_pos(p0, p1).expand(2.0),
                    0.0,
                    Stroke::new(2.0, SF_COPPER),
                    egui::StrokeKind::Outside,
                );
            }
        }
    }
    if !state.edit_path_points.is_empty() {
        let mut pts: Vec<Pos2> = state
            .edit_path_points
            .iter()
            .map(|p| world_to_screen(p.x as f64, p.y as f64))
            .collect();
        if let Some(c) = state.cursor_world {
            pts.push(world_to_screen(c.x as f64, c.y as f64));
        }
        painter.add(egui::Shape::line(pts, Stroke::new(2.0, SF_COPPER)));
    }
    if let (Some(a), Some(b)) = (state.edit_drag_start, state.cursor_world) {
        painter.line_segment(
            [
                world_to_screen(a.x as f64, a.y as f64),
                world_to_screen(b.x as f64, b.y as f64),
            ],
            Stroke::new(1.5, SF_MINT),
        );
    }

    // 3. Cross-probe highlights (`--watch-focus`)
    for hl in &state.cross_probe_highlights {
        let [x0, y0, x1, y1] = hl.bbox_dbu;
        let p0 = world_to_screen(x0 as f64, y1 as f64);
        let p1 = world_to_screen(x1 as f64, y0 as f64);
        let r = Rect::from_two_pos(p0, p1);
        painter.rect_stroke(
            r,
            2.0,
            Stroke::new(2.2, SF_COPPER),
            egui::StrokeKind::Outside,
        );
        if !hl.label.is_empty() {
            painter.text(
                Pos2::new(r.min.x + 4.0, r.min.y - 4.0),
                Align2::LEFT_BOTTOM,
                &hl.label,
                FontId::monospace(11.0),
                SF_COPPER,
            );
        }
    }

    // 4. Rubber-band Zoom/Select box
    if let Some((a, b)) = state.drag_box_world {
        let p0 = world_to_screen(a.x as f64, a.y as f64);
        let p1 = world_to_screen(b.x as f64, b.y as f64);
        let r = Rect::from_two_pos(p0, p1);
        painter.rect_filled(
            r,
            0.0,
            Color32::from_rgba_unmultiplied(0x4A, 0xDB, 0xC0, 28),
        );
        painter.rect_stroke(r, 0.0, Stroke::new(1.5, SF_MINT), egui::StrokeKind::Inside);
    }

    // 5. Persistent & active magnetic-snapping rulers
    let um_per_dbu = state.um_per_dbu();
    for ruler in &state.rulers {
        draw_ruler_overlay(
            &painter,
            ruler.start,
            ruler.end,
            &ruler.label,
            um_per_dbu,
            &world_to_screen,
            SF_MINT,
        );
    }
    if let (Some(start), Some(cur)) = (state.active_ruler_start, state.cursor_world) {
        let end = state.snap_point.map_or(cur, |s| s.point);
        draw_ruler_overlay(
            &painter,
            start,
            end,
            "Live",
            um_per_dbu,
            &world_to_screen,
            SF_COPPER,
        );
    }
    if let Some(snap) = state.snap_point {
        let sp = world_to_screen(snap.point.x as f64, snap.point.y as f64);
        match snap.kind {
            SnapKind::Corner => {
                // Copper diamond for exact corner snap
                let d = 6.0;
                painter.add(egui::Shape::closed_line(
                    vec![
                        Pos2::new(sp.x, sp.y - d),
                        Pos2::new(sp.x + d, sp.y),
                        Pos2::new(sp.x, sp.y + d),
                        Pos2::new(sp.x - d, sp.y),
                    ],
                    Stroke::new(2.0, SF_COPPER),
                ));
            }
            SnapKind::Midpoint => {
                painter.circle_stroke(sp, 5.5, Stroke::new(2.0, SF_MINT));
            }
            SnapKind::Edge => {
                painter.rect_stroke(
                    Rect::from_center_size(sp, Vec2::splat(9.0)),
                    0.0,
                    Stroke::new(1.5, SF_PAPER),
                    egui::StrokeKind::Middle,
                );
            }
        }
    }

    // 6. Scale bar (bottom-left)
    draw_scale_bar(&painter, rect, state, ppp);

    // 7. Live FPS / VRAM / Draw-Call Telemetry HUD (top-left)
    if state.show_hud {
        let st = state.last_render_stats;
        let vram_mib = st.vram.resident_bytes as f64 / (1024.0 * 1024.0);
        let hud_text = format!(
            "{:.0} FPS | {:.2} ms (cull {:.1} up {:.1} comp {:.1}){}\nDraws: {} | Rects: {} | HLOD: {} | VRAM: {:.1}/{} MiB",
            state.smoothed_fps,
            st.timings.total_ms,
            st.timings.cull_ms,
            st.timings.upload_ms,
            st.timings.composite_ms,
            if st.composite_only_hit {
                " [CACHE HIT]"
            } else {
                ""
            },
            st.draw_calls,
            st.rects_drawn,
            st.lod_quads_drawn,
            vram_mib,
            state.max_vram_mib,
        );
        let hud_rect = Rect::from_min_size(
            Pos2::new(rect.min.x + 10.0, rect.min.y + 10.0),
            Vec2::new(365.0, 38.0),
        );
        painter.rect_filled(
            hud_rect,
            4.0,
            Color32::from_rgba_unmultiplied(0x0B, 0x12, 0x1B, 210),
        );
        painter.rect_stroke(
            hud_rect,
            4.0,
            Stroke::new(1.0, SF_BORDER),
            egui::StrokeKind::Inside,
        );
        painter.text(
            Pos2::new(hud_rect.min.x + 8.0, hud_rect.min.y + 5.0),
            Align2::LEFT_TOP,
            hud_text,
            FontId::monospace(10.5),
            SF_PAPER,
        );
    }

    // Empty-state hint + quick Open button when no file is loaded yet
    if state.db.is_none() {
        let center = rect.center();
        if state.is_loading {
            painter.text(
                center,
                Align2::CENTER_CENTER,
                "Indexing layout in background...",
                FontId::proportional(16.0),
                SF_SLATE,
            );
        } else {
            painter.text(
                Pos2::new(center.x, center.y - 26.0),
                Align2::CENTER_CENTER,
                format!(
                    "Drop a .gds / .gds.gz / .oas / .rlay file here\nor use File > Open Layout ({}+O)",
                    cmd_prefix()
                ),
                FontId::proportional(15.0),
                SF_SLATE,
            );
            let btn_rect = Rect::from_center_size(
                Pos2::new(center.x, center.y + 20.0),
                Vec2::new(150.0, 28.0),
            );
            if ui
                .put(btn_rect, egui::Button::new("Open Layout..."))
                .clicked()
            {
                bridge.push_action(AppAction::OpenLayoutDialog);
            }
        }
    }
}

fn draw_coordinate_grid(
    painter: &egui::Painter,
    rect: Rect,
    state: &WorkbenchState,
    world_to_screen: &impl Fn(f64, f64) -> Pos2,
) {
    let vp = state.camera.visible_world_rect();
    if vp.is_empty() {
        return;
    }
    // Choose clean 1/2/5 power-of-10 spacing ~ 90 physical pixels apart
    let target_dbu = (state.camera.dbu_per_pixel * 120.0).max(1.0);
    let exp = target_dbu.log10().floor();
    let base = 10f64.powf(exp);
    let step = if target_dbu / base < 2.0 {
        base
    } else if target_dbu / base < 5.0 {
        2.0 * base
    } else {
        5.0 * base
    };
    let grid_col = if state.dark_theme {
        Color32::from_rgba_unmultiplied(0x27, 0x3C, 0x4F, 55)
    } else {
        Color32::from_rgba_unmultiplied(0x80, 0x90, 0xA0, 55)
    };
    let axis_col = Color32::from_rgba_unmultiplied(0xF0, 0x8A, 0x4B, 110);

    let start_x = ((vp.min_x as f64) / step).floor() as i64;
    let end_x = ((vp.max_x as f64) / step).ceil() as i64;
    if (end_x - start_x) <= 80 {
        for ix in start_x..=end_x {
            let wx = (ix as f64) * step;
            let p = world_to_screen(wx, 0.0);
            if p.x >= rect.min.x && p.x <= rect.max.x {
                let col = if ix == 0 { axis_col } else { grid_col };
                painter.line_segment(
                    [Pos2::new(p.x, rect.min.y), Pos2::new(p.x, rect.max.y)],
                    Stroke::new(1.0, col),
                );
            }
        }
    }

    let start_y = ((vp.min_y as f64) / step).floor() as i64;
    let end_y = ((vp.max_y as f64) / step).ceil() as i64;
    if (end_y - start_y) <= 80 {
        for iy in start_y..=end_y {
            let wy = (iy as f64) * step;
            let p = world_to_screen(0.0, wy);
            if p.y >= rect.min.y && p.y <= rect.max.y {
                let col = if iy == 0 { axis_col } else { grid_col };
                painter.line_segment(
                    [Pos2::new(rect.min.x, p.y), Pos2::new(rect.max.x, p.y)],
                    Stroke::new(1.0, col),
                );
            }
        }
    }
}

fn draw_scale_bar(painter: &egui::Painter, rect: Rect, state: &WorkbenchState, ppp: f64) {
    let um_per_dbu = state.um_per_dbu();
    let target_um = (state.camera.dbu_per_pixel * 120.0 * ppp * um_per_dbu).max(1e-6);
    let exp = target_um.log10().floor();
    let base = 10f64.powf(exp);
    let nice_um = if target_um / base < 2.0 {
        base
    } else if target_um / base < 5.0 {
        2.0 * base
    } else {
        5.0 * base
    };
    let bar_px = ((nice_um / um_per_dbu) / state.camera.dbu_per_pixel.max(1e-6) / ppp) as f32;
    let bar_px = bar_px.clamp(30.0, 220.0);
    let label = if nice_um >= 1000.0 {
        format!("{:.0} mm", nice_um / 1000.0)
    } else if nice_um >= 1.0 {
        format!("{nice_um:.0} um")
    } else {
        format!("{:.0} nm", nice_um * 1000.0)
    };

    let y = rect.max.y - 18.0;
    let x0 = rect.min.x + 14.0;
    let x1 = x0 + bar_px;
    painter.rect_filled(
        Rect::from_min_max(Pos2::new(x0 - 6.0, y - 16.0), Pos2::new(x1 + 8.0, y + 8.0)),
        3.0,
        Color32::from_rgba_unmultiplied(0x0B, 0x12, 0x1B, 200),
    );
    let stroke = Stroke::new(2.0, SF_PAPER);
    painter.line_segment([Pos2::new(x0, y), Pos2::new(x1, y)], stroke);
    painter.line_segment([Pos2::new(x0, y - 4.0), Pos2::new(x0, y + 4.0)], stroke);
    painter.line_segment([Pos2::new(x1, y - 4.0), Pos2::new(x1, y + 4.0)], stroke);
    painter.text(
        Pos2::new((x0 + x1) * 0.5, y - 4.0),
        Align2::CENTER_BOTTOM,
        label,
        FontId::monospace(10.5),
        SF_PAPER,
    );
}

fn draw_ruler_overlay(
    painter: &egui::Painter,
    start: PointI64,
    end: PointI64,
    label: &str,
    um_per_dbu: f64,
    world_to_screen: &impl Fn(f64, f64) -> Pos2,
    color: Color32,
) {
    let p0 = world_to_screen(start.x as f64, start.y as f64);
    let p1 = world_to_screen(end.x as f64, end.y as f64);
    painter.line_segment([p0, p1], Stroke::new(1.8, color));
    painter.circle_filled(p0, 3.0, color);
    painter.circle_filled(p1, 3.0, color);
    let r = crate::tools::Ruler {
        start,
        end,
        label: label.to_owned(),
    };
    let mid = Pos2::new((p0.x + p1.x) * 0.5, (p0.y + p1.y) * 0.5);
    let text = format!("{label}: {}", r.format_distance(um_per_dbu));
    painter.text(
        Pos2::new(mid.x + 4.0, mid.y - 6.0),
        Align2::LEFT_BOTTOM,
        text,
        FontId::monospace(11.0),
        color,
    );
}

fn draw_layers_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    ui.horizontal(|ui| {
        ui.label("Preset:");
        egui::ComboBox::from_id_salt("pdk-preset")
            .selected_text(format!("{:?}", state.preset))
            .width(105.0)
            .show_ui(ui, |ui| {
                for p in [
                    PdkPreset::Auto,
                    PdkPreset::Sky130A,
                    PdkPreset::IhpSg13g2,
                    PdkPreset::Gf180McuD,
                    PdkPreset::Canonical,
                ] {
                    if ui
                        .selectable_label(state.preset == p, format!("{p:?}"))
                        .clicked()
                    {
                        state.apply_preset(p);
                    }
                }
            });
        if ui.small_button("All").clicked() {
            state.set_all_layers_visible(true);
        }
        if ui.small_button("None").clicked() {
            state.set_all_layers_visible(false);
        }
    });

    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut state.layer_filter)
                .hint_text("Filter layer (e.g. met1 or 68/20)")
                .desired_width(ui.available_width() - 4.0),
        );
    });

    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut bridge.lyp_input)
                .hint_text("Path to .lyp file...")
                .desired_width((ui.available_width() - 108.0).max(60.0)),
        );
        if ui.small_button("Load").clicked() && !bridge.lyp_input.trim().is_empty() {
            let p = PathBuf::from(bridge.lyp_input.trim());
            state.load_lyp(&p);
        }
        if ui
            .small_button("Browse...")
            .on_hover_text("Open native file picker for KLayout .lyp")
            .clicked()
        {
            bridge.push_action(AppAction::LoadLypDialog);
        }
    });
    ui.separator();

    let needle = state.layer_filter.trim().to_ascii_lowercase();
    let matching_indices: Vec<usize> = state
        .styles
        .layers
        .iter()
        .enumerate()
        .filter(|(_, l)| {
            needle.is_empty()
                || l.name.to_ascii_lowercase().contains(&needle)
                || l.layer.to_string().contains(&needle)
        })
        .map(|(idx, _)| idx)
        .collect();

    let mut toggle_key = None;
    let mut solo_key = None;
    let mut move_action: Option<(usize, isize)> = None;
    let mut style_edited = false;

    TableBuilder::new(ui)
        .striped(true)
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .column(Column::exact(22.0)) // Vis
        .column(Column::exact(20.0)) // Solo
        .column(Column::exact(24.0)) // Swatch
        .column(Column::exact(52.0)) // L/D
        .column(Column::remainder()) // Name
        .column(Column::exact(36.0)) // Z-order
        .header(18.0, |mut header| {
            header.col(|ui| {
                ui.label("V");
            });
            header.col(|ui| {
                ui.label("S");
            });
            header.col(|ui| {
                ui.label("");
            });
            header.col(|ui| {
                ui.label("L/D");
            });
            header.col(|ui| {
                ui.label("Name");
            });
            header.col(|ui| {
                ui.label("Z");
            });
        })
        .body(|body| {
            body.rows(20.0, matching_indices.len(), |mut row| {
                let idx = matching_indices[row.index()];
                let layer_key = state.styles.layers[idx].layer;
                let visible = state.styles.layers[idx].visible;
                let is_solo = state.solo_layer == Some(layer_key);
                let fill = state.styles.layers[idx].fill_color;
                let frame = state.styles.layers[idx].frame_color;
                let stipple_id = state.styles.layers[idx].stipple_id;
                let stipple_bits = state
                    .styles
                    .stipples
                    .patterns()
                    .get(stipple_id as usize)
                    .map(|p| p.rows);

                row.col(|ui| {
                    let mut v = visible;
                    if ui.checkbox(&mut v, "").changed() {
                        toggle_key = Some(layer_key);
                    }
                });
                row.col(|ui| {
                    let lbl = RichText::new("S").size(10.0).color(if is_solo {
                        SF_COPPER
                    } else {
                        SF_SLATE
                    });
                    if ui.selectable_label(is_solo, lbl).clicked() {
                        solo_key = Some(layer_key);
                    }
                });
                row.col(|ui| {
                    // Live color + stipple swatch + clickable color editor!
                    let (sw_rect, sw_resp) =
                        ui.allocate_exact_size(Vec2::new(18.0, 14.0), Sense::click());
                    draw_stipple_swatch(ui.painter(), sw_rect, fill, frame, stipple_bits);
                    if sw_resp.clicked() {
                        // Cycle opacity/stipple quickly or show hover tooltip
                        state.styles.layers[idx].stipple_id = (state.styles.layers[idx].stipple_id
                            + 1)
                            % (state.styles.stipples.patterns().len().max(1) as u32);
                        style_edited = true;
                    }
                    sw_resp.on_hover_text("Click to cycle stipple pattern");
                });
                row.col(|ui| {
                    ui.label(
                        RichText::new(layer_key.to_string())
                            .monospace()
                            .size(11.0)
                            .color(if visible { SF_PAPER } else { SF_SLATE }),
                    );
                });
                row.col(|ui| {
                    let mut rgba = [
                        state.styles.layers[idx].fill_color.r,
                        state.styles.layers[idx].fill_color.g,
                        state.styles.layers[idx].fill_color.b,
                    ];
                    if ui.color_edit_button_srgb(&mut rgba).changed() {
                        state.styles.layers[idx].fill_color =
                            Rgba8::rgba(rgba[0], rgba[1], rgba[2], fill.a);
                        state.styles.layers[idx].frame_color =
                            Rgba8::rgb(rgba[0], rgba[1], rgba[2]);
                        style_edited = true;
                    }
                    ui.label(
                        RichText::new(&state.styles.layers[idx].name)
                            .size(11.0)
                            .color(if visible { SF_PAPER } else { SF_SLATE }),
                    );
                });
                row.col(|ui| {
                    if ui.small_button("^").clicked() {
                        move_action = Some((idx, -1));
                    }
                    if ui.small_button("v").clicked() {
                        move_action = Some((idx, 1));
                    }
                });
            });
        });

    if let Some(lk) = toggle_key {
        state.toggle_layer(lk);
    }
    if let Some(lk) = solo_key {
        state.toggle_solo_layer(lk);
    }
    if let Some((idx, delta)) = move_action {
        state.move_layer_z(idx, delta);
    }
    if style_edited {
        state.viewport_dirty = true;
        state.minimap_dirty = true;
    }
}

fn draw_stipple_swatch(
    painter: &egui::Painter,
    rect: Rect,
    fill: Rgba8,
    frame: Rgba8,
    rows: Option<[u32; 32]>,
) {
    painter.rect_filled(rect, 2.0, SF_INK);
    let fill_c = Color32::from_rgba_unmultiplied(fill.r, fill.g, fill.b, fill.a.max(140));
    let frame_c = Color32::from_rgb(frame.r, frame.g, frame.b);
    if let Some(bits) = rows {
        // Sample 8x6 sub-cells across the swatch from the 32x32 stipple bitmask
        let cols = 8usize;
        let rcnt = 6usize;
        let cw = rect.width() / (cols as f32);
        let ch = rect.height() / (rcnt as f32);
        for ry in 0..rcnt {
            let word = bits[(ry * 2) & 31];
            for cx in 0..cols {
                if ((word >> ((cx * 2) & 31)) & 1) != 0 {
                    let cell = Rect::from_min_size(
                        Pos2::new(rect.min.x + (cx as f32) * cw, rect.min.y + (ry as f32) * ch),
                        Vec2::new(cw, ch),
                    );
                    painter.rect_filled(cell, 0.0, fill_c);
                }
            }
        }
    } else {
        painter.rect_filled(rect, 2.0, fill_c);
    }
    painter.rect_stroke(
        rect,
        2.0,
        Stroke::new(1.0, frame_c),
        egui::StrokeKind::Inside,
    );
}

fn draw_hierarchy_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let mut filter = state.hierarchy.filter().to_owned();
    ui.horizontal(|ui| {
        if ui
            .add(
                egui::TextEdit::singleline(&mut filter)
                    .hint_text("Fuzzy search cells (100k+)")
                    .desired_width(ui.available_width() - 4.0),
            )
            .changed()
        {
            state.hierarchy.set_filter(filter);
        }
    });

    ui.horizontal(|ui| {
        ui.label("Depth:");
        let mut d = if state.max_depth == usize::MAX {
            16i32
        } else {
            (state.max_depth as i32).min(15)
        };
        if ui
            .add(egui::Slider::new(&mut d, 0..=16).custom_formatter(|v, _| {
                if v >= 16.0 {
                    "Full".to_owned()
                } else {
                    format!("{v:.0}")
                }
            }))
            .changed()
        {
            state.max_depth = if d >= 16 { usize::MAX } else { d as usize };
            state.viewport_dirty = true;
            state.minimap_dirty = true;
        }
    });
    ui.separator();

    let Some(db) = state.db.clone() else {
        ui.label(RichText::new("No layout loaded").color(SF_SLATE));
        return;
    };

    let rows = state.hierarchy.visible_rows(&db).to_vec();
    let active_top = state.top_cell;
    let mut toggle_key = None;
    let mut new_top = None;

    TableBuilder::new(ui)
        .striped(true)
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .column(Column::remainder())
        .column(Column::exact(48.0))
        .header(18.0, |mut header| {
            header.col(|ui| {
                ui.label(format!("Cell ({})", rows.len()));
            });
            header.col(|ui| {
                ui.label("Inst");
            });
        })
        .body(|body| {
            body.rows(19.0, rows.len(), |mut row| {
                let item = &rows[row.index()];
                let is_top = active_top == Some(item.cell_id);

                row.col(|ui| {
                    ui.add_space(f32::from(item.depth) * 12.0);
                    if item.has_children {
                        let arrow = if item.expanded { "v" } else { ">" };
                        if ui.small_button(arrow).clicked() {
                            toggle_key = Some(item.node_key);
                        }
                    } else {
                        ui.add_space(16.0);
                    }
                    let txt = RichText::new(&item.name)
                        .monospace()
                        .size(11.0)
                        .color(if is_top { SF_COPPER } else { SF_PAPER });
                    let resp = ui.selectable_label(is_top, txt);
                    if resp.double_clicked() {
                        new_top = Some(item.cell_id);
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Set as Top Cell").clicked() {
                            new_top = Some(item.cell_id);
                            ui.close();
                        }
                    });
                });
                row.col(|ui| {
                    ui.label(
                        RichText::new(format!("x{}", item.instance_count))
                            .monospace()
                            .size(10.5)
                            .color(SF_SLATE),
                    );
                });
            });
        });

    if let Some(k) = toggle_key {
        state.hierarchy.toggle_expand(k);
    }
    if let Some(cid) = new_top {
        state.set_top_cell(cid);
    }
}

fn draw_inspector_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let um = state.um_per_dbu();
    egui::ScrollArea::vertical().show(ui, |ui| {
        egui::CollapsingHeader::new(format!("Selection ({})", state.selection.len()))
            .id_salt("inspector-selection")
            .default_open(true)
            .show(ui, |ui| {
            if state.selection.is_empty() {
                ui.label(RichText::new("Click or box-select shapes in viewport").color(SF_SLATE));
            } else {
                if ui
                    .button("Focus Schematic")
                    .on_hover_text(
                        "Publish the selected nets / instances as a semantic rusteda.focus.v1 \
                         cross-probe for RustSchem (layout DBU only in a layout:<top> hint)",
                    )
                    .clicked()
                {
                    let _ = state.focus_schematic_from_selection();
                }
                let mut zoom_target = None;
                for (i, hit) in state.selection.iter().enumerate().take(16) {
                    let b = hit.world_bbox;
                    let w_um = (b.width() as f64) * um;
                    let h_um = (b.height() as f64) * um;
                    let area = w_um * h_um;
                    let perim = 2.0 * (w_um + h_um);
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("#{i} {:?} {}", hit.kind, hit.layer))
                                    .strong()
                                    .color(SF_COPPER),
                            );
                            if ui.small_button("Zoom").clicked() {
                                zoom_target = Some(b);
                            }
                        });
                        ui.label(
                            RichText::new(&hit.instance_path)
                                .monospace()
                                .size(10.5)
                                .color(SF_MINT),
                        );
                        ui.label(
                            RichText::new(format!(
                                "DBU: [{}, {}, {}, {}]",
                                b.min_x, b.min_y, b.max_x, b.max_y
                            ))
                            .monospace()
                            .size(10.5),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Size: {w_um:.3} x {h_um:.3} um | Area: {area:.4} um2 | Perim: {perim:.3} um"
                            ))
                            .size(10.5)
                            .color(SF_SLATE),
                        );
                        if matches!(hit.kind, PickShapeKind::Polygon | PickShapeKind::Path)
                            && !hit.world_vertices.is_empty()
                        {
                            ui.label(
                                RichText::new(format!("Vertices: {}", hit.world_vertices.len()))
                                    .size(10.0)
                                    .color(SF_SLATE),
                            );
                        }
                    });
                }
                if let Some(b) = zoom_target {
                    state.zoom_to_rect(b, 0.35);
                }
            }
        });

        ui.separator();
        egui::CollapsingHeader::new(format!("Rulers ({})", state.rulers.len()))
            .id_salt("inspector-rulers")
            .default_open(true)
            .show(ui, |ui| {
            let mut remove_idx = None;
            for (i, r) in state.rulers.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{}: {}", r.label, r.format_distance(um)))
                            .monospace()
                            .size(10.5)
                            .color(SF_MINT),
                    );
                    if ui.small_button("x").clicked() {
                        remove_idx = Some(i);
                    }
                });
            }
            if let Some(i) = remove_idx {
                state.rulers.remove(i);
            }
        });

        ui.separator();
        ui.collapsing(format!("Bookmarks ({})", state.bookmarks.len()), |ui| {
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut state.bookmark_input)
                        .hint_text("Bookmark name...")
                        .desired_width(120.0),
                );
                if ui.small_button("Save").clicked() {
                    let name = if state.bookmark_input.trim().is_empty() {
                        format!("View {}", state.bookmarks.len() + 1)
                    } else {
                        state.bookmark_input.trim().to_owned()
                    };
                    state.bookmarks.push(Bookmark {
                        name,
                        center_x: state.camera.center_x,
                        center_y: state.camera.center_y,
                        dbu_per_pixel: state.camera.dbu_per_pixel,
                    });
                    state.bookmark_input.clear();
                }
            });
            let mut jump = None;
            for bm in &state.bookmarks {
                if ui.selectable_label(false, &bm.name).clicked() {
                    jump = Some((bm.center_x, bm.center_y, bm.dbu_per_pixel));
                }
            }
            if let Some((cx, cy, dpp)) = jump {
                state.target_camera.center_x = cx;
                state.target_camera.center_y = cy;
                state.target_camera.dbu_per_pixel = dpp;
                state.viewport_dirty = true;
            }
        });

        if state.diff_db.is_some() {
            ui.separator();
            ui.collapsing(format!("XOR Diff Tiles ({})", state.diff_tiles.len()), |ui| {
                let mut jump_box = None;
                for tile in &state.diff_tiles {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("{} (delta {})", tile.label, tile.score))
                                .monospace()
                                .size(10.5)
                                .color(SF_COPPER),
                        );
                        if ui.small_button("Jump").clicked() {
                            jump_box = Some(tile.bbox);
                        }
                    });
                }
                if let Some(b) = jump_box {
                    state.diff_enabled = true;
                    state.zoom_to_rect(b, 0.10);
                }
            });
        }
    });
}

fn draw_minimap_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &ViewportBridge) {
    let avail = ui.available_size();
    let side = avail.x.min(avail.y).max(64.0);
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(avail.x, side), Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, SF_INK);

    if let Some(tex_id) = bridge.minimap_tex_id {
        painter.image(
            tex_id,
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
    }

    let (Some(db), Some(top_id)) = (state.db.as_ref(), state.top_cell) else {
        return;
    };
    let top_box = db.cells[top_id.index()].bbox;
    if top_box.is_empty() {
        return;
    }

    let mini_cam = CameraState::fit_rect(
        top_box,
        rect.width().max(1.0) as u32,
        rect.height().max(1.0) as u32,
        0.04,
    );

    // Draw current viewport indicator rectangle on minimap
    let vp = state.camera.visible_world_rect();
    let (sx0, sy0) = mini_cam.world_to_screen(vp.min_x as f64, vp.max_y as f64);
    let (sx1, sy1) = mini_cam.world_to_screen(vp.max_x as f64, vp.min_y as f64);
    let vp_rect = Rect::from_two_pos(
        Pos2::new(rect.min.x + sx0 as f32, rect.min.y + sy0 as f32),
        Pos2::new(rect.min.x + sx1 as f32, rect.min.y + sy1 as f32),
    )
    .intersect(rect);
    painter.rect_stroke(
        vp_rect,
        1.0,
        Stroke::new(1.8, SF_COPPER),
        egui::StrokeKind::Inside,
    );

    // Drag/click on minimap pans main camera instantaneously
    if response.clicked() || response.dragged() {
        if let Some(pos) = response.interact_pointer_pos() {
            let lx = f64::from(pos.x - rect.min.x);
            let ly = f64::from(pos.y - rect.min.y);
            let (wx, wy) = mini_cam.screen_to_world(lx, ly);
            state.target_camera.center_x = wx;
            state.target_camera.center_y = wy;
            state.camera.center_x = wx;
            state.camera.center_y = wy;
            state.viewport_dirty = true;
        }
    }
}

fn draw_command_palette(
    ctx: &egui::Context,
    state: &mut WorkbenchState,
    dock_state: &mut DockState<DockTab>,
    bridge: &mut ViewportBridge,
) {
    if !state.command_palette_open {
        return;
    }
    let mut open = true;
    let c = cmd_prefix();
    egui::Window::new("Command Palette")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 64.0))
        .fixed_size(Vec2::new(380.0, 320.0))
        .show(ctx, |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut state.command_query)
                    .hint_text("Type a command...")
                    .desired_width(f32::INFINITY),
            );
            ui.separator();
            let q = state.command_query.trim().to_ascii_lowercase();
            let cmds = [
                (format!("File: Open Layout... ({c}+O)"), "open"),
                (
                    format!("File: Open XOR Diff Reference... ({c}+Shift+D)"),
                    "open_diff",
                ),
                (
                    format!("File: Load Layer Properties (.lyp)... ({c}+Shift+L)"),
                    "load_lyp",
                ),
                (
                    "File: Save Layer Properties (.lyp)...".to_owned(),
                    "save_lyp",
                ),
                (
                    format!("File: Export Viewport PNG... ({c}+E)"),
                    "export_png",
                ),
                (
                    "File: Save Zero-Copy Cache (.rlay)...".to_owned(),
                    "save_rlay",
                ),
                (format!("File: Reload Layout ({c}+R)"), "reload"),
                (format!("File: Close Layout ({c}+W)"), "close"),
                (format!("File: Layout Info / Statistics ({c}+I)"), "info"),
                ("View: Zoom Fit (F)".to_owned(), "fit"),
                ("View: Full Hierarchy (*)".to_owned(), "full_hier"),
                ("View: Top Cell Only (0)".to_owned(), "top_hier"),
                ("Tool: Magnetic Ruler (R)".to_owned(), "ruler"),
                ("Tool: Select (S)".to_owned(), "select"),
                ("Tool: Zoom Box (Z)".to_owned(), "zoombox"),
                (
                    "Edit: Clear All Rulers (Shift+K)".to_owned(),
                    "clear_rulers",
                ),
                ("Layers: Show All Layers".to_owned(), "layers_all"),
                ("Layers: Hide All Layers".to_owned(), "layers_none"),
                (
                    "Layers: Invert Layer Visibility".to_owned(),
                    "layers_invert",
                ),
                ("View: Toggle Dark/Light Theme".to_owned(), "theme"),
                ("Edit: Go To Coordinate (G)".to_owned(), "goto"),
                ("Window: Reset Panel Layout".to_owned(), "reset_layout"),
                ("Help: Keyboard Shortcuts (F1)".to_owned(), "shortcuts"),
            ];
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (label, id) in &cmds {
                    if !q.is_empty() && !label.to_ascii_lowercase().contains(&q) {
                        continue;
                    }
                    if ui.selectable_label(false, label).clicked() {
                        match *id {
                            "open" => bridge.push_action(AppAction::OpenLayoutDialog),
                            "open_diff" => bridge.push_action(AppAction::OpenDiffDialog),
                            "load_lyp" => bridge.push_action(AppAction::LoadLypDialog),
                            "save_lyp" => bridge.push_action(AppAction::SaveLypDialog),
                            "export_png" => bridge.push_action(AppAction::ExportPngDialog),
                            "save_rlay" => bridge.push_action(AppAction::SaveRlayDialog),
                            "reload" => state.reload_primary_layout(),
                            "close" => state.close_primary_layout(),
                            "info" => state.info_modal_open = true,
                            "fit" => state.zoom_fit(),
                            "full_hier" => {
                                state.max_depth = usize::MAX;
                                state.viewport_dirty = true;
                                state.minimap_dirty = true;
                            }
                            "top_hier" => {
                                state.max_depth = 0;
                                state.viewport_dirty = true;
                                state.minimap_dirty = true;
                            }
                            "ruler" => state.tool = ActiveTool::Ruler,
                            "select" => state.tool = ActiveTool::Select,
                            "zoombox" => state.tool = ActiveTool::ZoomBox,
                            "clear_rulers" => {
                                state.rulers.clear();
                                state.active_ruler_start = None;
                            }
                            "layers_all" => state.set_all_layers_visible(true),
                            "layers_none" => state.set_all_layers_visible(false),
                            "layers_invert" => state.invert_layer_visibility(),
                            "theme" => {
                                state.toggle_theme();
                                bridge.theme_changed = true;
                            }
                            "goto" => state.goto_open = true,
                            "reset_layout" => *dock_state = default_dock_state(),
                            "shortcuts" => state.shortcuts_modal_open = true,
                            _ => {}
                        }
                        state.command_palette_open = false;
                        state.command_query.clear();
                    }
                }
            });
        });
    if !open {
        state.command_palette_open = false;
    }
}

fn draw_goto_modal(ctx: &egui::Context, state: &mut WorkbenchState) {
    if !state.goto_open {
        return;
    }
    let mut open = true;
    egui::Window::new("Go To Coordinate (um)")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            egui::Grid::new("goto-grid").num_columns(2).show(ui, |ui| {
                ui.label("Center X (um):");
                ui.text_edit_singleline(&mut state.goto_x_um);
                ui.end_row();
                ui.label("Center Y (um):");
                ui.text_edit_singleline(&mut state.goto_y_um);
                ui.end_row();
                ui.label("Window Span (um):");
                ui.text_edit_singleline(&mut state.goto_span_um);
                ui.end_row();
            });
            ui.horizontal(|ui| {
                if ui.button("Jump").clicked() {
                    let um = state.um_per_dbu().max(1e-9);
                    if let (Ok(x), Ok(y), Ok(span)) = (
                        state.goto_x_um.trim().parse::<f64>(),
                        state.goto_y_um.trim().parse::<f64>(),
                        state.goto_span_um.trim().parse::<f64>(),
                    ) {
                        let half = (span.abs().max(0.01) * 0.5 / um).round() as i64;
                        let cx = (x / um).round() as i64;
                        let cy = (y / um).round() as i64;
                        state.zoom_to_rect(
                            RectI64::new(cx - half, cy - half, cx + half, cy + half),
                            0.0,
                        );
                        state.goto_open = false;
                    }
                }
                if ui.button("Cancel").clicked() {
                    state.goto_open = false;
                }
            });
        });
    if !open {
        state.goto_open = false;
    }
}

fn draw_parasitics_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let has_db = state.db.is_some();
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("PDK:").strong().size(11.5));
        egui::ComboBox::from_id_salt("pex-pdk")
            .width(92.0)
            .selected_text(state.pex_config.pdk.as_str())
            .show_ui(ui, |ui| {
                for pdk in ["auto", "sky130A", "ihp-sg13g2", "gf180mcuD"] {
                    ui.selectable_value(&mut state.pex_config.pdk, pdk.to_owned(), pdk);
                }
            });

        egui::ComboBox::from_id_salt("pex-corner")
            .width(56.0)
            .selected_text(state.pex_config.corner.as_str())
            .show_ui(ui, |ui| {
                for c in [Corner::Min, Corner::Nom, Corner::Max] {
                    ui.selectable_value(&mut state.pex_config.corner, c, c.as_str());
                }
            });

        egui::ComboBox::from_id_salt("pex-engine")
            .width(86.0)
            .selected_text(match state.pex_config.engine {
                SolverEngine::Pex25d => "2.5D+FVM",
                SolverEngine::Field3dFd => "3D-FD",
                SolverEngine::Field3dBem => "3D-BEM",
                SolverEngine::Hybrid => "Hybrid",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut state.pex_config.engine,
                    SolverEngine::Pex25d,
                    "2.5D+FVM",
                );
                ui.selectable_value(
                    &mut state.pex_config.engine,
                    SolverEngine::Field3dFd,
                    "3D-FD",
                );
                ui.selectable_value(
                    &mut state.pex_config.engine,
                    SolverEngine::Field3dBem,
                    "3D-BEM",
                );
                ui.selectable_value(&mut state.pex_config.engine, SolverEngine::Hybrid, "Hybrid");
            });

        egui::ComboBox::from_id_salt("pex-mode")
            .width(52.0)
            .selected_text(state.pex_config.mode.as_str())
            .show_ui(ui, |ui| {
                for m in [
                    ExtractionMode::C,
                    ExtractionMode::CC,
                    ExtractionMode::R,
                    ExtractionMode::RC,
                    ExtractionMode::RCC,
                ] {
                    ui.selectable_value(&mut state.pex_config.mode, m, m.as_str());
                }
            });
    });

    ui.horizontal(|ui| {
        if ui
            .add_enabled(has_db, egui::Button::new("Extract Top Cell"))
            .clicked()
        {
            state.run_pex(false);
        }
        if ui
            .add_enabled(has_db, egui::Button::new("Extract Viewport"))
            .clicked()
        {
            state.run_pex(true);
        }
        if state.pex_output.is_some() && ui.button("Clear").clicked() {
            state.pex_output = None;
            state.pex_error = None;
            state.cross_probe_highlights.clear();
            state.viewport_dirty = true;
        }
    });

    if let Some(ref err) = state.pex_error {
        ui.label(RichText::new(err).color(SF_COPPER).size(11.5));
    }

    let mut focus_req: Option<([i64; 4], String, &'static str)> = None;

    if let Some(ref out) = state.pex_output {
        let ov = &out.overlay;
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "{} | {} | {:.1} ms",
                    ov.pdk, ov.engine, out.elapsed_ms
                ))
                .monospace()
                .size(11.0)
                .color(SF_MINT),
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "Nets: {}  Devs: {}  Cgnd: {:.2} fF  Ccc: {:.2} fF  R: {:.1} Ohm",
                    ov.nets.len(),
                    ov.device_count,
                    ov.total_ground_ff,
                    ov.total_coupling_ff,
                    ov.total_resistance_ohm,
                ))
                .monospace()
                .size(11.0),
            );
        });

        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Filter:");
            ui.text_edit_singleline(&mut state.pex_filter);
        });

        let filter_lc = state.pex_filter.trim().to_ascii_lowercase();
        let net_names: std::collections::HashMap<u32, &str> = ov
            .nets
            .iter()
            .map(|n| (n.net_id, n.name.as_str()))
            .collect();

        ui.label(
            RichText::new("Extracted Nets (click to zoom)")
                .strong()
                .size(11.5),
        );
        egui::ScrollArea::vertical()
            .id_salt("pex-nets-scroll")
            .max_height(180.0)
            .show(ui, |ui| {
                TableBuilder::new(ui)
                    .striped(true)
                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                    .column(Column::remainder().at_least(70.0))
                    .column(Column::auto().at_least(52.0))
                    .column(Column::auto().at_least(52.0))
                    .column(Column::auto().at_least(52.0))
                    .header(18.0, |mut hdr| {
                        hdr.col(|ui| {
                            ui.strong("Net");
                        });
                        hdr.col(|ui| {
                            ui.strong("Cgnd");
                        });
                        hdr.col(|ui| {
                            ui.strong("Ccc");
                        });
                        hdr.col(|ui| {
                            ui.strong("R(Ohm)");
                        });
                    })
                    .body(|mut body| {
                        for n in &ov.nets {
                            if !filter_lc.is_empty()
                                && !n.name.to_ascii_lowercase().contains(&filter_lc)
                            {
                                continue;
                            }
                            body.row(18.0, |mut row| {
                                row.col(|ui| {
                                    if ui
                                        .selectable_label(false, &n.name)
                                        .on_hover_text("Click to highlight & zoom to net")
                                        .clicked()
                                    {
                                        let bb = n.bbox;
                                        focus_req = Some((
                                            [bb.lx, bb.ly, bb.ux, bb.uy],
                                            format!(
                                                "NET {} (Ctot={:.2} fF, R={:.1} Ohm)",
                                                n.name, n.total_ff, n.resistance_ohm
                                            ),
                                            "#3DD9B6",
                                        ));
                                    }
                                });
                                row.col(|ui| {
                                    ui.monospace(format!("{:.2}", n.ground_ff));
                                });
                                row.col(|ui| {
                                    ui.monospace(format!("{:.2}", n.coupling_ff));
                                });
                                row.col(|ui| {
                                    ui.monospace(format!("{:.1}", n.resistance_ohm));
                                });
                            });
                        }
                    });
            });

        if !ov.hotspots.is_empty() {
            ui.separator();
            ui.label(
                RichText::new("Top Coupling Hotspots (click to zoom)")
                    .strong()
                    .size(11.5),
            );
            egui::ScrollArea::vertical()
                .id_salt("pex-hotspots-scroll")
                .max_height(130.0)
                .show(ui, |ui| {
                    for hs in ov.hotspots.iter().take(24) {
                        let na = net_names.get(&hs.net_a).copied().unwrap_or("?");
                        let nb = net_names.get(&hs.net_b).copied().unwrap_or("?");
                        let label = format!("{na} <-> {nb}  {:.3} fF", hs.cap_ff);
                        if ui.selectable_label(false, &label).clicked() {
                            let lx = hs.anchor_a[0].min(hs.anchor_b[0]) - 200;
                            let ly = hs.anchor_a[1].min(hs.anchor_b[1]) - 200;
                            let ux = hs.anchor_a[0].max(hs.anchor_b[0]) + 200;
                            let uy = hs.anchor_a[1].max(hs.anchor_b[1]) + 200;
                            focus_req = Some((
                                [lx, ly, ux, uy],
                                format!("CC {na} <-> {nb}: {:.3} fF", hs.cap_ff),
                                "#E07A5F",
                            ));
                        }
                    }
                });
        }
    } else {
        ui.separator();
        ui.label(
            RichText::new(
                "Run RustRCX directly on the loaded GDSII/OASIS/.rlay cell (2.5D+FVM, 3D-FD, 3D-BEM, or Hybrid).",
            )
            .size(11.5)
            .color(SF_SLATE),
        );
    }

    if let Some((bbox, label, color)) = focus_req {
        state.focus_pex_bbox(bbox, label, color);
    }
}
