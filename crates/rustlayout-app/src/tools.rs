// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Interactive CAD tools: magnetic-snapping rulers, bookmarks, view history, XOR diff jump-list,
//! and RustEDA cross-probing focus payloads.

use std::collections::HashSet;

use rustlayout_core::{CameraState, LayerKey, PointI64, RectI64};
use rustlayout_db::{LayoutDb, PickHit, PickShapeKind, pick_box};
use rustlayout_gds::CellId;
use serde::{Deserialize, Serialize};

/// Currently active interactive CAD viewport tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveTool {
    /// Default pan/zoom/hover navigation mode.
    #[default]
    Navigate,
    /// Click/box shape selection & inspection (`S`).
    Select,
    /// Magnetic-snapping measurement ruler (`R`).
    Ruler,
    /// Drag-to-zoom box mode (`Z` or `Shift+Drag`).
    ZoomBox,
    /// `.rlayout` editing: rubber-band rectangle on the active layer (`B`).
    DrawRect,
    /// `.rlayout` editing: click vertices, double-click / `Enter` to finish a path (`P`).
    DrawPath,
    /// `.rlayout` editing: rubber-band pin rectangle + label (`N`).
    PlacePin,
    /// `.rlayout` editing: click to select, drag to move the selection (`V`).
    Move,
    /// `.rlayout` editing: drag the nearest edge of a rectangle / pin / polygon (`T`).
    Stretch,
    /// `.rlayout` editing: click a conductor edge to add a snapped EM port (EM dock).
    AddEmPort,
}

impl ActiveTool {
    /// Whether this is a `.rlayout` editing tool (requires an open editable document).
    #[must_use]
    pub const fn is_edit_tool(self) -> bool {
        matches!(
            self,
            Self::DrawRect
                | Self::DrawPath
                | Self::PlacePin
                | Self::Move
                | Self::Stretch
                | Self::AddEmPort
        )
    }
}

/// Kind of geometric anchor snapped to by the magnetic ruler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapKind {
    /// Exact rectangle or polygon corner vertex.
    Corner,
    /// Exact edge midpoint.
    Midpoint,
    /// Nearest orthogonal projection onto a shape edge.
    Edge,
}

/// Snapped magnetic target in exact world DBU coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapPoint {
    /// Snapped world point in exact DBU.
    pub point: PointI64,
    /// Anchor classification.
    pub kind: SnapKind,
}

/// Persistent measurement ruler between two exact DBU world points.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ruler {
    /// Start point in exact DBU.
    pub start: PointI64,
    /// End point in exact DBU.
    pub end: PointI64,
    /// Optional user annotation.
    pub label: String,
}

impl Ruler {
    /// Horizontal delta `|end.x - start.x|` in DBU.
    #[must_use]
    pub const fn dx_dbu(&self) -> i64 {
        (self.end.x - self.start.x).abs()
    }

    /// Vertical delta `|end.y - start.y|` in DBU.
    #[must_use]
    pub const fn dy_dbu(&self) -> i64 {
        (self.end.y - self.start.y).abs()
    }

    /// Euclidean distance in DBU.
    #[must_use]
    pub fn dist_dbu(&self) -> f64 {
        let dx = (self.end.x - self.start.x) as f64;
        let dy = (self.end.y - self.start.y) as f64;
        dx.hypot(dy)
    }

    /// Formats a compact human-readable distance string (`um` or `nm`).
    #[must_use]
    pub fn format_distance(&self, um_per_dbu: f64) -> String {
        let d_um = self.dist_dbu() * um_per_dbu;
        let dx_um = (self.dx_dbu() as f64) * um_per_dbu;
        let dy_um = (self.dy_dbu() as f64) * um_per_dbu;
        if d_um < 1.0 {
            format!(
                "{:.1} nm (dx={:.1}, dy={:.1})",
                d_um * 1000.0,
                dx_um * 1000.0,
                dy_um * 1000.0
            )
        } else {
            format!("{d_um:.3} um (dx={dx_um:.3}, dy={dy_um:.3})")
        }
    }
}

