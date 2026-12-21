// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Source netlists: SPICE / CDL subcircuits and `.rschem` v1/v2 sheets, normalized into one
//! connectivity model with stable device uids (schematic uid when present, else the
//! hierarchical reference designator).

use std::collections::BTreeMap;

use serde::Serialize;
use sha2::{Digest, Sha256};

/// Device class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DevKind {
    /// MOSFET (`D G S B`).
    Mos,
    /// Resistor (two terminals).
    Res,
    /// Capacitor (two terminals).
    Cap,
    /// Bipolar transistor (`C B E [S]`).
    Bjt,
    /// Diode.
    Diode,
    /// RF passive / layout-only primitive: spiral inductor, transformer, transmission line,
    /// coupler, power divider, pad, or patterned ground shield (no compact SPICE device; the
    /// layout is the model, characterized by EM).
    Rf,
    /// Subcircuit instance.
    Inst,
}

/// One device or subcircuit instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Device {
    /// Reference designator (hierarchical `Xa/Xb/M1` after flattening).
    pub name: String,
    /// Stable correspondence uid.
    pub uid: String,
    /// Class.
    pub kind: DevKind,
    /// Model / subcircuit name.
    pub model: String,
    /// Nodes in SPICE order.
    pub nodes: Vec<String>,
    /// Parameters (lower-case keys, raw values).
    pub params: BTreeMap<String, String>,
}

/// A subcircuit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Subckt {
    /// Name.
    pub name: String,
    /// Ports.
    pub ports: Vec<String>,
    /// Devices in source order.
    pub devices: Vec<Device>,
}

/// A parsed source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Netlist {
    /// Subcircuits by name.
    pub subckts: BTreeMap<String, Subckt>,
    /// Subcircuit definition order.
    pub order: Vec<String>,
    /// PDK declared by the source (`.rschem`).
    pub pdk: Option<String>,
}

fn strip_comment(line: &str) -> &str {
    let l = line.trim_end();
    if l.trim_start().starts_with('*') {
        return "";
    }
    let cut = l
        .find(" $")
        .into_iter()
        .chain(l.find(';'))
        .min()
        .unwrap_or(l.len());
    &l[..cut]
}

/// RF primitive model families (`inductor2`, `xfmr_planar`, `cpw`, `coupler_90`, `bondpad`,
/// ...). A family member without a generator is still classified so binding fails closed with
/// its exact name instead of being mistaken for an undefined subcircuit.
const RF_FAMILIES: [&str; 12] = [
    "inductor",
    "ind2",
    "ind3",
    "xfmr",
    "cpw",
    "gcpw",
    "msline",
    "coupler",
    "wilkinson",
    "pad_gsg",
    "bondpad",
    "pgs",
];

/// Whether `model` names an RF primitive family (case-insensitive).
#[must_use]
pub fn is_rf_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    RF_FAMILIES.iter().any(|f| m.starts_with(f))
}

/// Signal pins of an RF primitive in SPICE node order; its ground / substrate terminals
/// (`GND`, `GND2`, ..., `BN`, `SUB`) share one trailing node when the layout draws them.
#[must_use]
pub fn rf_signal_pins(model: &str) -> &'static [&'static str] {
    let m = model.to_ascii_lowercase();
    if m.starts_with("inductor3") || m == "ind3" {
        &["P1", "P2", "CT"]
    } else if m.starts_with("inductor") || m == "ind2" {
        &["P1", "P2"]
    } else if m.starts_with("xfmr") {
        &["P1", "P2", "CT_P", "P3", "P4", "CT_S"]
    } else if m.starts_with("bondpad") {
        &["PAD"]
    } else if m.starts_with("pad_gsg") {
        &["G1", "S", "G2"]
    } else if m.starts_with("wilkinson") {
        &["P1", "P2", "P3"]
    } else if m.starts_with("pgs") {
        &[]
    } else {
        &["P1", "P2", "P3", "P4"]
    }
}

/// Whether a PCell terminal is a ground / substrate return (one shared SPICE node).
#[must_use]
pub fn is_ground_pin(name: &str) -> bool {
    name.starts_with("GND") || name == "BN" || name == "SUB"
}

