// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Semantic `rusteda.focus.v1` cross-probing between `RustLayout`, `RustSchem`, and `RustROAD`.
//!
//! Tools exchange *semantic* targets (block, hierarchical instance path, net, bus bit) through a
//! shared focus file; each tool resolves them in its own coordinate space. A coordinate `hint`
//! is tagged with its space (`layout:<top cell>` in DBU, `schematic:<sheet>` in schematic `mgu`)
//! and `RustLayout` only ever zooms to a `layout:` hint, so schematic `mgu` can never be
//! mistaken for layout DBU. Messages carry an `origin` and a Lamport `seq`: each tool drops its
//! own echo and stale replays. Legacy coordinate payloads (`rustlayout.focus.v1`: bare
//! `bbox_dbu` / `highlights`) are still accepted.
//!
//! The wire types mirror the `rusteda-focus` contract verbatim so this module can later re-export
//! the shared crate unchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use rustlayout_core::{Affine2D, LayerKey, PointI64, RectI64};
use rustlayout_db::{LayoutDb, PickHit, PickShapeKind};
use rustlayout_gds::CellId;
use serde::{Deserialize, Serialize};

use crate::tools::{CrossProbeFocus, CrossProbeHighlight};

/// Schema tag of the tool-neutral semantic cross-probe message.
pub const FOCUS_SCHEMA_V1: &str = "rusteda.focus.v1";
/// Name of the legacy coordinate payload (normally written without any `schema` field).
pub const LEGACY_FOCUS_SCHEMA: &str = "rustlayout.focus.v1";
/// `origin` of messages written by `RustLayout`.
pub const FOCUS_ORIGIN_RUSTLAYOUT: &str = "rustlayout";
/// `hint.space` prefix of layout coordinates (DBU) of a named top cell.
pub const LAYOUT_SPACE_PREFIX: &str = "layout:";
/// `hint.space` prefix of schematic coordinates (`mgu`) of a named sheet.
pub const SCHEMATIC_SPACE_PREFIX: &str = "schematic:";

/// Highlight color for resolved instances (crimson, matching `RustSchem` device focus).
pub const INSTANCE_HIGHLIGHT_COLOR: &str = "#C62828";
/// Highlight color for resolved nets (teal, matching `RustSchem` net focus).
pub const NET_HIGHLIGHT_COLOR: &str = "#00897B";

/// Upper bound on a focus file read from disk.
const MAX_FOCUS_FILE_BYTES: u64 = 4 << 20;
/// Hierarchy placements visited while resolving one message (keeps huge chips responsive).
const MAX_FOCUS_PLACEMENTS: usize = 250_000;
/// Hierarchy depth limit of the resolution walk.
const MAX_FOCUS_DEPTH: usize = 64;
/// `AREF` elements expanded per array (beyond that only element `(0, 0)` is visited).
const MAX_AREF_ELEMENTS: u32 = 64;
/// Highlight boxes emitted per message.
const MAX_FOCUS_HIGHLIGHTS: usize = 256;
/// Rectangles scanned to find the shape under one net label.
const MAX_LABEL_SHAPE_SCAN: usize = 200_000;
/// Half-size of a label highlight without an enclosing shape (micrometers).
const LABEL_HALO_UM: f64 = 0.25;
/// Targets / selection hits considered when building an outgoing message.
const MAX_OUTGOING_TARGETS: usize = 64;

// ---------------------------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------------------------

/// Kind of a semantic cross-probe target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusTargetKind {
    /// A device / cell instance (`path`).
    Instance,
    /// A net (`net`, optional `bit`).
    Net,
    /// A device pin (`path` = instance path + pin name).
    Pin,
    /// A DRC marker (usually with a `layout:` hint).
    DrcMarker,
    /// An LVS mismatch (`path` and/or `net`).
    LvsMismatch,
    /// A timing path (`path` / `net` of an endpoint).
    TimingPath,
}

impl FocusTargetKind {
    /// Wire spelling (`"lvs_mismatch"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Instance => "instance",
            Self::Net => "net",
            Self::Pin => "pin",
            Self::DrcMarker => "drc_marker",
            Self::LvsMismatch => "lvs_mismatch",
            Self::TimingPath => "timing_path",
        }
    }
}

