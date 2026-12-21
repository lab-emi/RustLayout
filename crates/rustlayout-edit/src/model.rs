// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `.rlayout` editable document model (`rustlayout.design.v1`).
//!
//! The document is the editable source of truth. Every cell is held behind an [`Arc`] so a
//! snapshot of the whole document is `O(cells)` pointer copies and an edit clones only the cells
//! it touches (copy-on-write). Every record list inside a cell is kept sorted by `uid`, and `uid`s
//! are unique across all record kinds of one cell, so serialization is canonical.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::em::{EmPort, EmRegion};
use crate::error::{EditError, EditResult, ErrorCode};

/// Document schema identifier.
pub const DESIGN_SCHEMA: &str = "rustlayout.design.v1";
/// Default database grid: 1000 DBU per micrometer (1 nm DBU).
pub const DEFAULT_DBU_PER_UM: u32 = 1000;

const fn default_dbu_per_um() -> u32 {
    DEFAULT_DBU_PER_UM
}

const fn is_false(v: &bool) -> bool {
    !*v
}

const fn is_zero_i16(v: &i16) -> bool {
    *v == 0
}

/// Complete editable layout document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayoutDoc {
    /// Always [`DESIGN_SCHEMA`].
    pub schema: String,
    /// Optional PDK identifier (`ihp-sg13g2`, `sky130A`, `gf180mcuD`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdk: Option<String>,
    /// Database units per micrometer (`1000` = 1 nm DBU).
    #[serde(default = "default_dbu_per_um")]
    pub dbu_per_um: u32,
    /// Primary top cell name.
    pub top_cell: String,
    /// All cells by name (copy-on-write).
    #[serde(default)]
    pub cells: BTreeMap<String, Arc<CellDoc>>,
    /// Optional floorplan / interface contract (outline + locked pin slots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<ContractMeta>,
}

/// One editable cell. All record vectors are sorted by `uid`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellDoc {
    /// Geometric shapes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shapes: Vec<ShapeRec>,
    /// Pins (pin rectangle + label).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<PinRec>,
    /// Free text labels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub texts: Vec<TextRec>,
    /// Child cell placements.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<InstanceRec>,
    /// Layout constraints (symmetry, matching, keepouts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<ConstraintRec>,
    /// Provenance when the cell was created by `import_cell`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<CellOrigin>,
    /// Named device terminals (metadata only, never streamed to GDSII). Sorted by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terminals: Vec<TerminalRec>,
    /// Generator provenance when the cell is a content-addressed parametric (PCell) master.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generator: Option<GeneratorMeta>,
    /// EM extraction regions (`rusteda.em-port.v1`), in definition order. Metadata only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub em_regions: Vec<EmRegion>,
    /// EM ports (`rusteda.em-port.v1`), in port order. Metadata only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub em_ports: Vec<EmPort>,
}

/// Named device terminal: the exact contact landing rectangle a route attaches to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalRec {
    /// Terminal name (`D`, `G`, `S`, `B`, `PLUS`, `MINUS`, or a net name for matched arrays).
    pub name: String,
    /// GDSII layer of the landing shape.
    pub layer: u16,
    /// GDSII datatype of the landing shape.
    pub purpose: u16,
    /// Landing rectangle `[x0, y0, x1, y1]` in master-cell DBU.
    pub rect: [i64; 4],
}

/// Provenance of a generated parametric master cell.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratorMeta {
    /// PDK identifier the geometry was generated for.
    pub pdk: String,
    /// Generator kind (e.g. `sg13_lv_nmos`, `rhigh`, `cap_cmim`, `via_stack`).
    pub kind: String,
    /// Normalized generator parameters.
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    /// `sha256:<hex>` content address of `(pdk, kind, params, generator version)`.
    pub content_sha256: String,
}

/// Which end of a route path is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteEnd {
    /// First spine vertex.
    Start,
    /// Last spine vertex.
    End,
}

/// Attachment of a route end (or a via stack) to a named terminal of a sibling instance.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TermRef {
    /// Instance uid in the same cell.
    pub inst: String,
    /// Terminal name on the instance's master.
    pub terminal: String,
    /// Attached path end (ignored for via stack instances).
    #[serde(default = "default_route_end")]
    pub end: RouteEnd,
}

