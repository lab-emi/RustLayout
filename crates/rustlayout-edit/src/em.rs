// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! EM extraction regions and ports carried by `.rlayout` cells (`rusteda.em-port.v1`
//! semantics) and their compilation to the `RustEMS` `rustems.ports.v1` port map.
//!
//! Regions and ports are cell metadata: they are never streamed to GDSII, they are skipped from
//! a cell's canonical JSON when empty (so every legacy `.rlayout` keeps its exact revision), and
//! they are edited only through the atomic, undoable `add_em_region` / `update_em_region` /
//! `delete_em_region` / `add_em_port` / `update_em_port` / `delete_em_port` ops.
//!
//! Every edge is exact integer DBU; the JSON compilers convert to nanometres / millimetres only
//! at the `RustEMS` boundary.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{EditError, EditResult, ErrorCode};
use crate::model::{CellDoc, fits_i32, ring_area2};

/// Schema identifier of the cross-tool EM port / region document.
pub const EM_PORT_SCHEMA: &str = "rusteda.em-port.v1";
/// Schema identifier consumed by `rustems solve --ports`.
pub const RUSTEMS_PORTS_SCHEMA: &str = "rustems.ports.v1";

const fn yes() -> bool {
    true
}

const fn default_f_start() -> f64 {
    1.0
}

const fn default_f_stop() -> f64 {
    60.0
}

const fn default_points() -> u32 {
    31
}

const fn default_z0() -> [f64; 2] {
    [50.0, 0.0]
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// `RustEMS` solver tier of a region.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmSolverTier {
    /// Thick-metal PEEC (default for on-chip passives).
    #[default]
    Peec,
    /// Full-wave RWG-MPIE.
    FullWave,
    /// Let `RustEMS` choose.
    Auto,
}

impl EmSolverTier {
    /// `rustems --tier` flag value.
    #[must_use]
    pub const fn cli_flag(self) -> &'static str {
        match self {
            Self::Peec => "peec",
            Self::FullWave => "full-wave",
            Self::Auto => "auto",
        }
    }

    /// `rusteda.em-port.v1` value.
    #[must_use]
    pub const fn contract_name(self) -> &'static str {
        match self {
            Self::Peec => "peec",
            Self::FullWave => "full_wave",
            Self::Auto => "auto",
        }
    }

    /// Parses `peec`, `full-wave` / `full_wave` / `fullwave`, or `auto`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "peec" => Some(Self::Peec),
            "full-wave" | "full_wave" | "fullwave" | "fw" => Some(Self::FullWave),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

/// Dummy-fill policy inside a region.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmFillPolicy {
    /// Enforce `noMetFiller` exclusion (default for high-Q inductors / transformers).
    #[default]
    Exclude,
    /// Include drawn dummy fill in the solve (`include_dummy` accepted as an alias).
    #[serde(alias = "include_dummy")]
    Include,
    /// Ignore fill without failing when `noMetFiller` is absent.
    Ignore,
}

impl EmFillPolicy {
    /// `rusteda.em-port.v1` value.
    #[must_use]
    pub const fn contract_name(self) -> &'static str {
        match self {
            Self::Exclude => "exclude",
            Self::Include => "include",
            Self::Ignore => "ignore",
        }
    }
}

/// Exact integer-DBU boundary of an [`EmRegion`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EmRegionGeometry {
    /// The whole cell master named by [`EmRegion::cell_name`] (plus the optional halo).
    #[default]
    CellBounds,
    /// Axis-aligned box `[x0, y0, x1, y1]` in DBU.
    BboxDbu {
        /// `[x0, y0, x1, y1]` with `x0 < x1`, `y0 < y1`.
        rect: [i64; 4],
    },
    /// Closed polygon `[[x, y], ...]` in DBU (closing vertex implicit).
    PolygonDbu {
        /// Ring vertices (`>= 3`, non-zero area).
        points: Vec<[i64; 2]>,
    },
}

