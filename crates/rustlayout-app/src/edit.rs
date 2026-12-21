// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Interactive layout editing for the Signal Forge v2 workbench.
//!
//! [`LayoutEditor`] is the GUI edit handler. It is display-free: every viewport gesture (draw
//! rectangle / path, place pin, move, mirror, rotate, stretch edge, delete, set net) is turned
//! into a `rustlayout.edit.v1` [`EditBatch`] locked to the current revision and dispatched
//! through the same [`EditSession`] that `rustlayout edit --ops` uses, after which the immutable
//! GPU [`LayoutDb`] is rebuilt incrementally. Undo / redo walk the session's 512-step history.
//! Because the dispatched batches are recorded in the session journal, any GUI editing session
//! can be replayed byte-for-byte by the CLI.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rustlayout_core::{PointI64, RectI64};
use rustlayout_db::LayoutDb;
use rustlayout_edit::{
    ApplyContext, ApplyReport, Edge, EditBatch, EditError, EditResult, EditSession, ErrorCode,
    LayoutDoc, LayoutOp, MirrorAxis, PathEndType, PinDirection, PinUse, nearest_edge, pick_record,
    record_bbox,
};

use crate::state::WorkbenchState;

/// Snaps `v` to the nearest multiple of `grid` (ties away from zero).
#[must_use]
pub fn snap_to_grid(v: i64, grid: i64) -> i64 {
    if grid <= 1 {
        return v;
    }
    let half = grid / 2;
    if v >= 0 {
        (v + half) / grid * grid
    } else {
        -((-v + half) / grid * grid)
    }
}

/// Display-free GUI edit handler over an [`EditSession`].
#[derive(Debug)]
pub struct LayoutEditor {
    session: EditSession,
    path: Option<PathBuf>,
    cell: String,
    selection: Vec<String>,
    saved_rev: Option<String>,
    db: Arc<LayoutDb>,
    /// Active drawing layer.
    pub layer: u16,
    /// Active drawing datatype / purpose.
    pub purpose: u16,
    /// Pin layer.
    pub pin_layer: u16,
    /// Pin datatype / purpose.
    pub pin_purpose: u16,
    /// Path width in DBU.
    pub path_width: i64,
    /// Snap grid in DBU (`<= 1` disables snapping).
    pub grid: i64,
    /// Pick / edge-grab tolerance in DBU.
    pub pick_tolerance: i64,
}

impl LayoutEditor {
    /// Wraps a document (editing its `top_cell`). `path` is where [`Self::save`] writes.
    ///
    /// # Errors
    /// Validation or compilation failure.
    pub fn new(doc: LayoutDoc, path: Option<PathBuf>) -> EditResult<Self> {
        let cell = doc.top_cell.clone();
        let mut session = EditSession::new(doc)?;
        // Same providers as `rustlayout edit --ops` (PCell generator + grid router), so op
        // logs with `place_pcell` / `route_net` replay identically through either front end.
        session.set_context(ApplyContext {
            base_dir: path
                .as_deref()
                .and_then(Path::parent)
                .filter(|d| !d.as_os_str().is_empty())
                .map(Path::to_path_buf),
            ..rustlayout_sdl::build::providers()
        });
        let db = Arc::new(session.compile_db()?);
        let saved_rev = path.as_ref().map(|_| session.revision().to_owned());
        Ok(Self {
            session,
            path,
            cell,
            selection: Vec::new(),
            saved_rev,
            db,
            layer: 8,
            purpose: 0,
            pin_layer: 8,
            pin_purpose: 2,
            path_width: 200,
            grid: 5,
            pick_tolerance: 0,
        })
    }

    /// Opens a `.rlayout` file.
    ///
    /// # Errors
    /// Load / validation / compilation failure.
    pub fn open(path: &Path) -> EditResult<Self> {
        Self::new(LayoutDoc::load(path)?, Some(path.to_path_buf()))
    }

    /// Current document.
    #[must_use]
    pub const fn doc(&self) -> &LayoutDoc {
        self.session.doc()
    }

    /// Underlying session.
    #[must_use]
    pub const fn session(&self) -> &EditSession {
        &self.session
    }

