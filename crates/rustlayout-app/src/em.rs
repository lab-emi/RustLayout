// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! EM (RustEMS) dock panel: EM regions and ports of the edited cell, the `AddEmPort`
//! snap-to-edge tool, an asynchronous, cancellable `rustems solve` (a background thread driving a
//! `std::process::Command`; `RustEMS` is never linked), the result summary, and multi-frequency /
//! per-layer current-density overlay selection.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::JoinHandle;
use std::time::Duration;

use egui::{Color32, RichText, Ui};
use rustlayout_core::{LayoutOverlay, OverlayLimits, PointI64};
use rustlayout_edit::{
    CellDoc, EmPort, EmPortKind, EmRegion, EmSolverTier, EmTerminal, Geometry, LayoutOp,
    model::ring_area2,
};
use rustlayout_pcell::em::{DEFAULT_REGION, em_stack};
use rustlayout_pcell::em_run::{
    EmRunSummary, RunFiles, SolveSettings, Touchstone, envelope, export_region, overlay_args,
    rustems_bin, solve_args,
};

use crate::state::WorkbenchState;

/// Result of a finished EM run.
#[derive(Debug, Clone)]
pub struct EmRunResult {
    /// Solved cell.
    pub cell: String,
    /// Port names in network order.
    pub ports: Vec<String>,
    /// Figures of merit.
    pub summary: EmRunSummary,
    /// Touchstone path.
    pub touchstone: PathBuf,
    /// Multi-frame overlay (when requested).
    pub overlay: Option<LayoutOverlay>,
}

/// Terminal state of a background EM job.
#[derive(Debug)]
pub enum EmJobOutcome {
    /// Finished.
    Done(Box<EmRunResult>),
    /// Failed with a reason.
    Failed(String),
    /// Cancelled by the user (subprocess killed).
    Cancelled,
}

/// A running background `rustems` job.
#[derive(Debug)]
pub struct EmJob {
    cancel: Arc<AtomicBool>,
    rx: Receiver<EmJobOutcome>,
    handle: Option<JoinHandle<()>>,
}

impl EmJob {
    /// Requests cancellation (the subprocess is killed at its next poll).
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// Non-blocking poll: `Some` once the job ended (the thread is joined).
    pub fn poll(&mut self) -> Option<EmJobOutcome> {
        match self.rx.try_recv() {
            Ok(o) => {
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
                Some(o)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                Some(EmJobOutcome::Failed("EM worker thread ended".to_owned()))
            }
        }
    }
}

/// Runs `bin args`, polling `cancel` every 20 ms (kills the child when set).
fn run_cancellable(
    bin: &PathBuf,
    args: &[std::ffi::OsString],
    cancel: &AtomicBool,
    what: &str,
) -> Result<Option<serde_json::Value>, String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    // Drain the pipes on helper threads so a chatty child never blocks.
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let t_out = std::thread::spawn(move || {
        let mut v = Vec::new();
        if let Some(o) = out.as_mut() {
            let _ = std::io::Read::read_to_end(o, &mut v);
        }
        v
    });
    let t_err = std::thread::spawn(move || {
        let mut v = Vec::new();
        if let Some(e) = err.as_mut() {
            let _ = std::io::Read::read_to_end(e, &mut v);
        }
        v
    });
    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = t_out.join();
            let _ = t_err.join();
            return Ok(None);
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let stdout = t_out.join().unwrap_or_default();
    let stderr = t_err.join().unwrap_or_default();
    envelope(what, status, &stdout, &stderr).map(Some)
}

/// Dock-panel state.
#[derive(Debug)]
pub struct EmPanel {
    /// Cell to solve (empty: the edited cell).
    pub cell: String,
    /// Region to solve (empty: the cell's first region).
    pub region: String,
    /// Solver tier.
    pub tier: EmSolverTier,
    /// Sweep start (GHz).
    pub f_start_ghz: f64,
    /// Sweep stop (GHz).
    pub f_stop_ghz: f64,
    /// Sweep points.
    pub points: u32,
    /// Adaptive frequency sampling.
    pub afs: bool,
    /// Overlay frequencies (GHz, comma-separated; empty: no overlay).
    pub overlay_freqs: String,
    /// Per-conductor-layer overlay frames.
    pub per_layer: bool,
    /// Report frequency of `|Sij|` (GHz).
    pub report_freq_ghz: f64,
    /// Run directory (default: `<temp>/rustlayout-em/<cell>`).
    pub out_dir: Option<PathBuf>,
    /// Running job.
    pub job: Option<EmJob>,
    /// Last result.
    pub result: Option<EmRunResult>,
    /// Last error / cancellation note.
    pub error: Option<String>,
    /// Selected overlay frame frequency (GHz).
    pub frame_freq_ghz: Option<f64>,
    /// Selected overlay frame layer (`None`: all layers).
    pub frame_layer: Option<String>,
    /// Characteristic impedance of new ports (ohm).
    pub new_port_z0: f64,
}