impl EmRegionGeometry {
    /// Bounding box of an explicit geometry (`None` for [`Self::CellBounds`]).
    #[must_use]
    pub fn bbox(&self) -> Option<[i64; 4]> {
        match self {
            Self::CellBounds => None,
            Self::BboxDbu { rect } => Some(*rect),
            Self::PolygonDbu { points } => {
                let mut it = points.iter();
                let first = it.next()?;
                let mut b = [first[0], first[1], first[0], first[1]];
                for p in it {
                    b = [
                        b[0].min(p[0]),
                        b[1].min(p[1]),
                        b[2].max(p[0]),
                        b[3].max(p[1]),
                    ];
                }
                Some(b)
            }
        }
    }
}

/// EM extraction region attached to a cell.
///
/// All floating-point fields are validated finite (a region holding a NaN is rejected), so the
/// manual [`Eq`] is reflexive for every stored value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmRegion {
    /// Unique region id within the cell.
    pub id: String,
    /// Cell the region extracts (empty = the owning cell).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cell_name: String,
    /// Region boundary (default: the whole cell).
    #[serde(default)]
    pub geometry: EmRegionGeometry,
    /// Halo around the geometry in nm (`>= 0`).
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub halo_nm: i64,
    /// Solver tier (default PEEC).
    #[serde(default)]
    pub tier: EmSolverTier,
    /// Sweep start (GHz, `>= 0`).
    #[serde(default = "default_f_start")]
    pub f_start_ghz: f64,
    /// Sweep stop (GHz, `> f_start_ghz`).
    #[serde(default = "default_f_stop")]
    pub f_stop_ghz: f64,
    /// Sweep points (`>= 1`).
    #[serde(default = "default_points")]
    pub points: u32,
    /// Adaptive frequency sampling.
    #[serde(default = "yes")]
    pub afs: bool,
    /// Include a DC / low-frequency point for macromodel fitting.
    #[serde(default = "yes")]
    pub include_dc: bool,
    /// `RustEMS` layer names kept in the solve (empty = all).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep_layers: Vec<String>,
    /// Dummy-fill policy.
    #[serde(default)]
    pub fill_policy: EmFillPolicy,
}

impl Eq for EmRegion {}

impl EmRegion {
    /// Default PEEC region `id` over the whole cell (`1..60 GHz`, 31 points).
    #[must_use]
    pub fn whole_cell(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            cell_name: String::new(),
            geometry: EmRegionGeometry::CellBounds,
            halo_nm: 0,
            tier: EmSolverTier::Peec,
            f_start_ghz: default_f_start(),
            f_stop_ghz: default_f_stop(),
            points: default_points(),
            afs: true,
            include_dc: true,
            keep_layers: Vec::new(),
            fill_policy: EmFillPolicy::Exclude,
        }
    }

    /// The cell this region extracts, given the owning cell.
    #[must_use]
    pub fn target_cell<'a>(&'a self, owner: &'a str) -> &'a str {
        if self.cell_name.is_empty() {
            owner
        } else {
            &self.cell_name
        }
    }

    /// `rusteda.em-port.v1` region object (`cell_name` resolved against `owner`).
    #[must_use]
    pub fn to_contract_json(&self, owner: &str) -> Value {
        let geometry = match &self.geometry {
            EmRegionGeometry::CellBounds => json!({"kind": "cell_bounds"}),
            EmRegionGeometry::BboxDbu { rect } => json!({"kind": "bbox_dbu", "rect": rect}),
            EmRegionGeometry::PolygonDbu { points } => {
                json!({"kind": "polygon_dbu", "points": points})
            }
        };
        json!({
            "id": self.id,
            "cell_name": self.target_cell(owner),
            "geometry": geometry,
            "halo_nm": self.halo_nm,
            "tier": self.tier.contract_name(),
            "f_start_ghz": self.f_start_ghz,
            "f_stop_ghz": self.f_stop_ghz,
            "points": self.points,
            "afs": self.afs,
            "include_dc": self.include_dc,
            "keep_layers": self.keep_layers,
            "fill_policy": self.fill_policy.contract_name(),
        })
    }
}

/// EM port excitation geometry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmPortKind {
    /// Single-ended edge port (default).
    #[default]
    Edge,
    /// One leg of a differential pair (`pair_port` names the partner).
    Differential,
    /// Co-calibrated internal port.
    CoCalibratedInternal,
    /// Lumped gap port.
    LumpedGap,
}