    /// Current revision.
    #[must_use]
    pub fn revision(&self) -> &str {
        self.session.revision()
    }

    /// Effective op log (every batch the GUI dispatched and that is still applied).
    #[must_use]
    pub fn op_log(&self) -> &[EditBatch] {
        self.session.journal()
    }

    /// Compiled GPU-ready database of the current document.
    #[must_use]
    pub fn db(&self) -> Arc<LayoutDb> {
        Arc::clone(&self.db)
    }

    /// Backing `.rlayout` path.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Cell currently being edited.
    #[must_use]
    pub fn cell(&self) -> &str {
        &self.cell
    }

    /// Switches the edited cell.
    ///
    /// # Errors
    /// `RLAYOUT_CELL_NOT_FOUND`.
    pub fn set_cell(&mut self, cell: &str) -> EditResult<()> {
        if self.doc().cell(cell).is_none() {
            return Err(EditError::new(
                ErrorCode::CellNotFound,
                format!("cell '{cell}' not found"),
            ));
        }
        cell.clone_into(&mut self.cell);
        self.selection.clear();
        Ok(())
    }

    /// Selected record uids (in the edited cell).
    #[must_use]
    pub fn selection(&self) -> &[String] {
        &self.selection
    }

    /// Unsaved changes since the last save / open.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.saved_rev.as_deref() != Some(self.session.revision())
    }

    fn snap(&self, p: PointI64) -> [i64; 2] {
        [snap_to_grid(p.x, self.grid), snap_to_grid(p.y, self.grid)]
    }

    fn rebuild(&mut self) -> EditResult<()> {
        self.db = Arc::new(self.session.compile_db()?);
        let cell = self.doc().cell(&self.cell).cloned();
        match cell {
            Some(c) => self.selection.retain(|uid| c.kind_of(uid).is_some()),
            None => {
                self.cell = self.session.doc().top_cell.clone();
                self.selection.clear();
            }
        }
        Ok(())
    }

    /// Dispatches a batch through the session (the single path for every GUI edit) and rebuilds
    /// the GPU database. An empty `base_rev` is filled with the current revision.
    ///
    /// # Errors
    /// Any batch error; the document is unchanged on error.
    pub fn dispatch_batch(&mut self, mut batch: EditBatch) -> EditResult<ApplyReport> {
        if batch.base_rev.is_empty() {
            self.session.revision().clone_into(&mut batch.base_rev);
        }
        let report = self.session.apply_batch(batch)?;
        self.rebuild()?;
        Ok(report)
    }

    /// Dispatches ops as one batch locked to the current revision.
    ///
    /// # Errors
    /// See [`Self::dispatch_batch`].
    pub fn dispatch(&mut self, ops: Vec<LayoutOp>) -> EditResult<ApplyReport> {
        let batch = EditBatch::new(self.session.revision().to_owned(), ops);
        self.dispatch_batch(batch)
    }

    /// Rubber-band rectangle gesture on the active layer.
    ///
    /// # Errors
    /// Degenerate rectangle (after snapping) or any op error.
    pub fn draw_rect(&mut self, a: PointI64, b: PointI64) -> EditResult<ApplyReport> {
        let (p, q) = (self.snap(a), self.snap(b));
        self.dispatch(vec![LayoutOp::AddRect {
            cell: self.cell.clone(),
            uid: None,
            layer: self.layer,
            purpose: self.purpose,
            rect: [p[0], p[1], q[0], q[1]],
            net: None,
        }])
    }

    /// Click-click-finish path gesture on the active layer with [`Self::path_width`].
    ///
    /// # Errors
    /// Fewer than 2 distinct snapped vertices or any op error.
    pub fn draw_path(&mut self, pts: &[PointI64]) -> EditResult<ApplyReport> {
        let mut spine: Vec<[i64; 2]> = Vec::with_capacity(pts.len());
        for &p in pts {
            let s = self.snap(p);
            if spine.last() != Some(&s) {
                spine.push(s);
            }
        }
        if spine.len() < 2 {
            return Err(EditError::new(
                ErrorCode::InvalidGeometry,
                "a path needs at least two distinct vertices",
            ));
        }
        self.dispatch(vec![LayoutOp::AddPath {
            cell: self.cell.clone(),
            uid: None,
            layer: self.layer,
            purpose: self.purpose,
            pts: spine,
            width: self.path_width,
            end_type: PathEndType::Flush,
            net: None,
        }])
    }

    /// Next free automatic pin name `P<n>` in the edited cell.
    #[must_use]
    pub fn next_pin_name(&self) -> String {
        let cell = self.doc().cell(&self.cell);
        (1u32..)
            .map(|n| format!("P{n}"))
            .find(|name| cell.is_none_or(|c| !c.pins.iter().any(|p| &p.name == name)))
            .unwrap_or_else(|| "P".to_owned())
    }

    /// Rubber-band pin gesture on the pin layer (`name = None` uses [`Self::next_pin_name`]).
    ///
    /// # Errors
    /// Degenerate rectangle or any op error.
    pub fn place_pin(
        &mut self,
        a: PointI64,
        b: PointI64,
        name: Option<&str>,
    ) -> EditResult<ApplyReport> {
        let (p, q) = (self.snap(a), self.snap(b));
        let name = name.map_or_else(|| self.next_pin_name(), str::to_owned);
        self.dispatch(vec![LayoutOp::AddPin {
            cell: self.cell.clone(),
            uid: None,
            name,
            layer: self.pin_layer,
            purpose: self.pin_purpose,
            rect: [p[0], p[1], q[0], q[1]],
            direction: PinDirection::Inout,
            pin_use: PinUse::Signal,
            net: None,
        }])
    }

    /// Text label gesture on the active layer.
    ///
    /// # Errors
    /// Any op error.
    pub fn add_text(&mut self, at: PointI64, text: &str) -> EditResult<ApplyReport> {
        self.dispatch(vec![LayoutOp::AddText {
            cell: self.cell.clone(),
            uid: None,
            text: text.to_owned(),
            layer: self.layer,
            purpose: self.purpose,
            pos: self.snap(at),
        }])
    }

    /// Places an instance of `master` at `at` (snapped).
    ///
    /// # Errors
    /// Missing master, hierarchy cycle, or any op error.
    pub fn place_instance(&mut self, master: &str, at: PointI64) -> EditResult<ApplyReport> {
        self.dispatch(vec![LayoutOp::PlaceInstance {
            cell: self.cell.clone(),
            uid: None,
            name: None,
            master: master.to_owned(),
            origin: self.snap(at),
            mirror_x: false,
            angle_deg: 0,
            schem_uid: None,
            pcell: None,
            array: None,
            conns: Default::default(),
        }])
    }

    /// Click selection: picks the record under `p`. With `additive`, toggles it in the current
    /// selection. Returns the picked uid.
    pub fn select_at(&mut self, p: PointI64, additive: bool) -> Option<String> {
        let hit = pick_record(self.doc(), &self.cell, p, self.pick_tolerance);
        match (&hit, additive) {
            (Some(uid), true) => {
                if let Some(pos) = self.selection.iter().position(|u| u == uid) {
                    self.selection.remove(pos);
                } else {
                    self.selection.push(uid.clone());
                }
            }
            (Some(uid), false) => self.selection = vec![uid.clone()],
            (None, false) => self.selection.clear(),
            (None, true) => {}
        }
        hit
    }

    /// Drag-start grab: keeps the selection when the record under `p` is already selected,
    /// otherwise selects just that record. Returns the grabbed uid.
    pub fn grab_at(&mut self, p: PointI64) -> Option<String> {
        let hit = pick_record(self.doc(), &self.cell, p, self.pick_tolerance)?;
        if !self.selection.contains(&hit) {
            self.selection = vec![hit.clone()];
        }
        Some(hit)
    }

    /// Replaces the selection (unknown uids are dropped).
    pub fn set_selection(&mut self, uids: &[String]) {
        let cell = self.doc().cell(&self.cell).cloned();
        self.selection = uids
            .iter()
            .filter(|u| cell.as_ref().is_some_and(|c| c.kind_of(u).is_some()))
            .cloned()
            .collect();
    }

    /// Bounding box of the current selection.
    #[must_use]
    pub fn selection_bbox(&self) -> Option<RectI64> {
        let mut out: Option<RectI64> = None;
        for uid in &self.selection {
            if let Some(r) = record_bbox(self.doc(), &self.cell, uid) {
                out = Some(out.map_or(r, |acc| acc.union(r)));
            }
        }
        out
    }

    fn require_selection(&self) -> EditResult<Vec<String>> {
        if self.selection.is_empty() {
            return Err(EditError::new(ErrorCode::InvalidOp, "nothing selected"));
        }
        Ok(self.selection.clone())
    }

    /// Drag-move gesture: translates the selection by the snapped drag vector. Returns `None`
    /// for a zero-length drag (nothing dispatched).
    ///
    /// # Errors
    /// Empty selection, locked records, or any op error.
    pub fn move_selection(
        &mut self,
        from: PointI64,
        to: PointI64,
    ) -> EditResult<Option<ApplyReport>> {
        let uids = self.require_selection()?;
        let dx = snap_to_grid(to.x - from.x, self.grid);
        let dy = snap_to_grid(to.y - from.y, self.grid);
        if dx == 0 && dy == 0 {
            return Ok(None);
        }
        self.dispatch(vec![LayoutOp::Move {
            cell: self.cell.clone(),
            uids,
            dx,
            dy,
        }])
        .map(Some)
    }

    /// Mirrors the selection about the horizontal (`X`) or vertical (`Y`) center line of its
    /// bounding box.
    ///
    /// # Errors
    /// Empty selection or any op error.
    pub fn mirror_selection(&mut self, axis: MirrorAxis) -> EditResult<ApplyReport> {
        let uids = self.require_selection()?;
        let bb = self
            .selection_bbox()
            .ok_or_else(|| EditError::new(ErrorCode::InvalidOp, "selection has no extent"))?;
        let about = match axis {
            MirrorAxis::X => (bb.min_y + bb.max_y).div_euclid(2),
            MirrorAxis::Y => (bb.min_x + bb.max_x).div_euclid(2),
        };
        self.dispatch(vec![LayoutOp::Mirror {
            cell: self.cell.clone(),
            uids,
            axis,
            about,
        }])
    }

    /// Rotates the selection counter-clockwise about its (grid-snapped) bounding-box center.
    ///
    /// # Errors
    /// Empty selection or any op error.
    pub fn rotate_selection(&mut self, angle_deg: i16) -> EditResult<ApplyReport> {
        let uids = self.require_selection()?;
        let bb = self
            .selection_bbox()
            .ok_or_else(|| EditError::new(ErrorCode::InvalidOp, "selection has no extent"))?;
        let center = [
            snap_to_grid((bb.min_x + bb.max_x).div_euclid(2), self.grid),
            snap_to_grid((bb.min_y + bb.max_y).div_euclid(2), self.grid),
        ];
        self.dispatch(vec![LayoutOp::Rotate {
            cell: self.cell.clone(),
            uids,
            angle_deg,
            center,
        }])
    }

    /// Explicit edge stretch of one record.
    ///
    /// # Errors
    /// Any op error.
    pub fn stretch_edge(&mut self, uid: &str, edge: Edge, delta: i64) -> EditResult<ApplyReport> {
        self.dispatch(vec![LayoutOp::StretchEdge {
            cell: self.cell.clone(),
            uid: uid.to_owned(),
            edge,
            delta,
        }])
    }

    /// Edge-drag gesture: grabs the bounding-box edge nearest `from` (selected records first,
    /// then the record under the cursor) and moves it by the snapped drag component normal to
    /// that edge. Returns `None` when no edge is grabbed or the drag is zero.
    ///
    /// # Errors
    /// Any op error.
    pub fn stretch_drag(
        &mut self,
        from: PointI64,
        to: PointI64,
    ) -> EditResult<Option<ApplyReport>> {
        let tol = self.pick_tolerance.max(self.grid);
        let mut candidates = self.selection.clone();
        if let Some(uid) = pick_record(self.doc(), &self.cell, from, tol) {
            if !candidates.contains(&uid) {
                candidates.push(uid);
            }
        }
        let grabbed = candidates.iter().find_map(|uid| {
            let bb = record_bbox(self.doc(), &self.cell, uid)?;
            nearest_edge(bb, from, tol).map(|e| (uid.clone(), e))
        });
        let Some((uid, edge)) = grabbed else {
            return Ok(None);
        };
        let delta = match edge {
            Edge::Left | Edge::Right => snap_to_grid(to.x - from.x, self.grid),
            Edge::Bottom | Edge::Top => snap_to_grid(to.y - from.y, self.grid),
        };
        if delta == 0 {
            return Ok(None);
        }
        self.selection = vec![uid.clone()];
        self.stretch_edge(&uid, edge, delta).map(Some)
    }

    /// Deletes the selection.
    ///
    /// # Errors
    /// Empty selection, locked records, or any op error.
    pub fn delete_selection(&mut self) -> EditResult<ApplyReport> {
        let uids = self.require_selection()?;
        let report = self.dispatch(vec![LayoutOp::Delete {
            cell: self.cell.clone(),
            uids,
        }])?;
        self.selection.clear();
        Ok(report)
    }

    /// Sets (or clears) the net of the selected shapes / pins.
    ///
    /// # Errors
    /// Empty selection or any op error.
    pub fn set_net_selection(&mut self, net: Option<&str>) -> EditResult<ApplyReport> {
        let uids = self.require_selection()?;
        self.dispatch(vec![LayoutOp::SetNet {
            cell: self.cell.clone(),
            uids,
            net: net.map(str::to_owned),
        }])
    }

    /// Undo (`Cmd/Ctrl+Z`). Returns `false` when there is nothing to undo.
    ///
    /// # Errors
    /// Recompilation failure.
    pub fn undo(&mut self) -> EditResult<bool> {
        if !self.session.undo() {
            return Ok(false);
        }
        self.rebuild()?;
        Ok(true)
    }

    /// Redo (`Cmd/Ctrl+Shift+Z`). Returns `false` when there is nothing to redo.
    ///
    /// # Errors
    /// Recompilation failure.
    pub fn redo(&mut self) -> EditResult<bool> {
        if !self.session.redo() {
            return Ok(false);
        }
        self.rebuild()?;
        Ok(true)
    }

    /// Saves to the backing path (`Cmd/Ctrl+S`). Returns the saved revision.
    ///
    /// # Errors
    /// No backing path or write failure.
    pub fn save(&mut self) -> EditResult<String> {
        let path = self.path.clone().ok_or_else(|| {
            EditError::new(ErrorCode::Io, "document has no file path; use Save As")
        })?;
        self.save_as(&path)
    }

    /// Saves to `path` and makes it the backing path. Returns the saved revision.
    ///
    /// # Errors
    /// Write failure.
    pub fn save_as(&mut self, path: &Path) -> EditResult<String> {
        let rev = self.doc().save(path)?;
        self.path = Some(path.to_path_buf());
        self.saved_rev = Some(rev.clone());
        Ok(rev)
    }

    /// Exports deterministic GDSII to `path`. Returns its `sha256:<hex>`.
    ///
    /// # Errors
    /// Compile / write failure.
    pub fn export_gds(&self, path: &Path) -> EditResult<String> {
        self.doc().export_gds(path)
    }
}