/// Finds the nearest shape corner, edge midpoint, or edge projection within `snap_radius_px`
/// screen pixels of `cursor_world` using exact `rustlayout-db` spatial picking.
#[must_use]
pub fn snap_point_in_db(
    db: &LayoutDb,
    root_cell: CellId,
    cursor_world: PointI64,
    dbu_per_pixel: f64,
    snap_radius_px: f64,
    max_depth: usize,
    visible_layers: Option<&HashSet<LayerKey>>,
) -> Option<SnapPoint> {
    let radius_dbu = (snap_radius_px * dbu_per_pixel.max(1e-6)).ceil() as i64;
    let query_box = RectI64::new(
        cursor_world.x.saturating_sub(radius_dbu),
        cursor_world.y.saturating_sub(radius_dbu),
        cursor_world.x.saturating_add(radius_dbu),
        cursor_world.y.saturating_add(radius_dbu),
    );
    let hits = pick_box(db, root_cell, query_box, max_depth, visible_layers, 64);
    if hits.is_empty() {
        return None;
    }

    let max_dist_sq = (radius_dbu as f64) * (radius_dbu as f64);
    let anchor_dist_sq = max_dist_sq * 0.65;
    let mut best_corner: Option<(f64, PointI64)> = None;
    let mut best_mid: Option<(f64, PointI64)> = None;
    let mut best_edge: Option<(f64, PointI64)> = None;

    let mut consider = |pt: PointI64, kind: SnapKind| {
        let dx = (pt.x - cursor_world.x) as f64;
        let dy = (pt.y - cursor_world.y) as f64;
        let d2 = dx * dx + dy * dy;
        match kind {
            SnapKind::Corner if d2 <= anchor_dist_sq && best_corner.is_none_or(|(b, _)| d2 < b) => {
                best_corner = Some((d2, pt));
            }
            SnapKind::Midpoint if d2 <= anchor_dist_sq && best_mid.is_none_or(|(b, _)| d2 < b) => {
                best_mid = Some((d2, pt));
            }
            SnapKind::Edge if d2 <= max_dist_sq && best_edge.is_none_or(|(b, _)| d2 < b) => {
                best_edge = Some((d2, pt));
            }
            _ => {}
        }
    };

    for hit in &hits {
        let b = hit.world_bbox;
        // Corners (highest magnetic priority)
        let corners = [
            PointI64::new(b.min_x, b.min_y),
            PointI64::new(b.max_x, b.min_y),
            PointI64::new(b.max_x, b.max_y),
            PointI64::new(b.min_x, b.max_y),
        ];
        for c in corners {
            consider(c, SnapKind::Corner);
        }
        // Midpoints of each bbox edge
        let mx = b.min_x + (b.max_x - b.min_x) / 2;
        let my = b.min_y + (b.max_y - b.min_y) / 2;
        for m in [
            PointI64::new(mx, b.min_y),
            PointI64::new(mx, b.max_y),
            PointI64::new(b.min_x, my),
            PointI64::new(b.max_x, my),
        ] {
            consider(m, SnapKind::Midpoint);
        }
        // Orthogonal projection onto bbox edges
        let cx = cursor_world.x.clamp(b.min_x, b.max_x);
        let cy = cursor_world.y.clamp(b.min_y, b.max_y);
        for e in [
            PointI64::new(cx, b.min_y),
            PointI64::new(cx, b.max_y),
            PointI64::new(b.min_x, cy),
            PointI64::new(b.max_x, cy),
        ] {
            consider(e, SnapKind::Edge);
        }
        // Polygon/path exact vertices
        if matches!(hit.kind, PickShapeKind::Polygon | PickShapeKind::Path) {
            for &v in &hit.world_vertices {
                consider(v, SnapKind::Corner);
            }
        }
    }

    if let Some((_, point)) = best_corner {
        Some(SnapPoint {
            point,
            kind: SnapKind::Corner,
        })
    } else if let Some((_, point)) = best_mid {
        Some(SnapPoint {
            point,
            kind: SnapKind::Midpoint,
        })
    } else {
        best_edge.map(|(_, point)| SnapPoint {
            point,
            kind: SnapKind::Edge,
        })
    }
}

/// Named saved viewport camera bookmark.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bookmark {
    /// Human-readable name.
    pub name: String,
    /// Target camera center X in DBU.
    pub center_x: f64,
    /// Target camera center Y in DBU.
    pub center_y: f64,
    /// Target zoom scale in DBU/px.
    pub dbu_per_pixel: f64,
}

/// Back / forward camera navigation history (`[` and `]`).
#[derive(Debug, Default)]
pub struct ViewHistory {
    entries: Vec<(f64, f64, f64)>,
    cursor: usize,
}

impl ViewHistory {
    /// Records a camera checkpoint, truncating any redo tail.
    pub fn push(&mut self, cam: &CameraState) {
        let entry = (cam.center_x, cam.center_y, cam.dbu_per_pixel);
        if let Some(&last) = self.entries.get(self.cursor) {
            let same = (last.0 - entry.0).abs() < 1e-3
                && (last.1 - entry.1).abs() < 1e-3
                && (last.2 - entry.2).abs() < last.2.max(1.0) * 1e-3;
            if same {
                return;
            }
        }
        if !self.entries.is_empty() && self.cursor + 1 < self.entries.len() {
            self.entries.truncate(self.cursor + 1);
        }
        self.entries.push(entry);
        if self.entries.len() > 64 {
            self.entries.remove(0);
        }
        self.cursor = self.entries.len().saturating_sub(1);
    }