impl EmPortKind {
    /// `snake_case` name shared by both JSON schemas.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Edge => "edge",
            Self::Differential => "differential",
            Self::CoCalibratedInternal => "co_calibrated_internal",
            Self::LumpedGap => "lumped_gap",
        }
    }
}

/// Directed port edge `[x0, y0, x1, y1]` (DBU) on a named `RustEMS` stackup layer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmTerminal {
    /// `RustEMS` stackup layer name (`TopMetal2`, `Metal5`, ...).
    pub layer: String,
    /// Edge endpoints `[x0, y0, x1, y1]` in DBU.
    pub edge_dbu: [i64; 4],
    /// Outward propagation direction in degrees (`E = 0`, `N = 90`, `W = 180`, `S = 270`).
    #[serde(default)]
    pub dir_deg: f64,
    /// Optional net.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
}

impl Eq for EmTerminal {}

impl EmTerminal {
    fn validate(&self, port: &str, side: &str) -> EditResult<()> {
        if self.layer.trim().is_empty() {
            return Err(invalid(format!(
                "em port '{port}' {side} terminal has an empty layer"
            )));
        }
        let [x0, y0, x1, y1] = self.edge_dbu;
        if x0 == x1 && y0 == y1 {
            return Err(geom(format!(
                "em port '{port}' {side} terminal has a zero-length edge_dbu"
            )));
        }
        if !self.edge_dbu.iter().all(|v| fits_i32(*v)) {
            return Err(EditError::new(
                ErrorCode::CoordRange,
                format!("em port '{port}' {side} edge exceeds the GDSII 32-bit DBU range"),
            ));
        }
        if !self.dir_deg.is_finite() {
            return Err(invalid(format!(
                "em port '{port}' {side} terminal has a non-finite dir_deg"
            )));
        }
        Ok(())
    }

    /// `rustems.ports.v1` coordinate terminal (`dbu_per_um` DBU per micrometre).
    #[must_use]
    pub fn to_rustems_json(&self, dbu_per_um: u32) -> Value {
        let dbu_per_mm = f64::from(dbu_per_um) * 1000.0;
        let nm_per_dbu = 1000.0 / f64::from(dbu_per_um);
        let [x0, y0, x1, y1] = self.edge_dbu;
        let cx = 0.5 * (x0 as f64 + x1 as f64);
        let cy = 0.5 * (y0 as f64 + y1 as f64);
        let width = ((x1 - x0) as f64).hypot((y1 - y0) as f64);
        let nm = |v: i64| (v as f64 * nm_per_dbu).round() as i64;
        let mut obj = Map::new();
        obj.insert("mode".into(), "coordinate".into());
        obj.insert("layer".into(), self.layer.clone().into());
        obj.insert("x_mm".into(), (cx / dbu_per_mm).into());
        obj.insert("y_mm".into(), (cy / dbu_per_mm).into());
        obj.insert("width_mm".into(), (width / dbu_per_mm).into());
        obj.insert("edge_nm".into(), json!([nm(x0), nm(y0), nm(x1), nm(y1)]));
        obj.insert("direction_deg".into(), self.dir_deg.into());
        if let Some(net) = &self.net {
            obj.insert("net".into(), net.clone().into());
        }
        Value::Object(obj)
    }

    /// `rusteda.em-port.v1` edge object.
    #[must_use]
    pub fn to_contract_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("layer".into(), self.layer.clone().into());
        obj.insert("edge_dbu".into(), json!(self.edge_dbu));
        obj.insert("dir_deg".into(), self.dir_deg.into());
        if let Some(net) = &self.net {
            obj.insert("net".into(), net.clone().into());
        }
        Value::Object(obj)
    }
}

/// One EM port.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmPort {
    /// Unique port name within the cell.
    pub name: String,
    /// Region the port belongs to (must name a region of the same cell).
    pub region_id: String,
    /// Excitation kind.
    #[serde(default)]
    pub kind: EmPortKind,
    /// Reference impedance `[re, im]` in ohms (`Re > 0`).
    #[serde(default = "default_z0")]
    pub z0_ohm: [f64; 2],
    /// Signal terminal.
    pub positive: EmTerminal,
    /// Optional return terminal (`None` = the stackup's ground reference).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negative: Option<EmTerminal>,
    /// Differential partner port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_port: Option<String>,
    /// Schematic pin for pin-bijection checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schematic_pin: Option<String>,
    /// Reference net of the return path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_net: Option<String>,
}