/// Status-bar summary of a successful dispatch.
fn summarize(label: &str, report: &ApplyReport) -> String {
    let short = report
        .revision
        .strip_prefix("sha256:")
        .map_or(report.revision.as_str(), |h| &h[..h.len().min(12)]);
    format!(
        "{label}: {} op(s) applied -> rev {short}",
        report.ops_applied
    )
}

impl WorkbenchState {
    /// Opens a `.rlayout` document with the interactive editing tools enabled.
    pub fn open_rlayout(&mut self, path: &Path) {
        let t0 = Instant::now();
        match LayoutEditor::open(path) {
            Ok(editor) => {
                let db = editor.db();
                self.requested_top_name = Some(editor.cell().to_owned());
                self.edit_path_points.clear();
                self.edit_drag_start = None;
                self.editor = None;
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                self.attach_primary_db(db, path.to_path_buf(), elapsed_ms);
                let rev = editor.revision().to_owned();
                self.editor = Some(editor);
                self.window_title_dirty = true;
                self.status_message = format!("{} | editable ({rev})", self.status_message);
                self.refresh_eco_status();
            }
            Err(e) => {
                self.is_loading = false;
                self.status_message = format!("Error opening {}: {e}", path.display());
            }
        }
    }

    /// Creates, saves, and opens a new empty `.rlayout` document.
    ///
    /// # Errors
    /// Invalid name or write failure.
    pub fn new_rlayout(&mut self, path: &Path, top: &str, pdk: Option<String>) -> EditResult<()> {
        LayoutDoc::new(top, pdk, rustlayout_edit::DEFAULT_DBU_PER_UM)?.save(path)?;
        self.open_rlayout(path);
        Ok(())
    }