const fn default_route_end() -> RouteEnd {
    RouteEnd::End
}

/// Provenance of an imported cell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellOrigin {
    /// `sha256:<hex>` of the imported GDSII file bytes.
    pub gds_sha256: String,
    /// Cell name inside the source GDSII library.
    pub source_cell: String,
}

/// Geometric shape on one `(layer, purpose)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShapeRec {
    /// Stable unique id within the cell.
    pub uid: String,
    /// GDSII layer number.
    pub layer: u16,
    /// GDSII datatype ("purpose").
    pub purpose: u16,
    /// Optional net annotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
    /// Locked shapes reject geometric edits and deletion.
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
    /// Geometry payload.
    pub geom: Geometry,
    /// Terminal attachments of route ends (sorted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attach: Vec<TermRef>,
}

/// Shape geometry in integer DBU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Geometry {
    /// Axis-aligned rectangle with `x0 < x1`, `y0 < y1`.
    Rect {
        /// Left.
        x0: i64,
        /// Bottom.
        y0: i64,
        /// Right.
        x1: i64,
        /// Top.
        y1: i64,
    },
    /// Simple polygon ring (open: the closing vertex is implicit).
    Polygon {
        /// Ring vertices.
        pts: Vec<[i64; 2]>,
    },
    /// Wire path along a spine.
    Path {
        /// Spine vertices.
        pts: Vec<[i64; 2]>,
        /// Full width in DBU (`> 0`).
        width: i64,
        /// End-cap style.
        #[serde(default)]
        end_type: PathEndType,
    },
}

/// Path end-cap style (GDSII `PATHTYPE` 0/1/2/4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathEndType {
    /// Flush ends (`PATHTYPE 0`).
    #[default]
    Flush,
    /// Round ends (`PATHTYPE 1`).
    Round,
    /// Half-width square extension (`PATHTYPE 2`).
    Square,
    /// Custom begin/end extensions (`PATHTYPE 4`).
    Custom {
        /// Begin extension in DBU.
        bgn_ext: i64,
        /// End extension in DBU.
        end_ext: i64,
    },
}

impl PathEndType {
    /// GDSII `(PATHTYPE, BGNEXTN, ENDEXTN)`.
    #[must_use]
    pub const fn gds(self) -> (u8, i64, i64) {
        match self {
            Self::Flush => (0, 0, 0),
            Self::Round => (1, 0, 0),
            Self::Square => (2, 0, 0),
            Self::Custom { bgn_ext, end_ext } => (4, bgn_ext, end_ext),
        }
    }
}

/// Pin signal direction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinDirection {
    /// Input.
    Input,
    /// Output.
    Output,
    /// Bidirectional (default).
    #[default]
    Inout,
}

/// Pin usage class.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinUse {
    /// Digital / generic signal (default).
    #[default]
    Signal,
    /// Analog signal.
    Analog,
    /// Power supply.
    Power,
    /// Ground.
    Ground,
    /// Clock.
    Clock,
}

/// Pin: a rectangle on a pin `(layer, purpose)` plus its label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinRec {
    /// Stable unique id within the cell.
    pub uid: String,
    /// Pin / terminal name (emitted as a GDSII `TEXT` at the rectangle center).
    pub name: String,
    /// GDSII layer.
    pub layer: u16,
    /// GDSII datatype.
    pub purpose: u16,
    /// `[x0, y0, x1, y1]` with `x0 < x1`, `y0 < y1`.
    pub rect: [i64; 4],
    /// Signal direction.
    #[serde(default)]
    pub direction: PinDirection,
    /// Usage class.
    #[serde(default)]
    pub pin_use: PinUse,
    /// Optional net (defaults to the pin name downstream).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
}

/// Free text label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextRec {
    /// Stable unique id within the cell.
    pub uid: String,
    /// Label string.
    pub text: String,
    /// GDSII layer.
    pub layer: u16,
    /// GDSII texttype.
    pub purpose: u16,
    /// Anchor `[x, y]`.
    pub pos: [i64; 2],
}

/// Parametric cell reference (Phase 6 PCell / SDL hook).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PcellRef {
    /// Generator kind (e.g. `ihp_sg13g2.nmos`).
    pub kind: String,
    /// Generator parameters (stringly typed, sorted).
    #[serde(default)]
    pub params: BTreeMap<String, String>,
}

