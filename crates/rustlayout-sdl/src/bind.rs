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
//!
//! RF devices (IHP SG13G2): the HBTs `npn13G2` / `npn13G2l` / `npn13G2v` (`C B E [BN]`), the
//! RF MIM `cap_rfcmim` (`PLUS MINUS [BN]`, exact `w` / `l`), the MOS varactor
//! `sg13_hv_svaricap` (`G1 W G2 [BN]`, `w` / `l` / `Nx` / `Ny` / `m`), and the RF primitives
//! of class [`DevKind::Rf`] (inductors, transformers, transmission lines, couplers, dividers,
//! pads, ground shields) whose signal pins follow
//! [`rf_signal_pins`] with one trailing ground node.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use rustlayout_edit::GeneratedCell;
use rustlayout_tech::{canonical_pdk, spice_number};
use serde::Serialize;

use crate::netlist::{DevKind, Device, Netlist, is_ground_pin, rf_signal_pins};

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

/// Error code of a device model the layout flow does not generate: an unknown model, or a
/// recognized PDK device without a PCell yet. Binding fails closed with it and the exact model
/// name rather than substituting another device (e.g. a thin-oxide MOS for `sg13_hv_nmos`).
pub const UNSUPPORTED_DEVICE: &str = "RLAYOUT_UNSUPPORTED_DEVICE";

fn unsupported(d: &Device, why: &str) -> String {
    format!(
        "{UNSUPPORTED_DEVICE}: {} ({} {:?}: {why})",
        d.model, d.name, d.kind
    )
}

/// Explicit, case-insensitive PDK model dispatch of one device class: `Some(Ok(kind))` binds
/// to a PCell kind, `Some(Err(reason))` is a recognized device without a generator, `None`
/// an unknown model. The generic `nmos` / `pmos` / `res_poly` / `cap_mim` aliases resolve to
/// the PDK's default (thin-oxide / high-R / MIM) devices.
fn dispatch(pdk: &str, class: DevKind, model: &str) -> Option<Result<&'static str, &'static str>> {
    let m = model.to_ascii_lowercase();
    let kind = match (canonical_pdk(pdk)?, class, m.as_str()) {
        ("ihp-sg13g2", DevKind::Mos, "sg13_lv_nmos" | "nmos") => "sg13_lv_nmos",
        ("ihp-sg13g2", DevKind::Mos, "sg13_hv_nmos") => "sg13_hv_nmos",
        ("ihp-sg13g2", DevKind::Mos, "sg13_lv_pmos" | "pmos") => "sg13_lv_pmos",
        ("ihp-sg13g2", DevKind::Mos, "sg13_hv_pmos") => "sg13_hv_pmos",
        ("ihp-sg13g2", DevKind::Res, "rhigh" | "res_poly") => "rhigh",
        ("ihp-sg13g2", DevKind::Res, "rppd") => "rppd",
        ("ihp-sg13g2", DevKind::Res, "rsil") => "rsil",
        ("ihp-sg13g2", DevKind::Cap, "cap_cmim" | "cmim" | "cap_mim") => "cap_cmim",
        ("ihp-sg13g2", DevKind::Cap, "cap_rfcmim" | "rfcmim") => "cap_rfcmim",
        ("ihp-sg13g2", DevKind::Cap, "sg13_hv_svaricap" | "svaricap") => "sg13_hv_svaricap",
        ("ihp-sg13g2", DevKind::Bjt, "npn13g2") => "npn13G2",
        ("ihp-sg13g2", DevKind::Bjt, "npn13g2l") => "npn13G2l",
        ("ihp-sg13g2", DevKind::Bjt, "npn13g2v") => "npn13G2v",
        ("ihp-sg13g2", DevKind::Rf, "inductor2" | "ind2") => "inductor2",
        ("ihp-sg13g2", DevKind::Rf, "inductor3" | "ind3") => "inductor3",
        ("ihp-sg13g2", DevKind::Rf, "xfmr_planar") => "xfmr_planar",
        ("ihp-sg13g2", DevKind::Rf, "xfmr_stacked") => "xfmr_stacked",
        ("ihp-sg13g2", DevKind::Rf, "cpw") => "cpw",
        ("ihp-sg13g2", DevKind::Rf, "gcpw") => "gcpw",
        ("ihp-sg13g2", DevKind::Rf, "msline") => "msline",
        ("ihp-sg13g2", DevKind::Rf, "coupler_90") => "coupler_90",
        ("ihp-sg13g2", DevKind::Rf, "wilkinson") => "wilkinson",
        ("ihp-sg13g2", DevKind::Rf, "pad_gsg") => "pad_gsg",
        ("ihp-sg13g2", DevKind::Rf, "bondpad") => "bondpad",
        ("ihp-sg13g2", DevKind::Rf, "pgs") => "pgs",
        ("sky130A", DevKind::Mos, "sky130_fd_pr__nfet_01v8" | "nmos") => "sky130_fd_pr__nfet_01v8",
        ("sky130A", DevKind::Mos, "sky130_fd_pr__pfet_01v8" | "pmos") => "sky130_fd_pr__pfet_01v8",
        ("sky130A", DevKind::Res, "sky130_fd_pr__res_high_po" | "res_high_po" | "res_poly") => {
            "sky130_fd_pr__res_high_po"
        }
        ("sky130A", DevKind::Cap, "sky130_fd_pr__cap_mim_m3_1" | "cap_mim") => {
            "sky130_fd_pr__cap_mim_m3_1"
        }
        ("gf180mcuD", DevKind::Mos, "nfet_03v3" | "nmos") => "nfet_03v3",
        ("gf180mcuD", DevKind::Mos, "pfet_03v3" | "pmos") => "pfet_03v3",
        ("gf180mcuD", DevKind::Res, "ppolyf_u" | "res_poly") => "ppolyf_u",
        ("gf180mcuD", DevKind::Cap, "cap_mim_2f0ff" | "cap_mim") => "cap_mim_2f0fF",
        _ => return None,
    };
    Some(Ok(kind))
}