    /// Re-reads the sync ledger (`<stem>.sdl.json`) of the open document and sets the amber
    /// ECO banner when the schematic changed since the last `sdl sync` (Case A) or the layout
    /// carries changes to back-annotate (Case B).
    pub fn refresh_eco_status(&mut self) {
        let status = self.editor.as_ref().and_then(|ed| {
            let path = ed.path()?;
            match rustlayout_sdl::sync::eco_status(ed.doc(), path) {
                Ok(s) => s,
                Err(e) => Some(rustlayout_sdl::sync::EcoStatus {
                    ledger: rustlayout_sdl::sync::ledger_path(path)
                        .display()
                        .to_string(),
                    cell: ed.cell().to_owned(),
                    synced_elec_rev: String::new(),
                    source_elec_rev: String::new(),
                    schematic_changed: false,
                    counts: std::collections::BTreeMap::new(),
                    back_changes: 0,
                    banner: format!("ECO status unavailable: {e}"),
                }),
            }
        });
        self.eco_banner = status
            .filter(|s| s.pending() || !s.banner.is_empty())
            .map(|s| s.banner);
    }

    /// Applies a `rustlayout.edit.v1` op file (or bare op array) through the GUI edit path
    /// (one undoable batch; an empty `base_rev` locks to the current revision).
    pub fn edit_apply_ops(&mut self, path: &Path) -> bool {
        let batch = std::fs::read(path)
            .map_err(|e| EditError::io(path, &e))
            .and_then(|b| EditBatch::from_json_slice(&b));
        let ok = self.with_editor("Apply ops", |ed| ed.dispatch_batch(batch?).map(Some));
        if ok {
            self.refresh_eco_status();
        }
        ok
    }