impl Default for EmPanel {
    fn default() -> Self {
        Self {
            cell: String::new(),
            region: String::new(),
            tier: EmSolverTier::Peec,
            f_start_ghz: 1.0,
            f_stop_ghz: 60.0,
            points: 31,
            afs: false,
            overlay_freqs: String::new(),
            per_layer: false,
            report_freq_ghz: 28.0,
            out_dir: None,
            job: None,
            result: None,
            error: None,
            frame_freq_ghz: None,
            frame_layer: None,
            new_port_z0: 50.0,
        }
    }
}

impl EmPanel {
    /// Whether a job is running.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.job.is_some()
    }
}

/// Closest edge of a conductor shape of `cell` to `p` within `tol`: `(layer, [x0, y0, x1, y1],
/// outward direction in degrees)`.
#[must_use]
pub fn nearest_conductor_edge(
    pdk: &str,
    cell: &CellDoc,
    p: PointI64,
    tol: i64,
) -> Option<(String, [i64; 4], f64)> {
    let stack = em_stack(pdk)?;
    let mut best: Option<(f64, String, [i64; 4], f64)> = None;
    for s in &cell.shapes {
        let Some(layer) = stack.conductor_name((s.layer, s.purpose)) else {
            continue;
        };
        let ring: Vec<[i64; 2]> = match &s.geom {
            Geometry::Rect { x0, y0, x1, y1 } => {
                vec![[*x0, *y0], [*x1, *y0], [*x1, *y1], [*x0, *y1]]
            }
            Geometry::Polygon { pts } => pts.clone(),
            Geometry::Path { .. } => continue,
        };
        let sign = ring_area2(&ring).signum() as f64;
        if sign == 0.0 {
            continue;
        }
        for i in 0..ring.len() {
            let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
            let (dx, dy) = ((b[0] - a[0]) as f64, (b[1] - a[1]) as f64);
            let len2 = dx * dx + dy * dy;
            if len2 == 0.0 {
                continue;
            }
            let (px, py) = ((p.x - a[0]) as f64, (p.y - a[1]) as f64);
            let t = ((px * dx + py * dy) / len2).clamp(0.0, 1.0);
            let d = (px - t * dx).hypot(py - t * dy);
            if d > tol as f64 || best.as_ref().is_some_and(|(bd, ..)| d >= *bd) {
                continue;
            }
            // Outward normal of a counter-clockwise ring edge a->b is (dy, -dx).
            let (nx, ny) = (dy * sign, -dx * sign);
            let mut deg = ny.atan2(nx).to_degrees().round();
            if deg < 0.0 {
                deg += 360.0;
            }
            best = Some((d, layer.to_owned(), [a[0], a[1], b[0], b[1]], deg % 360.0));
        }
    }
    best.map(|(_, l, e, d)| (l, e, d))
}

impl WorkbenchState {
    fn em_cell_name(&self) -> Option<String> {
        if !self.em.cell.is_empty() {
            return Some(self.em.cell.clone());
        }
        self.editor.as_ref().map(|ed| ed.cell().to_owned())
    }