/// Regular array placement (`AREF`). Pitches are per-step vectors in parent coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArraySpec {
    /// Columns (`>= 1`).
    pub cols: u16,
    /// Rows (`>= 1`).
    pub rows: u16,
    /// Displacement between adjacent columns.
    pub col_pitch: [i64; 2],
    /// Displacement between adjacent rows.
    pub row_pitch: [i64; 2],
}

/// Child cell placement. Orientation follows GDSII: optional mirror about the X axis, then a
/// counter-clockwise rotation by `angle_deg`, then translation by `origin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceRec {
    /// Stable unique id within the cell.
    pub uid: String,
    /// Instance name (unique among the cell's instances).
    pub name: String,
    /// Referenced (master) cell name.
    pub cell: String,
    /// Placement origin.
    pub origin: [i64; 2],
    /// Mirror about the X axis before rotation (`STRANS` bit 15).
    #[serde(default, skip_serializing_if = "is_false")]
    pub mirror_x: bool,
    /// Counter-clockwise rotation: `0`, `90`, `180`, or `270`.
    #[serde(default, skip_serializing_if = "is_zero_i16")]
    pub angle_deg: i16,
    /// Locked instances reject geometric edits and deletion.
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
    /// Optional `RustSchem` instance uid (schematic-driven layout correspondence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schem_uid: Option<String>,
    /// Optional PCell generator reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pcell: Option<PcellRef>,
    /// Optional array placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub array: Option<ArraySpec>,
    /// Terminal-to-net connectivity from the schematic (schematic-driven layout).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub conns: BTreeMap<String, String>,
    /// Attachment of a via-stack instance to a sibling instance terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach: Option<TermRef>,
}

/// Axis of a symmetry constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymmetryAxis {
    /// Mirror about the vertical line `x = coord`.
    Vertical,
    /// Mirror about the horizontal line `y = coord`.
    Horizontal,
}

/// Constraint payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Constraint {
    /// Members are placed symmetrically about an axis.
    Symmetry {
        /// Axis orientation.
        axis: SymmetryAxis,
        /// Axis coordinate in DBU.
        coord: i64,
        /// Member record uids.
        members: Vec<String>,
    },
    /// Members form a matched group (same orientation / environment).
    MatchGroup {
        /// Member record uids.
        members: Vec<String>,
    },
    /// Keepout region.
    Keepout {
        /// `[x0, y0, x1, y1]`.
        rect: [i64; 4],
        /// Blocked `[layer, purpose]` pairs (empty = all layers).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        layers: Vec<[u16; 2]>,
    },
    /// Free-form named constraint.
    Custom {
        /// Constraint name.
        name: String,
        /// Parameters.
        #[serde(default)]
        params: BTreeMap<String, String>,
    },
}

/// Constraint record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConstraintRec {
    /// Stable unique id within the cell.
    pub uid: String,
    /// Payload.
    pub rule: Constraint,
}

/// Locked interface pin slot of a floorplan contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractPinSlot {
    /// Pin name.
    pub name: String,
    /// GDSII layer.
    pub layer: u16,
    /// GDSII datatype.
    pub purpose: u16,
    /// Slot rectangle `[x0, y0, x1, y1]` in top-cell DBU.
    pub rect: [i64; 4],
    /// Whether the slot is locked by the integrator.
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
    /// Optional direction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<PinDirection>,
}

/// Floorplan / interface contract metadata (Tier 1 locked shell).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractMeta {
    /// Outline `[width, height]` in DBU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_dbu: Option<[i64; 2]>,
    /// Interface pin slots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<ContractPinSlot>,
    /// `interface_rev` of the abstract the contract was derived from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface_rev: Option<String>,
    /// Source contract path or id, informational.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Kind of a record addressed by `uid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    /// [`ShapeRec`].
    Shape,
    /// [`PinRec`].
    Pin,
    /// [`TextRec`].
    Text,
    /// [`InstanceRec`].
    Instance,
    /// [`ConstraintRec`].
    Constraint,
}