    /// Whether an editable document is open.
    #[must_use]
    pub const fn is_editing(&self) -> bool {
        self.editor.is_some()
    }

    fn sync_pick_tolerance(&mut self) {
        let tol = (self.camera.dbu_per_pixel.max(0.0) * 4.0).ceil() as i64;
        if let Some(ed) = self.editor.as_mut() {
            ed.pick_tolerance = tol;
        }
    }

    /// Swaps in the editor's freshly compiled database without moving the camera.
    pub fn refresh_edit_db(&mut self) {
        let Some(ed) = self.editor.as_ref() else {
            return;
        };
        let db = ed.db();
        let cell = ed.cell().to_owned();
        self.styles.ensure_layers(&db.layers);
        self.hierarchy.reset_for_db(&db);
        self.top_cell = db
            .cell_id(&cell)
            .or_else(|| db.primary_top_cell().map(|c| c.id));
        self.db = Some(db);
        self.selection.clear();
        self.needs_renderer_reset = true;
        self.recompute_diff_tiles();
        self.viewport_dirty = true;
        self.minimap_dirty = true;
        self.window_title_dirty = true;
    }

    fn finish_edit(&mut self, label: &str, result: EditResult<Option<ApplyReport>>) -> bool {
        match result {
            Ok(Some(report)) => {
                self.refresh_edit_db();
                self.status_message = summarize(label, &report);
                true
            }
            Ok(None) => false,
            Err(e) => {
                self.status_message = format!("{label} rejected: {e}");
                false
            }
        }
    }