    /// `AddEmPort` click: adds an edge port on the conductor edge nearest to `p` in the edited
    /// cell (creating the whole-cell `default` region first when the cell has none). One undoable
    /// batch.
    pub fn em_add_port_at(&mut self, p: PointI64) -> bool {
        let Some(ed) = self.editor.as_ref() else {
            self.status_message = "Open or create a .rlayout document to add EM ports".to_owned();
            return false;
        };
        let doc = ed.doc();
        let cell_name = ed.cell().to_owned();
        let pdk = doc.pdk.clone().unwrap_or_default();
        let Some(cell) = doc.cell(&cell_name) else {
            return false;
        };
        let tol = ((12.0 * self.camera.dbu_per_pixel).round() as i64).max(10);
        let Some((layer, edge, dir)) = nearest_conductor_edge(&pdk, cell, p, tol) else {
            self.status_message = "Add EM port: no conductor edge under the cursor".to_owned();
            return false;
        };
        let region = cell
            .em_regions
            .first()
            .map_or_else(|| DEFAULT_REGION.to_owned(), |r| r.id.clone());
        let mut n = cell.em_ports.len() + 1;
        while cell.em_port(&format!("P{n}")).is_some() {
            n += 1;
        }
        let name = format!("P{n}");
        let mut ops = Vec::new();
        if cell.em_regions.is_empty() {
            ops.push(LayoutOp::AddEmRegion {
                cell: cell_name.clone(),
                region: EmRegion::whole_cell(DEFAULT_REGION),
            });
        }
        ops.push(LayoutOp::AddEmPort {
            cell: cell_name,
            port: EmPort {
                name: name.clone(),
                region_id: region,
                kind: EmPortKind::Edge,
                z0_ohm: [self.em.new_port_z0, 0.0],
                positive: EmTerminal {
                    layer,
                    edge_dbu: edge,
                    dir_deg: dir,
                    net: Some(name.clone()),
                },
                negative: None,
                pair_port: None,
                schematic_pin: None,
                reference_net: None,
            },
        });
        let ok = self.with_editor_ops("Add EM port", ops);
        if ok {
            self.status_message = format!("Added EM port {name}");
        }
        ok
    }

    /// Deletes EM port `name` of the edited cell.
    pub fn em_delete_port(&mut self, name: &str) -> bool {
        let Some(cell) = self.editor.as_ref().map(|e| e.cell().to_owned()) else {
            return false;
        };
        self.with_editor_ops(
            "Delete EM port",
            vec![LayoutOp::DeleteEmPort {
                cell,
                name: name.to_owned(),
            }],
        )
    }

    /// Sets the characteristic impedance of EM port `name` of the edited cell.
    pub fn em_set_port_z0(&mut self, name: &str, z0: f64) -> bool {
        let Some(ed) = self.editor.as_ref() else {
            return false;
        };
        let cell = ed.cell().to_owned();
        let Some(mut port) = ed.doc().cell(&cell).and_then(|c| c.em_port(name)).cloned() else {
            return false;
        };
        port.z0_ohm = [z0, 0.0];
        self.with_editor_ops(
            "Update EM port",
            vec![LayoutOp::UpdateEmPort {
                cell,
                name: name.to_owned(),
                port,
            }],
        )
    }

    /// Adds the whole-cell `default` region to the edited cell.
    pub fn em_add_default_region(&mut self) -> bool {
        let Some(cell) = self.editor.as_ref().map(|e| e.cell().to_owned()) else {
            return false;
        };
        self.with_editor_ops(
            "Add EM region",
            vec![LayoutOp::AddEmRegion {
                cell,
                region: EmRegion::whole_cell(DEFAULT_REGION),
            }],
        )
    }

