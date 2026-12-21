// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `rustlayout em ...`: the RustLayout <-> RustEMS bridge.
//!
//! `RustEMS` is only ever run as a subprocess (`$RUSTLAYOUT_RUSTEMS`, `$RUSTSCHEM_RUSTEMS`,
//! `<ancestor>/.work/target/RustEMS/release/rustems`, then `PATH`); there is no Cargo
//! dependency on it. Every failure exits `2` with a `rusteda.v1` error receipt.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Subcommand;
use rustlayout_core::{CameraState, LayoutOverlay, OverlayLimits, ResourceLimits};
use rustlayout_edit::{
    EmPort, EmRegion, EmSolverTier, LayoutDoc, em_port_doc_json, open_layout_db,
};
use rustlayout_pcell::em::{
    EmExport, EmStack, cell_ports, em_layout_doc, em_stack, ems_counts, export_cell, prefix_ports,
    quadize, resolve_region,
};
use rustlayout_pcell::em_run::{
    EmRunSummary, RunFiles, SolveSettings, Touchstone, envelope, export_region, overlay_args,
    rustems_bin, solve_args,
};
use rustlayout_pcell::jacobian::{
    AdjointKind, AdjointTerm, DEFAULT_DELTA_NM, JacobianDoc, PCELL_JACOBIAN_SCHEMA, ParamSpec,
    Stencil, analytic_terms, delta_ladder, held_base, mapping, param_specs, perturb_pair,
};
use rustlayout_render::{RenderOptions, render_to_png_with_overlay_cpu};
use rustlayout_style::{LayerStyleTable, PdkPreset, Rgba8};
use serde_json::{Value, json};

use crate::edit_cmd::Output;

type R<T> = Result<T, String>;

/// `rustlayout em` actions.
#[derive(Debug, Subcommand)]
pub enum EmAction {
    /// Write the `rustems.ports.v1` (and optionally `rusteda.em-port.v1`) ports of a cell: its
    /// stored EM ports, else (PCell master) the generator's port hints. Exit 2 on zero ports.
    ExportPorts {
        /// Source `.rlayout`.
        file: PathBuf,
        /// Cell whose ports are exported.
        #[arg(long)]
        cell: String,
        /// Only ports of this region.
        #[arg(long)]
        region: Option<String>,
        /// `rustems.ports.v1` output.
        #[arg(long)]
        out: PathBuf,
        /// Optional `rusteda.em-port.v1` output.
        #[arg(long)]
        out_contract: Option<PathBuf>,
    },
    /// Export a cell (or one of its regions) as flat, quadized GDSII + ports and run
    /// `rustems solve` (plus `rustems overlay` when frames are requested).
    Solve {
        /// Source `.rlayout`.
        file: PathBuf,
        /// Cell to solve.
        #[arg(long)]
        cell: String,
        /// Region id (default: the cell's first region, else the whole cell).
        #[arg(long)]
        region: Option<String>,
        /// Solver tier (`peec`, `full_wave`, `auto`; default: the region's tier).
        #[arg(long)]
        tier: Option<String>,
        /// `RustEMS` stackup preset or JSON (default: the PDK's preset).
        #[arg(long)]
        stackup: Option<String>,
        /// Sweep start (GHz).
        #[arg(long)]
        f_start_ghz: Option<f64>,
        /// Sweep stop (GHz).
        #[arg(long)]
        f_stop_ghz: Option<f64>,
        /// Sweep points.
        #[arg(long)]
        points: Option<usize>,
        /// Force adaptive frequency sampling on.
        #[arg(long, conflicts_with = "no_afs")]
        afs: bool,
        /// Force adaptive frequency sampling off.
        #[arg(long)]
        no_afs: bool,
        /// Also fit a passive SPICE macromodel (`macro.sp`).
        #[arg(long)]
        fit_spice: bool,
        /// Current-density overlay frequency (GHz).
        #[arg(long)]
        overlay_freq: Option<f64>,
        /// Multi-frequency overlay frames (GHz, comma-separated).
        #[arg(long, value_delimiter = ',')]
        overlay_freqs: Vec<f64>,
        /// Per-conductor-layer overlay frames.
        #[arg(long)]
        per_layer: bool,
        /// Target mesh edge (um).
        #[arg(long)]
        max_edge_um: Option<f64>,
        /// Frequency (GHz) of the reported `|Sij|` dB matrix (default: the sweep stop).
        #[arg(long)]
        report_freq_ghz: Option<f64>,
        /// Output directory (`layout.gds`, `ports.json`, `model.sNp`, ...).
        #[arg(long)]
        out_dir: PathBuf,
    },
    /// Render a cell with one frame of a (multi-frame) `RustEMS` overlay. Exit 2 when the
    /// requested frame does not exist.
    Overlay {
        /// Source `.rlayout`.
        file: PathBuf,
        /// `rustlayout.overlay.v1` JSON.
        #[arg(long)]
        overlay: PathBuf,
        /// Cell to render (default: the top cell).
        #[arg(long)]
        cell: Option<String>,
        /// Frame frequency (GHz).
        #[arg(long)]
        freq_ghz: Option<f64>,
        /// Frame conductor layer (`TopMetal2`, ...).
        #[arg(long)]
        layer: Option<String>,
        /// Image width (px).
        #[arg(long, default_value_t = 1024)]
        width: u32,
        /// Image height (px; default: aspect-matched).
        #[arg(long)]
        height: Option<u32>,
        /// Palette preset (`auto`, `ihp-sg13g2`, `sky130A`, `gf180mcuD`, `canonical`).
        #[arg(long, default_value = "auto")]
        preset: String,
        /// Output PNG.
        #[arg(long)]
        out: PathBuf,
    },
    /// Flatten the passive geometry of regions of a top cell (active devices stripped) into one
    /// deterministic GDSII cell plus the combined, region-prefixed ports.
    ExportCoupledGds {
        /// Source `.rlayout`.
        file: PathBuf,
        /// Top cell.
        #[arg(long)]
        cell: String,
        /// Region ids, in order (comma-separated).
        #[arg(long, value_delimiter = ',', required = true)]
        regions: Vec<String>,
        /// Output GDSII cell name.
        #[arg(long)]
        out_cell: String,
        /// Output GDSII.
        #[arg(long)]
        out: PathBuf,
        /// Output `rustems.ports.v1`.
        #[arg(long)]
        out_ports: PathBuf,
    },
    /// Export the `rusteda.pcell-jacobian.v1` of a PCell (instance or master), optionally its
    /// `rustems.params.v1` and the nominal / perturbed `RustEMS` scenes.
    ExportJacobian {
        /// Source `.rlayout`.
        file: PathBuf,
        /// Cell holding the PCell instance (or the master itself).
        #[arg(long)]
        cell: String,
        /// PCell instance name in `--cell`, or a master cell name.
        #[arg(long)]
        pcell: String,
        /// `rusteda.pcell-jacobian.v1` output.
        #[arg(long)]
        out: PathBuf,
        /// `rustems.params.v1` output.
        #[arg(long)]
        out_params: Option<PathBuf>,
        /// Scene directory (`nominal.scene.json`, `<param>_{plus,minus}.scene.json`).
        #[arg(long)]
        out_scenes_dir: Option<PathBuf>,
        /// Also write the nominal `rustems.ports.v1` here.
        #[arg(long)]
        ports: Option<PathBuf>,
        /// `RustEMS` stackup (default: the PDK's preset).
        #[arg(long)]
        stackup: Option<String>,
        /// Scene-pair half step (nm).
        #[arg(long, default_value_t = DEFAULT_DELTA_NM)]
        delta_nm: i64,
        /// Use regenerated scene pairs even where analytic terms exist (cross-checks the
        /// analytic chain weights).
        #[arg(long)]
        scene_pairs_only: bool,
    },
}