impl CellDoc {
    /// Looks up which record list holds `uid`.
    #[must_use]
    pub fn kind_of(&self, uid: &str) -> Option<RecordKind> {
        if self.shape_index(uid).is_ok() {
            Some(RecordKind::Shape)
        } else if self.pin_index(uid).is_ok() {
            Some(RecordKind::Pin)
        } else if self.text_index(uid).is_ok() {
            Some(RecordKind::Text)
        } else if self.instance_index(uid).is_ok() {
            Some(RecordKind::Instance)
        } else if self.constraint_index(uid).is_ok() {
            Some(RecordKind::Constraint)
        } else {
            None
        }
    }

    /// Binary search into `shapes`.
    ///
    /// # Errors
    /// Returns the insertion point when absent.
    pub fn shape_index(&self, uid: &str) -> Result<usize, usize> {
        self.shapes.binary_search_by(|r| r.uid.as_str().cmp(uid))
    }

    /// Binary search into `pins`.
    ///
    /// # Errors
    /// Returns the insertion point when absent.
    pub fn pin_index(&self, uid: &str) -> Result<usize, usize> {
        self.pins.binary_search_by(|r| r.uid.as_str().cmp(uid))
    }

    /// Binary search into `texts`.
    ///
    /// # Errors
    /// Returns the insertion point when absent.
    pub fn text_index(&self, uid: &str) -> Result<usize, usize> {
        self.texts.binary_search_by(|r| r.uid.as_str().cmp(uid))
    }

    /// Binary search into `instances`.
    ///
    /// # Errors
    /// Returns the insertion point when absent.
    pub fn instance_index(&self, uid: &str) -> Result<usize, usize> {
        self.instances.binary_search_by(|r| r.uid.as_str().cmp(uid))
    }

    /// Binary search into `constraints`.
    ///
    /// # Errors
    /// Returns the insertion point when absent.
    pub fn constraint_index(&self, uid: &str) -> Result<usize, usize> {
        self.constraints
            .binary_search_by(|r| r.uid.as_str().cmp(uid))
    }

    /// Shape by uid.
    #[must_use]
    pub fn shape(&self, uid: &str) -> Option<&ShapeRec> {
        self.shape_index(uid).ok().map(|i| &self.shapes[i])
    }

    /// Pin by uid.
    #[must_use]
    pub fn pin(&self, uid: &str) -> Option<&PinRec> {
        self.pin_index(uid).ok().map(|i| &self.pins[i])
    }

    /// Instance by uid.
    #[must_use]
    pub fn instance(&self, uid: &str) -> Option<&InstanceRec> {
        self.instance_index(uid).ok().map(|i| &self.instances[i])
    }

    /// Terminal by name.
    #[must_use]
    pub fn terminal(&self, name: &str) -> Option<&TerminalRec> {
        self.terminals
            .binary_search_by(|t| t.name.as_str().cmp(name))
            .ok()
            .map(|i| &self.terminals[i])
    }

    /// Total record count across all kinds.
    #[must_use]
    pub fn record_count(&self) -> usize {
        self.shapes.len()
            + self.pins.len()
            + self.texts.len()
            + self.instances.len()
            + self.constraints.len()
    }

    /// Whether all record lists are strictly sorted by uid.
    #[must_use]
    pub fn is_sorted(&self) -> bool {
        self.shapes.is_sorted_by(|a, b| a.uid < b.uid)
            && self.pins.is_sorted_by(|a, b| a.uid < b.uid)
            && self.texts.is_sorted_by(|a, b| a.uid < b.uid)
            && self.instances.is_sorted_by(|a, b| a.uid < b.uid)
            && self.constraints.is_sorted_by(|a, b| a.uid < b.uid)
    }

    /// Sorts every record list by uid.
    pub fn sort_records(&mut self) {
        self.shapes.sort_by(|a, b| a.uid.cmp(&b.uid));
        self.pins.sort_by(|a, b| a.uid.cmp(&b.uid));
        self.texts.sort_by(|a, b| a.uid.cmp(&b.uid));
        self.instances.sort_by(|a, b| a.uid.cmp(&b.uid));
        self.constraints.sort_by(|a, b| a.uid.cmp(&b.uid));
    }