    /// Starts an asynchronous EM run of the panel's cell / region.
    ///
    /// # Errors
    /// No document, no `rustems`, export failures, or a job already running.
    pub fn em_start_run(&mut self) -> Result<(), String> {
        if self.em.job.is_some() {
            return Err("an EM run is already in progress".to_owned());
        }
        let ed = self
            .editor
            .as_ref()
            .ok_or_else(|| "open a .rlayout document to run EM".to_owned())?;
        let doc = ed.doc();
        let pdk = doc.pdk.clone().unwrap_or_default();
        let stack = em_stack(&pdk).ok_or_else(|| format!("no RustEMS stackup for PDK '{pdk}'"))?;
        let cell = self
            .em_cell_name()
            .ok_or_else(|| "no cell selected".to_owned())?;
        let region = (!self.em.region.is_empty()).then(|| self.em.region.clone());
        let (ex, reg) = export_region(stack, doc, &cell, region.as_deref())?;
        let bin = rustems_bin().ok_or_else(|| {
            "rustems not found ($RUSTLAYOUT_RUSTEMS, $RUSTSCHEM_RUSTEMS, .work/target/RustEMS/release, PATH)"
                .to_owned()
        })?;
        let mut st = SolveSettings::of_region(stack, reg.as_ref());
        st.tier = self.em.tier;
        st.f_start_ghz = self.em.f_start_ghz;
        st.f_stop_ghz = self.em.f_stop_ghz.max(self.em.f_start_ghz);
        st.points = self.em.points.max(1) as usize;
        st.afs = self.em.afs;
        let dir = self.em.out_dir.clone().unwrap_or_else(|| {
            std::env::temp_dir()
                .join("rustlayout-em")
                .join(cell.replace(['/', '\\'], "_"))
        });
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let files = RunFiles::in_dir(&dir, ex.ports.len());
        let gds = ex.doc.to_gds_bytes().map_err(|e| e.to_string())?;
        std::fs::write(&files.gds, gds).map_err(|e| e.to_string())?;
        let ports_json =
            serde_json::to_string_pretty(&ex.ports_json()).map_err(|e| e.to_string())?;
        std::fs::write(&files.ports, ports_json).map_err(|e| e.to_string())?;
        let freqs: Vec<f64> = self
            .em
            .overlay_freqs
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        let solve = solve_args(&files, &ex.cell, &st);
        let overlay = (!freqs.is_empty() || self.em.per_layer).then(|| {
            overlay_args(
                &files,
                &ex.cell,
                &st.stackup,
                &freqs,
                self.em.per_layer,
                st.f_stop_ghz,
            )
        });
        let ports: Vec<String> = ex.ports.iter().map(|p| p.name.clone()).collect();
        let report = self.em.report_freq_ghz;
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let flag = Arc::clone(&cancel);
        let cell_c = cell.clone();
        let handle = std::thread::spawn(move || {
            let outcome = (|| -> Result<Option<EmRunResult>, String> {
                let Some(env) = run_cancellable(&bin, &solve, &flag, "solve")? else {
                    return Ok(None);
                };
                let payload = env.get("payload").cloned().unwrap_or_default();
                let overlay = match &overlay {
                    Some(args) => {
                        if run_cancellable(&bin, args, &flag, "overlay")?.is_none() {
                            return Ok(None);
                        }
                        Some(
                            LayoutOverlay::load(&files.overlay, &OverlayLimits::default())
                                .map_err(|e| e.to_string())?,
                        )
                    }
                    None => None,
                };
                let text = std::fs::read_to_string(&files.touchstone)
                    .map_err(|e| format!("{}: {e}", files.touchstone.display()))?;
                let ts = Touchstone::parse(&text, ports.len())?;
                Ok(Some(EmRunResult {
                    cell: cell_c,
                    ports,
                    summary: EmRunSummary::from_payload(&payload, Some(&ts), report),
                    touchstone: files.touchstone.clone(),
                    overlay,
                }))
            })();
            let msg = match outcome {
                Ok(Some(r)) => EmJobOutcome::Done(Box::new(r)),
                Ok(None) => EmJobOutcome::Cancelled,
                Err(e) => EmJobOutcome::Failed(e),
            };
            let _ = tx.send(msg);
        });
        self.em.error = None;
        self.em.job = Some(EmJob {
            cancel,
            rx,
            handle: Some(handle),
        });
        self.status_message = format!("EM: solving {cell} ({} ports)...", ex.ports.len());
        Ok(())
    }

    /// Cancels the running EM job (if any).
    pub fn em_cancel(&mut self) {
        if let Some(job) = &self.em.job {
            job.cancel();
        }
    }

    /// Polls the running EM job; `true` when it finished this call.
    pub fn em_poll(&mut self) -> bool {
        let Some(job) = self.em.job.as_mut() else {
            return false;
        };
        let Some(outcome) = job.poll() else {
            return false;
        };
        self.em.job = None;
        match outcome {
            EmJobOutcome::Done(r) => {
                self.status_message = format!(
                    "EM: {} done (L = {} nH)",
                    r.cell,
                    r.summary
                        .l_eff_nh
                        .map_or_else(|| "-".to_owned(), |l| format!("{l:.4}"))
                );
                if let Some(ov) = &r.overlay {
                    self.em.frame_freq_ghz = ov.frame_freqs().first().copied();
                    self.em.frame_layer = None;
                }
                self.em.result = Some(*r);
                self.em_apply_frame();
            }
            EmJobOutcome::Failed(e) => {
                self.status_message = format!("EM failed: {e}");
                self.em.error = Some(e);
            }
            EmJobOutcome::Cancelled => {
                self.status_message = "EM run cancelled".to_owned();
                self.em.error = Some("cancelled".to_owned());
            }
        }
        true
    }

