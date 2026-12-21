// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `rustlayout.edit.v1` transactional op set shared identically by the GUI and the CLI.
//!
//! ```json
//! { "schema": "rustlayout.edit.v1", "base_rev": "sha256:...",
//!   "ops": [ { "op": "add_rect", "cell": "TOP", "layer": 8, "purpose": 0,
//!              "rect": [0, 0, 1000, 200] } ] }
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::em::{EmPort, EmRegion};
use crate::error::{EditError, EditResult, ErrorCode};
use crate::model::{
    ArraySpec, Constraint, ContractMeta, PathEndType, PcellRef, PinDirection, PinUse, RecordKind,
    TermRef,
};
use crate::provider::{DeviceProvider, RouteOptions, RouteProvider};

/// Edit batch schema identifier.
pub const EDIT_SCHEMA: &str = "rustlayout.edit.v1";

/// Mirror axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorAxis {
    /// Reflect across the horizontal line `y = about` (`y -> 2*about - y`).
    X,
    /// Reflect across the vertical line `x = about` (`x -> 2*about - x`).
    Y,
}

/// Rectangle / bounding-box edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    /// `x0` (min X).
    Left,
    /// `x1` (max X).
    Right,
    /// `y0` (min Y).
    Bottom,
    /// `y1` (max Y).
    Top,
}

/// Side of a reference bounding box.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// Toward -X.
    Left,
    /// Toward +X (default).
    #[default]
    Right,
    /// Toward +Y.
    Above,
    /// Toward -Y.
    Below,
}

/// Cross-axis alignment for `place_relative`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossAlign {
    /// Align min edges (bottom / left) (default).
    #[default]
    Start,
    /// Align centers.
    Center,
    /// Align max edges (top / right).
    End,
}

/// Edge or center line used by `align`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlignEdge {
    /// Bounding-box min X.
    Left,
    /// Bounding-box max X.
    Right,
    /// Bounding-box min Y.
    Bottom,
    /// Bounding-box max Y.
    Top,
    /// Bounding-box center X.
    CenterX,
    /// Bounding-box center Y.
    CenterY,
}

/// One device of a matched group (`common_centroid` / `interdigitate`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchedDevice {
    /// Device label used in the pattern (`A`, `B`, ...) and in terminal names.
    pub label: String,
    /// Per-device generator parameters (`w`, `ng`, ...).
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    /// Terminal-to-net map (`D`, `G`, `S`, `B`).
    #[serde(default)]
    pub conns: BTreeMap<String, String>,
    /// Optional schematic uid of the device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schem_uid: Option<String>,
}