    /// Whether two cells are equal ignoring their EM regions / ports (user-editable metadata
    /// that never changes generated geometry).
    #[must_use]
    pub fn eq_ignoring_em(&self, other: &Self) -> bool {
        self.shapes == other.shapes
            && self.pins == other.pins
            && self.texts == other.texts
            && self.instances == other.instances
            && self.constraints == other.constraints
            && self.origin == other.origin
            && self.terminals == other.terminals
            && self.generator == other.generator
    }

    /// EM region by id.
    #[must_use]
    pub fn em_region(&self, id: &str) -> Option<&EmRegion> {
        self.em_regions.iter().find(|r| r.id == id)
    }

    /// EM port by name.
    #[must_use]
    pub fn em_port(&self, name: &str) -> Option<&EmPort> {
        self.em_ports.iter().find(|p| p.name == name)
    }

    /// Names of directly referenced master cells.
    #[must_use]
    pub fn masters(&self) -> BTreeSet<&str> {
        self.instances.iter().map(|i| i.cell.as_str()).collect()
    }
}

/// Inclusive signed 32-bit GDSII coordinate check.
#[must_use]
pub const fn fits_i32(v: i64) -> bool {
    v >= i32::MIN as i64 && v <= i32::MAX as i64
}

pub(crate) fn check_coord(v: i64, what: &str) -> EditResult<()> {
    if fits_i32(v) {
        Ok(())
    } else {
        Err(EditError::new(
            ErrorCode::CoordRange,
            format!("{what} coordinate {v} exceeds the GDSII signed 32-bit DBU range"),
        ))
    }
}

pub(crate) fn check_rect(r: [i64; 4], what: &str) -> EditResult<()> {
    for v in r {
        check_coord(v, what)?;
    }
    if r[0] >= r[2] || r[1] >= r[3] {
        return Err(EditError::new(
            ErrorCode::InvalidGeometry,
            format!(
                "{what} rectangle [{}, {}, {}, {}] must satisfy x0 < x1 and y0 < y1",
                r[0], r[1], r[2], r[3]
            ),
        ));
    }
    Ok(())
}

/// Twice the signed area of a ring (exact, `i128`).
#[must_use]
pub fn ring_area2(pts: &[[i64; 2]]) -> i128 {
    let n = pts.len();
    let mut acc: i128 = 0;
    for i in 0..n {
        let [x0, y0] = pts[i];
        let [x1, y1] = pts[(i + 1) % n];
        acc += i128::from(x0) * i128::from(y1) - i128::from(x1) * i128::from(y0);
    }
    acc
}

/// Validates the payload of a geometry (`what` names it in errors).
pub(crate) fn check_geometry(g: &Geometry, what: &str) -> EditResult<()> {
    match g {
        Geometry::Rect { x0, y0, x1, y1 } => check_rect([*x0, *y0, *x1, *y1], what),
        Geometry::Polygon { pts } => {
            if pts.len() < 3 {
                return Err(EditError::new(
                    ErrorCode::InvalidGeometry,
                    format!("{what} polygon needs at least 3 vertices"),
                ));
            }
            if pts.first() == pts.last() {
                return Err(EditError::new(
                    ErrorCode::InvalidGeometry,
                    format!("{what} polygon ring must be open (omit the closing vertex)"),
                ));
            }
            if pts.len() > 8000 {
                return Err(EditError::new(
                    ErrorCode::InvalidGeometry,
                    format!("{what} polygon exceeds 8000 vertices"),
                ));
            }
            for p in pts {
                check_coord(p[0], what)?;
                check_coord(p[1], what)?;
            }
            if ring_area2(pts) == 0 {
                return Err(EditError::new(
                    ErrorCode::InvalidGeometry,
                    format!("{what} polygon has zero area"),
                ));
            }
            Ok(())
        }
        Geometry::Path {
            pts,
            width,
            end_type,
        } => {
            if pts.is_empty() {
                return Err(EditError::new(
                    ErrorCode::InvalidGeometry,
                    format!("{what} path needs at least one spine vertex"),
                ));
            }
            if pts.len() > 8000 {
                return Err(EditError::new(
                    ErrorCode::InvalidGeometry,
                    format!("{what} path exceeds 8000 vertices"),
                ));
            }
            if *width <= 0 || !fits_i32(*width) {
                return Err(EditError::new(
                    ErrorCode::InvalidGeometry,
                    format!("{what} path width {width} must be positive and fit 32 bits"),
                ));
            }
            if let PathEndType::Custom { bgn_ext, end_ext } = end_type {
                check_coord(*bgn_ext, what)?;
                check_coord(*end_ext, what)?;
            }
            for p in pts {
                check_coord(p[0], what)?;
                check_coord(p[1], what)?;
            }
            Ok(())
        }
    }
}

