// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Interactive Signal Forge v2 desktop IC layout workbench (`winit` + `wgpu` + `egui` + `egui_dock`).
//!
//! - Direct `winit 0.30` `ApplicationHandler` with `ControlFlow::Wait` when idle (0% CPU/GPU).
//! - Zero-copy `wgpu` offscreen viewport & minimap textures registered natively with `egui-wgpu`.
//! - Non-blocking background layout ingestion & semantic `rusteda.focus.v1` cross-probing
//!   (`--watch-focus`, legacy `rustlayout.focus.v1` payloads still accepted).
//! - Virtualized 100k+ cell hierarchy tree, 200+ layer properties table, magnetic-snapping rulers,
//!   bookmarks, view history, command palette, and real-time GPU Visual XOR Diff.
//! - Interactive `.rlayout` editing ([`LayoutEditor`]): every gesture dispatches the same
//!   `rustlayout.edit.v1` batches as `rustlayout edit --ops`, with 512-step undo / redo.
//! - EM dock ([`em`]): EM regions / ports, snap-to-edge port tool, asynchronous cancellable
//!   `rustems` runs (subprocess), figures of merit, and multi-frame current-density overlays.

#![deny(unsafe_code)]

pub mod edit;
pub mod em;
pub mod focus;
pub mod hierarchy;
pub mod loader;
pub mod menu;
pub mod panels;
pub mod pex;
pub mod runner;
pub mod state;
pub mod theme;
pub mod tools;

pub use edit::{LayoutEditor, snap_to_grid};
pub use em::{EmJobOutcome, EmPanel, EmRunResult, draw_em_tab, nearest_conductor_edge};
pub use focus::{
    FOCUS_ORIGIN_RUSTLAYOUT, FOCUS_SCHEMA_V1, FocusHint, FocusMessage, FocusPayload,
    FocusResolution, FocusSession, FocusTarget, FocusTargetKind, FocusVerdict,
    layout_focus_message, layout_hint_rect, parse_focus_payload, read_focus_payload, resolve_focus,
    write_focus_message,
};
pub use hierarchy::{HierarchyModel, VisibleCellRow};
pub use loader::{BackgroundLoader, FocusWatcher, LoadEvent, LoadTarget};
pub use menu::{AppAction, cmd_prefix, draw_menu_bar, toggle_dock_tab};
pub use panels::{DockTab, ViewportBridge, default_dock_state, draw_workbench_ui};
pub use pex::{
    PexRunConfig, PexRunOutput, PexSpiceNetlist, SpicePortPolicy, detect_pdk_name,
    flatten_layout_db, labeled_port_nets, pex_spice_subckt, resolve_process_stack, run_layout_pex,
};
pub use runner::run_viewer;
pub use state::{
    LaunchConfig, SemanticFocusOutcome, WorkbenchState, default_recent_store_path,
    default_schematic_focus_path,
};
pub use tools::{
    ActiveTool, Bookmark, CrossProbeFocus, CrossProbeHighlight, DiffTile, Ruler, SnapKind,
    SnapPoint, ViewHistory, compute_diff_tiles, snap_point_in_db,
};