    /// Shows the selected overlay frame in the viewport (no-op without a multi-frame overlay).
    /// Returns whether a frame is shown.
    pub fn em_apply_frame(&mut self) -> bool {
        let Some(ov) = self.em.result.as_ref().and_then(|r| r.overlay.as_ref()) else {
            return false;
        };
        let frame = if ov.frames.is_empty() {
            ov.select_frame(None, None)
        } else {
            ov.select_frame(self.em.frame_freq_ghz, self.em.frame_layer.as_deref())
        };
        match frame {
            Some(f) => {
                self.overlays = vec![f];
                self.viewport_dirty = true;
                true
            }
            None => {
                self.status_message = "EM overlay: no such frame".to_owned();
                false
            }
        }
    }
}

fn fmt_opt(v: Option<f64>, digits: usize, unit: &str) -> String {
    v.map_or_else(|| "-".to_owned(), |x| format!("{x:.digits$}{unit}"))
}

/// Draws the EM dock tab.
pub fn draw_em_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    if state.em_poll() {
        ui.ctx().request_repaint();
    }
    if state.em.is_running() {
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
    let Some(ed) = state.editor.as_ref() else {
        ui.label("Open or create a .rlayout document to set up EM regions and ports.");
        return;
    };
    let cell_name = state.em_cell_name().unwrap_or_default();
    let cell = ed.doc().cell(&cell_name).cloned();
    let pdk = ed.doc().pdk.clone().unwrap_or_default();
    ui.horizontal(|ui| {
        ui.label(RichText::new("Cell").strong());
        ui.label(&cell_name);
        if let Some(st) = em_stack(&pdk) {
            ui.label(RichText::new(format!("stackup {}", st.stackup)).weak());
        }
    });
    let Some(cell) = cell else {
        ui.label("Cell not found.");
        return;
    };
    ui.separator();
    ui.label(RichText::new(format!("Regions ({})", cell.em_regions.len())).strong());
    for r in &cell.em_regions {
        ui.label(format!(
            "{}  [{}]  {:.1}-{:.1} GHz x{}",
            r.id,
            r.tier.contract_name(),
            r.f_start_ghz,
            r.f_stop_ghz,
            r.points
        ));
    }
    if cell.em_regions.is_empty() && ui.button("Add whole-cell region").clicked() {
        state.em_add_default_region();
    }
    ui.separator();
    ui.label(RichText::new(format!("Ports ({})", cell.em_ports.len())).strong());
    let mut delete = None;
    let mut z0_edit = None;
    egui::Grid::new("em-ports").striped(true).show(ui, |ui| {
        for p in &cell.em_ports {
            ui.label(&p.name);
            ui.label(&p.positive.layer);
            ui.label(format!("{:.0} deg", p.positive.dir_deg));
            let mut z0 = p.z0_ohm[0];
            if ui
                .add(
                    egui::DragValue::new(&mut z0)
                        .range(1.0..=1000.0)
                        .suffix(" ohm"),
                )
                .changed()
            {
                z0_edit = Some((p.name.clone(), z0));
            }
            if ui.small_button("x").clicked() {
                delete = Some(p.name.clone());
            }
            ui.end_row();
        }
    });
    if let Some(n) = delete {
        state.em_delete_port(&n);
    }
    if let Some((n, z)) = z0_edit {
        state.em_set_port_z0(&n, z);
    }
    ui.horizontal(|ui| {
        let active = state.tool == crate::tools::ActiveTool::AddEmPort;
        if ui
            .selectable_label(active, "Add port (snap to edge)")
            .clicked()
        {
            state.tool = crate::tools::ActiveTool::AddEmPort;
        }
        ui.add(
            egui::DragValue::new(&mut state.em.new_port_z0)
                .range(1.0..=1000.0)
                .prefix("Z0 "),
        );
    });
    ui.separator();
    ui.label(RichText::new("Solve").strong());
    ui.horizontal_wrapped(|ui| {
        egui::ComboBox::from_id_salt("em-tier")
            .selected_text(state.em.tier.contract_name())
            .show_ui(ui, |ui| {
                for t in [
                    EmSolverTier::Peec,
                    EmSolverTier::FullWave,
                    EmSolverTier::Auto,
                ] {
                    ui.selectable_value(&mut state.em.tier, t, t.contract_name());
                }
            });
        ui.add(
            egui::DragValue::new(&mut state.em.f_start_ghz)
                .range(0.001..=1000.0)
                .suffix(" GHz"),
        );
        ui.label("to");
        ui.add(
            egui::DragValue::new(&mut state.em.f_stop_ghz)
                .range(0.001..=1000.0)
                .suffix(" GHz"),
        );
        ui.add(
            egui::DragValue::new(&mut state.em.points)
                .range(1..=2001)
                .suffix(" pts"),
        );
        ui.checkbox(&mut state.em.afs, "AFS");
    });
    ui.horizontal(|ui| {
        ui.label("Overlay GHz");
        ui.text_edit_singleline(&mut state.em.overlay_freqs);
        ui.checkbox(&mut state.em.per_layer, "per layer");
    });
    ui.horizontal(|ui| {
        if state.em.is_running() {
            ui.spinner();
            if ui.button("Cancel").clicked() {
                state.em_cancel();
            }
        } else if ui.button("Run EM").clicked() {
            if let Err(e) = state.em_start_run() {
                state.status_message = format!("EM: {e}");
                state.em.error = Some(e);
            }
        }
    });
    if let Some(e) = &state.em.error {
        ui.colored_label(Color32::from_rgb(250, 120, 120), e);
    }
    draw_em_results(ui, state);
}