fn null_as_empty<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

/// One semantic cross-probe target (never coordinates).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusTarget {
    /// Target kind.
    pub kind: FocusTargetKind,
    /// Block (schematic sheet / layout cell) that `path` and `net` are relative to.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub block: String,
    /// Hierarchical instance path inside `block` (`/M1`, `/X1/MN`; pins: `/M1/D`).
    #[serde(default)]
    pub path: Option<String>,
    /// Persistent instance identity path when the producer has stable `uid`s.
    #[serde(default)]
    pub uid: Option<String>,
    /// Net name inside `block`.
    #[serde(default)]
    pub net: Option<String>,
    /// Bus bit index of `net`.
    #[serde(default)]
    pub bit: Option<u32>,
}

impl FocusTarget {
    /// Instance target `block` + `path`.
    #[must_use]
    pub fn instance(block: &str, path: impl Into<String>) -> Self {
        Self {
            kind: FocusTargetKind::Instance,
            block: block.to_owned(),
            path: Some(path.into()),
            uid: None,
            net: None,
            bit: None,
        }
    }

    /// Net target `block` + `net`.
    #[must_use]
    pub fn net(block: &str, net: impl Into<String>) -> Self {
        Self {
            kind: FocusTargetKind::Net,
            block: block.to_owned(),
            path: None,
            uid: None,
            net: Some(net.into()),
            bit: None,
        }
    }

    /// Non-empty path components (`/X1/MN` -> `["X1", "MN"]`).
    #[must_use]
    pub fn path_components(&self) -> Vec<&str> {
        self.path
            .as_deref()
            .unwrap_or_default()
            .split('/')
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect()
    }

    /// Trimmed non-empty net name.
    #[must_use]
    pub fn net_name(&self) -> Option<&str> {
        self.net.as_deref().map(str::trim).filter(|n| !n.is_empty())
    }

    /// Human-readable description (`instance /M1`, `net vout[3]`).
    #[must_use]
    pub fn describe(&self) -> String {
        let mut out = self.kind.as_str().to_owned();
        if let Some(path) = self.path.as_deref().filter(|p| !p.trim().is_empty()) {
            let _ = write!(out, " {}", path.trim());
        }
        if let Some(net) = self.net_name() {
            if self.kind == FocusTargetKind::Net {
                let _ = write!(out, " {net}");
            } else {
                let _ = write!(out, " net {net}");
            }
            if let Some(bit) = self.bit {
                let _ = write!(out, "[{bit}]");
            }
        }
        out
    }
}

/// Coordinate hint tagged with its coordinate space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusHint {
    /// `layout:<top cell>` (DBU) or `schematic:<sheet>` (`mgu`).
    pub space: String,
    /// `[min_x, min_y, max_x, max_y]` in the integer units of `space`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox_units: Option<[i64; 4]>,
}

impl FocusHint {
    /// Top-cell name when this hint is in layout space.
    #[must_use]
    pub fn layout_cell(&self) -> Option<&str> {
        self.space.strip_prefix(LAYOUT_SPACE_PREFIX)
    }
}

/// The DBU rectangle of `msg.hint` when it is safe to use in a layout whose top cell is
/// `top_cell`: only `layout:<top_cell>` (or a bare `layout:`) hints with a non-empty bbox.
/// Schematic (`schematic:`) or other-cell hints are never interpreted as DBU.
#[must_use]
pub fn layout_hint_rect(msg: &FocusMessage, top_cell: &str) -> Option<RectI64> {
    let hint = msg.hint.as_ref()?;
    let cell = hint.layout_cell()?.trim();
    if !(cell.is_empty() || cell.eq_ignore_ascii_case(top_cell.trim())) {
        return None;
    }
    let [x0, y0, x1, y1] = hint.bbox_units?;
    let rect = RectI64::from_corners(x0, y0, x1, y1);
    (!rect.is_empty()).then_some(rect)
}

