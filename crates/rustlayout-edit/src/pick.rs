// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Exact document-level hit testing and bounding boxes for interactive editing tools.

use std::collections::BTreeMap;

use rustlayout_core::{PointI64, RectI64};

use crate::compile::instance_d4;
use crate::model::{Geometry, LayoutDoc, RecordKind};
use crate::ops::Edge;

fn rect_of(r: [i64; 4]) -> RectI64 {
    RectI64::new(r[0], r[1], r[2], r[3])
}

fn pts_bbox(pts: &[[i64; 2]]) -> RectI64 {
    let mut out = RectI64::EMPTY;
    for p in pts {
        out = out.union_point(PointI64::new(p[0], p[1]));
    }
    out
}

/// Conservative bounding box of a geometry (paths include half-width plus extensions).
#[must_use]
pub fn geometry_bbox(g: &Geometry) -> RectI64 {
    match g {
        Geometry::Rect { x0, y0, x1, y1 } => rect_of([*x0, *y0, *x1, *y1]),
        Geometry::Polygon { pts } => pts_bbox(pts),
        Geometry::Path {
            pts,
            width,
            end_type,
        } => {
            let (_, b, e) = end_type.gds();
            let grow = width / 2 + width % 2 + b.abs().max(e.abs()).max(width / 2);
            let r = pts_bbox(pts);
            RectI64::new(
                r.min_x - grow,
                r.min_y - grow,
                r.max_x + grow,
                r.max_y + grow,
            )
        }
    }
}

/// Hierarchical bounding boxes of every cell (memoized bottom-up).
#[must_use]
pub fn cell_bboxes(doc: &LayoutDoc) -> BTreeMap<String, RectI64> {
    fn visit(doc: &LayoutDoc, name: &str, memo: &mut BTreeMap<String, RectI64>) -> RectI64 {
        if let Some(r) = memo.get(name) {
            return *r;
        }
        memo.insert(name.to_owned(), RectI64::EMPTY);
        let Some(cell) = doc.cell(name) else {
            return RectI64::EMPTY;
        };
        let mut out = RectI64::EMPTY;
        for s in &cell.shapes {
            out = out.union(geometry_bbox(&s.geom));
        }
        for p in &cell.pins {
            out = out.union(rect_of(p.rect));
        }
        for t in &cell.texts {
            out = out.union_point(PointI64::new(t.pos[0], t.pos[1]));
        }
        for inst in &cell.instances {
            let child = visit(doc, &inst.cell, memo);
            out = out.union(instance_bbox(inst, child));
        }
        memo.insert(name.to_owned(), out);
        out
    }
    let mut memo = BTreeMap::new();
    for name in doc.cells.keys() {
        visit(doc, name, &mut memo);
    }
    memo
}

fn instance_bbox(inst: &crate::model::InstanceRec, child: RectI64) -> RectI64 {
    if child.is_empty() {
        return RectI64::EMPTY;
    }
    let base = instance_d4(inst)
        .apply_rect(child)
        .translate(inst.origin[0], inst.origin[1]);
    match inst.array {
        None => base,
        Some(a) => {
            let cx = i64::from(a.cols.max(1) - 1);
            let ry = i64::from(a.rows.max(1) - 1);
            let mut out = base;
            for (c, r) in [(cx, 0), (0, ry), (cx, ry)] {
                out = out.union(base.translate(
                    c * a.col_pitch[0] + r * a.row_pitch[0],
                    c * a.col_pitch[1] + r * a.row_pitch[1],
                ));
            }
            out
        }
    }
}

/// Bounding box of one record of `cell` (instances use their master's hierarchical bbox).
#[must_use]
pub fn record_bbox(doc: &LayoutDoc, cell: &str, uid: &str) -> Option<RectI64> {
    let c = doc.cell(cell)?;
    match c.kind_of(uid)? {
        RecordKind::Shape => c.shape(uid).map(|s| geometry_bbox(&s.geom)),
        RecordKind::Pin => c.pin(uid).map(|p| rect_of(p.rect)),
        RecordKind::Text => c
            .texts
            .iter()
            .find(|t| t.uid == uid)
            .map(|t| RectI64::new(t.pos[0], t.pos[1], t.pos[0], t.pos[1])),
        RecordKind::Instance => {
            let inst = c.instance(uid)?;
            let boxes = cell_bboxes(doc);
            Some(instance_bbox(
                inst,
                boxes.get(&inst.cell).copied().unwrap_or(RectI64::EMPTY),
            ))
        }
        RecordKind::Constraint => None,
    }
}