fn draw_em_results(ui: &mut Ui, state: &mut WorkbenchState) {
    let Some(r) = state.em.result.as_ref() else {
        return;
    };
    let s = &r.summary;
    ui.separator();
    ui.label(RichText::new(format!("Results: {} ({} ports)", r.cell, r.ports.len())).strong());
    let badge = match (s.passive, s.reciprocal) {
        (Some(true), Some(true)) => ("passive + reciprocal", Color32::from_rgb(110, 220, 140)),
        (None, _) | (_, None) => ("invariants n/a", Color32::GRAY),
        _ => ("INVARIANT VIOLATION", Color32::from_rgb(250, 90, 90)),
    };
    ui.colored_label(badge.1, badge.0);
    egui::Grid::new("em-results").show(ui, |ui| {
        for (k, v) in [
            ("L_eff", fmt_opt(s.l_eff_nh, 4, " nH")),
            ("R_eff", fmt_opt(s.r_eff_ohm, 3, " ohm")),
            ("Q peak", fmt_opt(s.q_peak, 2, "")),
            ("SRF", fmt_opt(s.srf_ghz, 2, " GHz")),
            ("k", fmt_opt(s.k_coupling, 4, "")),
            ("IL (balun)", fmt_opt(s.il_balun_db, 2, " dB")),
            ("CMRR", fmt_opt(s.cmrr_db, 1, " dB")),
            (
                "|S21|",
                format!(
                    "{} @ {}",
                    fmt_opt(s.s21_db, 2, " dB"),
                    fmt_opt(s.report_freq_ghz, 2, " GHz")
                ),
            ),
        ] {
            ui.label(k);
            ui.label(v);
            ui.end_row();
        }
    });
    let Some(ov) = r.overlay.as_ref() else {
        return;
    };
    let freqs = ov.frame_freqs();
    let layers = ov.frame_layers();
    if freqs.is_empty() {
        return;
    }
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label("Overlay frame");
        egui::ComboBox::from_id_salt("em-frame-freq")
            .selected_text(fmt_opt(state.em.frame_freq_ghz, 2, " GHz"))
            .show_ui(ui, |ui| {
                for f in &freqs {
                    changed |= ui
                        .selectable_value(
                            &mut state.em.frame_freq_ghz,
                            Some(*f),
                            format!("{f} GHz"),
                        )
                        .changed();
                }
            });
        egui::ComboBox::from_id_salt("em-frame-layer")
            .selected_text(
                state
                    .em
                    .frame_layer
                    .clone()
                    .unwrap_or_else(|| "all layers".to_owned()),
            )
            .show_ui(ui, |ui| {
                changed |= ui
                    .selectable_value(&mut state.em.frame_layer, None, "all layers")
                    .changed();
                for l in &layers {
                    changed |= ui
                        .selectable_value(&mut state.em.frame_layer, Some(l.clone()), l)
                        .changed();
                }
            });
    });
    if changed {
        state.em_apply_frame();
    }
}