/// One atomic layout edit operation. `cell` always names the cell being edited. Any omitted
/// `uid` is derived deterministically from `(base_rev, op_index, op kind)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum LayoutOp {
    /// Creates a new empty cell.
    CreateCell {
        /// New cell name.
        name: String,
    },
    /// Sets the document's primary top cell.
    SetTopCell {
        /// Existing cell.
        cell: String,
    },
    /// Adds an axis-aligned rectangle `[x0, y0, x1, y1]` (corners in any order).
    AddRect {
        /// Target cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// GDSII layer.
        layer: u16,
        /// GDSII datatype.
        #[serde(default)]
        purpose: u16,
        /// Corners.
        rect: [i64; 4],
        /// Optional net.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net: Option<String>,
    },
    /// Adds a polygon ring (open; closing vertex implicit).
    AddPolygon {
        /// Target cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// GDSII layer.
        layer: u16,
        /// GDSII datatype.
        #[serde(default)]
        purpose: u16,
        /// Ring vertices.
        pts: Vec<[i64; 2]>,
        /// Optional net.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net: Option<String>,
    },
    /// Adds a wire path.
    AddPath {
        /// Target cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// GDSII layer.
        layer: u16,
        /// GDSII datatype.
        #[serde(default)]
        purpose: u16,
        /// Spine.
        pts: Vec<[i64; 2]>,
        /// Width in DBU.
        width: i64,
        /// End caps.
        #[serde(default)]
        end_type: PathEndType,
        /// Optional net.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net: Option<String>,
    },
    /// Adds a pin rectangle + label.
    AddPin {
        /// Target cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// Pin name.
        name: String,
        /// GDSII layer.
        layer: u16,
        /// GDSII datatype.
        #[serde(default)]
        purpose: u16,
        /// Corners.
        rect: [i64; 4],
        /// Direction.
        #[serde(default)]
        direction: PinDirection,
        /// Usage.
        #[serde(default)]
        pin_use: PinUse,
        /// Optional net.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net: Option<String>,
    },
    /// Adds a text label.
    AddText {
        /// Target cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// Label string.
        text: String,
        /// GDSII layer.
        layer: u16,
        /// GDSII texttype.
        #[serde(default)]
        purpose: u16,
        /// Anchor.
        pos: [i64; 2],
    },
    /// Places an instance of `master` inside `cell`.
    PlaceInstance {
        /// Parent cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// Optional instance name (defaults to `I_<uid>`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Referenced cell.
        master: String,
        /// Origin.
        #[serde(default)]
        origin: [i64; 2],
        /// Mirror about X before rotation.
        #[serde(default)]
        mirror_x: bool,
        /// Rotation (multiple of 90).
        #[serde(default)]
        angle_deg: i16,
        /// Optional schematic correspondence.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schem_uid: Option<String>,
        /// Optional PCell reference.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pcell: Option<PcellRef>,
        /// Optional array.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        array: Option<ArraySpec>,
        /// Terminal / pin-to-net connectivity (schematic-driven layout and hierarchical routing).
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        conns: BTreeMap<String, String>,
    },
    /// Updates an instance's PCell parameters / metadata. `params` entries set a value, or
    /// remove the key when `null`.
    SetInstanceParams {
        /// Parent cell.
        cell: String,
        /// Instance uid.
        uid: String,
        /// Optional new/initial PCell kind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        /// Parameter updates (`null` removes).
        #[serde(default)]
        params: BTreeMap<String, Option<String>>,
        /// Optional new schematic uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schem_uid: Option<String>,
        /// Optional rename.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Connectivity updates (`null` removes a terminal's net).
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        conns: BTreeMap<String, Option<String>>,
    },
    /// Translates records by `(dx, dy)`.
    Move {
        /// Cell.
        cell: String,
        /// Target uids.
        uids: Vec<String>,
        /// X delta.
        dx: i64,
        /// Y delta.
        dy: i64,
    },
    /// Mirrors records across an axis line.
    Mirror {
        /// Cell.
        cell: String,
        /// Target uids.
        uids: Vec<String>,
        /// Axis.
        axis: MirrorAxis,
        /// Axis line coordinate.
        #[serde(default)]
        about: i64,
    },
    /// Rotates records counter-clockwise about `center`.
    Rotate {
        /// Cell.
        cell: String,
        /// Target uids.
        uids: Vec<String>,
        /// Multiple of 90 degrees.
        angle_deg: i16,
        /// Rotation center.
        #[serde(default)]
        center: [i64; 2],
    },
    /// Moves one edge of a rectangle / pin / polygon outward (`delta > 0` grows toward +X/+Y).
    StretchEdge {
        /// Cell.
        cell: String,
        /// Target uid.
        uid: String,
        /// Edge.
        edge: Edge,
        /// Signed displacement along the edge normal axis.
        delta: i64,
    },
    /// Sets (or clears with `null`) the net of shapes / pins.
    SetNet {
        /// Cell.
        cell: String,
        /// Target uids.
        uids: Vec<String>,
        /// Net.
        net: Option<String>,
    },
    /// Creates or replaces a constraint.
    SetConstraint {
        /// Cell.
        cell: String,
        /// Optional explicit uid (replaces when it names an existing constraint).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// Payload.
        rule: Constraint,
    },
    /// Locks / unlocks shapes and instances.
    SetLock {
        /// Cell.
        cell: String,
        /// Target uids.
        uids: Vec<String>,
        /// New state.
        locked: bool,
    },
    /// Deletes records.
    Delete {
        /// Cell.
        cell: String,
        /// Target uids.
        uids: Vec<String>,
    },
    /// Imports a GDSII cell and all of its descendants as new cells.
    ImportCell {
        /// `.gds` / `.gds.gz` path (relative paths resolve against the apply context base dir).
        path: String,
        /// Cell to import (default: the library's primary top cell).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_cell: Option<String>,
        /// Prefix prepended to every imported cell name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<String>,
        /// Final name of the imported root cell (after which `prefix` is not applied to it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_name: Option<String>,
    },
    /// Sets or clears the floorplan contract metadata.
    SetContract {
        /// New contract (`null` clears).
        contract: Option<ContractMeta>,
    },
    /// Places a parametric device: generates (or reuses) the content-addressed master and
    /// instantiates it.
    PlacePcell {
        /// Parent cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// Optional instance name (defaults to `I_<uid>`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Generator kind (`sg13_lv_nmos`, `rhigh`, `cap_cmim`, `guard_ring`, ...).
        kind: String,
        /// Generator parameters.
        #[serde(default)]
        params: BTreeMap<String, String>,
        /// Origin.
        #[serde(default)]
        origin: [i64; 2],
        /// Mirror about X before rotation.
        #[serde(default)]
        mirror_x: bool,
        /// Rotation (multiple of 90).
        #[serde(default)]
        angle_deg: i16,
        /// Optional schematic correspondence.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schem_uid: Option<String>,
        /// Terminal-to-net connectivity.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        conns: BTreeMap<String, String>,
    },
    /// Regenerates a PCell instance in place with updated parameters (`null` removes a key).
    /// Terminal-attached routes re-snap; unrecoverable attachments are reported as flylines.
    SetPcellParams {
        /// Parent cell.
        cell: String,
        /// Instance uid.
        uid: String,
        /// Optional new generator kind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        /// Parameter updates (`null` removes).
        #[serde(default)]
        params: BTreeMap<String, Option<String>>,
    },
    /// Moves `uid` so its bounding box sits next to `reference`'s bounding box.
    PlaceRelative {
        /// Cell.
        cell: String,
        /// Record to move.
        uid: String,
        /// Reference record.
        reference: String,
        /// Side of the reference.
        #[serde(default)]
        side: Side,
        /// Gap between the boxes in DBU.
        #[serde(default)]
        gap: i64,
        /// Cross-axis alignment.
        #[serde(default)]
        align: CrossAlign,
    },
    /// Abuts records in order along `direction` (each touches the previous bounding box minus
    /// `overlap`, e.g. a shared diffusion).
    Abut {
        /// Cell.
        cell: String,
        /// Records in abutment order (the first stays fixed).
        uids: Vec<String>,
        /// Growth direction.
        #[serde(default)]
        direction: Side,
        /// Shared overlap in DBU (`0` = edge-touching).
        #[serde(default)]
        overlap: i64,
    },
    /// Aligns bounding-box edges / centers to `to` (default: the first record's value).
    Align {
        /// Cell.
        cell: String,
        /// Records.
        uids: Vec<String>,
        /// Edge or center line.
        edge: AlignEdge,
        /// Optional explicit coordinate.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<i64>,
    },
    /// Sets (`cols * rows > 1`) or clears (`1 x 1`) a regular array on an instance.
    Array {
        /// Cell.
        cell: String,
        /// Instance uid.
        uid: String,
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
        /// Column step.
        #[serde(default)]
        col_pitch: [i64; 2],
        /// Row step.
        #[serde(default)]
        row_pitch: [i64; 2],
    },
    /// Places a common-centroid matched array (`ABBA`, `ABBA-BAAB`, ...).
    CommonCentroid {
        /// Parent cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// Optional instance name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Device generator kind (e.g. `sg13_lv_nmos`).
        device: String,
        /// Pattern rows separated by `-` (e.g. `ABBA-BAAB`).
        pattern: String,
        /// Matched devices.
        devices: Vec<MatchedDevice>,
        /// Shared parameters (`l`, `dummies`, ...).
        #[serde(default)]
        params: BTreeMap<String, String>,
        /// Origin.
        #[serde(default)]
        origin: [i64; 2],
    },
    /// Places an interdigitated matched array sharing source/drain diffusion (`ABAB`, ...).
    Interdigitate {
        /// Parent cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// Optional instance name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Device generator kind.
        device: String,
        /// Pattern (default: `AB` repeated).
        #[serde(default)]
        pattern: String,
        /// Matched devices.
        devices: Vec<MatchedDevice>,
        /// Shared parameters.
        #[serde(default)]
        params: BTreeMap<String, String>,
        /// Origin.
        #[serde(default)]
        origin: [i64; 2],
    },
    /// Places a substrate / well tap guard ring around records or an explicit rectangle.
    GuardRing {
        /// Parent cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// Optional instance name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// `ptap` (substrate) or `ntap` (n-well).
        tap: String,
        /// Records to enclose (their union bounding box).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        around: Vec<String>,
        /// Explicit inner rectangle (used when `around` is empty).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rect: Option<[i64; 4]>,
        /// Clearance between the enclosed box and the ring's inner edge.
        #[serde(default)]
        margin: i64,
        /// Ring net.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net: Option<String>,
        /// Extra generator parameters.
        #[serde(default)]
        params: BTreeMap<String, String>,
    },
    /// Adds a routed wire on one metal, optionally attached to named terminals at its ends.
    AddRoute {
        /// Cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// Net.
        net: String,
        /// GDSII layer.
        layer: u16,
        /// GDSII datatype.
        #[serde(default)]
        purpose: u16,
        /// Even wire width in DBU.
        width: i64,
        /// Manhattan spine (>= 2 points).
        pts: Vec<[i64; 2]>,
        /// Terminal attachments of the route ends.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attach: Vec<TermRef>,
    },
    /// Routes one net (all instance terminals mapped to it plus same-named pins) with the
    /// installed router; expands to `add_route` / `add_via_stack` records.
    RouteNet {
        /// Cell.
        cell: String,
        /// Net to route.
        net: String,
        /// Router options.
        #[serde(default)]
        options: RouteOptions,
    },
    /// Places a via stack between two metals at `at` (via cut array `rows x cols`).
    AddViaStack {
        /// Cell.
        cell: String,
        /// Optional explicit uid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
        /// Via center.
        at: [i64; 2],
        /// Bottom metal name (e.g. `Metal2`).
        bottom: String,
        /// Top metal name (e.g. `Metal3`).
        top: String,
        /// Cut rows.
        #[serde(default = "one_u16")]
        rows: u16,
        /// Cut columns.
        #[serde(default = "one_u16")]
        cols: u16,
        /// Optional net (recorded on the instance connectivity as `net`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net: Option<String>,
        /// Optional terminal attachment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attach: Option<TermRef>,
    },
    /// Appends an EM extraction region to a cell (unique `id`).
    AddEmRegion {
        /// Cell.
        cell: String,
        /// Region definition.
        region: EmRegion,
    },
    /// Replaces the EM region `id` (a new `region.id` renames it and re-targets its ports).
    UpdateEmRegion {
        /// Cell.
        cell: String,
        /// Current region id.
        id: String,
        /// New definition.
        region: EmRegion,
    },
    /// Deletes the EM region `id`. Ports referencing it make the op fail unless `cascade`
    /// deletes them too.
    DeleteEmRegion {
        /// Cell.
        cell: String,
        /// Region id.
        id: String,
        /// Also delete the region's ports.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cascade: bool,
    },
    /// Appends an EM port to a cell (unique `name`, existing `region_id`).
    AddEmPort {
        /// Cell.
        cell: String,
        /// Port definition.
        port: EmPort,
    },
    /// Replaces the EM port `name` in place (a new `port.name` renames it and re-targets
    /// `pair_port` references).
    UpdateEmPort {
        /// Cell.
        cell: String,
        /// Current port name.
        name: String,
        /// New definition.
        port: EmPort,
    },
    /// Deletes the EM port `name` (clearing `pair_port` references to it).
    DeleteEmPort {
        /// Cell.
        cell: String,
        /// Port name.
        name: String,
    },
}