pub(crate) fn check_uid_syntax(uid: &str) -> EditResult<()> {
    let ok = !uid.is_empty()
        && uid.len() <= 128
        && uid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'));
    if ok {
        Ok(())
    } else {
        Err(EditError::new(
            ErrorCode::UidConflict,
            format!("invalid uid '{uid}' (1..=128 chars of [A-Za-z0-9_.:-])"),
        ))
    }
}

pub(crate) fn check_cell_name(name: &str) -> EditResult<()> {
    let ok = !name.is_empty() && name.len() <= 512 && name.bytes().all(|b| b.is_ascii_graphic());
    if ok {
        Ok(())
    } else {
        Err(EditError::new(
            ErrorCode::InvalidOp,
            format!("invalid cell name '{name}' (1..=512 printable ASCII chars, no spaces)"),
        ))
    }
}

pub(crate) fn normalize_angle(angle_deg: i64) -> EditResult<i16> {
    if angle_deg.rem_euclid(90) != 0 {
        return Err(EditError::new(
            ErrorCode::InvalidOp,
            format!("angle {angle_deg} must be a multiple of 90 degrees"),
        ));
    }
    Ok(angle_deg.rem_euclid(360) as i16)
}

impl LayoutDoc {
    /// Creates an empty document holding only an empty `top_cell`.
    ///
    /// # Errors
    /// Rejects an invalid cell name or `dbu_per_um == 0`.
    pub fn new(top_cell: &str, pdk: Option<String>, dbu_per_um: u32) -> EditResult<Self> {
        check_cell_name(top_cell)?;
        if dbu_per_um == 0 {
            return Err(EditError::new(
                ErrorCode::InvalidOp,
                "dbu_per_um must be positive",
            ));
        }
        let mut cells = BTreeMap::new();
        cells.insert(top_cell.to_owned(), Arc::new(CellDoc::default()));
        Ok(Self {
            schema: DESIGN_SCHEMA.to_owned(),
            pdk,
            dbu_per_um,
            top_cell: top_cell.to_owned(),
            cells,
            contract: None,
        })
    }

    /// Cell by name.
    #[must_use]
    pub fn cell(&self, name: &str) -> Option<&CellDoc> {
        self.cells.get(name).map(AsRef::as_ref)
    }

    /// Total record count across all cells.
    #[must_use]
    pub fn record_count(&self) -> usize {
        self.cells.values().map(|c| c.record_count()).sum()
    }

    /// Whether `ancestor` (transitively) instantiates `descendant`, or they are equal.
    #[must_use]
    pub fn reaches(&self, ancestor: &str, descendant: &str) -> bool {
        if ancestor == descendant {
            return true;
        }
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut stack: Vec<&str> = vec![ancestor];
        while let Some(name) = stack.pop() {
            if !seen.insert(name) {
                continue;
            }
            let Some(cell) = self.cells.get(name) else {
                continue;
            };
            for m in cell.masters() {
                if m == descendant {
                    return true;
                }
                stack.push(m);
            }
        }
        false
    }

    /// Sorts every cell's records by uid (copy-on-write only for unsorted cells).
    pub fn canonicalize(&mut self) {
        for cell in self.cells.values_mut() {
            if !cell.is_sorted() {
                Arc::make_mut(cell).sort_records();
            }
        }
    }