impl Eq for EmPort {}

impl EmPort {
    /// `rustems.ports.v1` entry.
    #[must_use]
    pub fn to_rustems_json(&self, dbu_per_um: u32) -> Value {
        let mut obj = Map::new();
        obj.insert("name".into(), self.name.clone().into());
        obj.insert("kind".into(), self.kind.name().into());
        obj.insert("z0_ohm".into(), self.z0_ohm[0].into());
        if self.z0_ohm[1] != 0.0 {
            obj.insert("z0_complex_ohm".into(), json!(self.z0_ohm));
        }
        obj.insert("positive".into(), self.positive.to_rustems_json(dbu_per_um));
        if let Some(neg) = &self.negative {
            obj.insert("negative".into(), neg.to_rustems_json(dbu_per_um));
        }
        if let Some(p) = &self.pair_port {
            obj.insert("pair_port".into(), p.clone().into());
        }
        if let Some(p) = &self.schematic_pin {
            obj.insert("schematic_pin".into(), p.clone().into());
        }
        Value::Object(obj)
    }

    /// `rusteda.em-port.v1` port object.
    #[must_use]
    pub fn to_contract_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("name".into(), self.name.clone().into());
        obj.insert("region_id".into(), self.region_id.clone().into());
        obj.insert("kind".into(), self.kind.name().into());
        obj.insert("z0_ohm".into(), json!(self.z0_ohm));
        obj.insert("positive".into(), self.positive.to_contract_json());
        if let Some(neg) = &self.negative {
            obj.insert("negative".into(), neg.to_contract_json());
        }
        for (k, v) in [
            ("reference_net", &self.reference_net),
            ("pair_port", &self.pair_port),
            ("schematic_pin", &self.schematic_pin),
        ] {
            if let Some(v) = v {
                obj.insert(k.into(), v.clone().into());
            }
        }
        Value::Object(obj)
    }
}

/// `rustems.ports.v1` document of `ports`, in order.
#[must_use]
pub fn rustems_ports_json(ports: &[EmPort], dbu_per_um: u32) -> Value {
    json!({
        "schema": RUSTEMS_PORTS_SCHEMA,
        "ports": ports.iter().map(|p| p.to_rustems_json(dbu_per_um)).collect::<Vec<_>>(),
    })
}

/// `rusteda.em-port.v1` document of a cell (`dbu_per_micron` = `dbu_per_um`).
#[must_use]
pub fn em_port_doc_json(
    cell: &str,
    pdk: &str,
    dbu_per_um: u32,
    regions: &[EmRegion],
    ports: &[EmPort],
) -> Value {
    json!({
        "schema": EM_PORT_SCHEMA,
        "cell": cell,
        "pdk": pdk,
        "dbu_per_micron": dbu_per_um,
        "regions": regions.iter().map(|r| r.to_contract_json(cell)).collect::<Vec<_>>(),
        "ports": ports.iter().map(EmPort::to_contract_json).collect::<Vec<_>>(),
    })
}

fn invalid(msg: impl Into<String>) -> EditError {
    EditError::new(ErrorCode::InvalidOp, msg)
}

fn geom(msg: impl Into<String>) -> EditError {
    EditError::new(ErrorCode::InvalidGeometry, msg)
}

fn check_name(what: &str, name: &str) -> EditResult<()> {
    let ok =
        !name.trim().is_empty() && name.len() <= 128 && name.bytes().all(|b| b.is_ascii_graphic());
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "invalid {what} '{name}' (1..=128 printable ASCII chars, no spaces)"
        )))
    }
}