const fn one_u16() -> u16 {
    1
}

impl LayoutOp {
    /// Stable snake_case op name (also the `kind` used for uid derivation).
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::CreateCell { .. } => "create_cell",
            Self::SetTopCell { .. } => "set_top_cell",
            Self::AddRect { .. } => "add_rect",
            Self::AddPolygon { .. } => "add_polygon",
            Self::AddPath { .. } => "add_path",
            Self::AddPin { .. } => "add_pin",
            Self::AddText { .. } => "add_text",
            Self::PlaceInstance { .. } => "place_instance",
            Self::SetInstanceParams { .. } => "set_instance_params",
            Self::Move { .. } => "move",
            Self::Mirror { .. } => "mirror",
            Self::Rotate { .. } => "rotate",
            Self::StretchEdge { .. } => "stretch_edge",
            Self::SetNet { .. } => "set_net",
            Self::SetConstraint { .. } => "set_constraint",
            Self::SetLock { .. } => "set_lock",
            Self::Delete { .. } => "delete",
            Self::ImportCell { .. } => "import_cell",
            Self::SetContract { .. } => "set_contract",
            Self::PlacePcell { .. } => "place_pcell",
            Self::SetPcellParams { .. } => "set_pcell_params",
            Self::PlaceRelative { .. } => "place_relative",
            Self::Abut { .. } => "abut",
            Self::Align { .. } => "align",
            Self::Array { .. } => "array",
            Self::CommonCentroid { .. } => "common_centroid",
            Self::Interdigitate { .. } => "interdigitate",
            Self::GuardRing { .. } => "guard_ring",
            Self::AddRoute { .. } => "add_route",
            Self::RouteNet { .. } => "route_net",
            Self::AddViaStack { .. } => "add_via_stack",
            Self::AddEmRegion { .. } => "add_em_region",
            Self::UpdateEmRegion { .. } => "update_em_region",
            Self::DeleteEmRegion { .. } => "delete_em_region",
            Self::AddEmPort { .. } => "add_em_port",
            Self::UpdateEmPort { .. } => "update_em_port",
            Self::DeleteEmPort { .. } => "delete_em_port",
        }
    }
}

