// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Tier 2 signoff runner: real `rustdrc`, `rustlvs`, and `rustrcx` invoked as subprocesses
//! (never linked in-process), with their JSON reports and SPICE netlists ingested.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustlayout_core::{LayoutOverlay, OverlayLimits};
use serde::Serialize;
use serde_json::Value;

/// Located external tool binaries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ToolPaths {
    /// `rustdrc`.
    pub rustdrc: Option<PathBuf>,
    /// `rustlvs`.
    pub rustlvs: Option<PathBuf>,
    /// `rustrcx`.
    pub rustrcx: Option<PathBuf>,
}

fn exe_name(bin: &str) -> String {
    if cfg!(windows) {
        format!("{bin}.exe")
    } else {
        bin.to_owned()
    }
}

fn find_tool(env: &str, module: &str, bin: &str, hints: &[PathBuf]) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(env).map(PathBuf::from) {
        if p.is_file() {
            return Some(p);
        }
    }
    let exe = exe_name(bin);
    for hint in hints {
        for dir in hint.ancestors() {
            let cand = dir
                .join(".work")
                .join("target")
                .join(module)
                .join("release")
                .join(&exe);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(&exe))
        .find(|p| p.is_file())
}

impl ToolPaths {
    /// Discovers the tools: `$RUSTLAYOUT_RUSTDRC` / `$RUSTLAYOUT_RUSTLVS` /
    /// `$RUSTLAYOUT_RUSTRCX`, then `<ancestor>/.work/target/<Module>/release/<bin>` above
    /// `hint`, the working directory, and the running executable, then `$PATH`.
    #[must_use]
    pub fn discover(hint: Option<&Path>) -> Self {
        let mut hints: Vec<PathBuf> = Vec::new();
        if let Some(h) = hint {
            hints.push(h.to_path_buf());
        }
        if let Ok(cwd) = std::env::current_dir() {
            hints.push(cwd);
        }
        if let Ok(exe) = std::env::current_exe() {
            hints.push(exe);
        }
        Self {
            rustdrc: find_tool("RUSTLAYOUT_RUSTDRC", "RustDRC", "rustdrc", &hints),
            rustlvs: find_tool("RUSTLAYOUT_RUSTLVS", "RustLVS", "rustlvs", &hints),
            rustrcx: find_tool("RUSTLAYOUT_RUSTRCX", "RustRCX", "rustrcx", &hints),
        }
    }
}

fn run_json(cmd: &mut Command, what: &str) -> Result<Value, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("cannot run {what}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let start = stdout.find('{').ok_or_else(|| {
        format!(
            "{what} produced no JSON (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        )
    })?;
    serde_json::from_str(&stdout[start..]).map_err(|e| format!("{what} JSON: {e}"))
}

fn tool<'a>(p: &'a Option<PathBuf>, name: &str) -> Result<&'a Path, String> {
    p.as_deref().ok_or_else(|| {
        format!(
            "{name} binary not found (set RUSTLAYOUT_{} or build .work/target/...)",
            name.to_ascii_uppercase()
        )
    })
}

/// One DRC violation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DrcViolation {
    /// Rule id.
    pub rule_id: String,
    /// Cell.
    pub cell: String,
    /// Bounding box (DBU).
    pub bbox_dbu: [i64; 4],
}

/// `rustdrc check` result.
#[derive(Debug, Clone, Serialize)]
pub struct DrcReport {
    /// Whether the run completed without violations.
    pub clean: bool,
    /// Total violations.
    pub total: u64,
    /// Per-rule counts.
    pub rule_counts: BTreeMap<String, u64>,
    /// Violations (as reported).
    pub violations: Vec<DrcViolation>,
    /// Overlay markers, when requested.
    #[serde(skip)]
    pub overlay: Option<LayoutOverlay>,
}