/// Runs one `em` action.
pub fn run(out: Output, action: EmAction) -> ExitCode {
    let (command, result) = match action {
        EmAction::ExportPorts {
            file,
            cell,
            region,
            out: dst,
            out_contract,
        } => (
            "em.export_ports",
            export_ports(
                &file,
                &cell,
                region.as_deref(),
                &dst,
                out_contract.as_deref(),
            ),
        ),
        EmAction::Solve {
            file,
            cell,
            region,
            tier,
            stackup,
            f_start_ghz,
            f_stop_ghz,
            points,
            afs,
            no_afs,
            fit_spice,
            overlay_freq,
            overlay_freqs,
            per_layer,
            max_edge_um,
            report_freq_ghz,
            out_dir,
        } => (
            "em.solve",
            solve(&SolveArgs {
                file,
                cell,
                region,
                tier,
                stackup,
                f_start_ghz,
                f_stop_ghz,
                points,
                afs: if afs {
                    Some(true)
                } else if no_afs {
                    Some(false)
                } else {
                    None
                },
                fit_spice,
                overlay_freq,
                overlay_freqs,
                per_layer,
                max_edge_um,
                report_freq_ghz,
                out_dir,
            }),
        ),
        EmAction::Overlay {
            file,
            overlay,
            cell,
            freq_ghz,
            layer,
            width,
            height,
            preset,
            out: dst,
        } => (
            "em.overlay",
            render_overlay(
                &file,
                &overlay,
                cell.as_deref(),
                freq_ghz,
                layer.as_deref(),
                width,
                height,
                &preset,
                &dst,
            ),
        ),
        EmAction::ExportCoupledGds {
            file,
            cell,
            regions,
            out_cell,
            out: dst,
            out_ports,
        } => (
            "em.export_coupled_gds",
            export_coupled(&file, &cell, &regions, &out_cell, &dst, &out_ports),
        ),
        EmAction::ExportJacobian {
            file,
            cell,
            pcell,
            out: dst,
            out_params,
            out_scenes_dir,
            ports,
            stackup,
            delta_nm,
            scene_pairs_only,
        } => (
            "em.export_jacobian",
            export_jacobian(&JacArgs {
                file,
                cell,
                pcell,
                out: dst,
                out_params,
                out_scenes_dir,
                ports,
                stackup,
                delta_nm,
                scene_pairs_only,
            }),
        ),
    };
    match result {
        Ok((payload, human)) => {
            let mut v = json!({ "schema": "rusteda.v1", "command": command, "status": "ok" });
            if let (Some(o), Value::Object(p)) = (v.as_object_mut(), payload) {
                o.extend(p);
            }
            print_out(out, &v, &human);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            if out.json {
                let v = json!({
                    "schema": "rusteda.v1",
                    "command": command,
                    "status": "error",
                    "error": e,
                });
                print_out(out, &v, "");
            }
            ExitCode::from(2)
        }
    }
}