/// Validates one region in isolation.
///
/// # Errors
/// `RLAYOUT_INVALID_OP` / `RLAYOUT_INVALID_GEOMETRY` / `RLAYOUT_COORD_RANGE`.
pub fn validate_region(r: &EmRegion) -> EditResult<()> {
    check_name("em region id", &r.id)?;
    if !r.cell_name.is_empty() {
        check_name("em region cell_name", &r.cell_name)?;
    }
    if !r.f_start_ghz.is_finite()
        || !r.f_stop_ghz.is_finite()
        || r.f_start_ghz < 0.0
        || r.f_stop_ghz <= r.f_start_ghz
    {
        return Err(invalid(format!(
            "em region '{}' needs finite 0 <= f_start_ghz < f_stop_ghz (got {}..{})",
            r.id, r.f_start_ghz, r.f_stop_ghz
        )));
    }
    if r.points == 0 {
        return Err(invalid(format!("em region '{}' needs points >= 1", r.id)));
    }
    if r.halo_nm < 0 {
        return Err(invalid(format!(
            "em region '{}' halo_nm must be >= 0 (got {})",
            r.id, r.halo_nm
        )));
    }
    for l in &r.keep_layers {
        if l.trim().is_empty() {
            return Err(invalid(format!(
                "em region '{}' has an empty keep_layer",
                r.id
            )));
        }
    }
    match &r.geometry {
        EmRegionGeometry::CellBounds => {}
        EmRegionGeometry::BboxDbu { rect } => {
            if rect[0] >= rect[2] || rect[1] >= rect[3] {
                return Err(geom(format!(
                    "em region '{}' bbox [{}, {}, {}, {}] is degenerate",
                    r.id, rect[0], rect[1], rect[2], rect[3]
                )));
            }
            if !rect.iter().all(|v| fits_i32(*v)) {
                return Err(EditError::new(
                    ErrorCode::CoordRange,
                    format!("em region '{}' bbox exceeds the 32-bit DBU range", r.id),
                ));
            }
        }
        EmRegionGeometry::PolygonDbu { points } => {
            if points.len() < 3 {
                return Err(geom(format!(
                    "em region '{}' polygon needs at least 3 vertices",
                    r.id
                )));
            }
            if !points.iter().all(|p| fits_i32(p[0]) && fits_i32(p[1])) {
                return Err(EditError::new(
                    ErrorCode::CoordRange,
                    format!("em region '{}' polygon exceeds the 32-bit DBU range", r.id),
                ));
            }
            if ring_area2(points) == 0 {
                return Err(geom(format!("em region '{}' polygon has zero area", r.id)));
            }
        }
    }
    Ok(())
}

/// Validates one port in isolation (references are checked by [`validate_cell_em`]).
///
/// # Errors
/// `RLAYOUT_INVALID_OP` / `RLAYOUT_INVALID_GEOMETRY` / `RLAYOUT_COORD_RANGE`.
pub fn validate_port(p: &EmPort) -> EditResult<()> {
    check_name("em port name", &p.name)?;
    check_name("em port region_id", &p.region_id)?;
    let [re, im] = p.z0_ohm;
    if !re.is_finite() || !im.is_finite() || re <= 0.0 {
        return Err(invalid(format!(
            "em port '{}' needs a finite z0_ohm with Re > 0 (got [{re}, {im}])",
            p.name
        )));
    }
    p.positive.validate(&p.name, "positive")?;
    if let Some(n) = &p.negative {
        n.validate(&p.name, "negative")?;
    }
    if let Some(pair) = &p.pair_port {
        check_name("em pair_port", pair)?;
        if *pair == p.name {
            return Err(invalid(format!(
                "em port '{}' cannot pair with itself",
                p.name
            )));
        }
    }
    if p.kind == EmPortKind::Differential && p.pair_port.is_none() {
        return Err(invalid(format!(
            "differential em port '{}' must specify pair_port",
            p.name
        )));
    }
    Ok(())
}

