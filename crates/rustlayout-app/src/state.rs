// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Core workbench application state (fully decoupled from OS windowing so it can be unit- and
//! stress-tested headlessly at 100k+ cells / 200+ layers).

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustlayout_core::{CameraState, LayerKey, LayoutOverlay, PointI64, RectI64, ResourceLimits};
use rustlayout_db::{LayoutDb, PickHit, pick_box, pick_point};
use rustlayout_gds::CellId;
use rustlayout_render::{RenderOptions, RenderStats};
use rustlayout_style::{LayerStyleTable, PdkPreset, Rgba8};

use crate::edit::LayoutEditor;
use crate::focus::{
    FOCUS_ORIGIN_RUSTLAYOUT, FocusMessage, FocusPayload, FocusResolution, FocusSession,
    FocusVerdict, layout_focus_message, layout_hint_rect, resolve_focus, write_focus_message,
};
use crate::hierarchy::HierarchyModel;
use crate::loader::{BackgroundLoader, FocusWatcher, LoadEvent, LoadTarget};
use crate::pex::{PexRunConfig, PexRunOutput, run_layout_pex};
use crate::tools::{
    ActiveTool, Bookmark, CrossProbeFocus, CrossProbeHighlight, DiffTile, Ruler, SnapPoint,
    ViewHistory, compute_diff_tiles, snap_point_in_db,
};

/// Highlight color of a hint-only cross-probe box (e.g. a DRC marker without a semantic match).
const HINT_HIGHLIGHT_COLOR: &str = "#F9A825";

/// Startup launch configuration for `rustlayout view`.
#[derive(Debug, Clone)]
pub struct LaunchConfig {
    /// Optional primary `.gds` / `.gds.gz` / `.oas` / `.rlay` file to open immediately.
    pub file: Option<PathBuf>,
    /// Validated analysis overlays for the initial layout.
    pub overlays: Vec<LayoutOverlay>,
    /// Optional KLayout `.lyp` layer properties file.
    pub lyp: Option<PathBuf>,
    /// Optional PDK style preset (`Auto` by default).
    pub preset: PdkPreset,
    /// Optional top cell name override.
    pub top_cell: Option<String>,
    /// Optional secondary reference layout for real-time GPU Visual XOR Diff (`--diff`).
    pub diff_file: Option<PathBuf>,
    /// Optional focus file to watch for cross-probing: semantic `rusteda.focus.v1` messages
    /// (`RustSchem`, `RustROAD`, `RustSTA`) or legacy `rustlayout.focus.v1` DBU payloads. It is
    /// also the bus that `Focus Schematic` publishes to.
    pub watch_focus: Option<PathBuf>,
    /// Hard VRAM budget ceiling in MiB (`1024` default).
    pub max_vram_mib: u64,
    /// Initial HLOD threshold in physical pixels (`2.0` default).
    pub lod_px: f64,
    /// Optional JSON file path used to persist the `File -> Open Recent` MRU list.
    pub recent_store_path: Option<PathBuf>,
}

impl Default for LaunchConfig {
    fn default() -> Self {
        Self {
            file: None,
            overlays: Vec::new(),
            lyp: None,
            preset: PdkPreset::Auto,
            top_cell: None,
            diff_file: None,
            watch_focus: None,
            max_vram_mib: 1024,
            lod_px: 2.0,
            recent_store_path: None,
        }
    }
}

/// Returns the default per-user JSON path for persisting `File -> Open Recent` entries.
#[must_use]
pub fn default_recent_store_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return Some(PathBuf::from(xdg).join("rustlayout").join("recent.json"));
        }
    }
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join("rustlayout")
            .join("recent.json")
    })
}

/// Maximum number of entries retained in `File -> Open Recent`.
const MAX_RECENT_FILES: usize = 10;