fn model_kind(model: &str) -> DevKind {
    let m = model.to_ascii_lowercase();
    if m.contains("nmos") || m.contains("pmos") || m.contains("nfet") || m.contains("pfet") {
        DevKind::Mos
    } else if m.starts_with("cap")
        || m.contains("_cap")
        || m.contains("mim")
        || m.contains("varicap")
        || m.contains("varactor")
    {
        DevKind::Cap
    } else if m.starts_with('r')
        && (m.contains("res") || m.starts_with("rh") || m.starts_with("rp") || m.starts_with("rs"))
        || m.contains("res_")
        || m.contains("ppoly")
    {
        DevKind::Res
    } else if m.contains("npn") || m.contains("pnp") {
        DevKind::Bjt
    } else if m.starts_with('d') && m.contains("ant") || m.starts_with("diode") {
        DevKind::Diode
    } else if is_rf_model(&m) {
        DevKind::Rf
    } else {
        DevKind::Inst
    }
}

/// Splits `key=value` tokens from positional tokens.
fn split_params(tokens: &[&str]) -> (Vec<String>, BTreeMap<String, String>) {
    let mut pos = Vec::new();
    let mut params = BTreeMap::new();
    for t in tokens {
        if let Some((k, v)) = t.split_once('=') {
            params.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        } else {
            pos.push((*t).to_owned());
        }
    }
    (pos, params)
}

/// Parses SPICE / CDL text (`.subckt` blocks; devices outside any block form subckt `""`).
///
/// # Errors
/// Malformed element lines or unbalanced `.subckt` / `.ends`.
pub fn parse_spice(text: &str) -> Result<Netlist, String> {
    // Join continuation lines.
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        let l = strip_comment(raw);
        if l.trim().is_empty() {
            continue;
        }
        if let Some(rest) = l.trim_start().strip_prefix('+') {
            if let Some(last) = lines.last_mut() {
                last.push(' ');
                last.push_str(rest.trim());
                continue;
            }
        }
        lines.push(l.trim().to_owned());
    }
    let mut nl = Netlist::default();
    let mut cur: Option<Subckt> = None;
    let mut top = Subckt::default();
    for line in &lines {
        let toks: Vec<&str> = line
            .split_whitespace()
            .flat_map(|t| t.split(['(', ')']))
            .filter(|t| !t.is_empty())
            .collect();
        let Some(first) = toks.first() else { continue };
        let head = first.to_ascii_lowercase();
        if head == ".subckt" {
            if cur.is_some() {
                return Err(format!("nested .subckt at '{line}'"));
            }
            let (pos, _) = split_params(&toks[1..]);
            let name = pos.first().cloned().ok_or("'.subckt' without a name")?;
            cur = Some(Subckt {
                name,
                ports: pos[1..].to_vec(),
                devices: Vec::new(),
            });
            continue;
        }
        if head == ".ends" {
            let s = cur
                .take()
                .ok_or_else(|| format!("'.ends' without '.subckt' at '{line}'"))?;
            nl.order.push(s.name.clone());
            nl.subckts.insert(s.name.clone(), s);
            continue;
        }
        if head.starts_with('.') {
            continue;
        }
        let (pos, params) = split_params(&toks);
        let name = pos[0].clone();
        let lead = name.chars().next().unwrap_or(' ').to_ascii_lowercase();
        let dev = match lead {
            'm' => {
                if pos.len() < 6 {
                    return Err(format!("MOS line needs 4 nodes and a model: '{line}'"));
                }
                Device {
                    uid: String::new(),
                    kind: DevKind::Mos,
                    model: pos[5].clone(),
                    nodes: pos[1..5].to_vec(),
                    params,
                    name,
                }
            }
            'r' | 'c' => {
                if pos.len() < 3 {
                    return Err(format!("two-terminal line needs 2 nodes: '{line}'"));
                }
                let kind = if lead == 'r' {
                    DevKind::Res
                } else {
                    DevKind::Cap
                };
                let key = if lead == 'r' { "r" } else { "c" };
                let mut params = params;
                let mut model = String::new();
                for extra in &pos[3..] {
                    if extra
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit() || c == '.' || c == '-')
                    {
                        params.insert(key.into(), extra.clone());
                    } else if model.is_empty() {
                        model.clone_from(extra);
                    }
                }
                Device {
                    uid: String::new(),
                    kind,
                    model,
                    nodes: pos[1..3].to_vec(),
                    params,
                    name,
                }
            }
            'q' => {
                if pos.len() < 5 {
                    return Err(format!("BJT line needs 3 nodes and a model: '{line}'"));
                }
                let model = pos[pos.len() - 1].clone();
                Device {
                    uid: String::new(),
                    kind: DevKind::Bjt,
                    model,
                    nodes: pos[1..pos.len() - 1].to_vec(),
                    params,
                    name,
                }
            }
            'd' => {
                if pos.len() < 4 {
                    return Err(format!("diode line needs 2 nodes and a model: '{line}'"));
                }
                Device {
                    uid: String::new(),
                    kind: DevKind::Diode,
                    model: pos[3].clone(),
                    nodes: pos[1..3].to_vec(),
                    params,
                    name,
                }
            }
            'x' => {
                if pos.len() < 2 {
                    return Err(format!("instance line needs a model: '{line}'"));
                }
                let model = pos[pos.len() - 1].clone();
                Device {
                    uid: String::new(),
                    kind: model_kind(&model),
                    model,
                    nodes: pos[1..pos.len() - 1].to_vec(),
                    params,
                    name,
                }
            }
            _ => continue,
        };
        match cur.as_mut() {
            Some(s) => s.devices.push(dev),
            None => top.devices.push(dev),
        }
    }
    if cur.is_some() {
        return Err("unterminated .subckt".into());
    }
    if !top.devices.is_empty() {
        nl.subckts.insert(String::new(), top);
    }
    // Instances of defined subcircuits.
    let defined: Vec<String> = nl.subckts.keys().cloned().collect();
    for s in nl.subckts.values_mut() {
        for d in &mut s.devices {
            if defined.iter().any(|n| n.eq_ignore_ascii_case(&d.model)) && !d.model.is_empty() {
                d.kind = DevKind::Inst;
            }
            d.uid = format!("ref:{}", d.name);
        }
    }
    Ok(nl)
}