fn print_out(out: Output, v: &Value, human: &str) {
    if out.json {
        let text = serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string());
        #[expect(clippy::print_stdout, reason = "CLI stdout JSON receipt")]
        {
            println!("{text}");
        }
    } else if !out.quiet && !human.is_empty() {
        #[expect(clippy::print_stdout, reason = "CLI human summary output")]
        {
            println!("{human}");
        }
    }
}

// ------------------------------------------------------------------------------------------
// Shared helpers
// ------------------------------------------------------------------------------------------

fn load(file: &Path) -> R<LayoutDoc> {
    LayoutDoc::load(file).map_err(|e| format!("{}: {e}", file.display()))
}

fn stack_of(doc: &LayoutDoc) -> R<(&'static EmStack, String)> {
    let pdk = doc
        .pdk
        .clone()
        .ok_or_else(|| "document has no PDK (needed for the RustEMS layer map)".to_owned())?;
    let stack = em_stack(&pdk).ok_or_else(|| format!("no RustEMS stackup for PDK '{pdk}'"))?;
    Ok((stack, pdk))
}

fn write(path: &Path, bytes: &[u8]) -> R<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_json(path: &Path, v: &Value) -> R<()> {
    let mut text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    text.push('\n');
    write(path, text.as_bytes())
}

fn write_export(ex: &EmExport, gds: &Path, ports: &Path) -> R<()> {
    let bytes = ex
        .doc
        .to_gds_bytes()
        .map_err(|e| format!("GDSII export: {e}"))?;
    write(gds, &bytes)?;
    write_json(ports, &ex.ports_json())
}

/// Runs `rustems --format json <args>` and returns its envelope (`ok` required).
fn rustems(args: &[OsString]) -> R<Value> {
    let mut full = vec![os("--format"), os("json")];
    full.extend_from_slice(args);
    rustems_raw(&full)
}

/// Runs `rustems <args>` (arguments include `--format json`).
fn rustems_raw(args: &[OsString]) -> R<Value> {
    let bin = rustems_bin().ok_or_else(|| {
        "rustems not found ($RUSTLAYOUT_RUSTEMS, $RUSTSCHEM_RUSTEMS, .work/target/RustEMS/release, PATH)"
            .to_owned()
    })?;
    let output = Command::new(&bin)
        .args(args)
        .output()
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    let what = args
        .iter()
        .map(|a| a.to_string_lossy())
        .find(|a| !a.starts_with("--") && a != "json")
        .unwrap_or_default()
        .into_owned();
    envelope(&what, output.status, &output.stdout, &output.stderr)
}

fn os<S: AsRef<std::ffi::OsStr>>(s: S) -> OsString {
    s.as_ref().to_owned()
}

/// Region-filtered ports of `cell` (stored ports, else PCell hints).
fn ports_of(stack: &EmStack, doc: &LayoutDoc, cell: &str, region: Option<&str>) -> R<Vec<EmPort>> {
    let c = doc
        .cell(cell)
        .ok_or_else(|| format!("cell '{cell}' not found"))?;
    let all = cell_ports(stack, c);
    Ok(match region {
        Some(r) => all.into_iter().filter(|p| p.region_id == r).collect(),
        None => all,
    })
}

// ------------------------------------------------------------------------------------------
// export-ports
// ------------------------------------------------------------------------------------------

fn export_ports(
    file: &Path,
    cell: &str,
    region: Option<&str>,
    dst: &Path,
    contract: Option<&Path>,
) -> R<(Value, String)> {
    let doc = load(file)?;
    let (stack, pdk) = stack_of(&doc)?;
    let c = doc
        .cell(cell)
        .ok_or_else(|| format!("cell '{cell}' not found"))?;
    let from_hints = c.em_ports.is_empty();
    let ports = ports_of(stack, &doc, cell, region)?;
    if ports.is_empty() {
        return Err(format!(
            "cell '{cell}'{} has no EM ports (no stored ports and no PCell port hints)",
            region.map(|r| format!(" region '{r}'")).unwrap_or_default()
        ));
    }
    write_json(
        dst,
        &rustlayout_edit::rustems_ports_json(&ports, doc.dbu_per_um),
    )?;
    if let Some(cp) = contract {
        let regions: Vec<EmRegion> = if c.em_regions.is_empty() {
            vec![EmRegion::whole_cell(rustlayout_pcell::em::DEFAULT_REGION)]
        } else {
            c.em_regions
                .iter()
                .filter(|r| region.is_none_or(|id| r.id == id))
                .cloned()
                .collect()
        };
        write_json(
            cp,
            &em_port_doc_json(cell, &pdk, doc.dbu_per_um, &regions, &ports),
        )?;
    }
    let names: Vec<&str> = ports.iter().map(|p| p.name.as_str()).collect();
    Ok((
        json!({
            "cell": cell,
            "stackup": stack.stackup,
            "ports": names,
            "from_hints": from_hints,
            "out": dst.display().to_string(),
            "out_contract": contract.map(|p| p.display().to_string()),
        }),
        format!("{} EM port(s) of {cell} -> {}", ports.len(), dst.display()),
    ))
}