/// Complete mutable state of the RustLayout interactive workbench.
pub struct WorkbenchState {
    /// Active primary spatial database (`None` while loading or empty).
    pub db: Option<Arc<LayoutDb>>,
    /// Analysis overlays on the active layout's DBU grid.
    pub overlays: Vec<LayoutOverlay>,
    /// Path of the active primary layout.
    pub primary_path: Option<PathBuf>,
    /// Active diff reference database (`--diff`).
    pub diff_db: Option<Arc<LayoutDb>>,
    /// Path of the diff layout.
    pub diff_path: Option<PathBuf>,
    /// Whether real-time GPU XOR Diff mode is currently active.
    pub diff_enabled: bool,
    /// Precomputed differing tile regions for quick XOR Diff jumping.
    pub diff_tiles: Vec<DiffTile>,
    /// Current cursor index inside `diff_tiles` for Next/Previous Diff Tile navigation.
    pub diff_tile_cursor: usize,
    /// Recently opened layout files (MRU order, up to 10 entries).
    pub recent_files: Vec<PathBuf>,
    /// Optional disk path for persisting `recent_files`.
    recent_store_path: Option<PathBuf>,
    /// Show the quick-access CAD toolbar below the menu bar.
    pub show_toolbar: bool,
    /// Layout Info / Statistics modal (`Cmd/Ctrl+I`) open flag.
    pub info_modal_open: bool,
    /// Keyboard Shortcuts reference modal (`F1`) open flag.
    pub shortcuts_modal_open: bool,
    /// About RustLayout modal open flag.
    pub about_modal_open: bool,
    /// Active GPU adapter and graphics backend description (populated by window runner).
    pub gpu_info: String,
    /// True whenever the OS window title should be refreshed to reflect loaded files/diff state.
    pub window_title_dirty: bool,
    /// Currently displayed top cell ID.
    pub top_cell: Option<CellId>,
    /// Requested top cell override name from CLI.
    pub requested_top_name: Option<String>,
    /// Current rendered camera.
    pub camera: CameraState,
    /// Target camera for smooth exponential damping (equals `camera` when at rest!).
    pub target_camera: CameraState,
    /// True while user is actively panning/zooming (uses faster `lod_px`).
    pub in_motion: bool,
    /// Active layer style & Z-order table.
    pub styles: LayerStyleTable,
    /// Active PDK preset selection.
    pub preset: PdkPreset,
    /// Optional `.lyp` path override.
    pub lyp_path: Option<PathBuf>,
    /// Filter query in the Layer Properties panel.
    pub layer_filter: String,
    /// Optional soloed layer (clicking solo again restores all previously visible layers).
    pub solo_layer: Option<LayerKey>,
    /// Saved visibility snapshot before entering solo mode.
    solo_saved_visibility: Vec<(LayerKey, bool)>,
    /// Virtualized cell hierarchy tree model.
    pub hierarchy: HierarchyModel,
    /// Active CAD interaction tool.
    pub tool: ActiveTool,
    /// Hierarchy traversal depth cap (`usize::MAX` = Full).
    pub max_depth: usize,
    /// HLOD threshold in pixels during motion.
    pub lod_px: f64,
    /// Draw 32x32 stipples toggle.
    pub draw_stipples: bool,
    /// Draw crisp 1px borders toggle.
    pub draw_borders: bool,
    /// Draw coordinate grid & scale bar overlay.
    pub show_grid: bool,
    /// Draw live FPS / VRAM / draw-call telemetry HUD overlay.
    pub show_hud: bool,
    /// Draw cell instance bounding boxes overlay.
    pub show_cell_boxes: bool,
    /// Dark (`true`) vs light (`false`) Signal Forge v2 theme.
    pub dark_theme: bool,
    /// Currently hovered world cursor coordinate in exact DBU.
    pub cursor_world: Option<PointI64>,
    /// Active magnetic snap point when `tool == ActiveTool::Ruler`.
    pub snap_point: Option<SnapPoint>,
    /// Start point of an in-progress ruler drag/click.
    pub active_ruler_start: Option<PointI64>,
    /// Persistent rulers list (`Shift+K` clears).
    pub rulers: Vec<Ruler>,
    /// Drag start/current screen coordinates for zoom-box or box-select.
    pub drag_box_world: Option<(PointI64, PointI64)>,
    /// Currently selected shape hits in the Inspector panel.
    pub selection: Vec<PickHit>,
    /// Saved camera bookmarks.
    pub bookmarks: Vec<Bookmark>,
    /// New bookmark name input buffer.
    pub bookmark_input: String,
    /// Camera back/forward history (`[` and `]`).
    pub history: ViewHistory,
    /// Command palette (`Cmd/Ctrl+K`) open flag & search buffer.
    pub command_palette_open: bool,
    /// Command palette query string.
    pub command_query: String,
    /// Go-to-coordinate (`G`) modal open flag & text fields (`x_um`, `y_um`, `span_um`).
    pub goto_open: bool,
    /// Go-to X coordinate in micrometers.
    pub goto_x_um: String,
    /// Go-to Y coordinate in micrometers.
    pub goto_y_um: String,
    /// Go-to window span in micrometers.
    pub goto_span_um: String,
    /// Cross-probe highlights pushed via `--watch-focus`.
    pub cross_probe_highlights: Vec<CrossProbeHighlight>,
    /// Active `RustRCX` parasitic extraction settings for the Parasitics dock panel.
    pub pex_config: PexRunConfig,
    /// Latest `RustRCX` parasitic extraction result (devices, nets, coupling hotspots).
    pub pex_output: Option<PexRunOutput>,
    /// Last `RustRCX` extraction error message, if any.
    pub pex_error: Option<String>,
    /// Filter query for the Parasitics net table.
    pub pex_filter: String,
    /// Live status / loading banner text.
    pub status_message: String,
    /// True while a background loader thread is running.
    pub is_loading: bool,
    /// Most recent frame GPU telemetry.
    pub last_render_stats: RenderStats,
    /// Rolling smoothed FPS estimate.
    pub smoothed_fps: f64,
    /// Configured VRAM budget ceiling in MiB.
    pub max_vram_mib: u64,
    /// Monotonic counter incremented whenever layout/top/styles change and GPU redraw is needed.
    pub viewport_dirty: bool,
    /// Monotonic counter incremented whenever the minimap thumbnail needs re-rendering.
    pub minimap_dirty: bool,
    /// True when the renderer's VRAM caches must be cleared (new primary layout loaded).
    pub needs_renderer_reset: bool,
    /// Non-blocking background layout loader.
    pub loader: BackgroundLoader,
    /// Optional cross-probe JSON focus file watcher.
    pub focus_watcher: Option<FocusWatcher>,
    /// Semantic cross-probe endpoint (`origin = "rustlayout"`): Lamport `seq` for outgoing
    /// messages, echo / replay suppression for incoming ones.
    pub focus_session: FocusSession,
    /// Accepted semantic focus that arrived before a layout was loaded (applied on load).
    pub pending_focus: Option<FocusMessage>,
    /// Interactive `.rlayout` editor (present when an editable document is open).
    pub editor: Option<LayoutEditor>,
    /// Amber ECO banner: the schematic changed since the last `sdl sync`, or the layout has
    /// changes to back-annotate (`None`: in sync or no sync ledger).
    pub eco_banner: Option<String>,
    /// In-progress `DrawPath` vertices (world DBU).
    pub edit_path_points: Vec<PointI64>,
    /// Press origin of an in-progress `Move` / `Stretch` drag (world DBU).
    pub edit_drag_start: Option<PointI64>,
    /// EM (RustEMS) dock state: run settings, background job, last result.
    pub em: crate::em::EmPanel,
}

/// Default bus for `Focus Schematic` when no focus file is watched: `$RUSTLAYOUT_SCHEM_FOCUS`,
/// else the `RustSchem` default `<temp dir>/rustschem-cross-probe/layout_focus.json`.
#[must_use]
pub fn default_schematic_focus_path() -> PathBuf {
    std::env::var_os("RUSTLAYOUT_SCHEM_FOCUS")
        .filter(|v| !v.is_empty())
        .map_or_else(
            || {
                std::env::temp_dir()
                    .join("rustschem-cross-probe")
                    .join("layout_focus.json")
            },
            PathBuf::from,
        )
}

/// What [`WorkbenchState::apply_semantic_focus`] did with an incoming message.
#[derive(Debug, Clone)]
pub enum SemanticFocusOutcome {
    /// Dropped: our own echo or a stale replay.
    Ignored(FocusVerdict),
    /// Accepted while no layout is open; applied when one loads.
    Pending,
    /// Resolved against the open layout.
    Applied {
        /// Per-target resolution (highlights in exact DBU, found / missing).
        resolution: FocusResolution,
        /// Whether a `layout:<top>` hint bbox was honored.
        used_layout_hint: bool,
    },
}

impl std::fmt::Debug for WorkbenchState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkbenchState")
            .field("primary_path", &self.primary_path)
            .field("top_cell", &self.top_cell)
            .field("tool", &self.tool)
            .field("is_loading", &self.is_loading)
            .field("editing", &self.editor.is_some())
            .finish()
    }
}

