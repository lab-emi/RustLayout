//! Interactive Signal Forge v2 desktop IC layout workbench (`winit` + `wgpu` + `egui` + `egui_dock`).
//!
//! - Direct `winit 0.30` `ApplicationHandler` with `ControlFlow::Wait` when idle (0% CPU/GPU).
//! - Zero-copy `wgpu` offscreen viewport & minimap textures registered natively with `egui-wgpu`.
//! - Non-blocking background layout ingestion & RustEDA `--watch-focus` cross-probing.
//! - Virtualized 100k+ cell hierarchy tree, 200+ layer properties table, magnetic-snapping rulers,
//!   bookmarks, view history, command palette, and real-time GPU Visual XOR Diff.

pub mod hierarchy;
pub mod loader;
pub mod menu;
pub mod panels;
pub mod pex;
pub mod runner;
pub mod state;
pub mod theme;
pub mod tools;

pub use hierarchy::{HierarchyModel, VisibleCellRow};
pub use loader::{BackgroundLoader, FocusWatcher, LoadEvent, LoadTarget};
pub use menu::{AppAction, cmd_prefix, draw_menu_bar, toggle_dock_tab};
pub use panels::{DockTab, ViewportBridge, default_dock_state, draw_workbench_ui};
pub use pex::{
    PexRunConfig, PexRunOutput, detect_pdk_name, flatten_layout_db, resolve_process_stack,
    run_layout_pex,
};
pub use runner::run_viewer;
pub use state::{LaunchConfig, WorkbenchState, default_recent_store_path};
pub use tools::{
    ActiveTool, Bookmark, CrossProbeFocus, CrossProbeHighlight, DiffTile, Ruler, SnapKind,
    SnapPoint, ViewHistory, compute_diff_tiles, snap_point_in_db,
};