/// Tool-neutral semantic cross-probe message (`rusteda.focus.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusMessage {
    /// Always [`FOCUS_SCHEMA_V1`].
    pub schema: String,
    /// Producing tool: consumers drop their own echo.
    pub origin: String,
    /// Monotonic sequence number (Lamport clock across every tool sharing the focus file).
    pub seq: u64,
    /// Semantic targets.
    #[serde(default)]
    pub targets: Vec<FocusTarget>,
    /// Optional coordinate hint in a tagged space.
    #[serde(default)]
    pub hint: Option<FocusHint>,
    /// `layer/datatype` specs to make visible.
    #[serde(default)]
    pub layers: Vec<String>,
}

impl FocusMessage {
    /// Empty message from `origin` with sequence `seq`.
    #[must_use]
    pub fn new(origin: &str, seq: u64) -> Self {
        Self {
            schema: FOCUS_SCHEMA_V1.to_owned(),
            origin: origin.to_owned(),
            seq,
            targets: Vec::new(),
            hint: None,
            layers: Vec::new(),
        }
    }

    /// Comma-separated target descriptions.
    #[must_use]
    pub fn describe_targets(&self) -> String {
        if self.targets.is_empty() {
            return "no targets".to_owned();
        }
        self.targets
            .iter()
            .map(FocusTarget::describe)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// A parsed focus file: the semantic protocol or a legacy coordinate payload.
#[derive(Debug, Clone)]
pub enum FocusPayload {
    /// `rusteda.focus.v1`.
    Semantic(FocusMessage),
    /// Legacy `rustlayout.focus.v1` coordinate payload (layout DBU).
    Legacy(CrossProbeFocus),
}

/// Parse focus JSON: `"schema": "rusteda.focus.v1"` is semantic; a missing schema (or
/// `rustlayout.focus.v1`) is the legacy coordinate payload; any other schema is rejected.
///
/// # Errors
/// Returns a message on malformed JSON, an unknown schema, or an invalid message.
pub fn parse_focus_payload(text: &str) -> Result<FocusPayload, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("invalid focus JSON: {e}"))?;
    let schema = value
        .get("schema")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    match schema.as_deref() {
        Some(FOCUS_SCHEMA_V1) => serde_json::from_value(value)
            .map(FocusPayload::Semantic)
            .map_err(|e| format!("invalid {FOCUS_SCHEMA_V1} message: {e}")),
        None | Some(LEGACY_FOCUS_SCHEMA) => serde_json::from_value(value)
            .map(FocusPayload::Legacy)
            .map_err(|e| format!("invalid {LEGACY_FOCUS_SCHEMA} payload: {e}")),
        Some(other) => Err(format!(
            "unsupported focus schema `{other}` (expected `{FOCUS_SCHEMA_V1}` or a legacy \
             `{LEGACY_FOCUS_SCHEMA}` payload)"
        )),
    }
}