/// Atomic batch of ops guarded by an optimistic `base_rev` lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditBatch {
    /// Always [`EDIT_SCHEMA`].
    pub schema: String,
    /// Expected current document revision (`sha256:<hex>`). Empty disables the lock check (uids
    /// are then derived from the actual current revision).
    #[serde(default)]
    pub base_rev: String,
    /// Ops applied in order; all-or-nothing.
    pub ops: Vec<LayoutOp>,
}

impl EditBatch {
    /// New batch locked to `base_rev`.
    #[must_use]
    pub fn new(base_rev: impl Into<String>, ops: Vec<LayoutOp>) -> Self {
        Self {
            schema: EDIT_SCHEMA.to_owned(),
            base_rev: base_rev.into(),
            ops,
        }
    }

    /// Parses a batch from JSON. Accepts either a full batch object or a bare op array.
    ///
    /// # Errors
    /// `RLAYOUT_PARSE` on malformed JSON, `RLAYOUT_SCHEMA` on a wrong schema string.
    pub fn from_json_slice(bytes: &[u8]) -> EditResult<Self> {
        let value: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|e| EditError::new(ErrorCode::Parse, format!("invalid ops JSON: {e}")))?;
        let batch: Self = if value.is_array() {
            let ops: Vec<LayoutOp> = serde_json::from_value(value)
                .map_err(|e| EditError::new(ErrorCode::Parse, format!("invalid op: {e}")))?;
            Self::new(String::new(), ops)
        } else {
            serde_json::from_value(value)
                .map_err(|e| EditError::new(ErrorCode::Parse, format!("invalid edit batch: {e}")))?
        };
        if batch.schema != EDIT_SCHEMA {
            return Err(EditError::new(
                ErrorCode::Schema,
                format!(
                    "unsupported edit schema '{}' (expected '{EDIT_SCHEMA}')",
                    batch.schema
                ),
            ));
        }
        Ok(batch)
    }

    /// Canonical pretty JSON (sorted keys, trailing newline).
    ///
    /// # Errors
    /// Fails only on serialization failure.
    pub fn to_canonical_bytes(&self) -> EditResult<Vec<u8>> {
        crate::canonical::canonical_json_pretty(self)
    }
}

