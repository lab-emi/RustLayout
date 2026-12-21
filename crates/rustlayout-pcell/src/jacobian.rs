// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! PCell parameter -> `RustEMS` adjoint Jacobian (`rusteda.pcell-jacobian.v1`).
//!
//! Every PCell parameter maps onto a weighted sum of `RustEMS` adjoint parameters
//! (`dS/dp = sum_j w_j dS/dq_j`, `p` in meters):
//!
//! - discrete parameters (`turns`, `nx`, `shape`, ...) are `discrete_only` with no terms;
//! - straight `cpw` / `msline` widths and gaps are exact rigid edits of the generated geometry and
//!   map analytically onto `shape_width` / `shape_shift` of the 1-based `RustEMS` conductor ids
//!   of the flat EM export ([`crate::em::ems_shape_ids`]);
//! - every other continuous parameter (spiral `w`/`s`/`d_out`, line `len`, transformer and MIM
//!   dimensions) moves several mitred edges and ports together. With a scene directory it becomes
//!   a `scene_pair` of the PCell regenerated at `p +- delta` ([`perturb_pair`]: grid-exact,
//!   read back from the generator, free of rule-driven side effects, with identical conductor /
//!   via / port counts; one-sided at a rule bound); without one a `semi_analytic_perturb`
//!   placeholder.
//!
//! The JSON mirrors the `rusteda-rf-contract` `PcellJacobianDoc` field for field (that crate is
//! not a dependency: RustLayout stays a standalone submodule).

use std::collections::BTreeMap;

use rustlayout_edit::{CellDoc, GeneratorMeta, Geometry};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::em::{EmExport, EmStack, ems_shape_ids, export_cell, standalone_doc};

/// `rusteda.pcell-jacobian.v1`.
pub const PCELL_JACOBIAN_SCHEMA: &str = "rusteda.pcell-jacobian.v1";
/// `rustems.params.v1` (`rustems adjoint --params`).
pub const RUSTEMS_PARAMS_SCHEMA: &str = "rustems.params.v1";
/// Default central-difference half step of scene pairs (nm).
pub const DEFAULT_DELTA_NM: i64 = 20;
/// Discrete (never differentiated) parameters.
pub const DISCRETE_PARAMS: [&str; 14] = [
    "turns", "turns_p", "turns_s", "nx", "ng", "nf", "m", "rows", "cols", "ct_p", "ct_s", "shape",
    "style", "variant",
];

const NM: f64 = 1.0e-9;

/// One `RustEMS` adjoint parameter kind (subset of the contract's `AdjointKindSpec`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AdjointKind {
    /// Rigid translation of the shapes along `dir_xy`.
    ShapeShift {
        /// 1-based `RustEMS` conductor ids.
        shape_ids: Vec<String>,
        /// Unit direction.
        dir_xy: [f64; 2],
    },
    /// Symmetric width change of the shapes along `axis` (`x`, `y`, `transverse`).
    ShapeWidth {
        /// 1-based `RustEMS` conductor ids.
        shape_ids: Vec<String>,
        /// Width axis.
        axis: String,
    },
    /// Placeholder for an outer finite-difference sweep (no scene pair available).
    SemiAnalyticPerturb {
        /// Half step in DBU.
        delta_dbu: i64,
    },
    /// Paired scenes at `p + delta` / `p - delta` (`delta` in meters).
    ScenePair {
        /// Scene at `p + delta` (relative to the params file).
        plus_scene: String,
        /// Scene at `p - delta`.
        minus_scene: String,
        /// Half step in meters.
        delta: f64,
    },
}

/// Weighted contribution `weight * dS/dq`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AdjointTerm {
    /// Adjoint parameter.
    pub adjoint_param_kind: AdjointKind,
    /// Chain-rule weight `dq/dp`.
    pub weight: f64,
}

