//! Exact sub-millisecond hierarchical point and box spatial picker.

use std::collections::HashSet;

use rustlayout_core::{Affine2D, LayerKey, PointI32, PointI64, RectI32, RectI64};
use rustlayout_gds::{CellId, path_to_polygon};
use serde::{Deserialize, Serialize};

use crate::db::LayoutDb;
use crate::query::clamp_aref_indices;

/// Geometric kind of a picked shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickShapeKind {
    /// Axis-aligned rectangle (`BOUNDARY` / `BOX`).
    Rect,
    /// General polygon (`BOUNDARY`).
    Polygon,
    /// Path element (`PATH`).
    Path,
    /// Text label (`TEXT`).
    Text,
}

/// Detailed hierarchical inspection record for a picked shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PickHit {
    /// Full hierarchical instance path, e.g. `TOP/SRAM_BANK_64K/SRAM_BITCELL[3,12]`.
    pub instance_path: String,
    /// Owning leaf cell name.
    pub cell_name: String,
    /// Owning leaf cell ID.
    pub cell_id: CellId,
    /// Shape layer/datatype.
    pub layer: LayerKey,
    /// Geometric kind.
    pub kind: PickShapeKind,
    /// Local cell-space bounding box in DBU.
    pub local_bbox: RectI32,
    /// World-space bounding box in DBU.
    pub world_bbox: RectI64,
    /// Area in square DBU (0 for text).
    pub area_dbu2: f64,
    /// Perimeter in DBU (0 for text).
    pub perimeter_dbu: f64,
    /// World-space polygon vertices (4 corners for rect, expanded boundary for path).
    pub world_vertices: Vec<PointI64>,
    /// Optional text payload if `kind == PickShapeKind::Text`.
    pub text: Option<String>,
}

/// Exact hierarchical point pick at `world_pt` (with optional `tolerance_dbu` search radius).
#[must_use]
pub fn pick_point(
    db: &LayoutDb,
    root_cell: CellId,
    world_pt: PointI64,
    tolerance_dbu: i64,
    max_depth: usize,
    visible_layers: Option<&HashSet<LayerKey>>,
    max_hits: usize,
) -> Vec<PickHit> {
    let query_box = RectI64::new(
        world_pt.x.saturating_sub(tolerance_dbu),
        world_pt.y.saturating_sub(tolerance_dbu),
        world_pt.x.saturating_add(tolerance_dbu),
        world_pt.y.saturating_add(tolerance_dbu),
    );
    pick_box_inner(
        db,
        root_cell,
        query_box,
        Some(world_pt),
        tolerance_dbu,
        max_depth,
        visible_layers,
        max_hits,
    )
}

/// Exact hierarchical box pick returning all shapes intersecting `query_box` (up to `max_hits`).
#[must_use]
pub fn pick_box(
    db: &LayoutDb,
    root_cell: CellId,
    query_box: RectI64,
    max_depth: usize,
    visible_layers: Option<&HashSet<LayerKey>>,
    max_hits: usize,
) -> Vec<PickHit> {
    pick_box_inner(
        db,
        root_cell,
        query_box,
        None,
        0,
        max_depth,
        visible_layers,
        max_hits,
    )
}