/// Read and parse a focus file (bounded to 4 MiB).
///
/// # Errors
/// Returns a message when unreadable, oversized, or invalid.
pub fn read_focus_payload(path: &Path) -> Result<FocusPayload, String> {
    let len = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .len();
    if len > MAX_FOCUS_FILE_BYTES {
        return Err(format!(
            "{}: focus file is {len} bytes (limit {MAX_FOCUS_FILE_BYTES})",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_focus_payload(&text)
}

/// Atomically publish a `rusteda.focus.v1` message (sibling temporary file + `rename`),
/// creating parent directories.
///
/// # Errors
/// Returns a message when the file cannot be written.
pub fn write_focus_message(path: &Path, msg: &FocusMessage) -> Result<(), String> {
    let mut json = serde_json::to_string_pretty(msg).map_err(|e| e.to_string())?;
    json.push('\n');
    let name = path
        .file_name()
        .ok_or_else(|| format!("focus path `{}` has no file name", path.display()))?;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let result = std::fs::write(&tmp, json)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| format!("{}: {e}", path.display()));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Verdict of [`FocusSession::observe`] on an incoming message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusVerdict {
    /// A new message from another tool: apply it.
    Accept,
    /// Our own message read back from the shared file.
    Echo,
    /// Not newer than the last message already applied from the same origin.
    Stale {
        /// Last `seq` applied from that origin.
        last_seen: u64,
    },
}

/// One tool's endpoint on the shared focus file: stamps outgoing messages with a monotonic
/// Lamport `seq` and suppresses echoes and replays of incoming ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusSession {
    origin: String,
    clock: u64,
    last_seen: BTreeMap<String, u64>,
}

impl FocusSession {
    /// Endpoint for tool `origin`.
    #[must_use]
    pub fn new(origin: &str) -> Self {
        Self {
            origin: origin.to_owned(),
            clock: 0,
            last_seen: BTreeMap::new(),
        }
    }

    /// This endpoint's `origin`.
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Next outgoing `seq`: one past everything sent or seen, including the shared `bus` file's
    /// current message, so it stays monotonic across tool restarts.
    pub fn next_seq(&mut self, bus: Option<&Path>) -> u64 {
        if let Some(FocusPayload::Semantic(current)) = bus.and_then(|p| read_focus_payload(p).ok())
        {
            self.clock = self.clock.max(current.seq);
        }
        self.clock = self.clock.saturating_add(1);
        self.clock
    }

    /// Set `msg.origin` / `msg.seq` for publication on `bus`.
    pub fn stamp(&mut self, msg: &mut FocusMessage, bus: Option<&Path>) {
        msg.schema = FOCUS_SCHEMA_V1.to_owned();
        msg.origin.clone_from(&self.origin);
        msg.seq = self.next_seq(bus);
    }

    /// Classify an incoming message, recording it when accepted.
    pub fn observe(&mut self, msg: &FocusMessage) -> FocusVerdict {
        self.clock = self.clock.max(msg.seq);
        let origin = msg.origin.trim().to_ascii_lowercase();
        if origin == self.origin.to_ascii_lowercase() {
            return FocusVerdict::Echo;
        }
        if let Some(&last_seen) = self.last_seen.get(&origin) {
            if msg.seq <= last_seen {
                return FocusVerdict::Stale { last_seen };
            }
        }
        self.last_seen.insert(origin, msg.seq);
        FocusVerdict::Accept
    }
}

// ---------------------------------------------------------------------------------------------
// Resolution against a LayoutDb
// ---------------------------------------------------------------------------------------------

/// How the semantic targets of one message resolved in the open layout.
#[derive(Debug, Clone, Default)]
pub struct FocusResolution {
    /// Highlight boxes in exact top-cell DBU.
    pub highlights: Vec<CrossProbeHighlight>,
    /// Union of the highlight boxes.
    pub bbox: Option<RectI64>,
    /// Resolved targets (`instance /M1 -> cell x2`).
    pub found: Vec<String>,
    /// Targets absent from the open layout.
    pub missing: Vec<String>,
}

impl FocusResolution {
    /// Whether at least one target resolved.
    #[must_use]
    pub fn is_resolved(&self) -> bool {
        !self.found.is_empty()
    }
}

/// What a collected hit can stand for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    /// Placement of a cell named like the instance (path leaf).
    InstanceCell,
    /// Text label spelled like the instance (path leaf).
    InstanceLabel,
    /// Text label spelled like the net.
    NetLabel,
}

/// One label / cell placement hit collected by the hierarchy walk (top-cell DBU).
#[derive(Debug, Clone, Copy)]
struct Hit {
    bbox: RectI64,
    in_block: bool,
}

/// Normalized name used for matching (`VDD!` == `vdd`).
fn norm(s: &str) -> String {
    s.trim().trim_end_matches('!').to_ascii_lowercase()
}

/// Candidate spellings of a (possibly bit-indexed) net.
fn net_spellings(name: &str, bit: Option<u32>) -> Vec<String> {
    match bit {
        Some(b) => vec![
            format!("{name}[{b}]"),
            format!("{name}<{b}>"),
            format!("{name}_{b}"),
            name.to_owned(),
        ],
        None => vec![name.to_owned()],
    }
}

/// Resolve a target `block` to a layout cell (exact, then ASCII case-insensitive).
fn block_cell(db: &LayoutDb, msg: &FocusMessage) -> Option<CellId> {
    let block = msg
        .targets
        .iter()
        .map(|t| t.block.trim())
        .find(|b| !b.is_empty())?;
    db.cell_id(block).or_else(|| {
        db.cell_by_name
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(block))
            .map(|(_, &id)| id)
    })
}

