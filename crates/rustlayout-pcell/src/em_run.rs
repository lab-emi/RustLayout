// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Shared `RustEMS` run plumbing of `rustlayout em` and the workbench EM dock: subprocess
//! discovery, region export, `rustems solve` / `overlay` argument lists, Touchstone parsing, and
//! the result summary. Only `std` processes are involved: `RustEMS` is never linked.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use rustlayout_edit::{EmRegion, EmRegionGeometry, EmSolverTier, LayoutDoc};
use serde::Serialize;
use serde_json::Value;

use crate::em::{
    DEFAULT_REGION, EmExport, EmStack, cell_ports, em_layout_doc, ems_counts, export_cell, quadize,
    resolve_region,
};

/// `rustems` executable: `$RUSTLAYOUT_RUSTEMS`, `$RUSTSCHEM_RUSTEMS`, an ancestor's
/// `.work/target/RustEMS/release/rustems` (of the running executable, then of the working
/// directory), then `rustems` on `PATH`.
#[must_use]
pub fn rustems_bin() -> Option<PathBuf> {
    for var in ["RUSTLAYOUT_RUSTEMS", "RUSTSCHEM_RUSTEMS"] {
        if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let p = PathBuf::from(v);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        roots.push(exe);
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    let rel: PathBuf = [".work", "target", "RustEMS", "release", "rustems"]
        .iter()
        .collect();
    for root in &roots {
        for anc in root.ancestors() {
            let p = anc.join(&rel);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|d| d.join("rustems"))
        .find(|p| p.is_file())
}

/// EM export of `cell`: the region `region` (default: the cell's first region), the whole cell
/// when that region is its own cell bounds (or the cell has no regions), else the passive
/// geometry the region resolves to ([`resolve_region`]). Fails on zero ports or conductors.
///
/// # Errors
/// Human-readable reason.
pub fn export_region(
    stack: &EmStack,
    doc: &LayoutDoc,
    cell: &str,
    region: Option<&str>,
) -> Result<(EmExport, Option<EmRegion>), String> {
    let c = doc
        .cell(cell)
        .ok_or_else(|| format!("cell '{cell}' not found"))?;
    let rid = region
        .map(str::to_owned)
        .or_else(|| c.em_regions.first().map(|r| r.id.clone()));
    let reg = rid.as_deref().and_then(|r| c.em_region(r)).cloned();
    let whole = match &reg {
        None => {
            rid.is_none() || (rid.as_deref() == Some(DEFAULT_REGION) && c.em_regions.is_empty())
        }
        Some(r) => {
            matches!(r.geometry, EmRegionGeometry::CellBounds) && r.target_cell(cell) == cell
        }
    };
    let ex = if whole {
        let all = cell_ports(stack, c);
        let ports = match rid.as_deref() {
            Some(r) if all.iter().any(|p| p.region_id == r) => {
                all.into_iter().filter(|p| p.region_id == r).collect()
            }
            _ => all,
        };
        export_cell(stack, doc, cell, cell, Some(ports)).map_err(|e| e.to_string())?
    } else {
        let sel = resolve_region(stack, doc, cell, rid.as_deref().unwrap_or_default())
            .map_err(|e| e.to_string())?;
        let shapes = quadize(stack, &sel.shapes);
        let (conductors, vias) = ems_counts(stack, &shapes);
        EmExport {
            doc: em_layout_doc(doc.pdk.as_deref(), doc.dbu_per_um, cell, &shapes)
                .map_err(|e| e.to_string())?,
            cell: cell.to_owned(),
            ports: sel.ports,
            conductors,
            vias,
        }
    };
    if ex.ports.is_empty() {
        return Err(format!(
            "cell '{cell}'{} has no EM ports",
            rid.map(|r| format!(" region '{r}'")).unwrap_or_default()
        ));
    }
    if ex.conductors == 0 {
        return Err(format!("cell '{cell}' has no conductor geometry"));
    }
    Ok((ex, reg))
}

/// Sweep / solver settings of one EM run.
#[derive(Debug, Clone, PartialEq)]
pub struct SolveSettings {
    /// Solver tier.
    pub tier: EmSolverTier,
    /// `RustEMS` stackup.
    pub stackup: String,
    /// Sweep start (GHz).
    pub f_start_ghz: f64,
    /// Sweep stop (GHz).
    pub f_stop_ghz: f64,
    /// Sweep points.
    pub points: usize,
    /// Adaptive frequency sampling.
    pub afs: bool,
    /// Fit a passive SPICE macromodel.
    pub fit_spice: bool,
    /// Target mesh edge (um).
    pub max_edge_um: Option<f64>,
}

impl SolveSettings {
    /// Settings of `region` (defaults: [`EmRegion::whole_cell`]) on `stack`.
    #[must_use]
    pub fn of_region(stack: &EmStack, region: Option<&EmRegion>) -> Self {
        let r = region
            .cloned()
            .unwrap_or_else(|| EmRegion::whole_cell(DEFAULT_REGION));
        Self {
            tier: r.tier,
            stackup: stack.stackup.to_owned(),
            f_start_ghz: r.f_start_ghz,
            f_stop_ghz: r.f_stop_ghz,
            points: r.points as usize,
            afs: r.afs,
            fit_spice: false,
            max_edge_um: None,
        }
    }
}

/// Files of one EM run directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFiles {
    /// Flat EM GDSII.
    pub gds: PathBuf,
    /// `rustems.ports.v1`.
    pub ports: PathBuf,
    /// Touchstone result.
    pub touchstone: PathBuf,
    /// SPICE macromodel.
    pub spice: PathBuf,
    /// Overlay JSON.
    pub overlay: PathBuf,
}

impl RunFiles {
    /// Standard file names in `dir` for an `n_ports` network.
    #[must_use]
    pub fn in_dir(dir: &Path, n_ports: usize) -> Self {
        Self {
            gds: dir.join("layout.gds"),
            ports: dir.join("ports.json"),
            touchstone: dir.join(format!("model.s{n_ports}p")),
            spice: dir.join("macro.sp"),
            overlay: dir.join("overlay.json"),
        }
    }
}

fn os<S: AsRef<std::ffi::OsStr>>(s: S) -> OsString {
    s.as_ref().to_owned()
}

/// `rustems --format json solve ...` arguments (after the binary).
#[must_use]
pub fn solve_args(files: &RunFiles, cell: &str, s: &SolveSettings) -> Vec<OsString> {
    let mut a = vec![
        os("--format"),
        os("json"),
        os("solve"),
        os(&files.gds),
        os("--top-cell"),
        os(cell),
        os("--stackup"),
        os(&s.stackup),
        os("--ports"),
        os(&files.ports),
        os("--tier"),
        os(s.tier.cli_flag()),
        os("--f-start-ghz"),
        os(s.f_start_ghz.to_string()),
        os("--f-stop-ghz"),
        os(s.f_stop_ghz.to_string()),
        os("--points"),
        os(s.points.max(1).to_string()),
        os("--out"),
        os(&files.touchstone),
    ];
    if s.afs {
        a.push(os("--afs"));
    }
    if let Some(e) = s.max_edge_um {
        a.extend([os("--max-edge-um"), os(e.to_string())]);
    }
    if s.fit_spice {
        a.extend([os("--out-spice"), os(&files.spice)]);
    }
    a
}

/// `rustems --format json overlay ...` arguments: the primary frequency is the first of `freqs`
/// (else `fallback_ghz`); more than one frequency, or `per_layer`, adds frames.
#[must_use]
pub fn overlay_args(
    files: &RunFiles,
    cell: &str,
    stackup: &str,
    freqs: &[f64],
    per_layer: bool,
    fallback_ghz: f64,
) -> Vec<OsString> {
    let primary = freqs.first().copied().unwrap_or(fallback_ghz);
    let mut a = vec![
        os("--format"),
        os("json"),
        os("overlay"),
        os(&files.gds),
        os("--top-cell"),
        os(cell),
        os("--stackup"),
        os(stackup),
        os("--ports"),
        os(&files.ports),
        os("--freq-ghz"),
        os(primary.to_string()),
        os("--out"),
        os(&files.overlay),
    ];
    if freqs.len() > 1 || (per_layer && !freqs.is_empty()) {
        let list: Vec<String> = freqs.iter().map(f64::to_string).collect();
        a.extend([os("--freqs-ghz"), os(list.join(","))]);
    }
    if per_layer {
        a.push(os("--per-layer"));
    }
    a
}

/// The `rusteda.v1` envelope of `rustems` stdout, or an error naming `what` (with the
/// `diagnostic`, the exit status, and stderr).
///
/// # Errors
/// Non-zero exit, `ok: false`, or unparsable stdout.
pub fn envelope(
    what: &str,
    status: std::process::ExitStatus,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<Value, String> {
    let text = String::from_utf8_lossy(stdout);
    let env: Option<Value> = serde_json::from_str(text.trim()).ok();
    let ok = env
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if status.success() && ok {
        return env.ok_or_else(|| format!("rustems {what} returned no JSON"));
    }
    let diag = env
        .as_ref()
        .and_then(|v| v.get("diagnostic"))
        .map(Value::to_string)
        .unwrap_or_default();
    Err(format!(
        "rustems {what} failed ({status}): {diag} {}",
        String::from_utf8_lossy(stderr).trim()
    ))
}

/// Parsed Touchstone network: frequencies (GHz) and row-major `S[r][c]` per frequency.
#[derive(Debug, Clone, PartialEq)]
pub struct Touchstone {
    /// Port count.
    pub ports: usize,
    /// Frequencies (GHz).
    pub freqs_ghz: Vec<f64>,
    /// `[f][r * n + c] = (re, im)`.
    pub s: Vec<Vec<(f64, f64)>>,
}

impl Touchstone {
    /// Parses a Touchstone v1 `.sNp` (`RI`, `MA`, or `DB`; Hz..GHz).
    ///
    /// # Errors
    /// Malformed data.
    pub fn parse(text: &str, ports: usize) -> Result<Self, String> {
        let mut scale = 1.0e-9;
        let mut fmt = "MA";
        let mut nums: Vec<f64> = Vec::new();
        for line in text.lines() {
            let line = line.split('!').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Some(opt) = line.strip_prefix('#') {
                for tok in opt.split_whitespace() {
                    match tok.to_ascii_uppercase().as_str() {
                        "HZ" => scale = 1.0e-9,
                        "KHZ" => scale = 1.0e-6,
                        "MHZ" => scale = 1.0e-3,
                        "GHZ" => scale = 1.0,
                        "RI" => fmt = "RI",
                        "MA" => fmt = "MA",
                        "DB" => fmt = "DB",
                        _ => {}
                    }
                }
                continue;
            }
            for tok in line.split_whitespace() {
                nums.push(
                    tok.parse()
                        .map_err(|_| format!("touchstone: bad number '{tok}'"))?,
                );
            }
        }
        let rec = 1 + 2 * ports * ports;
        if ports == 0 || nums.is_empty() || !nums.len().is_multiple_of(rec) {
            return Err(format!(
                "touchstone: {} numbers is not a multiple of {rec}",
                nums.len()
            ));
        }
        let mut out = Self {
            ports,
            freqs_ghz: Vec::new(),
            s: Vec::new(),
        };
        for chunk in nums.chunks(rec) {
            out.freqs_ghz.push(chunk[0] * scale);
            let mut m = vec![(0.0, 0.0); ports * ports];
            for k in 0..ports * ports {
                let (a, b) = (chunk[1 + 2 * k], chunk[2 + 2 * k]);
                let z = match fmt {
                    "RI" => (a, b),
                    "DB" => {
                        let mag = 10f64.powf(a / 20.0);
                        (mag * b.to_radians().cos(), mag * b.to_radians().sin())
                    }
                    _ => (a * b.to_radians().cos(), a * b.to_radians().sin()),
                };
                // Touchstone v1 two-ports are column-major (S11 S21 S12 S22).
                let (r, c) = if ports == 2 {
                    (k % 2, k / 2)
                } else {
                    (k / ports, k % ports)
                };
                m[r * ports + c] = z;
            }
            out.s.push(m);
        }
        Ok(out)
    }

    /// Index of the sample closest to `f_ghz`.
    #[must_use]
    pub fn nearest(&self, f_ghz: f64) -> usize {
        let mut best = 0;
        for (i, f) in self.freqs_ghz.iter().enumerate() {
            if (f - f_ghz).abs() < (self.freqs_ghz[best] - f_ghz).abs() {
                best = i;
            }
        }
        best
    }

    /// `|S|` in dB at sample `fi`, row-major (rounded to 1e-4 dB).
    #[must_use]
    pub fn db_matrix(&self, fi: usize) -> Vec<Vec<f64>> {
        let n = self.ports;
        (0..n)
            .map(|r| {
                (0..n)
                    .map(|c| {
                        let (re, im) = self.s[fi][r * n + c];
                        let db = 20.0 * re.hypot(im).log10();
                        (db * 1.0e4).round() / 1.0e4
                    })
                    .collect()
            })
            .collect()
    }
}

/// Figures of merit of one EM run.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct EmRunSummary {
    /// Low-frequency effective inductance (nH).
    pub l_eff_nh: Option<f64>,
    /// Low-frequency effective resistance (ohm).
    pub r_eff_ohm: Option<f64>,
    /// Peak quality factor.
    pub q_peak: Option<f64>,
    /// Frequency of the peak Q (GHz).
    pub q_peak_freq_ghz: Option<f64>,
    /// Self-resonance (GHz).
    pub srf_ghz: Option<f64>,
    /// Transformer / coupled-pair coupling coefficient (4+ ports).
    pub k_coupling: Option<f64>,
    /// Primary inductance (nH, 4+ ports).
    pub lp_nh: Option<f64>,
    /// Secondary inductance (nH, 4+ ports).
    pub ls_nh: Option<f64>,
    /// Balun insertion loss (dB, 4+ ports).
    pub il_balun_db: Option<f64>,
    /// Common-mode rejection (dB, 4+ ports).
    pub cmrr_db: Option<f64>,
    /// `|S21|` (dB) at the report frequency.
    pub s21_db: Option<f64>,
    /// Passivity verdict.
    pub passive: Option<bool>,
    /// Reciprocity verdict.
    pub reciprocal: Option<bool>,
    /// Report frequency (GHz, nearest sample).
    pub report_freq_ghz: Option<f64>,
    /// `|Sij|` (dB) at the report frequency.
    pub s_db: Vec<Vec<f64>>,
}

impl EmRunSummary {
    /// Summary of a `rustems solve` payload (transformer metrics are flattened into it; older
    /// builds nest them under `transformer`) and its Touchstone at `report_ghz`.
    #[must_use]
    pub fn from_payload(payload: &Value, ts: Option<&Touchstone>, report_ghz: f64) -> Self {
        let num = |k: &str| -> Option<f64> {
            payload
                .get(k)
                .and_then(Value::as_f64)
                .or_else(|| payload.get("transformer")?.get(k)?.as_f64())
        };
        let inv = payload.get("invariants");
        let flag = |k: &str| inv.and_then(|v| v.get(k)).and_then(Value::as_bool);
        let (report_freq_ghz, s_db) = ts.map_or((None, Vec::new()), |t| {
            let fi = t.nearest(report_ghz);
            (Some(t.freqs_ghz[fi]), t.db_matrix(fi))
        });
        Self {
            l_eff_nh: num("l_low_freq_nh"),
            r_eff_ohm: num("r_low_freq_ohm"),
            q_peak: num("q_peak"),
            q_peak_freq_ghz: num("q_peak_freq_ghz"),
            srf_ghz: num("srf_ghz"),
            k_coupling: num("k_coupling"),
            lp_nh: num("lp_nh"),
            ls_nh: num("ls_nh"),
            il_balun_db: num("il_balun_db"),
            cmrr_db: num("cmrr_db"),
            s21_db: s_db.get(1).and_then(|r| r.first()).copied(),
            passive: flag("passive"),
            reciprocal: flag("reciprocal"),
            report_freq_ghz,
            s_db,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touchstone_two_port_is_column_major() {
        let t = "# GHZ S RI R 50\n1 0.1 0 0.9 0 0.8 0 0.2 0\n";
        let ts = Touchstone::parse(t, 2).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(ts.s[0][1], (0.8, 0.0)); // S12
        assert_eq!(ts.s[0][2], (0.9, 0.0)); // S21
        assert!(Touchstone::parse("# GHZ S RI R 50\n1 0 0\n", 2).is_err());
    }

    #[test]
    fn summary_reads_flat_and_nested_transformer_metrics() {
        let flat = serde_json::json!({"l_low_freq_nh": 0.5, "k_coupling": 0.1,
            "invariants": {"passive": true, "reciprocal": true}});
        let nested = serde_json::json!({"transformer": {"k_coupling": 0.2}});
        let a = EmRunSummary::from_payload(&flat, None, 10.0);
        assert_eq!(
            (a.l_eff_nh, a.k_coupling, a.passive),
            (Some(0.5), Some(0.1), Some(true))
        );
        assert_eq!(
            EmRunSummary::from_payload(&nested, None, 1.0).k_coupling,
            Some(0.2)
        );
    }
}