impl WorkbenchState {
    /// Creates initial workbench state and immediately launches background file loading if given.
    #[must_use]
    pub fn new(cfg: LaunchConfig) -> Self {
        let mut styles = match cfg.lyp.as_deref() {
            Some(p) => {
                LayerStyleTable::from_lyp_file(p).unwrap_or_else(|_| cfg.preset.build_table())
            }
            None => cfg.preset.build_table(),
        };
        styles.background = Rgba8::SIGNAL_FORGE_INK;

        let loader = BackgroundLoader::new(ResourceLimits::standard());
        let focus_watcher = cfg.watch_focus.clone().map(FocusWatcher::new);
        let recent_files = cfg
            .recent_store_path
            .as_deref()
            .and_then(load_recent_list)
            .unwrap_or_default();

        let mut st = Self {
            db: None,
            overlays: cfg.overlays,
            primary_path: cfg.file.clone(),
            diff_db: None,
            diff_path: cfg.diff_file.clone(),
            diff_enabled: cfg.diff_file.is_some(),
            diff_tiles: Vec::new(),
            diff_tile_cursor: 0,
            recent_files,
            recent_store_path: cfg.recent_store_path,
            show_toolbar: true,
            info_modal_open: false,
            shortcuts_modal_open: false,
            about_modal_open: false,
            gpu_info: "Headless / Uninitialized".to_owned(),
            window_title_dirty: true,
            top_cell: None,
            requested_top_name: cfg.top_cell,
            camera: CameraState::new(0.0, 0.0, 10.0, 1280, 800),
            target_camera: CameraState::new(0.0, 0.0, 10.0, 1280, 800),
            in_motion: false,
            styles,
            preset: cfg.preset,
            lyp_path: cfg.lyp,
            layer_filter: String::new(),
            solo_layer: None,
            solo_saved_visibility: Vec::new(),
            hierarchy: HierarchyModel::new(),
            tool: ActiveTool::Navigate,
            max_depth: usize::MAX,
            lod_px: cfg.lod_px,
            draw_stipples: true,
            draw_borders: true,
            show_grid: true,
            show_hud: true,
            show_cell_boxes: false,
            dark_theme: true,
            cursor_world: None,
            snap_point: None,
            active_ruler_start: None,
            rulers: Vec::new(),
            drag_box_world: None,
            selection: Vec::new(),
            bookmarks: Vec::new(),
            bookmark_input: String::new(),
            history: ViewHistory::default(),
            command_palette_open: false,
            command_query: String::new(),
            goto_open: false,
            goto_x_um: "0.0".to_owned(),
            goto_y_um: "0.0".to_owned(),
            goto_span_um: "50.0".to_owned(),
            cross_probe_highlights: Vec::new(),
            pex_config: PexRunConfig {
                preset_hint: cfg.preset,
                ..PexRunConfig::default()
            },
            pex_output: None,
            pex_error: None,
            pex_filter: String::new(),
            status_message: "Ready — use File > Open Layout or drop a .gds / .oas / .rlay file"
                .to_owned(),
            is_loading: false,
            last_render_stats: RenderStats::default(),
            smoothed_fps: 0.0,
            max_vram_mib: cfg.max_vram_mib,
            viewport_dirty: true,
            minimap_dirty: true,
            needs_renderer_reset: false,
            loader,
            focus_watcher,
            focus_session: FocusSession::new(FOCUS_ORIGIN_RUSTLAYOUT),
            pending_focus: None,
            editor: None,
            eco_banner: None,
            edit_path_points: Vec::new(),
            edit_drag_start: None,
            em: crate::em::EmPanel::default(),
        };

        if let Some(ref p) = cfg.file {
            st.open_file_async(p.clone(), LoadTarget::Primary);
        }
        if let Some(ref d) = cfg.diff_file {
            st.open_file_async(d.clone(), LoadTarget::Diff);
        }
        st
    }

    /// Starts asynchronous loading of a layout or synchronously applies a `.lyp` file.
    pub fn open_file_async(&mut self, path: PathBuf, target: LoadTarget) {
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lyp"))
        {
            self.load_lyp(&path);
            return;
        }
        if target == LoadTarget::Primary && rustlayout_edit::is_rlayout_path(&path) {
            // Editable analog-scale documents compile in milliseconds: open synchronously so
            // the editor and the GPU database are attached atomically.
            self.open_rlayout(&path);
            return;
        }
        self.is_loading = true;
        self.status_message = format!("Loading {}...", path.display());
        self.loader.load_async(target, path);
    }

    /// Loads a KLayout `.lyp` file and preserves any discovered layout layers.
    pub fn load_lyp(&mut self, path: &Path) {
        match LayerStyleTable::from_lyp_file(path) {
            Ok(mut table) => {
                table.background = if self.dark_theme {
                    Rgba8::SIGNAL_FORGE_INK
                } else {
                    Rgba8::WHITE
                };
                if let Some(ref db) = self.db {
                    table.ensure_layers(&db.layers);
                }
                if let Some(ref ddb) = self.diff_db {
                    table.ensure_layers(&ddb.layers);
                }
                self.styles = table;
                self.lyp_path = Some(path.to_path_buf());
                self.status_message = format!("Loaded layer properties: {}", path.display());
                self.viewport_dirty = true;
                self.minimap_dirty = true;
            }
            Err(e) => {
                self.status_message = format!("Failed to load .lyp: {e}");
            }
        }
    }

    /// Switches to a built-in PDK preset (`Sky130A`, `IhpSg13g2`, `Gf180McuD`, `Canonical`, `Auto`).
    pub fn apply_preset(&mut self, preset: PdkPreset) {
        self.preset = preset;
        let mut table = preset.build_table();
        table.background = if self.dark_theme {
            Rgba8::SIGNAL_FORGE_INK
        } else {
            Rgba8::WHITE
        };
        if let Some(ref db) = self.db {
            table.ensure_layers(&db.layers);
        }
        if let Some(ref ddb) = self.diff_db {
            table.ensure_layers(&ddb.layers);
        }
        self.styles = table;
        self.solo_layer = None;
        self.viewport_dirty = true;
        self.minimap_dirty = true;
    }