    fn with_editor(
        &mut self,
        label: &str,
        f: impl FnOnce(&mut LayoutEditor) -> EditResult<Option<ApplyReport>>,
    ) -> bool {
        self.sync_pick_tolerance();
        let Some(ed) = self.editor.as_mut() else {
            self.status_message = "Open or create a .rlayout document to edit".to_owned();
            return false;
        };
        let result = f(ed);
        self.finish_edit(label, result)
    }

    /// Dispatches `ops` as one undoable batch on the open editor (EM dock edits).
    pub(crate) fn with_editor_ops(&mut self, label: &str, ops: Vec<LayoutOp>) -> bool {
        self.with_editor(label, |ed| ed.dispatch(ops).map(Some))
    }

    /// `DrawRect` gesture (rubber band `a -> b`).
    pub fn edit_draw_rect(&mut self, a: PointI64, b: PointI64) -> bool {
        self.with_editor("Draw rect", |ed| ed.draw_rect(a, b).map(Some))
    }

    /// `DrawPath` click: appends a vertex to the in-progress path.
    pub fn edit_path_click(&mut self, p: PointI64) {
        self.edit_path_points.push(p);
        self.viewport_dirty = true;
    }

    /// `DrawPath` finish (double-click / Enter): dispatches the in-progress path.
    pub fn edit_finish_path(&mut self) -> bool {
        let pts = std::mem::take(&mut self.edit_path_points);
        if pts.len() < 2 {
            return false;
        }
        self.with_editor("Draw path", |ed| ed.draw_path(&pts).map(Some))
    }