/// Runs `rustdrc check --suite main` on `gds`.
///
/// # Errors
/// Missing binary, failed run, or unparsable report.
pub fn run_drc(
    tools: &ToolPaths,
    gds: &Path,
    pdk: &str,
    top: Option<&str>,
    overlay: Option<&Path>,
) -> Result<DrcReport, String> {
    let bin = tool(&tools.rustdrc, "rustdrc")?;
    let mut cmd = Command::new(bin);
    cmd.arg("check")
        .arg("--gds")
        .arg(gds)
        .arg("--pdk")
        .arg(pdk)
        .args(["--suite", "main", "--format", "json", "-q"]);
    if let Some(t) = top {
        cmd.arg("--top").arg(t);
    }
    if let Some(o) = overlay {
        cmd.arg("--out-overlay").arg(o);
    }
    let v = run_json(&mut cmd, "rustdrc")?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        return Err(format!("rustdrc: {err}"));
    }
    let total = v
        .get("total_violations")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("rustdrc report lacks total_violations: {v}"))?;
    let rule_counts = v
        .get("rule_counts")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, c)| c.as_u64().map(|c| (k.clone(), c)))
                .collect()
        })
        .unwrap_or_default();
    let violations = v
        .get("violations")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|x| DrcViolation {
                    rule_id: x
                        .get("rule_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    cell: x
                        .get("cell")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    bbox_dbu: x
                        .get("bbox_dbu")
                        .and_then(|b| serde_json::from_value(b.clone()).ok())
                        .unwrap_or([0; 4]),
                })
                .collect()
        })
        .unwrap_or_default();
    let overlay = match overlay {
        Some(o) if o.exists() => Some(
            LayoutOverlay::load(o, &OverlayLimits::default())
                .map_err(|e| format!("rustdrc overlay: {e}"))?,
        ),
        _ => None,
    };
    Ok(DrcReport {
        clean: total == 0,
        total,
        rule_counts,
        violations,
        overlay,
    })
}

/// `rustlvs compare` result.
#[derive(Debug, Clone, Serialize)]
pub struct LvsReport {
    /// `pass` / `fail` / `unverified`.
    pub verdict: String,
    /// Whether the comparison matched.
    pub matched: bool,
    /// Layout device count.
    pub devices_layout: u64,
    /// Schematic device count.
    pub devices_schematic: u64,
    /// Layout net count.
    pub nets_layout: u64,
    /// Schematic net count.
    pub nets_schematic: u64,
    /// Mismatch messages.
    pub mismatches: Vec<String>,
}

/// Runs `rustlvs compare` of `gds` against a SPICE/CDL `schematic`.
///
/// # Errors
/// Missing binary, failed run, or unparsable report.
pub fn run_lvs(
    tools: &ToolPaths,
    gds: &Path,
    schematic: &Path,
    pdk: &str,
    top: Option<&str>,
    overlay: Option<&Path>,
) -> Result<LvsReport, String> {
    run_lvs_with(
        tools,
        gds,
        schematic,
        pdk,
        &LvsOptions {
            top,
            overlay,
            ..LvsOptions::default()
        },
    )
}

/// `rustlvs compare` options.
#[derive(Debug, Clone, Default)]
pub struct LvsOptions<'a> {
    /// Layout and schematic top cell.
    pub top: Option<&'a str>,
    /// Schematic top cell when it differs from the layout top.
    pub schematic_top: Option<&'a str>,
    /// Overlay output path.
    pub overlay: Option<&'a Path>,
    /// Flatten both sides before comparison (`--flat`).
    pub flat: bool,
}

/// Runs `rustlvs compare` with explicit options.
///
/// # Errors
/// Missing tool, tool failure, or malformed output.
pub fn run_lvs_with(
    tools: &ToolPaths,
    gds: &Path,
    schematic: &Path,
    pdk: &str,
    opts: &LvsOptions<'_>,
) -> Result<LvsReport, String> {
    let bin = tool(&tools.rustlvs, "rustlvs")?;
    let mut cmd = Command::new(bin);
    cmd.arg("compare")
        .arg("--layout")
        .arg(gds)
        .arg("--schematic")
        .arg(schematic)
        .arg("--pdk")
        .arg(pdk)
        .args(["--format", "json", "-q"]);
    if let Some(t) = opts.top {
        cmd.arg("--layout-top")
            .arg(t)
            .arg("--schematic-top")
            .arg(opts.schematic_top.unwrap_or(t));
    }
    if opts.flat {
        cmd.arg("--flat");
    }
    if let Some(o) = opts.overlay {
        cmd.arg("--out-overlay").arg(o);
    }
    let v = run_json(&mut cmd, "rustlvs")?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        return Err(format!("rustlvs: {err}"));
    }
    let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let verdict = v
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("unverified")
        .to_owned();
    let mismatches = v
        .get("mismatches")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|m| {
                    m.get("message")
                        .and_then(Value::as_str)
                        .map_or_else(|| m.to_string(), str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(LvsReport {
        matched: verdict == "pass" && v.get("ok").and_then(Value::as_bool) == Some(true),
        verdict,
        devices_layout: n("devices_layout"),
        devices_schematic: n("devices_schematic"),
        nets_layout: n("nets_layout"),
        nets_schematic: n("nets_schematic"),
        mismatches,
    })
}

/// One extracted device line of a SPICE netlist.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpiceDevice {
    /// Instance name.
    pub name: String,
    /// Connected nodes.
    pub nodes: Vec<String>,
    /// Model name.
    pub model: String,
    /// Parameters in SI units (`w=1u` -> `1e-6`).
    pub params: BTreeMap<String, f64>,
}