/// Smallest same-layer-number rectangle of `cell` containing local point `p`.
fn shape_under_label(db: &LayoutDb, cell: CellId, layer: LayerKey, p: PointI64) -> Option<RectI64> {
    let cell = db.cells.get(cell.index())?;
    let mut best: Option<RectI64> = None;
    let mut scanned = 0usize;
    let area = |r: RectI64| r.width().saturating_mul(r.height());
    for bucket in cell.layers.iter().filter(|b| b.layer.layer == layer.layer) {
        for r in db.bucket_rects(bucket) {
            scanned += 1;
            if scanned > MAX_LABEL_SHAPE_SCAN {
                return best;
            }
            let r = r.to_i64();
            if r.contains_point(p) && best.is_none_or(|b| area(r) < area(b)) {
                best = Some(r);
            }
        }
    }
    best
}

/// Visit every placement under `top` (bounded), calling `visit(cell, world_transform, in_block)`.
///
/// `in_block` is true for `top` itself when it is the block (or no block is known) and for
/// everything placed (transitively) under a placement of `block`.
fn walk_placements(
    db: &LayoutDb,
    top: CellId,
    block: Option<CellId>,
    mut visit: impl FnMut(CellId, Affine2D, bool),
) {
    let mut stack = vec![(
        top,
        Affine2D::IDENTITY,
        0usize,
        block.is_none_or(|b| b == top),
    )];
    let mut visited = 0usize;
    while let Some((id, xf, depth, in_block)) = stack.pop() {
        visited += 1;
        if visited > MAX_FOCUS_PLACEMENTS {
            break;
        }
        visit(id, xf, in_block);
        if depth >= MAX_FOCUS_DEPTH {
            continue;
        }
        let Some(cell) = db.cells.get(id.index()) else {
            continue;
        };
        let child_in = |target: CellId| in_block || block == Some(target);
        for s in &cell.srefs {
            stack.push((
                s.target,
                xf.compose(s.transform),
                depth + 1,
                child_in(s.target),
            ));
        }
        for a in &cell.arefs {
            let elements = u32::from(a.cols.max(1)) * u32::from(a.rows.max(1));
            let (cols, rows) = if elements <= MAX_AREF_ELEMENTS {
                (a.cols.max(1), a.rows.max(1))
            } else {
                (1, 1)
            };
            for c in 0..cols {
                for r in 0..rows {
                    let element = a.instance_transform(c, r);
                    stack.push((a.target, xf.compose(element), depth + 1, child_in(a.target)));
                }
            }
        }
    }
}

/// Prefer hits inside the message block; fall back to every hit.
fn prefer_block(hits: &[Hit]) -> Vec<Hit> {
    let inside: Vec<Hit> = hits.iter().copied().filter(|h| h.in_block).collect();
    if inside.is_empty() {
        hits.to_vec()
    } else {
        inside
    }
}

fn push_highlights(res: &mut FocusResolution, hits: &[Hit], label: &str, color: &str) {
    for h in hits {
        if res.highlights.len() >= MAX_FOCUS_HIGHLIGHTS || h.bbox.is_empty() {
            continue;
        }
        res.highlights.push(CrossProbeHighlight {
            bbox_dbu: [h.bbox.min_x, h.bbox.min_y, h.bbox.max_x, h.bbox.max_y],
            label: label.to_owned(),
            color: Some(color.to_owned()),
        });
        res.bbox = Some(res.bbox.map_or(h.bbox, |b| b.union(h.bbox)));
    }
}