    /// `PlacePin` gesture (rubber band `a -> b`, automatic `P<n>` name).
    pub fn edit_place_pin(&mut self, a: PointI64, b: PointI64) -> bool {
        self.with_editor("Place pin", |ed| ed.place_pin(a, b, None).map(Some))
    }

    /// Places an instance of `master` at `at`.
    pub fn edit_place_instance(&mut self, master: &str, at: PointI64) -> bool {
        self.with_editor("Place instance", |ed| {
            ed.place_instance(master, at).map(Some)
        })
    }

    /// Edit-mode click selection.
    pub fn edit_select_at(&mut self, p: PointI64, additive: bool) -> Option<String> {
        self.sync_pick_tolerance();
        let hit = self.editor.as_mut()?.select_at(p, additive);
        self.viewport_dirty = true;
        hit
    }

    /// `Move` drag start: grab the record under `p` (keeping an existing multi-selection).
    pub fn edit_grab_at(&mut self, p: PointI64) -> Option<String> {
        self.sync_pick_tolerance();
        let hit = self.editor.as_mut()?.grab_at(p);
        self.viewport_dirty = true;
        hit
    }

    /// `Move` drag gesture.
    pub fn edit_move(&mut self, from: PointI64, to: PointI64) -> bool {
        self.with_editor("Move", |ed| ed.move_selection(from, to))
    }

    /// `Stretch` drag gesture.
    pub fn edit_stretch(&mut self, from: PointI64, to: PointI64) -> bool {
        self.with_editor("Stretch edge", |ed| ed.stretch_drag(from, to))
    }

    /// Mirror the selection (`X`: flip about its horizontal center line, `Y`: vertical).
    pub fn edit_mirror(&mut self, axis: MirrorAxis) -> bool {
        self.with_editor("Mirror", |ed| ed.mirror_selection(axis).map(Some))
    }

    /// Rotate the selection counter-clockwise.
    pub fn edit_rotate(&mut self, angle_deg: i16) -> bool {
        self.with_editor("Rotate", |ed| ed.rotate_selection(angle_deg).map(Some))
    }

    /// Delete the selection.
    pub fn edit_delete(&mut self) -> bool {
        self.with_editor("Delete", |ed| ed.delete_selection().map(Some))
    }

    /// Set (or clear) the net of the selection.
    pub fn edit_set_net(&mut self, net: Option<&str>) -> bool {
        self.with_editor("Set net", |ed| ed.set_net_selection(net).map(Some))
    }