/// The PCell kind of an explicitly modelled device, failing closed on anything else.
fn kind_of(pdk: &str, d: &Device) -> Result<String, String> {
    match dispatch(pdk, d.kind, &d.model) {
        Some(Ok(kind)) => Ok(kind.to_owned()),
        Some(Err(why)) => Err(unsupported(d, why)),
        None => Err(unsupported(
            d,
            &format!("unknown {} model", canonical_pdk(pdk).unwrap_or(pdk)),
        )),
    }
}

/// Terminal names of the PCell `kind` generated with `params`.
fn pcell_terminals(
    pdk: &str,
    d: &Device,
    kind: &str,
    params: &BTreeMap<String, String>,
) -> Result<Vec<String>, String> {
    let g =
        rustlayout_pcell::generate(pdk, kind, params).map_err(|e| format!("{}: {e}", d.name))?;
    Ok(g.cell.terminals.into_iter().map(|t| t.name).collect())
}

/// Integer-valued SPICE parameter (`Nx=2`, `m=1`) with a default.
fn int_param(d: &Device, keys: &[&str], default: i64) -> Result<String, String> {
    let Some(v) = keys.iter().find_map(|k| d.params.get(*k)) else {
        return Ok(default.to_string());
    };
    spice_number(v)
        .filter(|x| x.fract() == 0.0 && *x >= 1.0)
        .map(fmt_num)
        .ok_or_else(|| format!("{}: bad integer '{}={v}'", d.name, keys[0]))
}

/// `sg13_hv_svaricap`: exact `w` / `l`, `Nx` finger pairs per row, `Ny` rows, `m` copies;
/// nodes `G1 W G2 [BN]` (the CDL form omits the substrate).
fn bind_varactor(
    d: &Device,
    params: &mut BTreeMap<String, String>,
    conns: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    for k in ["w", "l"] {
        let v = d
            .params
            .get(k)
            .ok_or_else(|| format!("{}: missing {k}", d.name))?;
        params.insert(k.into(), um_of(v)?);
    }
    params.insert("nx".into(), int_param(d, &["nx"], 1)?);
    params.insert("ny".into(), int_param(d, &["ny"], 1)?);
    params.insert("m".into(), int_param(d, &["m"], 1)?);
    if !(3..=4).contains(&d.nodes.len()) {
        return Err(format!(
            "{}: sg13_hv_svaricap connects G1 W G2 [BN], got {} nodes",
            d.name,
            d.nodes.len()
        ));
    }
    for (t, n) in ["G1", "W", "G2", "BN"].iter().zip(&d.nodes) {
        conns.insert((*t).to_owned(), n.clone());
    }
    Ok(())
}