/// Sensitivity mapping of one PCell parameter.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ParamMapping {
    /// PCell parameter name.
    pub pcell_param: String,
    /// `m` (continuous), `count`, or `enum`.
    pub unit: String,
    /// Inclusive bounds in `unit`.
    pub bounds: [f64; 2],
    /// Realizable increment in DBU.
    pub grid_snap_dbu: i64,
    /// Excluded from continuous optimization.
    pub discrete_only: bool,
    /// Adjoint terms (empty when `discrete_only`).
    pub terms: Vec<AdjointTerm>,
}

/// `rusteda.pcell-jacobian.v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JacobianDoc {
    /// Schema id.
    pub schema: String,
    /// PCell master (or instance) name; prefixes the raw `RustEMS` parameter names.
    pub cell_name: String,
    /// Generator kind.
    pub pcell_kind: String,
    /// DBU per micron.
    pub dbu_per_micron: i64,
    /// Normalized generator parameters.
    pub params: BTreeMap<String, String>,
    /// Per-parameter mappings.
    pub mappings: Vec<ParamMapping>,
}

impl JacobianDoc {
    /// Raw `RustEMS` parameter name of term `ti` of `param`.
    #[must_use]
    pub fn raw_name(&self, param: &str, ti: usize) -> String {
        format!("{}__{param}__t{ti}", self.cell_name)
    }

    /// `rustems.params.v1` of every continuous non-semi-analytic term (the contract's
    /// `to_rustems_params_json`).
    #[must_use]
    pub fn to_rustems_params_json(&self) -> Value {
        let mut parameters = Vec::new();
        for m in self.mappings.iter().filter(|m| !m.discrete_only) {
            for (ti, t) in m.terms.iter().enumerate() {
                let mut obj = Map::new();
                match &t.adjoint_param_kind {
                    AdjointKind::SemiAnalyticPerturb { .. } => continue,
                    AdjointKind::ShapeShift { shape_ids, dir_xy } => {
                        obj.insert("kind".into(), "shape_shift".into());
                        obj.insert("shape_ids".into(), json!(ids_u32(shape_ids)));
                        obj.insert("dir_xy".into(), json!(dir_xy));
                    }
                    AdjointKind::ShapeWidth { shape_ids, axis } => {
                        obj.insert("kind".into(), "shape_width".into());
                        obj.insert("shape_ids".into(), json!(ids_u32(shape_ids)));
                        obj.insert("axis".into(), axis.clone().into());
                    }
                    AdjointKind::ScenePair {
                        plus_scene,
                        minus_scene,
                        delta,
                    } => {
                        obj.insert("kind".into(), "scene_pair".into());
                        obj.insert("plus_scene".into(), json!(plus_scene));
                        obj.insert("minus_scene".into(), json!(minus_scene));
                        obj.insert("delta".into(), json!(delta));
                    }
                }
                obj.insert("name".into(), self.raw_name(&m.pcell_param, ti).into());
                parameters.push(Value::Object(obj));
            }
        }
        json!({ "schema": RUSTEMS_PARAMS_SCHEMA, "parameters": parameters })
    }

    /// `pcell_param -> [(raw RustEMS name, weight)]` of the compiled terms.
    #[must_use]
    pub fn chains(&self) -> BTreeMap<String, Vec<(String, f64)>> {
        let mut out = BTreeMap::new();
        for m in self.mappings.iter().filter(|m| !m.discrete_only) {
            let v: Vec<(String, f64)> = m
                .terms
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    !matches!(
                        t.adjoint_param_kind,
                        AdjointKind::SemiAnalyticPerturb { .. }
                    )
                })
                .map(|(ti, t)| (self.raw_name(&m.pcell_param, ti), t.weight))
                .collect();
            if !v.is_empty() {
                out.insert(m.pcell_param.clone(), v);
            }
        }
        out
    }
}

fn ids_u32(ids: &[String]) -> Vec<u32> {
    ids.iter().filter_map(|s| s.parse().ok()).collect()
}