    /// Undo (`Cmd/Ctrl+Z`).
    pub fn edit_undo(&mut self) -> bool {
        let Some(ed) = self.editor.as_mut() else {
            return false;
        };
        match ed.undo() {
            Ok(true) => {
                let rev = ed.revision().to_owned();
                self.refresh_edit_db();
                self.status_message = format!("Undo -> {rev}");
                true
            }
            Ok(false) => {
                self.status_message = "Nothing to undo".to_owned();
                false
            }
            Err(e) => {
                self.status_message = format!("Undo failed: {e}");
                false
            }
        }
    }

    /// Redo (`Cmd/Ctrl+Shift+Z`).
    pub fn edit_redo(&mut self) -> bool {
        let Some(ed) = self.editor.as_mut() else {
            return false;
        };
        match ed.redo() {
            Ok(true) => {
                let rev = ed.revision().to_owned();
                self.refresh_edit_db();
                self.status_message = format!("Redo -> {rev}");
                true
            }
            Ok(false) => {
                self.status_message = "Nothing to redo".to_owned();
                false
            }
            Err(e) => {
                self.status_message = format!("Redo failed: {e}");
                false
            }
        }
    }

    /// Save `.rlayout` (`Cmd/Ctrl+S`).
    pub fn edit_save(&mut self) -> bool {
        let Some(ed) = self.editor.as_mut() else {
            return false;
        };
        match ed.save() {
            Ok(rev) => {
                self.status_message = format!("Saved .rlayout ({rev})");
                self.window_title_dirty = true;
                true
            }
            Err(e) => {
                self.status_message = format!("Save failed: {e}");
                false
            }
        }
    }

    /// Save `.rlayout` as `path`.
    pub fn edit_save_as(&mut self, path: &Path) -> bool {
        let Some(ed) = self.editor.as_mut() else {
            return false;
        };
        match ed.save_as(path) {
            Ok(rev) => {
                self.primary_path = Some(path.to_path_buf());
                self.record_recent_file(path);
                self.status_message = format!("Saved {} ({rev})", path.display());
                self.window_title_dirty = true;
                true
            }
            Err(e) => {
                self.status_message = format!("Save failed: {e}");
                false
            }
        }
    }

    /// Export deterministic `.gds`.
    pub fn edit_export_gds(&mut self, path: &Path) -> bool {
        let Some(ed) = self.editor.as_ref() else {
            return false;
        };
        match ed.export_gds(path) {
            Ok(sha) => {
                self.status_message = format!("Exported {} ({sha})", path.display());
                true
            }
            Err(e) => {
                self.status_message = format!("GDS export failed: {e}");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapping_is_symmetric() {
        assert_eq!(snap_to_grid(7, 5), 5);
        assert_eq!(snap_to_grid(8, 5), 10);
        assert_eq!(snap_to_grid(-7, 5), -5);
        assert_eq!(snap_to_grid(-8, 5), -10);
        assert_eq!(snap_to_grid(123, 1), 123);
    }

    #[test]
    fn gestures_dispatch_ops_and_undo() {
        let doc = LayoutDoc::new("TOP", None, 1000).expect("doc");
        let mut ed = LayoutEditor::new(doc, None).expect("editor");
        let rev0 = ed.revision().to_owned();
        ed.draw_rect(PointI64::new(0, 0), PointI64::new(1003, 498))
            .expect("rect");
        assert_eq!(ed.op_log().len(), 1);
        let uid = ed.select_at(PointI64::new(10, 10), false).expect("picked");
        assert_eq!(ed.selection(), std::slice::from_ref(&uid));
        ed.move_selection(PointI64::new(0, 0), PointI64::new(52, 0))
            .expect("move")
            .expect("dispatched");
        let shape = ed.doc().cell("TOP").and_then(|c| c.shape(&uid)).cloned();
        assert!(matches!(
            shape.map(|s| s.geom),
            Some(rustlayout_edit::Geometry::Rect {
                x0: 50,
                y0: 0,
                x1: 1055,
                y1: 500
            })
        ));
        assert!(ed.undo().expect("undo"));
        assert!(ed.undo().expect("undo"));
        assert_eq!(ed.revision(), rev0);
        assert!(!ed.undo().expect("nothing"));
        assert!(ed.redo().expect("redo"));
        assert_eq!(ed.op_log().len(), 1);
    }
}