// ------------------------------------------------------------------------------------------
// solve
// ------------------------------------------------------------------------------------------

struct SolveArgs {
    file: PathBuf,
    cell: String,
    region: Option<String>,
    tier: Option<String>,
    stackup: Option<String>,
    f_start_ghz: Option<f64>,
    f_stop_ghz: Option<f64>,
    points: Option<usize>,
    afs: Option<bool>,
    fit_spice: bool,
    overlay_freq: Option<f64>,
    overlay_freqs: Vec<f64>,
    per_layer: bool,
    max_edge_um: Option<f64>,
    report_freq_ghz: Option<f64>,
    out_dir: PathBuf,
}

fn solve(a: &SolveArgs) -> R<(Value, String)> {
    let doc = load(&a.file)?;
    let (stack, _) = stack_of(&doc)?;
    let (ex, reg) = export_region(stack, &doc, &a.cell, a.region.as_deref())?;
    let mut st = SolveSettings::of_region(stack, reg.as_ref());
    if let Some(t) = &a.tier {
        st.tier = EmSolverTier::parse(t).ok_or_else(|| format!("unknown tier '{t}'"))?;
    }
    st.f_start_ghz = a.f_start_ghz.unwrap_or(st.f_start_ghz);
    st.f_stop_ghz = a.f_stop_ghz.unwrap_or(st.f_stop_ghz);
    st.points = a.points.unwrap_or(st.points).max(1);
    st.afs = a.afs.unwrap_or(st.afs);
    st.fit_spice = a.fit_spice;
    st.max_edge_um = a.max_edge_um;
    if let Some(s) = &a.stackup {
        s.clone_into(&mut st.stackup);
    }
    let (f0, f1) = (st.f_start_ghz, st.f_stop_ghz);
    if !(f0 > 0.0 && f1 >= f0 && f1.is_finite()) {
        return Err(format!("invalid sweep {f0}..{f1} GHz"));
    }
    let dir = &a.out_dir;
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let np = ex.ports.len();
    let files = RunFiles::in_dir(dir, np);
    write_export(&ex, &files.gds, &files.ports)?;
    let env = rustems_raw(&solve_args(&files, &ex.cell, &st))?;
    let payload = env.get("payload").cloned().unwrap_or(Value::Null);
    let mut freqs = a.overlay_freqs.clone();
    if let Some(f) = a.overlay_freq
        && !freqs.iter().any(|g| (g - f).abs() < 1e-12)
    {
        freqs.insert(0, f);
    }
    let overlay = if !freqs.is_empty() || a.per_layer {
        rustems_raw(&overlay_args(
            &files,
            &ex.cell,
            &st.stackup,
            &freqs,
            a.per_layer,
            f1,
        ))?;
        Some(files.overlay.display().to_string())
    } else {
        None
    };
    let ts_text = fs::read_to_string(&files.touchstone)
        .map_err(|e| format!("{}: {e}", files.touchstone.display()))?;
    let ts = Touchstone::parse(&ts_text, np)?;
    let summary = EmRunSummary::from_payload(&payload, Some(&ts), a.report_freq_ghz.unwrap_or(f1));
    let port_names: Vec<&str> = ex.ports.iter().map(|p| p.name.as_str()).collect();
    let human = format!(
        "EM {} [{}] {np} port(s): L={:?} nH Q={:?} SRF={:?} GHz -> {}",
        a.cell,
        st.tier.contract_name(),
        summary.l_eff_nh,
        summary.q_peak,
        summary.srf_ghz,
        files.touchstone.display()
    );
    Ok((
        json!({
            "cell": a.cell,
            "region": reg.map_or_else(|| rustlayout_pcell::em::DEFAULT_REGION.to_owned(), |r| r.id),
            "tier": st.tier.contract_name(),
            "stackup": st.stackup,
            "sweep": { "f_start_ghz": f0, "f_stop_ghz": f1, "points": st.points, "afs": st.afs },
            "ports": port_names,
            "conductors": ex.conductors,
            "vias": ex.vias,
            "gds": files.gds.display().to_string(),
            "ports_json": files.ports.display().to_string(),
            "touchstone": files.touchstone.display().to_string(),
            "spice": st.fit_spice.then(|| files.spice.display().to_string()),
            "overlay": overlay,
            "summary": summary,
            "rustems": payload,
        }),
        human,
    ))
}