impl Netlist {
    /// The last defined subcircuit (conventional top), or `""` for a flat deck.
    #[must_use]
    pub fn default_top(&self) -> Option<&str> {
        self.order
            .last()
            .map(String::as_str)
            .or_else(|| self.subckts.contains_key("").then_some(""))
    }

    /// Flattens `top` into primitive devices with hierarchical names, uids, and nets.
    ///
    /// # Errors
    /// Unknown subcircuit, port-count mismatch, or recursion deeper than 32.
    pub fn flatten(&self, top: &str) -> Result<Subckt, String> {
        let s = self
            .subckts
            .get(top)
            .ok_or_else(|| format!("unknown subcircuit '{top}'"))?;
        let mut out = Subckt {
            name: s.name.clone(),
            ports: s.ports.clone(),
            devices: Vec::new(),
        };
        let map: BTreeMap<String, String> =
            s.ports.iter().map(|p| (p.clone(), p.clone())).collect();
        self.flatten_into(s, "", &map, &mut out.devices, 0)?;
        Ok(out)
    }

    fn flatten_into(
        &self,
        s: &Subckt,
        prefix: &str,
        map: &BTreeMap<String, String>,
        out: &mut Vec<Device>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > 32 {
            return Err("subcircuit recursion deeper than 32".into());
        }
        let net = |n: &str| -> String {
            map.get(n)
                .cloned()
                .unwrap_or_else(|| format!("{prefix}{n}"))
        };
        for d in &s.devices {
            if d.kind == DevKind::Inst {
                let child = self
                    .subckts
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&d.model))
                    .map(|(_, v)| v)
                    .ok_or_else(|| format!("unknown subcircuit or model '{}'", d.model))?;
                if child.ports.len() != d.nodes.len() {
                    return Err(format!(
                        "{} connects {} nodes to '{}' with {} ports",
                        d.name,
                        d.nodes.len(),
                        child.name,
                        child.ports.len()
                    ));
                }
                let cmap: BTreeMap<String, String> = child
                    .ports
                    .iter()
                    .zip(&d.nodes)
                    .map(|(p, n)| (p.clone(), net(n)))
                    .collect();
                let cprefix = format!("{prefix}{}/", d.name);
                self.flatten_into(child, &cprefix, &cmap, out, depth + 1)?;
            } else {
                let mut nd = d.clone();
                nd.name = format!("{prefix}{}", d.name);
                if d.uid.starts_with("ref:") || d.uid.is_empty() {
                    nd.uid = format!("ref:{}", nd.name);
                } else if !prefix.is_empty() {
                    nd.uid = format!("{prefix}{}", d.uid);
                }
                nd.nodes = d.nodes.iter().map(|n| net(n)).collect();
                out.push(nd);
            }
        }
        Ok(())
    }

    /// Electrical revision of a flattened subcircuit: `sha256` over its canonical
    /// connectivity and parameters.
    #[must_use]
    pub fn elec_rev(flat: &Subckt) -> String {
        let mut h = Sha256::new();
        h.update(b"rustlayout.sdl.elec.v1\0");
        h.update(flat.name.as_bytes());
        for p in &flat.ports {
            h.update(b"\0p:");
            h.update(p.as_bytes());
        }
        let mut devs: Vec<&Device> = flat.devices.iter().collect();
        devs.sort_by(|a, b| a.uid.cmp(&b.uid));
        for d in devs {
            h.update(b"\0d:");
            h.update(d.uid.as_bytes());
            h.update(b"|");
            h.update(d.model.as_bytes());
            for n in &d.nodes {
                h.update(b"|");
                h.update(n.as_bytes());
            }
            for (k, v) in &d.params {
                h.update(b"|");
                h.update(k.as_bytes());
                h.update(b"=");
                h.update(v.as_bytes());
            }
        }
        format!("sha256:{:x}", h.finalize())
    }
}