/// Validates the EM metadata of one cell: every region and port, unique region ids and port
/// names, every port's `region_id` naming a region of the cell, and every `pair_port` naming a
/// port of the cell.
///
/// # Errors
/// The first violation, prefixed with the cell name.
pub fn validate_cell_em(cell_name: &str, cell: &CellDoc) -> EditResult<()> {
    if cell.em_regions.is_empty() && cell.em_ports.is_empty() {
        return Ok(());
    }
    let ctx = |e: EditError| EditError::new(e.code, format!("cell '{cell_name}': {}", e.message));
    let mut ids = BTreeSet::new();
    for r in &cell.em_regions {
        validate_region(r).map_err(ctx)?;
        if !ids.insert(r.id.as_str()) {
            return Err(EditError::new(
                ErrorCode::NameConflict,
                format!("cell '{cell_name}': duplicate em region id '{}'", r.id),
            ));
        }
    }
    let mut names = BTreeSet::new();
    for p in &cell.em_ports {
        validate_port(p).map_err(ctx)?;
        if !names.insert(p.name.as_str()) {
            return Err(EditError::new(
                ErrorCode::NameConflict,
                format!("cell '{cell_name}': duplicate em port '{}'", p.name),
            ));
        }
        if !ids.contains(p.region_id.as_str()) {
            return Err(EditError::new(
                ErrorCode::UidNotFound,
                format!(
                    "cell '{cell_name}': em port '{}' references unknown region '{}'",
                    p.name, p.region_id
                ),
            ));
        }
    }
    for p in &cell.em_ports {
        if let Some(pair) = &p.pair_port {
            if !names.contains(pair.as_str()) {
                return Err(EditError::new(
                    ErrorCode::UidNotFound,
                    format!(
                        "cell '{cell_name}': em port '{}' references unknown pair_port '{pair}'",
                        p.name
                    ),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(name: &str) -> EmPort {
        EmPort {
            name: name.into(),
            region_id: "default".into(),
            kind: EmPortKind::Edge,
            z0_ohm: [50.0, 0.0],
            positive: EmTerminal {
                layer: "TopMetal2".into(),
                edge_dbu: [0, 0, 0, 5000],
                dir_deg: 180.0,
                net: None,
            },
            negative: None,
            pair_port: None,
            schematic_pin: Some(name.into()),
            reference_net: None,
        }
    }

    #[test]
    fn rustems_terminal_is_exact_nm() {
        let v = port("P1").to_rustems_json(1000);
        assert_eq!(v["positive"]["edge_nm"], json!([0, 0, 0, 5000]));
        assert_eq!(v["positive"]["width_mm"], json!(0.005));
        assert_eq!(v["positive"]["mode"], json!("coordinate"));
        assert!(v.get("z0_complex_ohm").is_none());
        let mut c = port("P1");
        c.z0_ohm = [25.0, 5.0];
        assert_eq!(
            c.to_rustems_json(1000)["z0_complex_ohm"],
            json!([25.0, 5.0])
        );
    }

    #[test]
    fn cell_validation_is_fail_closed() {
        let mut cell = CellDoc::default();
        cell.em_regions.push(EmRegion::whole_cell("default"));
        cell.em_ports.push(port("P1"));
        assert!(validate_cell_em("C", &cell).is_ok());
        let mut bad = cell.clone();
        bad.em_ports[0].region_id = "nope".into();
        assert!(validate_cell_em("C", &bad).is_err());
        let mut bad = cell.clone();
        bad.em_ports.push(port("P1"));
        assert!(validate_cell_em("C", &bad).is_err());
        let mut bad = cell.clone();
        bad.em_ports[0].kind = EmPortKind::Differential;
        assert!(validate_cell_em("C", &bad).is_err());
        bad.em_ports[0].pair_port = Some("P9".into());
        assert!(validate_cell_em("C", &bad).is_err());
        let mut bad = cell.clone();
        bad.em_regions[0].f_stop_ghz = f64::NAN;
        assert!(validate_cell_em("C", &bad).is_err());
        let mut bad = cell;
        bad.em_regions[0].geometry = EmRegionGeometry::BboxDbu {
            rect: [0, 0, 0, 10],
        };
        assert!(validate_cell_em("C", &bad).is_err());
    }

    #[test]
    fn fill_policy_accepts_include_dummy_alias() {
        let r: EmRegion =
            serde_json::from_str(r#"{"id":"a","fill_policy":"include_dummy"}"#).unwrap();
        assert_eq!(r.fill_policy, EmFillPolicy::Include);
        assert_eq!(r.tier, EmSolverTier::Peec);
        assert_eq!(r.points, 31);
    }
}