    /// Drains background loader & cross-probe focus events; returns `true` if redraw is needed.
    pub fn poll_background(&mut self) -> bool {
        let mut changed = false;
        for ev in self.loader.poll_events() {
            changed = true;
            match ev {
                LoadEvent::Started { path, .. } => {
                    self.is_loading = true;
                    self.status_message = format!("Indexing {} in background...", path.display());
                }
                LoadEvent::Finished {
                    target,
                    path,
                    db,
                    elapsed_ms,
                } => {
                    self.is_loading = false;
                    match target {
                        LoadTarget::Primary => {
                            self.editor = None;
                            self.eco_banner = None;
                            self.edit_path_points.clear();
                            self.edit_drag_start = None;
                            self.attach_primary_db(db, path, elapsed_ms);
                        }
                        LoadTarget::Diff => {
                            self.attach_diff_db(db, path, elapsed_ms);
                        }
                    }
                }
                LoadEvent::Failed { path, error, .. } => {
                    self.is_loading = false;
                    self.status_message = format!("Error loading {}: {error}", path.display());
                }
                LoadEvent::CacheSaved {
                    path,
                    bytes,
                    elapsed_ms,
                } => {
                    self.is_loading = false;
                    self.status_message = format!(
                        "Saved .rlay cache {} ({:.1} MiB) in {elapsed_ms:.1} ms",
                        path.file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("cache.rlay"),
                        bytes as f64 / (1024.0 * 1024.0),
                    );
                }
                LoadEvent::CacheSaveFailed { path, error } => {
                    self.is_loading = false;
                    self.status_message =
                        format!("Error saving .rlay cache {}: {error}", path.display());
                }
            }
        }

        let payload = self
            .focus_watcher
            .as_mut()
            .and_then(FocusWatcher::poll_payload);
        match payload {
            Some(FocusPayload::Legacy(focus)) => {
                self.apply_cross_probe_focus(focus);
                changed = true;
            }
            Some(FocusPayload::Semantic(msg)) => {
                changed |= !matches!(
                    self.apply_semantic_focus(msg),
                    SemanticFocusOutcome::Ignored(_)
                );
            }
            None => {}
        }
        changed
    }

    /// Attaches a loaded primary [`LayoutDb`] and fits camera to top cell.
    pub fn attach_primary_db(&mut self, db: Arc<LayoutDb>, path: PathBuf, elapsed_ms: f64) {
        if self
            .primary_path
            .as_ref()
            .is_some_and(|active| active != &path)
        {
            self.overlays.clear();
        }
        let mut overlay_error = None;
        self.overlays
            .retain(|overlay| match overlay.validate_layout_units(db.units) {
                Ok(()) => true,
                Err(error) => {
                    overlay_error.get_or_insert(error);
                    false
                }
            });
        self.styles.ensure_layers(&db.layers);
        let requested_top = self.requested_top_name.take();
        let top_id = requested_top
            .as_deref()
            .and_then(|n| db.cell_id(n))
            .or_else(|| db.primary_top_cell().map(|c| c.id));
        self.hierarchy.reset_for_db(&db);
        self.primary_path = Some(path.clone());
        self.record_recent_file(&path);
        self.top_cell = top_id;
        let rects = db.total_rects();
        let cells = db.cells.len();
        self.db = Some(db);
        self.selection.clear();
        self.needs_renderer_reset = true;
        self.zoom_fit();
        self.camera = self.target_camera;
        self.history.push(&self.camera);
        self.recompute_diff_tiles();
        self.viewport_dirty = true;
        self.minimap_dirty = true;
        self.window_title_dirty = true;
        self.status_message = format!(
            "Loaded {} ({cells} cells, {rects} rects) in {elapsed_ms:.1} ms",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("layout")
        );
        if let Some(error) = overlay_error {
            self.status_message.push_str(&format!(" | {error}"));
        }
        if let Some(msg) = self.pending_focus.take() {
            let loaded = std::mem::take(&mut self.status_message);
            self.show_semantic_focus(&msg);
            self.status_message = format!("{loaded} | {}", self.status_message);
        }
    }

    /// Attaches a loaded secondary [`LayoutDb`] for real-time GPU Visual XOR Diff.
    pub fn attach_diff_db(&mut self, db: Arc<LayoutDb>, path: PathBuf, elapsed_ms: f64) {
        self.styles.ensure_layers(&db.layers);
        self.diff_path = Some(path.clone());
        self.diff_db = Some(db);
        self.diff_enabled = true;
        self.recompute_diff_tiles();
        self.viewport_dirty = true;
        self.window_title_dirty = true;
        self.status_message = format!(
            "XOR Diff reference loaded: {} ({elapsed_ms:.1} ms, {} diff tiles)",
            path.file_name().and_then(|s| s.to_str()).unwrap_or("diff"),
            self.diff_tiles.len()
        );
    }

    /// Recomputes coarse tile-level diff jump-list when both primary and diff DBs are present.
    pub fn recompute_diff_tiles(&mut self) {
        self.diff_tiles.clear();
        self.diff_tile_cursor = 0;
        let (Some(db_a), Some(top_a), Some(db_b)) =
            (self.db.as_ref(), self.top_cell, self.diff_db.as_ref())
        else {
            return;
        };
        let top_b = db_b.primary_top_cell().map(|c| c.id).unwrap_or(CellId(0));
        self.diff_tiles = compute_diff_tiles(db_a, top_a, db_b, top_b, 8);
    }

    /// Unloads the active primary layout and resets selection/hierarchy cleanly.
    pub fn close_primary_layout(&mut self) {
        self.db = None;
        self.editor = None;
        self.eco_banner = None;
        self.edit_path_points.clear();
        self.edit_drag_start = None;
        self.overlays.clear();
        self.primary_path = None;
        self.top_cell = None;
        self.requested_top_name = None;
        self.hierarchy = HierarchyModel::new();
        self.selection.clear();
        self.rulers.clear();
        self.active_ruler_start = None;
        self.drag_box_world = None;
        self.diff_tiles.clear();
        self.diff_tile_cursor = 0;
        self.needs_renderer_reset = true;
        self.viewport_dirty = true;
        self.minimap_dirty = true;
        self.window_title_dirty = true;
        self.status_message = "Closed layout — use File > Open Layout (Cmd/Ctrl+O)".to_owned();
    }

    /// Unloads the secondary XOR diff reference layout and exits XOR diff mode.
    pub fn close_diff_layout(&mut self) {
        self.diff_db = None;
        self.diff_path = None;
        self.diff_enabled = false;
        self.diff_tiles.clear();
        self.diff_tile_cursor = 0;
        self.viewport_dirty = true;
        self.window_title_dirty = true;
        self.status_message = "Closed XOR Diff reference layout".to_owned();
    }