/// One differentiable or discrete parameter of a PCell master.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamSpec {
    /// Parameter name (generator key).
    pub name: String,
    /// Discrete (no adjoint terms).
    pub discrete: bool,
    /// Realizable increment in DBU (the generator's snap).
    pub snap_dbu: i64,
    /// Nominal value in nm (continuous parameters).
    pub nominal_nm: Option<i64>,
    /// Keys removed from the base parameters before perturbing (aliases that would win).
    pub drop_keys: &'static [&'static str],
}

/// Normalized generator length (micrometres unless suffixed) in nm.
#[must_use]
pub fn len_param_nm(v: &str) -> Option<i64> {
    let v = v.trim();
    if let Some(n) = v.strip_suffix('n') {
        return n.parse::<f64>().ok().map(|x| x.round() as i64);
    }
    v.parse::<f64>().ok().map(|x| (x * 1000.0).round() as i64)
}

/// Continuous parameters of `kind`: `(name, snap in grid steps, keys to drop)`.
fn continuous(
    kind: &str,
    user: Option<&BTreeMap<String, String>>,
) -> Vec<(&'static str, i64, &'static [&'static str])> {
    const NONE: &[&str] = &[];
    const D_IN_DROP: &[&str] = &["d_out", "dout", "d"];
    match kind {
        "inductor2" | "inductor3" => {
            let explicit_d_in = user.is_some_and(|u| {
                ["d_in", "din"].iter().any(|k| u.contains_key(*k))
                    && !["d_out", "dout", "d"].iter().any(|k| u.contains_key(*k))
            });
            let mut v = vec![("w", 2, NONE), ("s", 2, NONE)];
            if explicit_d_in {
                v.push(("d_in", 4, D_IN_DROP));
            } else {
                v.push(("d_out", 4, NONE));
            }
            v.push(("lead_len", 1, NONE));
            v
        }
        "xfmr_planar" | "xfmr_stacked" => vec![
            ("w_p", 2, NONE),
            ("w_s", 2, NONE),
            ("s", 2, NONE),
            ("d_out", 4, NONE),
        ],
        "cpw" | "gcpw" => vec![("w", 2, NONE), ("gap", 1, NONE), ("len", 2, NONE)],
        "msline" => vec![("w", 2, NONE), ("len", 2, NONE)],
        "cap_rfcmim" => vec![("w", 2, NONE), ("l", 2, NONE)],
        _ => Vec::new(),
    }
}

/// Parameters of a master: discrete ones present in its normalized parameters, then the kind's
/// continuous ones (with their nominal values).
#[must_use]
pub fn param_specs(
    meta: &GeneratorMeta,
    user: Option<&BTreeMap<String, String>>,
    grid: i64,
) -> Vec<ParamSpec> {
    let mut out: Vec<ParamSpec> = DISCRETE_PARAMS
        .iter()
        .filter(|k| meta.params.contains_key(**k))
        .map(|k| ParamSpec {
            name: (*k).to_owned(),
            discrete: true,
            snap_dbu: grid,
            nominal_nm: None,
            drop_keys: &[],
        })
        .collect();
    for (name, steps, drop_keys) in continuous(&meta.kind, user) {
        let Some(nominal) = meta.params.get(name).and_then(|v| len_param_nm(v)) else {
            continue;
        };
        out.push(ParamSpec {
            name: name.to_owned(),
            discrete: false,
            snap_dbu: steps * grid,
            nominal_nm: Some(nominal),
            drop_keys,
        });
    }
    out
}

/// Mapping of `spec` with `terms` (bounds: discrete counts, or `[max(snap, p/2), 2p]` m).
#[must_use]
pub fn mapping(spec: &ParamSpec, meta: &GeneratorMeta, terms: Vec<AdjointTerm>) -> ParamMapping {
    let (unit, bounds) = if spec.discrete {
        let v = meta.params.get(&spec.name).map_or("", String::as_str);
        match v.trim().parse::<f64>() {
            Ok(x) => {
                let hi = match spec.name.as_str() {
                    "ct_p" | "ct_s" => 1.0,
                    "turns" | "turns_p" | "turns_s" => 6.0_f64.max(x),
                    _ => 64.0_f64.max(x),
                };
                let lo = if hi <= 1.0 { 0.0 } else { 1.0_f64.min(x) };
                ("count", [lo, hi])
            }
            Err(_) => ("enum", [0.0, 0.0]),
        }
    } else {
        let p = spec.nominal_nm.unwrap_or(0);
        let snap = spec.snap_dbu.max(1);
        let lo = ((p / 2 + snap - 1) / snap * snap).max(snap);
        ("m", [lo as f64 * NM, (2 * p) as f64 * NM])
    };
    ParamMapping {
        pcell_param: spec.name.clone(),
        unit: unit.to_owned(),
        bounds,
        grid_snap_dbu: spec.snap_dbu,
        discrete_only: spec.discrete,
        terms: if spec.discrete { Vec::new() } else { terms },
    }
}

fn ring_bbox(g: &Geometry) -> Option<[i64; 4]> {
    match g {
        Geometry::Rect { x0, y0, x1, y1 } => Some([*x0, *y0, *x1, *y1]),
        Geometry::Polygon { pts } => {
            pts.iter()
                .try_fold([i64::MAX, i64::MAX, i64::MIN, i64::MIN], |b, p| {
                    Some([
                        b[0].min(p[0]),
                        b[1].min(p[1]),
                        b[2].max(p[0]),
                        b[3].max(p[1]),
                    ])
                })
        }
        Geometry::Path { .. } => None,
    }
}

fn shift(id: u32, dir: [f64; 2], weight: f64) -> AdjointTerm {
    AdjointTerm {
        adjoint_param_kind: AdjointKind::ShapeShift {
            shape_ids: vec![id.to_string()],
            dir_xy: dir,
        },
        weight,
    }
}

/// Exact analytic terms of a straight `cpw` / `msline` `w` or `gap` on the flat EM cell `em`
/// (`None` for every other kind / variant / parameter, or when the geometry is not the expected
/// signal + coplanar grounds / plane set).
#[must_use]
pub fn analytic_terms(
    stack: &EmStack,
    meta: &GeneratorMeta,
    em: &CellDoc,
    param: &str,
) -> Option<Vec<AdjointTerm>> {
    let variant = meta
        .params
        .get("variant")
        .map_or("straight", String::as_str);
    if variant != "straight" || !matches!(meta.kind.as_str(), "cpw" | "msline") {
        return None;
    }
    let w = len_param_nm(meta.params.get("w")?)?;
    let gap = len_param_nm(meta.params.get("gap")?)?;
    let (ids, _) = ems_shape_ids(stack, em);
    let cond: Vec<(u32, [i64; 4])> = em
        .shapes
        .iter()
        .zip(&ids)
        .filter_map(|(s, id)| Some(((*id)?, ring_bbox(&s.geom)?)))
        .collect();
    let one = |pred: &dyn Fn(&[i64; 4]) -> bool| -> Option<u32> {
        let hits: Vec<u32> = cond
            .iter()
            .filter(|(_, b)| pred(b))
            .map(|(i, _)| *i)
            .collect();
        (hits.len() == 1).then(|| hits[0])
    };
    let sig = one(&|b| b[1] == -w / 2 && b[3] == w / 2)?;
    if meta.kind == "cpw" {
        if cond.len() != 3 {
            return None;
        }
        let top = one(&|b| b[1] == w / 2 + gap)?;
        let bot = one(&|b| b[3] == -(w / 2 + gap))?;
        match param {
            "w" => Some(vec![
                AdjointTerm {
                    adjoint_param_kind: AdjointKind::ShapeWidth {
                        shape_ids: vec![sig.to_string()],
                        axis: "y".into(),
                    },
                    weight: 1.0,
                },
                shift(top, [0.0, 1.0], 0.5),
                shift(bot, [0.0, -1.0], 0.5),
            ]),
            "gap" => Some(vec![
                shift(top, [0.0, 1.0], 1.0),
                shift(bot, [0.0, -1.0], 1.0),
            ]),
            _ => None,
        }
    } else {
        if cond.len() != 2 || param != "w" {
            return None;
        }
        let plane = one(&|b| b[1] == -b[3] && b[3] > w / 2)?;
        Some(vec![AdjointTerm {
            adjoint_param_kind: AdjointKind::ShapeWidth {
                shape_ids: vec![sig.to_string(), plane.to_string()],
                axis: "y".into(),
            },
            weight: 1.0,
        }])
    }
}

/// Candidate half steps (nm): the requested one, then 10 / 20 / 40 nm, each rounded up to the
/// parameter's snap, deduplicated, and smaller than the nominal value.
#[must_use]
pub fn delta_ladder(requested_nm: i64, spec: &ParamSpec) -> Vec<i64> {
    let snap = spec.snap_dbu.max(1);
    let nominal = spec.nominal_nm.unwrap_or(i64::MAX);
    let mut out = Vec::new();
    for d in [requested_nm, 10, 20, 40] {
        let d = (d.max(1) + snap - 1) / snap * snap;
        if d < nominal && !out.contains(&d) {
            out.push(d);
        }
    }
    out
}

/// Normalized parameters that are outputs of the generator (never held, never compared).
const DERIVED: [&str; 6] = [
    "em_ports",
    "l_nh",
    "centerline_um",
    "centerline_axis_nm",
    "centerline_diag_steps",
    "ratio",
];

/// Parameters every perturbation regenerates from: the master's normalized parameters minus
/// generator outputs, so that every other geometric parameter is held fixed (an inductor's
/// `d_out`, or its `d_in` when that is the user's explicit parameter). Also returns the keys
/// excluded from the side-effect check of [`perturb_pair`].
#[must_use]
pub fn held_base(
    meta: &GeneratorMeta,
    specs: &[ParamSpec],
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut derived: Vec<String> = DERIVED.iter().map(|k| (*k).to_owned()).collect();
    if matches!(meta.kind.as_str(), "inductor2" | "inductor3") {
        let d_in_mode = specs.iter().any(|s| s.name == "d_in");
        let keys: &[&str] = if d_in_mode {
            &["d_out", "dout", "d"]
        } else {
            &["d_in", "din"]
        };
        derived.extend(keys.iter().map(|k| (*k).to_owned()));
    }
    let base = meta
        .params
        .iter()
        .filter(|(k, _)| !derived.contains(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    derived.sort();
    derived.dedup();
    (base, derived)
}

/// Finite-difference stencil of a scene pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stencil {
    /// `(p + d, p - d)`, half step `d`.
    Central,
    /// `(p + d, p)`, half step `d / 2` (one-sided at a lower bound / rule threshold).
    Forward,
    /// `(p, p - d)`, half step `d / 2` (one-sided at an upper bound / rule threshold).
    Backward,
}

impl Stencil {
    /// Stable name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Central => "central",
            Self::Forward => "forward",
            Self::Backward => "backward",
        }
    }

    /// `(plus, minus)` offsets in units of the step (`0` = the nominal scene).
    #[must_use]
    pub const fn offsets(self) -> (i64, i64) {
        match self {
            Self::Central => (1, -1),
            Self::Forward => (1, 0),
            Self::Backward => (0, -1),
        }
    }

    /// Half step (m) of a step of `d_nm` (the scene pair's `delta`).
    #[must_use]
    pub fn delta_m(self, d_nm: i64) -> f64 {
        match self {
            Self::Central => d_nm as f64 * NM,
            Self::Forward | Self::Backward => d_nm as f64 * NM * 0.5,
        }
    }
}