/// Parses an engineering-notation SPICE number (`1.5u`, `10f`, `2meg`).
#[must_use]
pub fn spice_number(s: &str) -> Option<f64> {
    let t = s.trim().to_ascii_lowercase();
    let split = t
        .char_indices()
        .find(|&(i, c)| {
            !(c.is_ascii_digit()
                || c == '.'
                || c == '+'
                || c == '-'
                || (c == 'e'
                    && t[i + 1..]
                        .chars()
                        .next()
                        .is_some_and(|n| n.is_ascii_digit() || n == '-' || n == '+')))
        })
        .map_or(t.len(), |(i, _)| i);
    let (num, suffix) = t.split_at(split);
    let v: f64 = num.parse().ok()?;
    let scale = if suffix.starts_with("meg") {
        1e6
    } else {
        match suffix.chars().next() {
            None => 1.0,
            Some('t') => 1e12,
            Some('g') => 1e9,
            Some('k') => 1e3,
            Some('m') => 1e-3,
            Some('u') => 1e-6,
            Some('n') => 1e-9,
            Some('p') => 1e-12,
            Some('f') => 1e-15,
            Some('a') => 1e-18,
            Some(_) => 1.0,
        }
    };
    Some(v * scale)
}

/// Extracted SPICE netlist summary.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SpiceNetlist {
    /// `.subckt` name.
    pub subckt: String,
    /// `.subckt` port order.
    pub ports: Vec<String>,
    /// Device (`X`/`M`/`Q`/`R`/`C` with a model) lines.
    pub devices: Vec<SpiceDevice>,
    /// Parasitic resistor count.
    pub parasitic_r: usize,
    /// Parasitic capacitor count.
    pub parasitic_c: usize,
}

/// Parses the extracted SPICE written by `rustrcx extract-gds --out-spice`.
#[must_use]
pub fn parse_extracted_spice(text: &str) -> SpiceNetlist {
    let mut out = SpiceNetlist::default();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('*') {
            continue;
        }
        let toks: Vec<&str> = l.split_whitespace().collect();
        let head = toks[0].to_ascii_lowercase();
        if head == ".subckt" && out.subckt.is_empty() {
            out.subckt = toks.get(1).copied().unwrap_or_default().to_owned();
            out.ports = toks.iter().skip(2).map(|s| (*s).to_owned()).collect();
            continue;
        }
        if head.starts_with('.') {
            continue;
        }
        if head.starts_with("rp") {
            out.parasitic_r += 1;
            continue;
        }
        if head.starts_with("cp") {
            out.parasitic_c += 1;
            continue;
        }
        let first = head.chars().next().unwrap_or(' ');
        if !matches!(first, 'x' | 'm' | 'q' | 'r' | 'c' | 'd') {
            continue;
        }
        let pos_param = toks.iter().position(|t| t.contains('='));
        let positional = &toks[1..pos_param.unwrap_or(toks.len())];
        if positional.is_empty() {
            continue;
        }
        let (nodes, model) = positional.split_at(positional.len() - 1);
        let params = toks[pos_param.unwrap_or(toks.len())..]
            .iter()
            .filter_map(|kv| {
                let (k, v) = kv.split_once('=')?;
                Some((k.to_ascii_lowercase(), spice_number(v)?))
            })
            .collect();
        out.devices.push(SpiceDevice {
            name: toks[0].to_owned(),
            nodes: nodes.iter().map(|s| (*s).to_owned()).collect(),
            model: model[0].to_owned(),
            params,
        });
    }
    out
}

/// Net name of an extracted node (`PLUS_3` -> `PLUS`).
#[must_use]
pub fn node_net(node: &str) -> &str {
    match node.rsplit_once('_') {
        Some((head, tail)) if !head.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => node,
    }
}