// ------------------------------------------------------------------------------------------
// overlay
// ------------------------------------------------------------------------------------------

fn preset_of(s: &str) -> R<PdkPreset> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "auto" => PdkPreset::Auto,
        "ihp-sg13g2" | "ihp_sg13g2" | "sg13g2" => PdkPreset::IhpSg13g2,
        "sky130a" | "sky130" => PdkPreset::Sky130A,
        "gf180mcud" | "gf180" => PdkPreset::Gf180McuD,
        "canonical" => PdkPreset::Canonical,
        other => return Err(format!("unknown preset '{other}'")),
    })
}

fn render_overlay(
    file: &Path,
    overlay: &Path,
    cell: Option<&str>,
    freq_ghz: Option<f64>,
    layer: Option<&str>,
    width: u32,
    height: Option<u32>,
    preset: &str,
    dst: &Path,
) -> R<(Value, String)> {
    let preset = preset_of(preset)?;
    let ov = LayoutOverlay::load(overlay, &OverlayLimits::default()).map_err(|e| e.to_string())?;
    let freqs = ov.frame_freqs();
    let layers = ov.frame_layers();
    let frame = ov.select_frame(freq_ghz, layer).ok_or_else(|| {
        format!(
            "overlay has no frame at freq {} GHz layer {} (frames: {:?} GHz, layers {:?})",
            freq_ghz.map_or_else(|| "*".to_owned(), |f| f.to_string()),
            layer.unwrap_or("<all>"),
            freqs,
            layers
        )
    })?;
    let db = open_layout_db(file, &ResourceLimits::standard()).map_err(|e| e.to_string())?;
    let top = match cell {
        Some(name) => {
            let id = db
                .cell_id(name)
                .ok_or_else(|| format!("cell '{name}' not found"))?;
            &db.cells[id.index()]
        }
        None => db
            .primary_top_cell()
            .ok_or_else(|| "layout has no top cell".to_owned())?,
    };
    frame
        .validate_layout_units(db.units)
        .map_err(|e| e.to_string())?;
    let bbox = top.bbox;
    let h = height.unwrap_or_else(|| {
        let rw = (bbox.width() as f64).max(1.0);
        let rh = (bbox.height() as f64).max(1.0);
        ((f64::from(width) * rh / rw).round() as u32).clamp(64, 8192)
    });
    let cam = CameraState::fit_rect(bbox, width, h, 0.02);
    let mut styles: LayerStyleTable = preset.build_table();
    styles.ensure_layers(&db.layers);
    styles.background = Rgba8::BLACK;
    let opts = RenderOptions::exact_headless();
    let (_, stats) = render_to_png_with_overlay_cpu(
        &db,
        top.id,
        &cam,
        &styles,
        opts,
        std::slice::from_ref(&frame),
        dst,
    )
    .map_err(|e| e.to_string())?;
    let tiles = frame.heatmap.as_ref().map_or(0, |hm| hm.tiles.len());
    Ok((
        json!({
            "out": dst.display().to_string(),
            "title": frame.title,
            "freq_ghz": freq_ghz,
            "layer": layer,
            "tiles": tiles,
            "markers": frame.markers.len(),
            "frame_freqs_ghz": freqs,
            "frame_layers": layers,
            "width": width,
            "height": h,
            "overlay_stats": stats,
        }),
        format!("{} ({tiles} tiles) -> {}", frame.title, dst.display()),
    ))
}

// ------------------------------------------------------------------------------------------
// export-coupled-gds
// ------------------------------------------------------------------------------------------