/// A topology-preserving perturbed pair of a PCell parameter (`None` side = the nominal).
#[derive(Debug, Clone)]
pub struct PerturbedPair {
    /// Step (nm).
    pub step_nm: i64,
    /// Stencil.
    pub stencil: Stencil,
    /// EM export at the plus side.
    pub plus: Option<EmExport>,
    /// EM export at the minus side.
    pub minus: Option<EmExport>,
}

/// Regenerates `kind` from `base` with `spec` stepped by `step_nm` per `stencil` and builds the
/// EM exports. Fails unless the generator realizes exactly the requested value (read back from
/// its normalized parameters), changes no other held parameter (rule-driven side effects such as
/// a wide-metal spacing jump), and keeps the nominal conductor / via / port counts and names.
///
/// # Errors
/// Human-readable reason.
pub fn perturb_pair(
    stack: &EmStack,
    pdk: &str,
    base: &BTreeMap<String, String>,
    derived: &[String],
    kind: &str,
    spec: &ParamSpec,
    nominal_params: &BTreeMap<String, String>,
    nominal: &EmExport,
    step_nm: i64,
    stencil: Stencil,
) -> Result<PerturbedPair, String> {
    let p0 = spec
        .nominal_nm
        .ok_or_else(|| format!("{} is not continuous", spec.name))?;
    let (op, om) = stencil.offsets();
    let mut sides: Vec<Option<EmExport>> = Vec::with_capacity(2);
    for off in [op, om] {
        if off == 0 {
            sides.push(None);
            continue;
        }
        let want = p0 + off * step_nm;
        let mut params = base.clone();
        for k in spec.drop_keys {
            params.remove(*k);
        }
        params.insert(spec.name.clone(), format!("{want}n"));
        let g = crate::generate(pdk, kind, &params).map_err(|e| e.to_string())?;
        let norm = g
            .cell
            .generator
            .as_ref()
            .map(|m| m.params.clone())
            .unwrap_or_default();
        let got = norm.get(&spec.name).and_then(|v| len_param_nm(v));
        if got != Some(want) {
            return Err(format!(
                "{} = {want} nm realized as {} nm (snap / rule clamp)",
                spec.name,
                got.map_or_else(|| "?".to_owned(), |v| v.to_string())
            ));
        }
        for (k, v0) in nominal_params {
            if *k == spec.name || derived.contains(k) {
                continue;
            }
            let v1 = norm.get(k).map_or("", String::as_str);
            if v1 != v0 {
                return Err(format!(
                    "{} = {want} nm also changes {k} ({v0} -> {v1}): rule-driven side effect",
                    spec.name
                ));
            }
        }
        let name = format!("{kind}_{}", if off > 0 { "plus" } else { "minus" });
        let doc = standalone_doc(Some(pdk), nominal.doc.dbu_per_um, &name, g.cell)
            .map_err(|e| e.to_string())?;
        let ex = export_cell(stack, &doc, &name, &nominal.cell, None).map_err(|e| e.to_string())?;
        if ex.counts() != nominal.counts() {
            return Err(format!(
                "{} = {want} nm changes (conductors, vias, ports) {:?} -> {:?}",
                spec.name,
                nominal.counts(),
                ex.counts()
            ));
        }
        let names = |e: &EmExport| e.ports.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        if names(&ex) != names(nominal) {
            return Err(format!("{} = {want} nm changes the port names", spec.name));
        }
        sides.push(Some(ex));
    }
    let minus = sides.pop().flatten();
    let plus = sides.pop().flatten();
    Ok(PerturbedPair {
        step_nm,
        stencil,
        plus,
        minus,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_parse_as_micrometres_or_nm() {
        assert_eq!(len_param_nm("5"), Some(5000));
        assert_eq!(len_param_nm("100.02"), Some(100_020));
        assert_eq!(len_param_nm("5020n"), Some(5020));
        assert_eq!(len_param_nm("x"), None);
    }

    #[test]
    fn ladder_respects_snap_and_nominal() {
        let spec = ParamSpec {
            name: "d_out".into(),
            discrete: false,
            snap_dbu: 20,
            nominal_nm: Some(100_000),
            drop_keys: &[],
        };
        assert_eq!(delta_ladder(20, &spec), vec![20, 40]);
        assert_eq!(delta_ladder(30, &spec), vec![40, 20]);
    }
}