/// Parses a `.rschem` sheet (v1 `rustschem.sheet.v1` or v2 `rustschem.sheet.v2`): every
/// non-testbench instance with explicit `pin_nets` becomes a device; sheet parameters are
/// substituted; ports become subcircuit ports. Device uids are the v2 instance uids (v1:
/// `ref:<refdes>`).
///
/// # Errors
/// Malformed JSON or an unsupported schema.
pub fn parse_rschem(text: &str) -> Result<Netlist, String> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("invalid .rschem JSON: {e}"))?;
    let schema = v.get("schema").and_then(|s| s.as_str()).unwrap_or_default();
    if !matches!(schema, "rustschem.sheet.v1" | "rustschem.sheet.v2") {
        return Err(format!("unsupported .rschem schema '{schema}'"));
    }
    let name = v
        .get("name")
        .and_then(|s| s.as_str())
        .unwrap_or("top")
        .to_owned();
    let sheet_params: BTreeMap<String, String> = v
        .get("params")
        .and_then(|p| p.as_object())
        .map(|m| m.iter().map(|(k, x)| (k.clone(), value_text(x))).collect())
        .unwrap_or_default();
    let resolve = |s: &str| -> String {
        let mut cur = s.to_owned();
        for _ in 0..8 {
            match sheet_params.get(cur.trim_matches(|c| c == '{' || c == '}')) {
                Some(next) if *next != cur => cur.clone_from(next),
                _ => break,
            }
        }
        cur
    };
    let mut sub = Subckt {
        name: name.clone(),
        ..Subckt::default()
    };
    if let Some(ports) = v.get("ports").and_then(|p| p.as_array()) {
        for p in ports {
            if let Some(n) = p.get("name").and_then(|n| n.as_str()) {
                sub.ports.push(n.to_owned());
            }
        }
    }
    for inst in v
        .get("instances")
        .and_then(|i| i.as_array())
        .into_iter()
        .flatten()
    {
        let flag = |k: &str| inst.get(k).and_then(serde_json::Value::as_bool) == Some(true);
        if flag("testbench_only") || flag("spice_ignore") || flag("lvs_ignore") {
            continue;
        }
        let refdes = inst
            .get("refdes")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_owned();
        let symbol = inst
            .get("symbol")
            .and_then(|s| s.as_str())
            .unwrap_or_default();
        let base = symbol.rsplit(':').next().unwrap_or(symbol).to_owned();
        let pins: BTreeMap<String, String> = inst
            .get("pin_nets")
            .and_then(|p| p.as_object())
            .map(|m| {
                m.iter()
                    .map(|(k, x)| (k.to_ascii_uppercase(), value_text(x)))
                    .collect()
            })
            .unwrap_or_default();
        let params: BTreeMap<String, String> = inst
            .get("params")
            .and_then(|p| p.as_object())
            .map(|m| {
                m.iter()
                    .map(|(k, x)| (k.to_ascii_lowercase(), resolve(&value_text(x))))
                    .collect()
            })
            .unwrap_or_default();
        let pick =
            |names: &[&str]| -> Option<String> { names.iter().find_map(|n| pins.get(*n).cloned()) };
        let lb = base.to_ascii_lowercase();
        let (kind, model, nodes) = if model_kind(&base) == DevKind::Mos {
            let n = ["D", "G", "S", "B"]
                .iter()
                .map(|t| pins.get(*t).cloned().unwrap_or_default())
                .collect();
            (DevKind::Mos, base.clone(), n)
        } else if matches!(lb.as_str(), "res" | "resistor" | "r")
            || model_kind(&base) == DevKind::Res
        {
            let a = pick(&["P", "PLUS", "1", "A"]).unwrap_or_default();
            let b = pick(&["N", "MINUS", "2", "B"]).unwrap_or_default();
            // Generic symbols are ideal elements; PDK symbols keep their device model so the
            // binder dispatches (or rejects) exactly that device.
            let model = if matches!(lb.as_str(), "res" | "resistor" | "r") {
                String::new()
            } else {
                base.clone()
            };
            (DevKind::Res, model, vec![a, b])
        } else if model_kind(&base) == DevKind::Cap && lb.contains("varicap") {
            // MOS varactor: `G1 W G2 [BN]` (IHP `sg13_hv_svaricap`).
            let mut n: Vec<String> = ["G1", "W", "G2"]
                .iter()
                .map(|t| pins.get(*t).cloned().unwrap_or_default())
                .collect();
            n.extend(pins.get("BN").cloned());
            (DevKind::Cap, base.clone(), n)
        } else if matches!(lb.as_str(), "cap" | "capacitor" | "c")
            || model_kind(&base) == DevKind::Cap
        {
            let a = pick(&["P", "PLUS", "1", "A"]).unwrap_or_default();
            let b = pick(&["N", "MINUS", "2", "B"]).unwrap_or_default();
            let model = if matches!(lb.as_str(), "cap" | "capacitor" | "c") {
                String::new()
            } else {
                base.clone()
            };
            (DevKind::Cap, model, vec![a, b])
        } else if model_kind(&base) == DevKind::Bjt {
            let n = ["C", "B", "E"]
                .iter()
                .map(|t| pins.get(*t).cloned().unwrap_or_default())
                .collect();
            (DevKind::Bjt, base.clone(), n)
        } else if model_kind(&base) == DevKind::Rf {
            // Signal pins in SPICE order (symbol aliases `P` / `N`, `CTP` / `CTS`), then the
            // ground return (`GND` / `BN`) when the symbol has one. A pad's `SUB` pin is not
            // netlisted (single-terminal PDK card) unless the layout draws its ring (`sub=1`).
            let alias = |t: &str| -> &[&str] {
                match t {
                    "P1" => &["P1", "P", "PLUS"],
                    "P2" => &["P2", "N", "MINUS"],
                    "CT_P" => &["CT_P", "CTP"],
                    "CT_S" => &["CT_S", "CTS"],
                    _ => &[],
                }
            };
            let mut n: Vec<String> = rf_signal_pins(&base)
                .iter()
                .filter_map(|t| {
                    pins.get(*t)
                        .cloned()
                        .or_else(|| alias(t).iter().find_map(|a| pins.get(*a).cloned()))
                })
                .collect();
            let sub_ring = params
                .get("sub")
                .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
            n.extend(if sub_ring {
                pick(&["GND", "BN", "SUB"])
            } else {
                pick(&["GND", "BN"])
            });
            (DevKind::Rf, base.clone(), n)
        } else {
            // Sources, grounds, and other non-layout symbols.
            continue;
        };
        let uid = inst
            .get("uid")
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .map_or_else(|| format!("ref:{refdes}"), str::to_owned);
        sub.devices.push(Device {
            name: refdes,
            uid,
            kind,
            model,
            nodes,
            params,
        });
    }
    let mut nl = Netlist {
        pdk: v.get("pdk").and_then(|s| s.as_str()).map(str::to_owned),
        ..Netlist::default()
    };
    nl.order.push(name.clone());
    nl.subckts.insert(name, sub);
    Ok(nl)
}