fn pick_box_inner(
    db: &LayoutDb,
    root_cell: CellId,
    query_box: RectI64,
    exact_point: Option<PointI64>,
    tolerance_dbu: i64,
    max_depth: usize,
    visible_layers: Option<&HashSet<LayerKey>>,
    max_hits: usize,
) -> Vec<PickHit> {
    let mut hits = Vec::new();
    let Some(root) = db.cells.get(root_cell.index()) else {
        return hits;
    };
    if root.bbox.is_empty() || !root.bbox.intersects(query_box) {
        return hits;
    }

    struct Frame {
        cell_id: CellId,
        tf: Affine2D,
        depth: usize,
        path: String,
    }

    let mut stack = vec![Frame {
        cell_id: root_cell,
        tf: Affine2D::IDENTITY,
        depth: 0,
        path: root.name.clone(),
    }];
    let mut bvh_stack = Vec::with_capacity(64);

    while let Some(frame) = stack.pop() {
        if max_hits > 0 && hits.len() >= max_hits {
            break;
        }
        let cell = &db.cells[frame.cell_id.index()];
        let local_box = match frame.tf.inverse() {
            Some(inv) => inv.transform_rect_i64(query_box).clamp_to_i32(),
            None => RectI32::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX),
        };
        let local_pt =
            exact_point.and_then(|wp| frame.tf.inverse().map(|inv| inv.transform_point_i64(wp)));

        for bucket in &cell.layers {
            if let Some(vis) = visible_layers {
                if !vis.contains(&bucket.layer) {
                    continue;
                }
            }
            if bucket.bbox.is_empty() || !bucket.bbox.intersects(local_box) {
                continue;
            }

            // Rects via BVH
            let rect_bvh = db.bucket_rect_bvh(bucket);
            if !rect_bvh.is_empty() {
                let rects = db.bucket_rects(bucket);
                bvh_stack.clear();
                bvh_stack.push(0u32);
                while let Some(ni) = bvh_stack.pop() {
                    if max_hits > 0 && hits.len() >= max_hits {
                        break;
                    }
                    let node = &rect_bvh[ni as usize];
                    for s in 0..usize::from(node.valid_count) {
                        if !node.child_bbox(s).intersects(local_box) {
                            continue;
                        }
                        if node.is_child_leaf(s) {
                            let st = node.child_start[s] as usize;
                            let en = st + node.child_shape_count(s) as usize;
                            for &r in &rects[st..en] {
                                if !r.intersects(local_box) {
                                    continue;
                                }
                                let wbox = frame.tf.transform_rect_i64(r.to_i64());
                                if !wbox.intersects(query_box) {
                                    continue;
                                }
                                let corners = [
                                    frame.tf.transform_point_i64(PointI64::new(
                                        i64::from(r.min_x),
                                        i64::from(r.min_y),
                                    )),
                                    frame.tf.transform_point_i64(PointI64::new(
                                        i64::from(r.max_x),
                                        i64::from(r.min_y),
                                    )),
                                    frame.tf.transform_point_i64(PointI64::new(
                                        i64::from(r.max_x),
                                        i64::from(r.max_y),
                                    )),
                                    frame.tf.transform_point_i64(PointI64::new(
                                        i64::from(r.min_x),
                                        i64::from(r.max_y),
                                    )),
                                ];
                                hits.push(PickHit {
                                    instance_path: frame.path.clone(),
                                    cell_name: cell.name.clone(),
                                    cell_id: cell.id,
                                    layer: bucket.layer,
                                    kind: PickShapeKind::Rect,
                                    local_bbox: r,
                                    world_bbox: wbox,
                                    area_dbu2: r.area_u128() as f64,
                                    perimeter_dbu: 2.0 * (r.width() + r.height()) as f64,
                                    world_vertices: corners.to_vec(),
                                    text: None,
                                });
                                if max_hits > 0 && hits.len() >= max_hits {
                                    break;
                                }
                            }
                        } else {
                            bvh_stack.push(node.child_start[s]);
                        }
                    }
                }
            }

            // Polygons via BVH
            let poly_bvh = db.bucket_poly_bvh(bucket);
            if !poly_bvh.is_empty() {
                bvh_stack.clear();
                bvh_stack.push(0u32);
                while let Some(ni) = bvh_stack.pop() {
                    if max_hits > 0 && hits.len() >= max_hits {
                        break;
                    }
                    let node = &poly_bvh[ni as usize];
                    for s in 0..usize::from(node.valid_count) {
                        if !node.child_bbox(s).intersects(local_box) {
                            continue;
                        }
                        if node.is_child_leaf(s) {
                            let st = node.child_start[s] as usize;
                            let en = st + node.child_shape_count(s) as usize;
                            for poly in &bucket.polys[st..en] {
                                if !poly.bbox.intersects(local_box) {
                                    continue;
                                }
                                let verts = db.polygon_vertices(bucket, poly);
                                if let Some(lp) = local_pt {
                                    if tolerance_dbu == 0 && !point_in_polygon(lp, verts) {
                                        continue;
                                    }
                                }
                                let wverts: Vec<PointI64> = verts
                                    .iter()
                                    .map(|p| frame.tf.transform_point_i64(p.to_i64()))
                                    .collect();
                                let (area, perim) = polygon_area_perimeter(verts);
                                hits.push(PickHit {
                                    instance_path: frame.path.clone(),
                                    cell_name: cell.name.clone(),
                                    cell_id: cell.id,
                                    layer: bucket.layer,
                                    kind: PickShapeKind::Polygon,
                                    local_bbox: poly.bbox,
                                    world_bbox: frame.tf.transform_rect_i64(poly.bbox.to_i64()),
                                    area_dbu2: area,
                                    perimeter_dbu: perim,
                                    world_vertices: wverts,
                                    text: None,
                                });
                                if max_hits > 0 && hits.len() >= max_hits {
                                    break;
                                }
                            }
                        } else {
                            bvh_stack.push(node.child_start[s]);
                        }
                    }
                }
            }

            // Paths
            for path in &bucket.paths {
                if max_hits > 0 && hits.len() >= max_hits {
                    break;
                }
                if !path.bbox.intersects(local_box) {
                    continue;
                }
                let spine = db.path_vertices(bucket, path);
                let expanded =
                    path_to_polygon(spine, path.width, path.pathtype, path.bgnextn, path.endextn);
                if let Some(lp) = local_pt {
                    if tolerance_dbu == 0 && !point_in_polygon(lp, &expanded) {
                        continue;
                    }
                }
                let (area, perim) = polygon_area_perimeter(&expanded);
                let wverts: Vec<PointI64> = expanded
                    .iter()
                    .map(|p| frame.tf.transform_point_i64(p.to_i64()))
                    .collect();
                hits.push(PickHit {
                    instance_path: frame.path.clone(),
                    cell_name: cell.name.clone(),
                    cell_id: cell.id,
                    layer: bucket.layer,
                    kind: PickShapeKind::Path,
                    local_bbox: path.bbox,
                    world_bbox: frame.tf.transform_rect_i64(path.bbox.to_i64()),
                    area_dbu2: area,
                    perimeter_dbu: perim,
                    world_vertices: wverts,
                    text: None,
                });
            }

            // Texts
            for txt in &bucket.texts {
                if max_hits > 0 && hits.len() >= max_hits {
                    break;
                }
                if local_box.contains_point(txt.position) {
                    let wp = frame.tf.transform_point_i64(txt.position.to_i64());
                    hits.push(PickHit {
                        instance_path: frame.path.clone(),
                        cell_name: cell.name.clone(),
                        cell_id: cell.id,
                        layer: bucket.layer,
                        kind: PickShapeKind::Text,
                        local_bbox: RectI32::new(
                            txt.position.x,
                            txt.position.y,
                            txt.position.x,
                            txt.position.y,
                        ),
                        world_bbox: RectI64::new(wp.x, wp.y, wp.x, wp.y),
                        area_dbu2: 0.0,
                        perimeter_dbu: 0.0,
                        world_vertices: vec![wp],
                        text: Some(txt.text.clone()),
                    });
                }
            }
        }

        if frame.depth >= max_depth {
            continue;
        }

        // Descend SREFs (accelerated via 4-wide Hilbert SREF BVH when available)
        if !cell.sref_bvh.is_empty() {
            bvh_stack.clear();
            bvh_stack.push(0);
            while let Some(ni) = bvh_stack.pop() {
                let node = &cell.sref_bvh[ni as usize];
                for s in 0..usize::from(node.valid_count) {
                    if !node.child_bbox(s).intersects(local_box) {
                        continue;
                    }
                    if node.is_child_leaf(s) {
                        let st = node.child_start[s] as usize;
                        let en = st + node.child_shape_count(s) as usize;
                        for &si in &cell.sref_order[st..en] {
                            let sref = &cell.srefs[si as usize];
                            let child = &db.cells[sref.target.index()];
                            if child.bbox.is_empty() {
                                continue;
                            }
                            let ctf = frame.tf.compose(sref.transform);
                            if ctf.transform_rect_i64(child.bbox).intersects(query_box) {
                                stack.push(Frame {
                                    cell_id: sref.target,
                                    tf: ctf,
                                    depth: frame.depth + 1,
                                    path: format!("{}/{}", frame.path, child.name),
                                });
                            }
                        }
                    } else {
                        bvh_stack.push(node.child_start[s]);
                    }
                }
            }
        } else {
            for sref in &cell.srefs {
                let child = &db.cells[sref.target.index()];
                if child.bbox.is_empty() {
                    continue;
                }
                let ctf = frame.tf.compose(sref.transform);
                if ctf.transform_rect_i64(child.bbox).intersects(query_box) {
                    stack.push(Frame {
                        cell_id: sref.target,
                        tf: ctf,
                        depth: frame.depth + 1,
                        path: format!("{}/{}", frame.path, child.name),
                    });
                }
            }
        }

        // Descend clamped AREFs
        for aref in &cell.arefs {
            let child = &db.cells[aref.target.index()];
            if child.bbox.is_empty() {
                continue;
            }
            let Some((c0, c1, r0, r1)) = clamp_aref_indices(aref, frame.tf, child.bbox, query_box)
            else {
                continue;
            };
            for r in r0..=r1 {
                for c in c0..=c1 {
                    let ctf = frame.tf.compose(aref.instance_transform(c, r));
                    if ctf.transform_rect_i64(child.bbox).intersects(query_box) {
                        stack.push(Frame {
                            cell_id: aref.target,
                            tf: ctf,
                            depth: frame.depth + 1,
                            path: format!("{}/{}[{},{}]", frame.path, child.name, c, r),
                        });
                    }
                }
            }
        }
    }

    hits
}

/// Exact ray-casting point-in-polygon test in 64-bit integer coordinates.
#[must_use]
pub fn point_in_polygon(pt: PointI64, verts: &[PointI32]) -> bool {
    let n = verts.len();
    if n < 3 {
        return false;
    }
    let px = pt.x as f64;
    let py = pt.y as f64;
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let xi = f64::from(verts[i].x);
        let yi = f64::from(verts[i].y);
        let xj = f64::from(verts[j].x);
        let yj = f64::from(verts[j].y);
        let intersects = ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn polygon_area_perimeter(verts: &[PointI32]) -> (f64, f64) {
    let n = verts.len();
    if n < 3 {
        return (0.0, 0.0);
    }
    let mut area2 = 0.0f64;
    let mut perim = 0.0f64;
    for i in 0..n {
        let a = verts[i];
        let b = verts[(i + 1) % n];
        area2 += f64::from(a.x) * f64::from(b.y) - f64::from(b.x) * f64::from(a.y);
        perim += (f64::from(b.x) - f64::from(a.x)).hypot(f64::from(b.y) - f64::from(a.y));
    }
    (0.5 * area2.abs(), perim)
}