fn export_coupled(
    file: &Path,
    cell: &str,
    regions: &[String],
    out_cell: &str,
    dst: &Path,
    out_ports: &Path,
) -> R<(Value, String)> {
    let doc = load(file)?;
    let (stack, _) = stack_of(&doc)?;
    let regions: Vec<&str> = regions
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if regions.is_empty() {
        return Err("--regions is empty".to_owned());
    }
    let mut shapes = Vec::new();
    let mut ports = Vec::new();
    let mut report = Vec::new();
    for reg in &regions {
        let sel = resolve_region(stack, &doc, cell, reg).map_err(|e| e.to_string())?;
        if sel.ports.is_empty() {
            return Err(format!(
                "region '{reg}' resolved ({}) but has no EM ports",
                sel.resolved_as
            ));
        }
        let pre = prefix_ports(reg, &sel.ports);
        report.push(json!({
            "region": reg,
            "resolved_as": sel.resolved_as,
            "shapes": sel.shapes.len(),
            "ports": pre.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        }));
        shapes.extend(sel.shapes);
        ports.extend(pre);
    }
    let mut seen = std::collections::BTreeSet::new();
    for p in &ports {
        if !seen.insert(p.name.clone()) {
            return Err(format!(
                "duplicate port '{}' (region listed twice?)",
                p.name
            ));
        }
    }
    let shapes = quadize(stack, &shapes);
    let (conductors, vias) = ems_counts(stack, &shapes);
    let em = em_layout_doc(doc.pdk.as_deref(), doc.dbu_per_um, out_cell, &shapes)
        .map_err(|e| e.to_string())?;
    let bytes = em.to_gds_bytes().map_err(|e| e.to_string())?;
    write(dst, &bytes)?;
    write_json(
        out_ports,
        &rustlayout_edit::rustems_ports_json(&ports, doc.dbu_per_um),
    )?;
    let stripped: Vec<String> = doc
        .cell(cell)
        .map(|c| {
            c.instances
                .iter()
                .filter(|i| {
                    doc.cell(&i.cell)
                        .is_some_and(rustlayout_pcell::em::is_active_master)
                })
                .map(|i| i.name.clone())
                .collect()
        })
        .unwrap_or_default();
    let mut layers: Vec<String> = shapes
        .iter()
        .map(|s| format!("{}/{}", s.gds.0, s.gds.1))
        .collect();
    layers.sort();
    layers.dedup();
    let names: Vec<&str> = ports.iter().map(|p| p.name.as_str()).collect();
    Ok((
        json!({
            "cell": cell,
            "out_cell": out_cell,
            "regions": report,
            "ports": names,
            "conductors": conductors,
            "vias": vias,
            "layers": layers,
            "stripped_active_instances": stripped,
            "out": dst.display().to_string(),
            "out_ports": out_ports.display().to_string(),
            "gds_sha256": rustlayout_edit::sha256_tagged(&bytes),
        }),
        format!(
            "{} region(s), {} port(s), {conductors} conductors -> {}",
            regions.len(),
            ports.len(),
            dst.display()
        ),
    ))
}

// ------------------------------------------------------------------------------------------
// export-jacobian
// ------------------------------------------------------------------------------------------

struct JacArgs {
    file: PathBuf,
    cell: String,
    pcell: String,
    out: PathBuf,
    out_params: Option<PathBuf>,
    out_scenes_dir: Option<PathBuf>,
    ports: Option<PathBuf>,
    stackup: Option<String>,
    delta_nm: i64,
    scene_pairs_only: bool,
}

/// Absolute form of `p` with its deepest existing ancestor canonicalized (symlinks resolved).
fn canon(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(c) = fs::canonicalize(cur) {
            let mut out = c;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return out;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_owned());
                cur = parent;
            }
            _ => return abs,
        }
    }
}

/// `target` relative to the directory `base` (`..` where needed).
fn rel_path(base: &Path, target: &Path) -> String {
    let b = canon(base);
    let t = canon(target);
    let bc: Vec<_> = b.components().collect();
    let tc: Vec<_> = t.components().collect();
    let common = bc.iter().zip(&tc).take_while(|(x, y)| x == y).count();
    let mut out = PathBuf::new();
    for _ in common..bc.len() {
        out.push("..");
    }
    for c in &tc[common..] {
        out.push(c.as_os_str());
    }
    out.to_string_lossy().replace('\\', "/")
}

fn inspect(stackup: &str, gds: &Path, cell: &str, ports: &Path, scene: &Path) -> R<Value> {
    let env = rustems(&[
        os("inspect"),
        gds.as_os_str().to_owned(),
        os("--top-cell"),
        os(cell),
        os("--stackup"),
        os(stackup),
        os("--ports"),
        ports.as_os_str().to_owned(),
        os("--out-scene"),
        scene.as_os_str().to_owned(),
    ])?;
    let p = env.get("payload").cloned().unwrap_or(Value::Null);
    Ok(json!([p["conductors"], p["vias"], p["ports"]]))
}