fn value_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Reads a source by extension: `.rschem` (JSON) or SPICE/CDL text.
///
/// # Errors
/// Read / parse failures.
pub fn read_source(path: &std::path::Path) -> Result<Netlist, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("rschem"))
    {
        parse_rschem(&text)
    } else {
        parse_spice(&text)
    }
}

/// Reads one or more sources: a single `.rschem` sheet, or SPICE / CDL files concatenated in
/// order (so a top netlist can reference subcircuits defined in other files).
///
/// # Errors
/// Read / parse failures, or a `.rschem` sheet mixed with other files.
pub fn read_sources(paths: &[std::path::PathBuf]) -> Result<Netlist, String> {
    let is_rschem = |p: &std::path::PathBuf| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("rschem"))
    };
    match paths {
        [] => Err("no schematic source given".into()),
        [one] => read_source(one),
        many if many.iter().any(is_rschem) => {
            Err("a .rschem sheet cannot be combined with other sources".into())
        }
        many => {
            let mut text = String::new();
            for p in many {
                let t = std::fs::read_to_string(p)
                    .map_err(|e| format!("cannot read {}: {e}", p.display()))?;
                text.push_str(&t);
                text.push('\n');
            }
            parse_spice(&text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_flattens_hierarchy() {
        let text = "* t\n.subckt inv a y vdd vss\nXM1 y a vss vss sg13_lv_nmos w=1u l=0.13u\nXM2 y a vdd vdd sg13_lv_pmos w=2u\n+ l=0.13u\n.ends\n.subckt top i o vdd vss\nX1 i m vdd vss inv\nX2 m o vdd vss inv\nR1 o vss 10k\nC1 o vss 5f\n.ends top\n";
        let nl = parse_spice(text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(nl.default_top(), Some("top"));
        let f = nl.flatten("top").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(f.devices.len(), 6);
        let m = &f.devices[0];
        assert_eq!(m.name, "X1/XM1");
        // `y` is a port of `inv`, bound to `m` by `X1`: the drain lands on the parent net.
        assert_eq!(m.nodes, vec!["m", "i", "vss", "vss"]);
        assert_eq!(f.devices[2].nodes[0], "o");
        assert_eq!(
            f.devices[3].params.get("l").map(String::as_str),
            Some("0.13u")
        );
        assert_eq!(f.devices[4].kind, DevKind::Res);
        assert_eq!(
            f.devices[4].params.get("r").map(String::as_str),
            Some("10k")
        );
        assert_eq!(f.devices[5].kind, DevKind::Cap);
    }

    #[test]
    fn rschem_v1_resolves_sheet_params() {
        let j = r#"{"schema":"rustschem.sheet.v1","name":"amp","pdk":"ihp-sg13g2","params":{"Win":"10u"},
          "instances":[{"refdes":"M1","symbol":"ihp:sg13_lv_nmos","params":{"w":"Win","l":"0.5u","ng":"2"},
          "pin_nets":{"D":"o","G":"i","S":"vss","B":"vss"}},
          {"refdes":"C1","symbol":"analog_basic:cap","params":{"c":"10f"},"pin_nets":{"P":"o","N":"vss"}},
          {"refdes":"V1","symbol":"analog_basic:vdc","pin_nets":{"P":"vdd","N":"0"}}],
          "ports":[{"name":"i"},{"name":"o"}]}"#;
        let nl = parse_rschem(j).unwrap_or_else(|e| panic!("{e}"));
        let s = &nl.subckts["amp"];
        assert_eq!(s.devices.len(), 2);
        assert_eq!(s.devices[0].params["w"], "10u");
        assert_eq!(s.devices[0].uid, "ref:M1");
        assert_eq!(s.devices[1].nodes, vec!["o", "vss"]);
    }
}