    /// Reloads the active primary layout asynchronously from disk.
    pub fn reload_primary_layout(&mut self) {
        let Some(path) = self.primary_path.clone() else {
            self.status_message = "No layout open to reload".to_owned();
            return;
        };
        self.open_file_async(path, LoadTarget::Primary);
    }

    /// Writes the active layer style table to a KLayout `.lyp` XML file on disk.
    pub fn save_lyp(&mut self, path: &Path) {
        let xml = self.styles.to_lyp_xml();
        match std::fs::write(path, xml) {
            Ok(()) => {
                self.lyp_path = Some(path.to_path_buf());
                self.status_message = format!("Saved layer properties: {}", path.display());
            }
            Err(e) => {
                self.status_message = format!("Failed to save .lyp: {e}");
            }
        }
    }

    /// Saves the active primary layout database as a zero-copy `.rlay` cache in the background.
    pub fn save_rlay_async(&mut self, path: PathBuf) {
        let Some(db) = self.db.as_ref().map(Arc::clone) else {
            self.status_message = "No layout loaded to export .rlay cache".to_owned();
            return;
        };
        self.is_loading = true;
        self.status_message = format!("Writing .rlay cache to {}...", path.display());
        self.loader.save_rlay_async(db, path);
    }

    /// Attaches or detaches the `--watch-focus` JSON cross-probe watcher at runtime.
    pub fn set_focus_watch_path(&mut self, path: Option<PathBuf>) {
        match path {
            Some(p) => {
                self.status_message = format!("Watching cross-probe focus: {}", p.display());
                self.focus_watcher = Some(FocusWatcher::new(p));
            }
            None => {
                self.focus_watcher = None;
                self.status_message = "Stopped cross-probe focus watcher".to_owned();
            }
        }
    }

    /// Records `path` at the head of the `File -> Open Recent` MRU list and persists if configured.
    pub fn record_recent_file(&mut self, path: &Path) {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.recent_files.retain(|p| p != &canonical);
        self.recent_files.insert(0, canonical);
        self.recent_files.truncate(MAX_RECENT_FILES);
        if let Some(ref store) = self.recent_store_path {
            save_recent_list(store, &self.recent_files);
        }
    }

    /// Clears all entries from `File -> Open Recent`.
    pub fn clear_recent_files(&mut self) {
        self.recent_files.clear();
        if let Some(ref store) = self.recent_store_path {
            save_recent_list(store, &self.recent_files);
        }
        self.status_message = "Cleared recent files list".to_owned();
    }

    /// Switches to Signal Forge Dark theme and marks viewport/minimap dirty.
    pub fn use_dark_theme(&mut self) {
        self.dark_theme = true;
        self.styles.background = Rgba8::SIGNAL_FORGE_INK;
        self.viewport_dirty = true;
        self.minimap_dirty = true;
    }

    /// Switches to Signal Forge Light theme and marks viewport/minimap dirty.
    pub fn use_light_theme(&mut self) {
        self.dark_theme = false;
        self.styles.background = Rgba8::WHITE;
        self.viewport_dirty = true;
        self.minimap_dirty = true;
    }

    /// Toggles between Signal Forge Dark and Light themes.
    pub fn toggle_theme(&mut self) {
        if self.dark_theme {
            self.use_light_theme();
        } else {
            self.use_dark_theme();
        }
    }

    /// Inverts visibility of every layer in the active style table.
    pub fn invert_layer_visibility(&mut self) {
        for st in &mut self.styles.layers {
            st.visible = !st.visible;
        }
        self.solo_layer = None;
        self.solo_saved_visibility.clear();
        self.viewport_dirty = true;
        self.minimap_dirty = true;
    }

    /// Exits layer solo mode and restores previously saved layer visibility.
    pub fn exit_solo_layer(&mut self) {
        if let Some(lk) = self.solo_layer {
            self.toggle_solo_layer(lk);
        }
    }

    /// Zooms in around the viewport center by a comfortable CAD step.
    pub fn zoom_in(&mut self) {
        let cx = f64::from(self.camera.viewport_width) * 0.5;
        let cy = f64::from(self.camera.viewport_height) * 0.5;
        self.target_camera.zoom_at_pixel(cx, cy, 0.65);
        self.history.push(&self.target_camera);
        self.viewport_dirty = true;
    }

    /// Zooms out around the viewport center by a comfortable CAD step.
    pub fn zoom_out(&mut self) {
        let cx = f64::from(self.camera.viewport_width) * 0.5;
        let cy = f64::from(self.camera.viewport_height) * 0.5;
        self.target_camera.zoom_at_pixel(cx, cy, 1.0 / 0.65);
        self.history.push(&self.target_camera);
        self.viewport_dirty = true;
    }

    /// Frames the union bounding box of all currently selected shapes.
    pub fn zoom_to_selection(&mut self) {
        let mut union = RectI64::EMPTY;
        for hit in &self.selection {
            union = union.union(hit.world_bbox);
        }
        if !union.is_empty() {
            self.zoom_to_rect(union, 0.25);
        }
    }

    /// Saves the current camera center and zoom level as a named bookmark.
    pub fn add_quick_bookmark(&mut self) {
        let name = if self.bookmark_input.trim().is_empty() {
            format!("View {}", self.bookmarks.len() + 1)
        } else {
            self.bookmark_input.trim().to_owned()
        };
        self.bookmarks.push(Bookmark {
            name: name.clone(),
            center_x: self.camera.center_x,
            center_y: self.camera.center_y,
            dbu_per_pixel: self.camera.dbu_per_pixel,
        });
        self.bookmark_input.clear();
        self.status_message = format!("Saved bookmark '{name}'");
    }

    /// Navigates to the next differing tile in the XOR Diff jump-list.
    pub fn jump_next_diff_tile(&mut self) {
        if self.diff_tiles.is_empty() {
            return;
        }
        let idx = self.diff_tile_cursor % self.diff_tiles.len();
        let tile = self.diff_tiles[idx].clone();
        self.diff_tile_cursor = (idx + 1) % self.diff_tiles.len();
        self.diff_enabled = true;
        self.zoom_to_rect(tile.bbox, 0.10);
        self.status_message = format!(
            "XOR Diff tile {}/{}: {} (delta {})",
            idx + 1,
            self.diff_tiles.len(),
            tile.label,
            tile.score
        );
    }