fn export_jacobian(a: &JacArgs) -> R<(Value, String)> {
    let doc = load(&a.file)?;
    let (stack, pdk) = stack_of(&doc)?;
    if doc.dbu_per_um != 1000 {
        return Err(format!(
            "PCell Jacobians need 1 nm DBU (dbu_per_um = 1000, got {})",
            doc.dbu_per_um
        ));
    }
    let holder = doc
        .cell(&a.cell)
        .ok_or_else(|| format!("cell '{}' not found", a.cell))?;
    let (master_name, user) = match holder.instances.iter().find(|i| i.name == a.pcell) {
        Some(inst) => (
            inst.cell.clone(),
            inst.pcell.as_ref().map(|p| p.params.clone()),
        ),
        None if doc.cell(&a.pcell).is_some() => (a.pcell.clone(), None),
        None => {
            return Err(format!(
                "'{}' is neither an instance of '{}' nor a cell",
                a.pcell, a.cell
            ));
        }
    };
    let master = doc
        .cell(&master_name)
        .ok_or_else(|| format!("master '{master_name}' not found"))?;
    let meta = master
        .generator
        .clone()
        .ok_or_else(|| format!("'{master_name}' is not a PCell master"))?;
    let kind = meta.kind.clone();
    let grid = rustlayout_pcell::recipe(&pdk)
        .map_err(|e| e.to_string())?
        .grid;
    let stackup = a
        .stackup
        .clone()
        .unwrap_or_else(|| stack.stackup.to_owned());
    let nominal =
        export_cell(stack, &doc, &master_name, &master_name, None).map_err(|e| e.to_string())?;
    if nominal.ports.is_empty() {
        return Err(format!("'{master_name}' has no EM ports"));
    }
    let specs = param_specs(&meta, user.as_ref(), grid);
    // Perturbations regenerate from the normalized parameters with every other geometric
    // parameter held; the held base must reproduce the master exactly.
    let (base, derived) = held_base(&meta, &specs);
    let regen = rustlayout_pcell::generate(&pdk, &kind, &base).map_err(|e| e.to_string())?;
    let regen_ok = regen.cell.shapes == master.shapes && regen.cell.instances == master.instances;
    let mut warnings: Vec<String> = Vec::new();
    if !regen_ok {
        warnings.push(format!(
            "regenerating {kind} from its parameters does not reproduce '{master_name}' (stale generator?): no scene pairs"
        ));
    }
    let base_dir = a
        .out_params
        .as_deref()
        .or(Some(a.out.as_path()))
        .and_then(Path::parent)
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let base_dir = if base_dir.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        base_dir
    };
    fs::create_dir_all(&base_dir).map_err(|e| format!("{}: {e}", base_dir.display()))?;
    let mut nominal_counts = None;
    if let Some(dir) = &a.out_scenes_dir {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let (g, p, s) = (
            dir.join("nominal.gds"),
            dir.join("nominal.ports.json"),
            dir.join("nominal.scene.json"),
        );
        write_export(&nominal, &g, &p)?;
        nominal_counts = Some(inspect(&stackup, &g, &nominal.cell, &p, &s)?);
    }
    if let Some(p) = &a.ports {
        write_json(p, &nominal.ports_json())?;
    }
    let mut mappings = Vec::new();
    let mut methods = Vec::new();
    for spec in &specs {
        let (terms, method, delta) = if spec.discrete {
            (Vec::new(), "discrete".to_owned(), None)
        } else if let Some(t) =
            analytic_terms(stack, &meta, nominal.flat(), &spec.name).filter(|_| !a.scene_pairs_only)
        {
            (t, "analytic".to_owned(), None)
        } else {
            jac_pair_terms(
                a,
                &PairCtx {
                    stack,
                    pdk: &pdk,
                    stackup: &stackup,
                    kind: &kind,
                    base: &base,
                    derived: &derived,
                    nominal_params: &meta.params,
                    nominal: &nominal,
                    nominal_counts: nominal_counts.as_ref().filter(|_| regen_ok),
                    base_dir: &base_dir,
                },
                spec,
                &mut warnings,
            )?
        };
        methods.push(json!({
            "param": spec.name,
            "method": method,
            "step_nm": delta,
            "nominal_nm": spec.nominal_nm,
            "terms": terms.len(),
        }));
        mappings.push(mapping(spec, &meta, terms));
    }
    let jac = JacobianDoc {
        schema: PCELL_JACOBIAN_SCHEMA.to_owned(),
        cell_name: master_name.clone(),
        pcell_kind: kind.clone(),
        dbu_per_micron: i64::from(doc.dbu_per_um),
        params: meta.params.clone(),
        mappings,
    };
    let jac_json = serde_json::to_value(&jac).map_err(|e| e.to_string())?;
    write_json(&a.out, &jac_json)?;
    let params_json = jac.to_rustems_params_json();
    if let Some(p) = &a.out_params {
        write_json(p, &params_json)?;
    }
    let raw = params_json["parameters"].as_array().map_or(0, Vec::len);
    Ok((
        json!({
            "cell_name": master_name,
            "pcell_kind": kind,
            "stackup": stackup,
            "params": methods,
            "raw_parameters": raw,
            "chains": jac.chains(),
            "warnings": warnings,
            "out": a.out.display().to_string(),
            "out_params": a.out_params.as_ref().map(|p| p.display().to_string()),
            "scenes_dir": a.out_scenes_dir.as_ref().map(|p| p.display().to_string()),
            "nominal_counts": nominal_counts,
        }),
        format!(
            "{} mapping(s), {raw} RustEMS parameter(s) for {master_name} -> {}",
            jac.mappings.len(),
            a.out.display()
        ),
    ))
}

/// Shared inputs of [`jac_pair_terms`].
struct PairCtx<'a> {
    stack: &'a EmStack,
    pdk: &'a str,
    stackup: &'a str,
    kind: &'a str,
    base: &'a BTreeMap<String, String>,
    derived: &'a [String],
    nominal_params: &'a BTreeMap<String, String>,
    nominal: &'a EmExport,
    nominal_counts: Option<&'a Value>,
    base_dir: &'a Path,
}