    /// Steps backward in history (`[`).
    pub fn back(&mut self) -> Option<(f64, f64, f64)> {
        if self.cursor == 0 || self.entries.is_empty() {
            return None;
        }
        self.cursor -= 1;
        self.entries.get(self.cursor).copied()
    }

    /// Steps forward in history (`]`).
    pub fn forward(&mut self) -> Option<(f64, f64, f64)> {
        if self.cursor + 1 >= self.entries.len() {
            return None;
        }
        self.cursor += 1;
        self.entries.get(self.cursor).copied()
    }
}

/// Tile region containing a geometric discrepancy between two layouts for XOR Diff jump-list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffTile {
    /// Human-readable tile label (e.g. `Tile (2, 3)`).
    pub label: String,
    /// Exact world bounding box in DBU.
    pub bbox: RectI64,
    /// Differing shape count delta or pixel mismatch estimate.
    pub score: u64,
}

/// Scans a coarse `grid x grid` decomposition of `db_a` vs `db_b` to locate differing world tiles
/// so users can jump straight to discrepancies in real-time GPU Visual XOR Diff mode!
#[must_use]
pub fn compute_diff_tiles(
    db_a: &LayoutDb,
    root_a: CellId,
    db_b: &LayoutDb,
    root_b: CellId,
    grid: u32,
) -> Vec<DiffTile> {
    let box_a = db_a
        .cells
        .get(root_a.index())
        .map_or(RectI64::EMPTY, |c| c.bbox);
    let box_b = db_b
        .cells
        .get(root_b.index())
        .map_or(RectI64::EMPTY, |c| c.bbox);
    let union = box_a.union(box_b);
    if union.is_empty() || grid == 0 {
        return Vec::new();
    }

    let g_u = i128::from(grid.clamp(1, 16));
    let g = grid.clamp(1, 16) as i64;
    let dx = (union.width() / g_u).max(1) as i64;
    let dy = (union.height() / g_u).max(1) as i64;
    let mut out = Vec::new();

    for gy in 0..g {
        for gx in 0..g {
            let x0 = union.min_x + gx * dx;
            let y0 = union.min_y + gy * dy;
            let x1 = if gx + 1 == g { union.max_x } else { x0 + dx };
            let y1 = if gy + 1 == g { union.max_y } else { y0 + dy };
            let tile = RectI64::new(x0, y0, x1, y1);
            let ha = pick_box(db_a, root_a, tile, usize::MAX, None, 256);
            let hb = pick_box(db_b, root_b, tile, usize::MAX, None, 256);
            if !hits_geometrically_equal(&ha, &hb) {
                let score = (ha.len() as u64).abs_diff(hb.len() as u64).max(1);
                out.push(DiffTile {
                    label: format!("Tile ({gx}, {gy})"),
                    bbox: tile,
                    score,
                });
            }
        }
    }
    out
}

fn hits_geometrically_equal(a: &[PickHit], b: &[PickHit]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut sig_a: Vec<(LayerKey, RectI64)> = a.iter().map(|h| (h.layer, h.world_bbox)).collect();
    let mut sig_b: Vec<(LayerKey, RectI64)> = b.iter().map(|h| (h.layer, h.world_bbox)).collect();
    sig_a.sort_unstable();
    sig_b.sort_unstable();
    sig_a == sig_b
}

/// Highlight box pushed into RustLayout via `--watch-focus <json-path>` from `RustEDA`,
/// `RustROAD` DRC/antenna reports, or `RustSTA` timing critical paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossProbeHighlight {
    /// Exact world bounding box `[min_x, min_y, max_x, max_y]` in DBU.
    pub bbox_dbu: [i64; 4],
    /// Optional label (e.g. `DRC: met1.spacing` or `NET: clk_buf_3`).
    #[serde(default)]
    pub label: String,
    /// Optional `#RRGGBB` hex color.
    #[serde(default)]
    pub color: Option<String>,
}

/// JSON cross-probe payload read from `--watch-focus <path>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossProbeFocus {
    /// Optional target viewport bbox `[min_x, min_y, max_x, max_y]` in DBU to zoom to.
    #[serde(default)]
    pub bbox_dbu: Option<[i64; 4]>,
    /// Optional layer specs (`"68/20"`) to ensure visible.
    #[serde(default)]
    pub layers: Vec<String>,
    /// Optional highlight markers rendered directly over the GPU layout viewport.
    #[serde(default)]
    pub highlights: Vec<CrossProbeHighlight>,
    /// Optional status banner message.
    #[serde(default)]
    pub message: Option<String>,
}