/// Total extracted coupling capacitance (fF) between nets `a` and `b` in a RustRCX SPICE
/// netlist (sums every `Cp` element whose two nodes belong to the two nets).
#[must_use]
pub fn coupling_ff(spice: &str, a: &str, b: &str) -> f64 {
    let mut tot = 0.0;
    for line in spice.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.len() < 4 || !t[0].to_ascii_lowercase().starts_with("cp") {
            continue;
        }
        let (na, nb) = (node_net(t[1]), node_net(t[2]));
        if (na == a && nb == b) || (na == b && nb == a) {
            tot += spice_number(t[3]).unwrap_or(0.0) * 1e15;
        }
    }
    tot
}

/// `rustrcx extract-gds` result.
#[derive(Debug, Clone, Serialize)]
pub struct PexReport {
    /// `ok` on success.
    pub status: String,
    /// JSON summary counters (`mosfets`, `nmos`, `pmos`, `mim_caps`, ...).
    pub counts: BTreeMap<String, f64>,
    /// Parsed SPICE netlist (when `out_spice` was given).
    pub netlist: Option<SpiceNetlist>,
}

impl PexReport {
    /// Integer counter.
    #[must_use]
    pub fn count(&self, key: &str) -> u64 {
        self.counts.get(key).copied().unwrap_or(0.0).max(0.0) as u64
    }
}

/// PEX invocation options.
#[derive(Debug, Clone, Default)]
pub struct PexOptions<'a> {
    /// Top cell.
    pub cell: Option<&'a str>,
    /// Canonical external port order (`--strict-ports --expected-ports`).
    pub expected_ports: Option<&'a [String]>,
    /// `--mode` (`devices`, `rcc`, ...).
    pub mode: Option<&'a str>,
    /// SPICE output.
    pub out_spice: Option<&'a Path>,
    /// SPEF output.
    pub out_spef: Option<&'a Path>,
}

/// Runs `rustrcx extract-gds`.
///
/// # Errors
/// Missing binary, failed run, or unparsable report.
pub fn run_pex(
    tools: &ToolPaths,
    gds: &Path,
    pdk: &str,
    opts: &PexOptions<'_>,
) -> Result<PexReport, String> {
    let bin = tool(&tools.rustrcx, "rustrcx")?;
    let mut cmd = Command::new(bin);
    cmd.arg("extract-gds")
        .arg(gds)
        .arg("--pdk")
        .arg(pdk)
        .args(["--json", "-q"]);
    if let Some(c) = opts.cell {
        cmd.arg("--cell").arg(c);
    }
    if let Some(m) = opts.mode {
        cmd.arg("--mode").arg(m);
    }
    if let Some(p) = opts.expected_ports {
        cmd.arg("--strict-ports")
            .arg("--expected-ports")
            .arg(p.join(","));
    }
    if let Some(s) = opts.out_spice {
        cmd.arg("--out-spice").arg(s);
    }
    if let Some(s) = opts.out_spef {
        cmd.arg("--out-spef").arg(s);
    }
    let v = run_json(&mut cmd, "rustrcx")?;
    let status = v
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("error")
        .to_owned();
    if status != "ok" {
        return Err(format!("rustrcx: {v}"));
    }
    let counts = v
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, x)| x.as_f64().map(|f| (k.clone(), f)))
                .collect()
        })
        .unwrap_or_default();
    let netlist = match opts.out_spice {
        Some(p) => Some(parse_extracted_spice(
            &std::fs::read_to_string(p).map_err(|e| format!("read {}: {e}", p.display()))?,
        )),
        None => None,
    };
    Ok(PexReport {
        status,
        counts,
        netlist,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spice_numbers() {
        let close = |a: Option<f64>, b: f64| a.is_some_and(|a| (a - b).abs() <= b.abs() * 1e-9);
        assert!(close(spice_number("1.5u"), 1.5e-6));
        assert!(close(spice_number("10f"), 1e-14));
        assert!(close(spice_number("2meg"), 2e6));
        assert!(close(spice_number("36k"), 36e3));
        assert!(close(spice_number("1e-6"), 1e-6));
    }

    #[test]
    fn parses_device_lines() {
        let n = parse_extracted_spice(
            ".subckt nm1 D G S B\nXM0 S G D B sg13_lv_nmos w=1.000000u l=0.130000u nf=1 m=1\n\
             Rp0 a b 1\nCp0 a VSS 1f\n.ends nm1\n",
        );
        assert_eq!(n.ports, vec!["D", "G", "S", "B"]);
        assert_eq!(n.devices.len(), 1);
        assert_eq!(n.devices[0].model, "sg13_lv_nmos");
        assert_eq!(n.devices[0].nodes, vec!["S", "G", "D", "B"]);
        assert_eq!((n.parasitic_r, n.parasitic_c), (1, 1));
    }
}