/// Runs a one-frequency `rustems adjoint` of a single scene pair: `Ok(())` when `RustEMS`
/// accepts the pair's mesh topology.
fn topology_check(
    ctx: &PairCtx<'_>,
    dir: &Path,
    name: &str,
    plus: &str,
    minus: &str,
    delta: f64,
) -> R<()> {
    let tmp = ctx.base_dir.join(format!(".{name}.topology.params.json"));
    write_json(
        &tmp,
        &json!({
            "schema": rustlayout_pcell::jacobian::RUSTEMS_PARAMS_SCHEMA,
            "parameters": [{
                "name": name, "kind": "scene_pair",
                "plus_scene": plus, "minus_scene": minus, "delta": delta,
            }],
        }),
    )?;
    let res = rustems(&[
        os("adjoint"),
        dir.join("nominal.scene.json").into_os_string(),
        os("--tier"),
        os("peec"),
        os("--params"),
        tmp.clone().into_os_string(),
        os("--f-start-ghz"),
        os("10"),
        os("--f-stop-ghz"),
        os("10"),
        os("--points"),
        os("1"),
    ]);
    let _ = fs::remove_file(&tmp);
    res.map(|_| ())
}

/// Scene-pair (or semi-analytic fallback) terms of one continuous parameter: central pairs over
/// the step ladder first, then one-sided pairs; each must keep the scene counts and pass the
/// `RustEMS` mesh-topology check.
fn jac_pair_terms(
    a: &JacArgs,
    ctx: &PairCtx<'_>,
    spec: &ParamSpec,
    warnings: &mut Vec<String>,
) -> R<(Vec<AdjointTerm>, String, Option<i64>)> {
    let ladder = delta_ladder(a.delta_nm, spec);
    let semi = |d: i64| AdjointTerm {
        adjoint_param_kind: AdjointKind::SemiAnalyticPerturb { delta_dbu: d },
        weight: 1.0,
    };
    let first = ladder.first().copied().unwrap_or(a.delta_nm);
    let (Some(dir), Some(counts)) = (&a.out_scenes_dir, ctx.nominal_counts) else {
        return Ok((vec![semi(first)], "semi_analytic".to_owned(), Some(first)));
    };
    let mut reasons = Vec::new();
    for stencil in [Stencil::Central, Stencil::Forward, Stencil::Backward] {
        for &d in &ladder {
            let pair = match perturb_pair(
                ctx.stack,
                ctx.pdk,
                ctx.base,
                ctx.derived,
                ctx.kind,
                spec,
                ctx.nominal_params,
                ctx.nominal,
                d,
                stencil,
            ) {
                Ok(p) => p,
                Err(e) => {
                    reasons.push(format!("{} {d} nm: {e}", stencil.name()));
                    continue;
                }
            };
            let mut scenes = Vec::new();
            let mut ok = true;
            for (tag, ex) in [("plus", &pair.plus), ("minus", &pair.minus)] {
                let Some(ex) = ex else {
                    scenes.push(dir.join("nominal.scene.json"));
                    continue;
                };
                let stem = format!("{}_{tag}", spec.name);
                let g = dir.join(format!("{stem}.gds"));
                let p = dir.join(format!("{stem}.ports.json"));
                let s = dir.join(format!("{stem}.scene.json"));
                write_export(ex, &g, &p)?;
                let c = inspect(ctx.stackup, &g, &ex.cell, &p, &s)?;
                if &c != counts {
                    ok = false;
                    reasons.push(format!(
                        "{} {d} nm {tag}: scene counts {c} != nominal {counts}",
                        stencil.name()
                    ));
                }
                scenes.push(s);
            }
            if !ok {
                continue;
            }
            let plus = rel_path(ctx.base_dir, &scenes[0]);
            let minus = rel_path(ctx.base_dir, &scenes[1]);
            let delta = stencil.delta_m(d);
            if let Err(e) = topology_check(ctx, dir, &spec.name, &plus, &minus, delta) {
                reasons.push(format!("{} {d} nm: {e}", stencil.name()));
                continue;
            }
            if stencil != Stencil::Central {
                warnings.push(format!(
                    "{}: one-sided ({}) scene pair, step {d} nm, centred at p {} {} nm (central pairs: {})",
                    spec.name,
                    stencil.name(),
                    if stencil == Stencil::Forward { "+" } else { "-" },
                    d / 2,
                    reasons.join("; ")
                ));
            }
            let term = AdjointTerm {
                adjoint_param_kind: AdjointKind::ScenePair {
                    plus_scene: plus,
                    minus_scene: minus,
                    delta,
                },
                weight: 1.0,
            };
            let method = if stencil == Stencil::Central {
                "scene_pair".to_owned()
            } else {
                format!("scene_pair_{}", stencil.name())
            };
            return Ok((vec![term], method, Some(d)));
        }
    }
    warnings.push(format!(
        "{}: no topology-preserving scene pair ({}); semi_analytic_perturb fallback",
        spec.name,
        reasons.join("; ")
    ));
    Ok((vec![semi(first)], "semi_analytic".to_owned(), Some(first)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_path_walks_up() {
        let base = std::env::temp_dir();
        let r = rel_path(&base, &base.join("a").join("b.json"));
        assert_eq!(r, "a/b.json");
    }
}