/// Environment of a batch application.
#[derive(Debug, Clone, Default)]
pub struct ApplyContext {
    /// Base directory for relative `import_cell` paths (default: process working directory).
    pub base_dir: Option<PathBuf>,
    /// Parametric device generator for `place_pcell` and friends.
    pub devices: Option<Arc<dyn DeviceProvider>>,
    /// Router for `route_net`.
    pub router: Option<Arc<dyn RouteProvider>>,
}

/// An attachment that could not be re-snapped after a PCell regeneration (open until routed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Flyline {
    /// Cell.
    pub cell: String,
    /// Net of the detached route (empty when unknown).
    pub net: String,
    /// Detached route uid.
    pub route_uid: String,
    /// Former endpoint.
    pub from: [i64; 2],
    /// Center of the moved terminal.
    pub to: [i64; 2],
    /// Instance uid.
    pub inst: String,
    /// Terminal name.
    pub terminal: String,
}

/// Record created by a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreatedRecord {
    /// Op index.
    pub op_index: usize,
    /// Cell.
    pub cell: String,
    /// Uid (or cell name for created / imported cells).
    pub uid: String,
    /// Record kind (`None` for cells).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<RecordKind>,
}

/// Successful batch outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApplyReport {
    /// Revision the batch was applied on.
    pub base_rev: String,
    /// Revision after the batch.
    pub revision: String,
    /// Number of ops applied.
    pub ops_applied: usize,
    /// Created records and cells.
    pub created: Vec<CreatedRecord>,
    /// Cells whose content changed (sorted).
    pub touched_cells: Vec<String>,
    /// Detached terminal attachments that need re-routing (empty when every route re-snapped).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub flylines: Vec<Flyline>,
}
