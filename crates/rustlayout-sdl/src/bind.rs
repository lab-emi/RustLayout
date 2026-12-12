// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! PDK device binding: schematic devices -> RustLayout PCell kinds and parameters, plus the
//! **layout-bound LVS netlist**.
//!
//! Ideal schematic `R` / `C` elements have no physical device class, so LVS compares the
//! layout against the schematic *after PDK binding*: every connection and net name comes from
//! the source netlist; each `R` becomes its generated serpentine (series `rhigh` / ... segments
//! with exact `w` / `l`), each `C` its MIM (`cap_cmim` / ... with exact `w` / `l`), and every
//! bound value is checked against the schematic value within a relative tolerance. MOS and
//! other PDK devices are emitted verbatim.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use rustlayout_edit::GeneratedCell;
use rustlayout_tech::{canonical_pdk, spice_number};
use serde::Serialize;

use crate::netlist::{DevKind, Device, Netlist};

/// Binding options.
#[derive(Debug, Clone, Default)]
pub struct BindOptions {
    /// Resistor PCell kind (default: the PDK's high-R poly).
    pub res_kind: Option<String>,
    /// Default resistor width in um.
    pub res_w_um: Option<f64>,
    /// Per-reference-designator parameter overrides (e.g. `max_seg`, `w`, `dummies`).
    pub overrides: BTreeMap<String, BTreeMap<String, String>>,
    /// Relative value tolerance for bound R / C (default 2 %).
    pub tolerance: Option<f64>,
}

/// A device bound to a PCell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Binding {
    /// Schematic uid.
    pub uid: String,
    /// Reference designator.
    pub refdes: String,
    /// Device class.
    pub class: DevKind,
    /// PCell kind.
    pub kind: String,
    /// PCell parameters.
    pub params: BTreeMap<String, String>,
    /// Terminal -> net.
    pub conns: BTreeMap<String, String>,
}

fn fmt_num(v: f64) -> String {
    let s = format!("{v:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".into()
    } else {
        s.to_owned()
    }
}

fn um_of(v: &str) -> Result<String, String> {
    let m = spice_number(v).ok_or_else(|| format!("bad length '{v}'"))?;
    // Bare numbers >= 1e-3 are taken as um already (schematic convention `w=10`).
    let um = if v.chars().all(|c| c.is_ascii_digit() || c == '.') && m >= 1e-3 {
        m
    } else {
        m * 1e6
    };
    Ok(fmt_num(um))
}

/// PCell kinds of the PDK: `(nmos, pmos, res, mim)`.
fn pdk_kinds(
    pdk: &str,
) -> Result<(&'static str, &'static str, &'static str, &'static str), String> {
    match canonical_pdk(pdk) {
        Some("ihp-sg13g2") => Ok(("sg13_lv_nmos", "sg13_lv_pmos", "rhigh", "cap_cmim")),
        Some("sky130A") => Ok((
            "sky130_fd_pr__nfet_01v8",
            "sky130_fd_pr__pfet_01v8",
            "sky130_fd_pr__res_high_po",
            "sky130_fd_pr__cap_mim_m3_1",
        )),
        Some("gf180mcuD") => Ok(("nfet_03v3", "pfet_03v3", "ppolyf_u", "cap_mim_2f0fF")),
        _ => Err(format!("unknown PDK '{pdk}'")),
    }
}