/// Resolve the semantic targets of `msg` against cell `top` of `db`.
///
/// * Instance paths (`instance`, `pin`, `lvs_mismatch`, `drc_marker`, `timing_path` with a
///   `path`) match placements of a cell named like the leaf path component (pins: else the
///   parent instance), then text labels spelled like it. Boxes are exact world bboxes.
/// * Nets match text labels (`vout`; bus bits as `d[3]` / `d<3>` / `d_3`), each highlighted by
///   the smallest same-layer-number shape under the label (else a small halo).
/// * Matches under placements of the message `block` cell win when that cell exists.
///
/// Nothing is guessed: unmatched targets are listed in [`FocusResolution::missing`]; targets with
/// neither `path` nor `net` (e.g. a `drc_marker` carried only by its `layout:` hint) are skipped.
#[must_use]
pub fn resolve_focus(db: &LayoutDb, top: CellId, msg: &FocusMessage) -> FocusResolution {
    let block = block_cell(db, msg);

    // Normalized name -> (target index, match kind).
    let mut wanted: BTreeMap<String, Vec<(usize, Match)>> = BTreeMap::new();
    for (i, t) in msg.targets.iter().enumerate() {
        let comps = t.path_components();
        if let Some(leaf) = comps.last() {
            let w = wanted.entry(norm(leaf)).or_default();
            w.push((i, Match::InstanceCell));
            w.push((i, Match::InstanceLabel));
            if t.kind == FocusTargetKind::Pin && comps.len() > 1 {
                let w = wanted.entry(norm(comps[comps.len() - 2])).or_default();
                w.push((i, Match::InstanceCell));
                w.push((i, Match::InstanceLabel));
            }
        }
        if let Some(net) = t.net_name() {
            for spelling in net_spellings(net, t.bit) {
                wanted
                    .entry(norm(&spelling))
                    .or_default()
                    .push((i, Match::NetLabel));
            }
        }
    }

    let halo = (LABEL_HALO_UM / db.units.micrometers_per_dbu().max(1e-12)).round() as i64;
    let mut hits: BTreeMap<(usize, Match), Vec<Hit>> = BTreeMap::new();
    if !wanted.is_empty() {
        walk_placements(db, top, block, |id, xf, in_block| {
            let Some(cell) = db.cells.get(id.index()) else {
                return;
            };
            if let Some(w) = wanted.get(&norm(&cell.name)) {
                let bbox = xf.transform_rect_i64(cell.bbox);
                for &(i, m) in w.iter().filter(|(_, m)| *m == Match::InstanceCell) {
                    hits.entry((i, m)).or_default().push(Hit { bbox, in_block });
                }
            }
            for bucket in &cell.layers {
                for text in &bucket.texts {
                    let Some(w) = wanted.get(&norm(&text.text)) else {
                        continue;
                    };
                    let local = text.position.to_i64();
                    let bbox = shape_under_label(db, id, bucket.layer, local).map_or_else(
                        || {
                            let p = xf.transform_point_i64(local);
                            RectI64::new(p.x - halo, p.y - halo, p.x + halo, p.y + halo)
                        },
                        |r| xf.transform_rect_i64(r),
                    );
                    for &(i, m) in w.iter().filter(|(_, m)| *m != Match::InstanceCell) {
                        hits.entry((i, m)).or_default().push(Hit { bbox, in_block });
                    }
                }
            }
        });
    }
    let get = |i: usize, m: Match| hits.get(&(i, m)).map(Vec::as_slice).unwrap_or_default();

    let mut res = FocusResolution::default();
    for (i, t) in msg.targets.iter().enumerate() {
        if !t.path_components().is_empty() {
            let path = t.path.as_deref().unwrap_or_default().trim();
            let (found, what) = match get(i, Match::InstanceCell) {
                [] => (get(i, Match::InstanceLabel), "label"),
                cells => (cells, "cell"),
            };
            if found.is_empty() {
                res.missing.push(format!("{} {path}", t.kind.as_str()));
            } else {
                let chosen = prefer_block(found);
                push_highlights(
                    &mut res,
                    &chosen,
                    &format!("INST: {path}"),
                    INSTANCE_HIGHLIGHT_COLOR,
                );
                res.found.push(format!(
                    "{} {path} -> {what} x{}",
                    t.kind.as_str(),
                    chosen.len()
                ));
            }
        }
        if let Some(net) = t.net_name() {
            let shown = t
                .bit
                .map_or_else(|| net.to_owned(), |b| format!("{net}[{b}]"));
            let found = get(i, Match::NetLabel);
            if found.is_empty() {
                res.missing.push(format!("net {shown}"));
            } else {
                let chosen = prefer_block(found);
                push_highlights(
                    &mut res,
                    &chosen,
                    &format!("NET: {shown}"),
                    NET_HIGHLIGHT_COLOR,
                );
                res.found
                    .push(format!("net {shown} -> label x{}", chosen.len()));
            }
        }
    }
    res
}