/// PCell parameters of an RF primitive: schematic values verbatim (the generator reads SI
/// suffixes and bare um), with the IHP symbol conventions translated: inductor `nr_r` (turns)
/// and `d` (inner diameter), bondpad `shape` (0 square, 1 octagon) and numeric `padtype` (0
/// only; `rf` / `dc` pass through).
fn rf_params(d: &Device, kind: &str) -> Result<BTreeMap<String, String>, String> {
    let mut p = d.params.clone();
    if let Some(m) = p.remove("m") {
        if spice_number(&m).is_none_or(|v| (v - 1.0).abs() > 1e-9) {
            return Err(unsupported(
                d,
                &format!("m = {m} (RF primitive arrays are not generated; place m devices)"),
            ));
        }
    }
    match kind {
        "inductor2" | "inductor3" => {
            if let Some(n) = p.remove("nr_r") {
                p.entry("turns".into()).or_insert(n);
            }
            if let Some(di) = p.remove("d") {
                if p.contains_key("d_in") || p.contains_key("d_out") {
                    return Err(format!(
                        "{}: give one of d (inner diameter), d_in, d_out",
                        d.name
                    ));
                }
                p.insert("d_in".into(), di);
            }
        }
        "bondpad" => {
            if let Some(sh) = p.remove("shape") {
                let s = match sh.trim() {
                    "0" => "square".to_owned(),
                    "1" => "oct".to_owned(),
                    "2" => return Err(unsupported(d, "circular bondpad (shape = 2)")),
                    other => other.to_owned(),
                };
                p.insert("shape".into(), s);
            }
            // IHP numeric `padtype`: only 0 is generated; `rf` / `dc` name the PCell styles.
            for k in ["padtype", "pad_type"] {
                if let Some(t) = p.remove(k) {
                    match spice_number(&t) {
                        None => {
                            p.insert("padtype".into(), t);
                        }
                        Some(v) if v != 0.0 => {
                            return Err(unsupported(d, &format!("{k} = {t}")));
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        _ => {}
    }
    Ok(p)
}

/// Pin map of an RF primitive: its signal terminals in SPICE order, then one node for all of
/// its ground / substrate terminals; the node count must match the generated layout exactly.
fn rf_conns(d: &Device, kind: &str, terms: &[String]) -> Result<BTreeMap<String, String>, String> {
    let order = rf_signal_pins(kind);
    if let Some(t) = terms
        .iter()
        .find(|t| !is_ground_pin(t) && !order.contains(&t.as_str()))
    {
        return Err(format!(
            "{}: {kind} terminal '{t}' has no SPICE node",
            d.name
        ));
    }
    let sig: Vec<&str> = order
        .iter()
        .copied()
        .filter(|o| terms.iter().any(|t| t == o))
        .collect();
    let grounds: Vec<&String> = terms.iter().filter(|t| is_ground_pin(t)).collect();
    let need = sig.len() + usize::from(!grounds.is_empty());
    if d.nodes.len() != need {
        let mut pins: Vec<&str> = sig.clone();
        if !grounds.is_empty() {
            pins.push("GND");
        }
        return Err(format!(
            "{}: {kind} connects {need} nodes ({}), got {}",
            d.name,
            pins.join(" "),
            d.nodes.len()
        ));
    }
    let mut conns: BTreeMap<String, String> = sig
        .iter()
        .zip(&d.nodes)
        .map(|(t, n)| ((*t).to_owned(), n.clone()))
        .collect();
    if let Some(gnd) = d.nodes.get(sig.len()) {
        for g in grounds {
            conns.insert(g.clone(), gnd.clone());
        }
    }
    Ok(conns)
}

/// MIM capacitance density (aF/um^2) of a PDK.
fn mim_density(pdk: &str) -> Option<f64> {
    rustlayout_pcell::recipe(pdk)
        .ok()?
        .t
        .stack
        .devices
        .mim_cap
        .as_ref()
        .map(|m| m.3)
        .filter(|d| *d > 0.0)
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
    let (_, _, rk, ck) = pdk_kinds(pdk)?;
    let mut params = BTreeMap::new();
    let mut conns = BTreeMap::new();
    let kind = match d.kind {
        DevKind::Mos => {
            // Explicit dispatch only: never fall back from an unknown (e.g. thick-oxide) model
            // to the PDK's default thin-oxide device.
            let kind = kind_of(pdk, d)?;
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
            // An ideal schematic resistor takes the configured (default high-R) kind; an
            // explicit PDK model binds to exactly that device.
            if d.model.is_empty() {
                o.res_kind.clone().unwrap_or_else(|| rk.to_owned())
            } else {
                kind_of(pdk, d)?
            }
        }
        DevKind::Cap => {
            // Explicit models dispatch first so unsupported devices fail closed before any
            // parameter is read.
            let kind = if d.model.is_empty() {
                ck.to_owned()
            } else {
                kind_of(pdk, d)?
            };
            if kind == "sg13_hv_svaricap" {
                bind_varactor(d, &mut params, &mut conns)?;
                return finish(d, kind, params, conns, o);
            }
            let rf_mim = kind == "cap_rfcmim";
            let mult = match d.params.get("m") {
                Some(m) => spice_number(m)
                    .filter(|v| *v > 0.0)
                    .ok_or_else(|| format!("{}: bad multiplier m='{m}'", d.name))?,
                None => 1.0,
            };
            if (mult - 1.0).abs() > 1e-9 {
                return Err(unsupported(
                    d,
                    &format!(
                        "m = {mult} (MIM multiplier arrays are not generated; place m devices)"
                    ),
                ));
            }
            match (
                d.params.get("c").or_else(|| d.params.get("value")),
                d.params.get("w"),
                d.params.get("l"),
            ) {
                (_, Some(w), Some(l)) => {
                    // Exact plate size from the schematic (`w` / `l`, PDK MIM convention); the
                    // nominal value for the bound-value check comes from the PCell density.
                    let (wu, lu) = (um_of(w)?, um_of(l)?);
                    let (wv, lv): (f64, f64) = (
                        wu.parse().map_err(|_| format!("{}: bad w '{w}'", d.name))?,
                        lu.parse().map_err(|_| format!("{}: bad l '{l}'", d.name))?,
                    );
                    let density = mim_density(pdk)
                        .ok_or_else(|| format!("{}: {pdk} has no MIM density", d.name))?;
                    params.insert("w".into(), wu);
                    params.insert("l".into(), lu);
                    params.insert("c".into(), fmt_num(density * wv * lv / 1000.0));
                }
                (Some(_), _, _) if rf_mim => {
                    return Err(format!(
                        "{}: cap_rfcmim binds from its plate `w` and `l` only",
                        d.name
                    ));
                }
                (Some(c), _, _) => {
                    let cv = spice_number(c)
                        .ok_or_else(|| format!("{}: bad capacitance '{c}'", d.name))?;
                    params.insert("c".into(), fmt_num(cv * 1e15));
                }
                _ => {
                    return Err(format!(
                        "{}: missing capacitance (`c`, or MIM `w` and `l`)",
                        d.name
                    ));
                }
            }
            conns.insert("PLUS".into(), d.nodes[0].clone());
            conns.insert("MINUS".into(), d.nodes[1].clone());
            if rf_mim {
                // `cap_rfcmim PLUS MINUS bn`: the substrate node lands on the guard ring.
                match d.nodes.get(2..) {
                    Some([bn]) => {
                        conns.insert("BN".into(), bn.clone());
                    }
                    Some([]) | None => {}
                    Some(_) => {
                        return Err(format!("{}: cap_rfcmim connects PLUS MINUS [BN]", d.name));
                    }
                }
            }
            kind
        }
        DevKind::Bjt => {
            let kind = kind_of(pdk, d)?;
            for (k, v) in &d.params {
                params.insert(k.clone(), v.trim_end_matches('u').to_owned());
            }
            for (t, n) in ["C", "B", "E"].iter().zip(&d.nodes) {
                conns.insert((*t).to_owned(), n.clone());
            }
            // `C B E bn [t]`: the substrate node binds only to a drawn `BN` ring (RF HBTs);
            // the thermal node has no layout terminal.
            if let Some(bn) = d.nodes.get(3) {
                let mut full = params.clone();
                if let Some(ov) = o.overrides.get(&d.name) {
                    full.extend(ov.clone());
                }
                if pcell_terminals(pdk, d, &kind, &full)?
                    .iter()
                    .any(|t| t == "BN")
                {
                    conns.insert("BN".into(), bn.clone());
                }
            }
            kind
        }
        DevKind::Rf => {
            let kind = kind_of(pdk, d)?;
            params = rf_params(d, &kind)?;
            let mut full = params.clone();
            if let Some(ov) = o.overrides.get(&d.name) {
                full.extend(ov.clone());
            }
            conns = rf_conns(d, &kind, &pcell_terminals(pdk, d, &kind, &full)?)?;
            kind
        }
        DevKind::Diode | DevKind::Inst => {
            return Err(format!(
                "{}: no layout generator for '{}' ({:?})",
                d.name, d.model, d.kind
            ));
        }
    };
    finish(d, kind, params, conns, o)
}

/// Applies per-device overrides and assembles the binding.
#[allow(clippy::unnecessary_wraps)]
fn finish(
    d: &Device,
    kind: String,
    mut params: BTreeMap<String, String>,
    conns: BTreeMap<String, String>,
    o: &BindOptions,
) -> Result<Binding, String> {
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
    // Varactors are MOS-like devices: emitted verbatim (RustRCX extracts `G1 W G2 BN` with
    // `w` / `l` / `Nx`), never through the MIM value check.
    let varactor = d.kind == DevKind::Cap && kind_of(pdk, d).is_ok_and(|k| k == "sg13_hv_svaricap");
    match d.kind {
        DevKind::Mos | DevKind::Bjt | DevKind::Diode | DevKind::Rf => {
            let name = if matches!(d.kind, DevKind::Mos | DevKind::Rf) {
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
        DevKind::Cap if varactor => {
            bind(pdk, d, o)?;
            Ok((
                vec![
                    format!(
                        "{} {} {} {}",
                        spice_name(&d.name),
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
            // The device class RustRCX extracts for the generated layout (`cap_rfcmim` plates
            // extract as `cap_cmim` with the same exact `w` / `l`).
            let model = p
                .get("lvs_model")
                .cloned()
                .map_or_else(|| get("model"), Ok)?;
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