/// Binds one device.
///
/// # Errors
/// Unsupported classes or malformed values.
pub fn bind(pdk: &str, d: &Device, o: &BindOptions) -> Result<Binding, String> {
    let (nk, pk, rk, ck) = pdk_kinds(pdk)?;
    let mut params = BTreeMap::new();
    let mut conns = BTreeMap::new();
    let kind = match d.kind {
        DevKind::Mos => {
            let m = d.model.to_ascii_lowercase();
            let kind = if rustlayout_pcell::kinds(pdk).iter().any(|k| *k == d.model) {
                d.model.clone()
            } else if m.contains("pmos") || m.contains("pfet") {
                pk.to_owned()
            } else {
                nk.to_owned()
            };
            let w = d
                .params
                .get("w")
                .ok_or_else(|| format!("{}: missing w", d.name))?;
            let l = d
                .params
                .get("l")
                .ok_or_else(|| format!("{}: missing l", d.name))?;
            params.insert("w".into(), um_of(w)?);
            params.insert("l".into(), um_of(l)?);
            let nf = d
                .params
                .get("nf")
                .or_else(|| d.params.get("ng"))
                .cloned()
                .unwrap_or_else(|| "1".into());
            params.insert("nf".into(), fmt_num(spice_number(&nf).unwrap_or(1.0)));
            let mm = d.params.get("m").cloned().unwrap_or_else(|| "1".into());
            params.insert("m".into(), fmt_num(spice_number(&mm).unwrap_or(1.0)));
            for (t, n) in ["D", "G", "S", "B"].iter().zip(&d.nodes) {
                conns.insert((*t).to_owned(), n.clone());
            }
            kind
        }
        DevKind::Res => {
            let r = d
                .params
                .get("r")
                .or_else(|| d.params.get("value"))
                .ok_or_else(|| format!("{}: missing resistance", d.name))?;
            let rv = spice_number(r).ok_or_else(|| format!("{}: bad resistance '{r}'", d.name))?;
            params.insert("r".into(), fmt_num(rv));
            let w = match d.params.get("w") {
                Some(w) => um_of(w)?,
                None => fmt_num(o.res_w_um.unwrap_or(0.5)),
            };
            params.insert("w".into(), w);
            conns.insert("PLUS".into(), d.nodes[0].clone());
            conns.insert("MINUS".into(), d.nodes[1].clone());
            o.res_kind.clone().unwrap_or_else(|| rk.to_owned())
        }
        DevKind::Cap => {
            let c = d
                .params
                .get("c")
                .or_else(|| d.params.get("value"))
                .ok_or_else(|| format!("{}: missing capacitance", d.name))?;
            let cv = spice_number(c).ok_or_else(|| format!("{}: bad capacitance '{c}'", d.name))?;
            params.insert("c".into(), fmt_num(cv * 1e15));
            conns.insert("PLUS".into(), d.nodes[0].clone());
            conns.insert("MINUS".into(), d.nodes[1].clone());
            ck.to_owned()
        }
        DevKind::Bjt => {
            for (k, v) in &d.params {
                params.insert(k.clone(), v.trim_end_matches('u').to_owned());
            }
            for (t, n) in ["C", "B", "E"].iter().zip(&d.nodes) {
                conns.insert((*t).to_owned(), n.clone());
            }
            d.model.clone()
        }
        DevKind::Diode | DevKind::Inst => {
            return Err(format!(
                "{}: no layout generator for '{}' ({:?})",
                d.name, d.model, d.kind
            ));
        }
    };
    if let Some(ov) = o.overrides.get(&d.name) {
        for (k, v) in ov {
            params.insert(k.clone(), v.clone());
        }
    }
    Ok(Binding {
        uid: d.uid.clone(),
        refdes: d.name.clone(),
        class: d.kind,
        kind,
        params,
        conns,
    })
}

/// A bound R / C value checked against the schematic.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ValueCheck {
    /// Reference designator (hierarchical).
    pub refdes: String,
    /// `r` (ohm) or `c` (fF).
    pub quantity: String,
    /// Schematic value.
    pub target: f64,
    /// Bound (generated) value.
    pub bound: f64,
    /// Relative error.
    pub rel_err: f64,
    /// Within tolerance.
    pub ok: bool,
}