// ---------------------------------------------------------------------------------------------
// Outgoing (RustLayout -> RustSchem)
// ---------------------------------------------------------------------------------------------

/// Text of the first label on `hit`'s layer number lying inside its local bbox.
fn label_inside(db: &LayoutDb, hit: &PickHit) -> Option<String> {
    let cell = db.cells.get(hit.cell_id.index())?;
    let b = hit.local_bbox.to_i64();
    cell.layers
        .iter()
        .filter(|bucket| bucket.layer.layer == hit.layer.layer)
        .flat_map(|bucket| bucket.texts.iter())
        .find(|t| b.contains_point(t.position.to_i64()) && !t.text.trim().is_empty())
        .map(|t| t.text.trim().to_owned())
}

/// `CELL[3,12]` (picker notation of an `AREF` element) -> `CELL`.
fn strip_aref_index(component: &str) -> &str {
    match component.rfind('[') {
        Some(i) if component.ends_with(']') && component[i..].contains(',') => &component[..i],
        _ => component,
    }
}

/// Build the outgoing semantic message for a viewport selection (unstamped: `seq == 0`).
///
/// Text hits and shapes carrying a same-layer label become `net` targets; shapes inside a child
/// placement become `instance` targets with the placement path below the top cell (`/M1`). The
/// optional hint is the selection bbox tagged `layout:<top>` (DBU), which a schematic ignores.
#[must_use]
pub fn layout_focus_message(db: &LayoutDb, top: CellId, selection: &[PickHit]) -> FocusMessage {
    let top_name = db
        .cells
        .get(top.index())
        .map_or_else(String::new, |c| c.name.clone());
    let mut msg = FocusMessage::new(FOCUS_ORIGIN_RUSTLAYOUT, 0);
    let mut nets = BTreeSet::new();
    let mut paths = BTreeSet::new();
    let mut layers = BTreeSet::new();
    let mut bbox: Option<RectI64> = None;
    for hit in selection.iter().take(MAX_OUTGOING_TARGETS) {
        if !hit.world_bbox.is_empty() {
            bbox = Some(bbox.map_or(hit.world_bbox, |b| b.union(hit.world_bbox)));
        }
        layers.insert(hit.layer.to_string());
        let net = if hit.kind == PickShapeKind::Text {
            hit.text.as_deref().map(str::trim).map(str::to_owned)
        } else {
            label_inside(db, hit)
        };
        if let Some(net) = net.filter(|n| !n.is_empty()) {
            if nets.insert(net.clone()) {
                msg.targets.push(FocusTarget::net(&top_name, net));
            }
        }
        let below_top: Vec<&str> = hit
            .instance_path
            .split('/')
            .filter(|c| !c.is_empty())
            .skip(1)
            .map(strip_aref_index)
            .collect();
        if !below_top.is_empty() {
            let path = format!("/{}", below_top.join("/"));
            if paths.insert(path.clone()) {
                msg.targets.push(FocusTarget::instance(&top_name, path));
            }
        }
    }
    msg.hint = bbox.map(|b| FocusHint {
        space: format!("{LAYOUT_SPACE_PREFIX}{top_name}"),
        bbox_units: Some([b.min_x, b.min_y, b.max_x, b.max_y]),
    });
    msg.layers = layers.into_iter().collect();
    msg
}