    /// Full structural validation (schema, names, uid uniqueness, geometry, hierarchy).
    ///
    /// # Errors
    /// Returns the first violation found.
    pub fn validate(&self) -> EditResult<()> {
        if self.schema != DESIGN_SCHEMA {
            return Err(EditError::new(
                ErrorCode::Schema,
                format!(
                    "unsupported document schema '{}' (expected '{DESIGN_SCHEMA}')",
                    self.schema
                ),
            ));
        }
        if self.dbu_per_um == 0 {
            return Err(EditError::new(
                ErrorCode::Parse,
                "dbu_per_um must be positive",
            ));
        }
        if !self.cells.contains_key(&self.top_cell) {
            return Err(EditError::new(
                ErrorCode::CellNotFound,
                format!("top_cell '{}' is not defined", self.top_cell),
            ));
        }
        for (name, cell) in &self.cells {
            check_cell_name(name)?;
            let mut uids: BTreeSet<&str> = BTreeSet::new();
            let mut inst_names: BTreeSet<&str> = BTreeSet::new();
            let all = cell
                .shapes
                .iter()
                .map(|r| r.uid.as_str())
                .chain(cell.pins.iter().map(|r| r.uid.as_str()))
                .chain(cell.texts.iter().map(|r| r.uid.as_str()))
                .chain(cell.instances.iter().map(|r| r.uid.as_str()))
                .chain(cell.constraints.iter().map(|r| r.uid.as_str()));
            for uid in all {
                check_uid_syntax(uid)?;
                if !uids.insert(uid) {
                    return Err(EditError::new(
                        ErrorCode::UidConflict,
                        format!("duplicate uid '{uid}' in cell '{name}'"),
                    ));
                }
            }
            for s in &cell.shapes {
                check_geometry(&s.geom, &format!("{name}/{}", s.uid))?;
            }
            for p in &cell.pins {
                check_rect(p.rect, &format!("{name}/{}", p.uid))?;
            }
            for (i, t) in cell.terminals.iter().enumerate() {
                check_rect(t.rect, &format!("{name}/terminal {}", t.name))?;
                if t.name.is_empty() || (i > 0 && cell.terminals[i - 1].name >= t.name) {
                    return Err(EditError::new(
                        ErrorCode::Parse,
                        format!("cell '{name}' terminals must have unique names sorted ascending"),
                    ));
                }
            }
            for t in &cell.texts {
                check_coord(t.pos[0], &t.uid)?;
                check_coord(t.pos[1], &t.uid)?;
            }
            crate::em::validate_cell_em(name, cell)?;
            for inst in &cell.instances {
                if !self.cells.contains_key(&inst.cell) {
                    return Err(EditError::new(
                        ErrorCode::CellNotFound,
                        format!(
                            "instance '{}' in '{name}' references missing cell '{}'",
                            inst.uid, inst.cell
                        ),
                    ));
                }
                if !inst_names.insert(inst.name.as_str()) {
                    return Err(EditError::new(
                        ErrorCode::NameConflict,
                        format!("duplicate instance name '{}' in cell '{name}'", inst.name),
                    ));
                }
                if !matches!(inst.angle_deg, 0 | 90 | 180 | 270) {
                    return Err(EditError::new(
                        ErrorCode::Parse,
                        format!("instance '{}' angle_deg must be 0/90/180/270", inst.uid),
                    ));
                }
                check_coord(inst.origin[0], &inst.uid)?;
                check_coord(inst.origin[1], &inst.uid)?;
                if let Some(a) = inst.array {
                    check_array(&a, inst.origin, &inst.uid)?;
                }
            }
        }
        for name in self.cells.keys() {
            for m in self.cells[name].masters() {
                if self.reaches(m, name) {
                    return Err(EditError::new(
                        ErrorCode::HierarchyCycle,
                        format!("cell '{name}' participates in a hierarchy cycle via '{m}'"),
                    ));
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn check_array(a: &ArraySpec, origin: [i64; 2], what: &str) -> EditResult<()> {
    if a.cols == 0 || a.rows == 0 || a.cols > 32767 || a.rows > 32767 {
        return Err(EditError::new(
            ErrorCode::InvalidOp,
            format!("{what} array cols/rows must be within 1..=32767"),
        ));
    }
    let cv = [
        i64::from(a.cols).saturating_mul(a.col_pitch[0]),
        i64::from(a.cols).saturating_mul(a.col_pitch[1]),
    ];
    let rv = [
        i64::from(a.rows).saturating_mul(a.row_pitch[0]),
        i64::from(a.rows).saturating_mul(a.row_pitch[1]),
    ];
    for v in [
        origin[0].saturating_add(cv[0]),
        origin[1].saturating_add(cv[1]),
        origin[0].saturating_add(rv[0]),
        origin[1].saturating_add(rv[1]),
    ] {
        check_coord(v, what)?;
    }
    Ok(())
}