fn param_line(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn spice_name(name: &str) -> String {
    if name.starts_with(['X', 'x']) {
        name.to_owned()
    } else {
        format!("X{name}")
    }
}

/// Layout-bound device lines of one device (plus its value check).
///
/// # Errors
/// Binding or generator failures.
pub fn bound_lines(
    pdk: &str,
    d: &Device,
    prefix: &str,
    o: &BindOptions,
) -> Result<(Vec<String>, Option<ValueCheck>), String> {
    let tol = o.tolerance.unwrap_or(0.02);
    match d.kind {
        DevKind::Mos | DevKind::Bjt | DevKind::Diode => {
            let name = if d.kind == DevKind::Mos {
                spice_name(&d.name)
            } else {
                d.name.clone()
            };
            Ok((
                vec![
                    format!(
                        "{name} {} {} {}",
                        d.nodes.join(" "),
                        d.model,
                        param_line(&d.params)
                    )
                    .trim_end()
                    .to_owned(),
                ],
                None,
            ))
        }
        DevKind::Inst => Ok((
            vec![format!(
                "{} {} {}",
                spice_name(&d.name),
                d.nodes.join(" "),
                d.model
            )],
            None,
        )),
        DevKind::Res | DevKind::Cap => {
            let b = bind(pdk, d, o)?;
            // Targets come from the source value, never from shape overrides.
            let src = bind(
                pdk,
                d,
                &BindOptions {
                    overrides: BTreeMap::new(),
                    ..o.clone()
                },
            )?;
            let g: GeneratedCell = rustlayout_pcell::generate(pdk, &b.kind, &b.params)
                .map_err(|e| format!("{}: {e}", d.name))?;
            let meta = g
                .cell
                .generator
                .as_ref()
                .ok_or_else(|| format!("{}: generator metadata missing", d.name))?;
            let p = &meta.params;
            let get = |k: &str| -> Result<String, String> {
                p.get(k)
                    .cloned()
                    .ok_or_else(|| format!("{}: generator param '{k}' missing", d.name))
            };
            let model = get("model")?;
            let hier = format!("{prefix}{}", d.name);
            if d.kind == DevKind::Res {
                let n: usize = get("segments")?.parse().map_err(|_| "bad segments")?;
                let seg_l = get("seg_l")?;
                let w = get("w")?;
                let mut lines = Vec::new();
                let base = spice_name(&d.name);
                for k in 0..n {
                    let a = if k == 0 {
                        d.nodes[0].clone()
                    } else {
                        format!("{}__n{k}", d.name)
                    };
                    let z = if k + 1 == n {
                        d.nodes[1].clone()
                    } else {
                        format!("{}__n{}", d.name, k + 1)
                    };
                    lines.push(format!("{base}__s{k} {a} {z} {model} w={w}u l={seg_l}u"));
                }
                let target = src
                    .params
                    .get("r")
                    .and_then(|r| r.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let bound: f64 = get("r")?.parse().unwrap_or(0.0);
                let rel = if target > 0.0 {
                    (bound - target).abs() / target
                } else {
                    1.0
                };
                Ok((
                    lines,
                    Some(ValueCheck {
                        refdes: hier,
                        quantity: "r".into(),
                        target,
                        bound,
                        rel_err: rel,
                        ok: rel <= tol,
                    }),
                ))
            } else {
                let w = get("w")?;
                let l = get("l")?;
                let target = src
                    .params
                    .get("c")
                    .and_then(|c| c.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let bound: f64 = get("c")?.parse().unwrap_or(0.0);
                let rel = if target > 0.0 {
                    (bound - target).abs() / target
                } else {
                    1.0
                };
                Ok((
                    vec![format!(
                        "{} {} {} {model} w={w}u l={l}u",
                        spice_name(&d.name),
                        d.nodes[0],
                        d.nodes[1]
                    )],
                    Some(ValueCheck {
                        refdes: hier,
                        quantity: "c".into(),
                        target,
                        bound,
                        rel_err: rel,
                        ok: rel <= tol,
                    }),
                ))
            }
        }
    }
}

/// Writes the hierarchical layout-bound LVS netlist of `nl` (all subcircuits) and returns it
/// with every R / C value check.
///
/// # Errors
/// Binding or generator failures.
pub fn bound_netlist(
    pdk: &str,
    nl: &Netlist,
    o: &BindOptions,
) -> Result<(String, Vec<ValueCheck>), String> {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "* RustLayout SDL layout-bound LVS netlist ({pdk}): source connectivity with PDK-bound\n* R/C devices (exact generated w/l); MOS/BJT lines verbatim."
    );
    let mut checks = Vec::new();
    for name in &nl.order {
        let sub = &nl.subckts[name];
        let _ = writeln!(s, ".subckt {} {}", sub.name, sub.ports.join(" "));
        for d in &sub.devices {
            let prefix = if nl.order.len() > 1 {
                format!("{}/", sub.name)
            } else {
                String::new()
            };
            let (lines, chk) = bound_lines(pdk, d, &prefix, o)?;
            for l in lines {
                let _ = writeln!(s, "{l}");
            }
            checks.extend(chk);
        }
        let _ = writeln!(s, ".ends {}", sub.name);
    }
    Ok((s, checks))
}