fn point_in_polygon(pts: &[[i64; 2]], p: PointI64) -> bool {
    let n = pts.len();
    let mut inside = false;
    let (px, py) = (i128::from(p.x), i128::from(p.y));
    for i in 0..n {
        let [xi, yi] = pts[i];
        let [xj, yj] = pts[(i + n - 1) % n];
        let (xi, yi, xj, yj) = (
            i128::from(xi),
            i128::from(yi),
            i128::from(xj),
            i128::from(yj),
        );
        if (yi > py) != (yj > py) {
            // x-intersection test without division: px < xi + (py-yi)*(xj-xi)/(yj-yi)
            let lhs = (px - xi) * (yj - yi);
            let rhs = (py - yi) * (xj - xi);
            if (yj > yi && lhs < rhs) || (yj < yi && lhs > rhs) {
                inside = !inside;
            }
        }
    }
    inside
}

fn dist2_point_segment(p: PointI64, a: [i64; 2], b: [i64; 2]) -> f64 {
    let (px, py) = (p.x as f64, p.y as f64);
    let (ax, ay, bx, by) = (a[0] as f64, a[1] as f64, b[0] as f64, b[1] as f64);
    let (dx, dy) = (bx - ax, by - ay);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 {
        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (cx, cy) = (ax + t * dx, ay + t * dy);
    (px - cx).powi(2) + (py - cy).powi(2)
}

/// Picks the record of `cell` under `p` (within `tol` DBU). Among hits, the smallest-area record
/// wins (ties: pins, shapes, texts, instances; then uid order). Constraints are not pickable.
#[must_use]
pub fn pick_record(doc: &LayoutDoc, cell: &str, p: PointI64, tol: i64) -> Option<String> {
    let c = doc.cell(cell)?;
    let tol = tol.max(0);
    let near = |r: RectI64| {
        p.x >= r.min_x - tol && p.x <= r.max_x + tol && p.y >= r.min_y - tol && p.y <= r.max_y + tol
    };
    let area = |r: RectI64| -> i128 { r.width().max(0) * r.height().max(0) };
    let mut best: Option<(i128, u8, String)> = None;
    let mut consider = |a: i128, rank: u8, uid: &str| {
        let cand = (a, rank, uid.to_owned());
        if best.as_ref().is_none_or(|b| cand < *b) {
            best = Some(cand);
        }
    };
    for pin in &c.pins {
        let r = rect_of(pin.rect);
        if near(r) {
            consider(area(r), 0, &pin.uid);
        }
    }
    for s in &c.shapes {
        let bb = geometry_bbox(&s.geom);
        if !near(bb) {
            continue;
        }
        let hit = match &s.geom {
            Geometry::Rect { .. } => true,
            Geometry::Polygon { pts } => {
                point_in_polygon(pts, p)
                    || pts.iter().enumerate().any(|(i, &a)| {
                        let b = pts[(i + 1) % pts.len()];
                        dist2_point_segment(p, a, b) <= (tol * tol) as f64
                    })
            }
            Geometry::Path { pts, width, .. } => {
                let reach = (*width as f64) / 2.0 + tol as f64;
                if pts.len() == 1 {
                    dist2_point_segment(p, pts[0], pts[0]) <= reach * reach
                } else {
                    pts.windows(2)
                        .any(|w| dist2_point_segment(p, w[0], w[1]) <= reach * reach)
                }
            }
        };
        if hit {
            consider(area(bb), 1, &s.uid);
        }
    }
    for t in &c.texts {
        let r = RectI64::new(t.pos[0], t.pos[1], t.pos[0], t.pos[1]);
        if near(r) {
            consider(0, 2, &t.uid);
        }
    }
    if !c.instances.is_empty() {
        let boxes = cell_bboxes(doc);
        for inst in &c.instances {
            let bb = instance_bbox(
                inst,
                boxes.get(&inst.cell).copied().unwrap_or(RectI64::EMPTY),
            );
            if !bb.is_empty() && near(bb) {
                consider(area(bb), 3, &inst.uid);
            }
        }
    }
    best.map(|(_, _, uid)| uid)
}

/// Nearest bounding-box edge of `bbox` to `p`, if within `tol` DBU of that edge's span.
#[must_use]
pub fn nearest_edge(bbox: RectI64, p: PointI64, tol: i64) -> Option<Edge> {
    if bbox.is_empty() {
        return None;
    }
    let inside_x = p.x >= bbox.min_x - tol && p.x <= bbox.max_x + tol;
    let inside_y = p.y >= bbox.min_y - tol && p.y <= bbox.max_y + tol;
    let mut best: Option<(i64, Edge)> = None;
    let mut consider = |d: i64, e: Edge| {
        if d <= tol && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, e));
        }
    };
    if inside_y {
        consider((p.x - bbox.min_x).abs(), Edge::Left);
        consider((p.x - bbox.max_x).abs(), Edge::Right);
    }
    if inside_x {
        consider((p.y - bbox.min_y).abs(), Edge::Bottom);
        consider((p.y - bbox.max_y).abs(), Edge::Top);
    }
    best.map(|(_, e)| e)
}