    /// Navigates to the previous differing tile in the XOR Diff jump-list.
    pub fn jump_prev_diff_tile(&mut self) {
        if self.diff_tiles.is_empty() {
            return;
        }
        let len = self.diff_tiles.len();
        let idx = (self.diff_tile_cursor + len - 1) % len;
        self.diff_tile_cursor = idx;
        let tile = self.diff_tiles[idx].clone();
        self.diff_enabled = true;
        self.zoom_to_rect(tile.bbox, 0.10);
        self.status_message = format!(
            "XOR Diff tile {}/{}: {} (delta {})",
            idx + 1,
            len,
            tile.label,
            tile.score
        );
    }

    /// Builds a descriptive OS window title reflecting the active layout and XOR diff state.
    #[must_use]
    pub fn window_title(&self) -> String {
        let primary = self
            .primary_path
            .as_deref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str());
        let diff = self
            .diff_path
            .as_deref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str());
        let dirty = if self.editor.as_ref().is_some_and(LayoutEditor::is_dirty) {
            "*"
        } else {
            ""
        };
        match (primary, diff, self.diff_enabled) {
            (Some(a), Some(b), true) => format!("{a}{dirty} vs {b} [XOR Diff] - RustLayout"),
            (Some(a), _, _) => format!("{a}{dirty} - RustLayout"),
            (None, _, _) => "RustLayout - High-Performance IC Layout Viewer".to_owned(),
        }
    }

    /// Applies a JSON cross-probe focus request from `RustEDA`/`RustROAD`/`RustSTA`.
    pub fn apply_cross_probe_focus(&mut self, focus: CrossProbeFocus) {
        if let Some([x0, y0, x1, y1]) = focus.bbox_dbu {
            let rect = RectI64::from_corners(x0, y0, x1, y1);
            self.zoom_to_rect(rect, 0.15);
        }
        for spec in &focus.layers {
            if let Ok(lk) = spec.parse::<LayerKey>() {
                if let Some(style) = self.styles.get_mut(lk) {
                    style.visible = true;
                }
            }
        }
        self.cross_probe_highlights = focus.highlights;
        if let Some(msg) = focus.message {
            self.status_message = msg;
        }
        self.viewport_dirty = true;
    }

    /// Applies an incoming semantic `rusteda.focus.v1` message.
    ///
    /// Our own echo (`origin == "rustlayout"`) and replays (`seq <=` the last applied from that
    /// origin) are dropped silently. Otherwise targets are resolved against the open layout
    /// (cell names, instance cell names, text labels), highlighted, and framed with their exact
    /// DBU bbox. `hint.bbox_units` is used as DBU only when `hint.space` is `layout:<open top>`;
    /// schematic-space hints never move the layout camera. Nothing resolved keeps the current
    /// view and highlights and reports what was not found.
    pub fn apply_semantic_focus(&mut self, msg: FocusMessage) -> SemanticFocusOutcome {
        match self.focus_session.observe(&msg) {
            FocusVerdict::Accept => {}
            other => return SemanticFocusOutcome::Ignored(other),
        }
        if self.db.is_none() || self.top_cell.is_none() {
            self.status_message = format!(
                "\u{2190} {} #{}: {} (queued until a layout is open)",
                msg.origin,
                msg.seq,
                msg.describe_targets()
            );
            self.pending_focus = Some(msg);
            return SemanticFocusOutcome::Pending;
        }
        self.show_semantic_focus(&msg)
    }

    /// Resolves an accepted semantic message against the open layout and shows it.
    fn show_semantic_focus(&mut self, msg: &FocusMessage) -> SemanticFocusOutcome {
        let (Some(db), Some(top)) = (self.db.as_ref().map(Arc::clone), self.top_cell) else {
            return SemanticFocusOutcome::Pending;
        };
        let top_name = db
            .cells
            .get(top.index())
            .map_or_else(String::new, |c| c.name.clone());
        let resolution = resolve_focus(&db, top, msg);
        let hint_rect = layout_hint_rect(msg, &top_name);

        for spec in &msg.layers {
            if let Ok(lk) = spec.trim().parse::<LayerKey>() {
                if let Some(style) = self.styles.get_mut(lk) {
                    style.visible = true;
                }
            }
        }

        let header = format!("\u{2190} {} #{}", msg.origin, msg.seq);
        let resolution_bbox_absent = resolution.bbox.is_none();
        let frame = resolution.bbox.or(hint_rect);
        if let Some(rect) = frame {
            let mut highlights = resolution.highlights.clone();
            if highlights.is_empty() {
                highlights.push(CrossProbeHighlight {
                    bbox_dbu: [rect.min_x, rect.min_y, rect.max_x, rect.max_y],
                    label: msg.describe_targets(),
                    color: Some(HINT_HIGHLIGHT_COLOR.to_owned()),
                });
            }
            self.cross_probe_highlights = highlights;
            self.zoom_to_rect(rect, 0.25);
        }
        let mut banner = header;
        if resolution.found.is_empty() {
            if hint_rect.is_some() {
                let _ = write!(banner, ": {} (layout hint)", msg.describe_targets());
            } else {
                let _ = write!(
                    banner,
                    ": {} not found in layout `{top_name}`",
                    msg.describe_targets()
                );
            }
        } else {
            let _ = write!(banner, ": {}", resolution.found.join("; "));
            if !resolution.missing.is_empty() {
                let _ = write!(banner, " (not found: {})", resolution.missing.join(", "));
            }
        }
        self.status_message = banner;
        self.viewport_dirty = true;
        SemanticFocusOutcome::Applied {
            resolution,
            used_layout_hint: resolution_bbox_absent && hint_rect.is_some(),
        }
    }

    /// Bus that `Focus Schematic` publishes to: the watched focus file (a shared bidirectional
    /// bus whose echo is ignored), else [`default_schematic_focus_path`].
    #[must_use]
    pub fn schematic_focus_path(&self) -> PathBuf {
        self.focus_watcher
            .as_ref()
            .map_or_else(default_schematic_focus_path, |w| w.path().to_path_buf())
    }

    /// Publishes the current selection as a semantic `rusteda.focus.v1` message for `RustSchem`
    /// (`origin = "rustlayout"`, next Lamport `seq`, `hint.space = "layout:<top cell>"`).
    ///
    /// Labeled shapes / text become `net` targets and shapes inside child placements become
    /// `instance` targets (`/CHILD/LEAF`); layout DBU only ever travels in the `layout:` hint.
    ///
    /// # Errors
    /// Returns (and shows) a message when nothing is selected, the selection names no net or
    /// instance, or the bus cannot be written.
    pub fn focus_schematic_from_selection(&mut self) -> Result<FocusMessage, String> {
        let result = self.publish_schematic_focus();
        match &result {
            Ok(msg) => {
                self.status_message = format!(
                    "\u{2192} schematic #{}: {}",
                    msg.seq,
                    msg.describe_targets()
                );
            }
            Err(err) => self.status_message = format!("Focus Schematic: {err}"),
        }
        result
    }

    fn publish_schematic_focus(&mut self) -> Result<FocusMessage, String> {
        let (Some(db), Some(top)) = (self.db.as_ref(), self.top_cell) else {
            return Err("no layout loaded".to_owned());
        };
        if self.selection.is_empty() {
            return Err("select a labeled shape, a text label, or a placed instance first".into());
        }
        let mut msg = layout_focus_message(db, top, &self.selection);
        if msg.targets.is_empty() {
            return Err("the selection carries no net label and no child instance".to_owned());
        }
        let bus = self.schematic_focus_path();
        self.focus_session.stamp(&mut msg, Some(&bus));
        write_focus_message(&bus, &msg)?;
        Ok(msg)
    }

    /// Fits camera to the active top cell's bounding box (`F` / `F2`).
    pub fn zoom_fit(&mut self) {
        let Some(ref db) = self.db else {
            return;
        };
        let Some(top_id) = self.top_cell else {
            return;
        };
        let Some(cell) = db.cells.get(top_id.index()) else {
            return;
        };
        if !cell.bbox.is_empty() {
            self.zoom_to_rect(cell.bbox, 0.04);
        }
    }

    /// Animates smoothly to frame `rect` with fractional `margin`.
    pub fn zoom_to_rect(&mut self, rect: RectI64, margin: f64) {
        let w = self.camera.viewport_width.max(1);
        let h = self.camera.viewport_height.max(1);
        self.target_camera = CameraState::fit_rect(rect, w, h, margin);
        self.history.push(&self.target_camera);
        self.viewport_dirty = true;
    }

    /// Switches active top cell and fits view.
    pub fn set_top_cell(&mut self, cell_id: CellId) {
        self.top_cell = Some(cell_id);
        self.selection.clear();
        self.zoom_fit();
        self.minimap_dirty = true;
        self.viewport_dirty = true;
    }

    /// Advances smooth exponential camera damping; returns `true` if still animating!
    pub fn step_camera_animation(&mut self, dt_secs: f64) -> bool {
        let dt = dt_secs.clamp(0.001, 0.05);
        let alpha = 1.0 - (-dt * 18.0).exp();
        let dx = self.target_camera.center_x - self.camera.center_x;
        let dy = self.target_camera.center_y - self.camera.center_y;
        let log_cur = self.camera.dbu_per_pixel.max(1e-6).ln();
        let log_tgt = self.target_camera.dbu_per_pixel.max(1e-6).ln();
        let dlog = log_tgt - log_cur;

        let settled = dx.abs() < self.camera.dbu_per_pixel * 0.05
            && dy.abs() < self.camera.dbu_per_pixel * 0.05
            && dlog.abs() < 1e-4;

        if settled {
            if self.camera != self.target_camera {
                self.camera = self.target_camera;
                self.viewport_dirty = true;
            }
            self.in_motion = false;
            return false;
        }

        self.camera.center_x += dx * alpha;
        self.camera.center_y += dy * alpha;
        self.camera.dbu_per_pixel = (log_cur + dlog * alpha).exp();
        self.in_motion = true;
        self.viewport_dirty = true;
        true
    }

    /// Updates viewport pixel dimensions cleanly without altering world center or scale.
    pub fn resize_viewport(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.camera.viewport_width != w || self.camera.viewport_height != h {
            self.camera.viewport_width = w;
            self.camera.viewport_height = h;
            self.target_camera.viewport_width = w;
            self.target_camera.viewport_height = h;
            self.viewport_dirty = true;
        }
    }

    /// Pans camera directly in screen pixels (snapped to integer pixels when at rest to activate
    /// GPU Pan Tile-Shift fast-path!).
    pub fn pan_by_pixels(&mut self, dx_px: f64, dy_px: f64) {
        let shift_x = dx_px.round();
        let shift_y = dy_px.round();
        self.camera.pan_by_pixels(shift_x, shift_y);
        self.target_camera = self.camera;
        self.in_motion = true;
        self.viewport_dirty = true;
    }

    /// Smoothly zooms toward pixel `(px, py)` by multiplicative factor (`< 1.0` zooms in).
    pub fn zoom_at_pixel(&mut self, px: f64, py: f64, factor: f64) {
        self.target_camera.zoom_at_pixel(px, py, factor);
        self.camera = self.target_camera;
        self.in_motion = true;
        self.viewport_dirty = true;
    }

    /// Returns the active set of visible [`LayerKey`]s.
    #[must_use]
    pub fn visible_layer_set(&self) -> HashSet<LayerKey> {
        self.styles
            .layers
            .iter()
            .filter(|l| l.visible)
            .map(|l| l.layer)
            .collect()
    }

    /// Toggles visibility of a single layer (hitting the `< 1 ms` GPU composite-only mask cache!).
    pub fn toggle_layer(&mut self, layer: LayerKey) {
        if let Some(st) = self.styles.get_mut(layer) {
            st.visible = !st.visible;
            self.solo_layer = None;
            self.viewport_dirty = true;
            self.minimap_dirty = true;
        }
    }

    /// Solos `layer` (or restores previous visibility if already soloed).
    pub fn toggle_solo_layer(&mut self, layer: LayerKey) {
        if self.solo_layer == Some(layer) {
            for &(lk, vis) in &self.solo_saved_visibility {
                if let Some(st) = self.styles.get_mut(lk) {
                    st.visible = vis;
                }
            }
            self.solo_saved_visibility.clear();
            self.solo_layer = None;
        } else {
            if self.solo_layer.is_none() {
                self.solo_saved_visibility = self
                    .styles
                    .layers
                    .iter()
                    .map(|l| (l.layer, l.visible))
                    .collect();
            }
            for st in &mut self.styles.layers {
                st.visible = st.layer == layer;
            }
            self.solo_layer = Some(layer);
        }
        self.viewport_dirty = true;
        self.minimap_dirty = true;
    }

    /// Sets all layers visible (`true`) or hidden (`false`).
    pub fn set_all_layers_visible(&mut self, visible: bool) {
        for st in &mut self.styles.layers {
            st.visible = visible;
        }
        self.solo_layer = None;
        self.viewport_dirty = true;
        self.minimap_dirty = true;
    }

    /// Moves a layer up (`delta = -1`) or down (`delta = 1`) in Z-order.
    pub fn move_layer_z(&mut self, idx: usize, delta: isize) {
        let len = self.styles.layers.len();
        if idx >= len {
            return;
        }
        let target = idx.saturating_add_signed(delta);
        if target < len && target != idx {
            self.styles.layers.swap(idx, target);
            self.viewport_dirty = true;
            self.minimap_dirty = true;
        }
    }

    /// Performs an exact spatial point pick at `world_pt` and updates `selection`.
    pub fn pick_at_world(&mut self, world_pt: PointI64) {
        let (Some(db), Some(top_id)) = (self.db.as_ref(), self.top_cell) else {
            return;
        };
        let vis = self.visible_layer_set();
        let tol = (self.camera.dbu_per_pixel * 6.0).ceil() as i64;
        self.selection = pick_point(db, top_id, world_pt, tol, self.max_depth, Some(&vis), 64);
        self.status_message = if self.selection.is_empty() {
            "No shape selected".to_owned()
        } else {
            format!(
                "Selected {} shape(s) — top hit: {} on {}",
                self.selection.len(),
                self.selection[0].instance_path,
                self.selection[0].layer
            )
        };
    }

    /// Performs an exact box pick over `world_box` and updates `selection`.
    pub fn pick_in_box(&mut self, world_box: RectI64) {
        let (Some(db), Some(top_id)) = (self.db.as_ref(), self.top_cell) else {
            return;
        };
        let vis = self.visible_layer_set();
        self.selection = pick_box(db, top_id, world_box, self.max_depth, Some(&vis), 128);
        self.status_message = format!("Box selected {} shape(s)", self.selection.len());
    }

    /// Updates the magnetic ruler snap point for `cursor_world`.
    pub fn update_ruler_snap(&mut self, cursor_world: PointI64) {
        let (Some(db), Some(top_id)) = (self.db.as_ref(), self.top_cell) else {
            self.snap_point = None;
            return;
        };
        let vis = self.visible_layer_set();
        self.snap_point = snap_point_in_db(
            db,
            top_id,
            cursor_world,
            self.camera.dbu_per_pixel,
            12.0,
            self.max_depth,
            Some(&vis),
        );
    }

    /// Handles a ruler click at `cursor_world` (snapping magnetically if an anchor is nearby).
    pub fn click_ruler(&mut self, cursor_world: PointI64) {
        self.update_ruler_snap(cursor_world);
        let pt = self.snap_point.map_or(cursor_world, |s| s.point);
        if let Some(start) = self.active_ruler_start.take() {
            let idx = self.rulers.len() + 1;
            self.rulers.push(Ruler {
                start,
                end: pt,
                label: format!("R{idx}"),
            });
        } else {
            self.active_ruler_start = Some(pt);
        }
    }

    /// Returns [`RenderOptions`] matching current UI settings and motion state.
    #[must_use]
    pub fn render_options(&self) -> RenderOptions {
        RenderOptions {
            lod_threshold_px: if self.in_motion {
                self.lod_px
            } else {
                (self.lod_px * 0.5).min(1.0)
            },
            max_depth: self.max_depth,
            draw_stipples: self.draw_stipples,
            draw_borders: self.draw_borders,
            border_width_px: 1.0,
            enforce_upload_budget: self.in_motion,
            enable_layer_cache: true,
            max_query_items: if self.in_motion { 60_000 } else { 200_000 },
        }
    }

    /// Micrometers per DBU for the active layout (`0.001` fallback when empty).
    #[must_use]
    pub fn um_per_dbu(&self) -> f64 {
        self.db
            .as_ref()
            .map_or(0.001, |db| db.units.micrometers_per_dbu())
    }

    /// Runs `RustRCX` parasitic extraction on the currently loaded top cell (or visible viewport).
    pub fn run_pex(&mut self, viewport_only: bool) {
        let (Some(db), Some(top_id)) = (self.db.as_ref(), self.top_cell) else {
            self.pex_error = Some("No layout loaded".to_owned());
            return;
        };
        let mut cfg = self.pex_config.clone();
        cfg.preset_hint = self.preset;
        cfg.region_dbu = if viewport_only {
            let vp = self.camera.visible_world_rect();
            if vp.is_empty() { None } else { Some(vp) }
        } else {
            None
        };
        match run_layout_pex(db, top_id, &cfg) {
            Ok(out) => {
                let ov = &out.overlay;
                self.status_message = format!(
                    "RustRCX ({}, {}) extracted {} nets, {} devices, C_gnd={:.2} fF, C_cc={:.2} fF, R={:.1} Ohm in {:.1} ms",
                    out.pdk,
                    out.engine,
                    ov.nets.len(),
                    ov.device_count,
                    ov.total_ground_ff,
                    ov.total_coupling_ff,
                    ov.total_resistance_ohm,
                    out.elapsed_ms,
                );
                self.pex_error = None;
                self.pex_output = Some(out);
            }
            Err(err) => {
                self.status_message = format!("RustRCX error: {err}");
                self.pex_error = Some(err);
            }
        }
    }

    /// Highlights a parasitic net or coupling hotspot on the GPU viewport and zooms to it.
    pub fn focus_pex_bbox(&mut self, bbox_dbu: [i64; 4], label: String, color: &str) {
        let rect = RectI64::from_corners(bbox_dbu[0], bbox_dbu[1], bbox_dbu[2], bbox_dbu[3]);
        self.cross_probe_highlights = vec![CrossProbeHighlight {
            bbox_dbu,
            label: label.clone(),
            color: Some(color.to_owned()),
        }];
        if !rect.is_empty() {
            self.zoom_to_rect(rect, 0.25);
        }
        self.status_message = format!("Focused parasitic: {label}");
        self.viewport_dirty = true;
    }
}

fn load_recent_list(path: &Path) -> Option<Vec<PathBuf>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut items: Vec<PathBuf> = serde_json::from_str(&text).ok()?;
    items.truncate(MAX_RECENT_FILES);
    Some(items)
}

fn save_recent_list(path: &Path, recent: &[PathBuf]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(recent) {
        let _ = std::fs::write(path, json);
    }
}
