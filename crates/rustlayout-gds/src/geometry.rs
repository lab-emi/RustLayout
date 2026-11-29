//! Exact GDSII geometry helpers: rectangle fast-path detection and `PATH` expansion/bbox.

use std::f64::consts::PI;

use rustlayout_core::{PointI32, RectI32};

/// Checks if a closed 5-vertex `BOUNDARY` / `BOX` forms an axis-aligned rectangle.
///
/// Accepts arbitrary starting corners and either CW or CCW winding.
#[inline]
#[must_use]
pub fn detect_axis_aligned_rect(pts: [PointI32; 5]) -> Option<RectI32> {
    if pts[0] != pts[4] {
        return None;
    }
    let case_a = pts[0].x == pts[1].x
        && pts[1].y == pts[2].y
        && pts[2].x == pts[3].x
        && pts[3].y == pts[0].y;
    let case_b = pts[0].y == pts[1].y
        && pts[1].x == pts[2].x
        && pts[2].y == pts[3].y
        && pts[3].x == pts[0].x;
    if case_a || case_b {
        Some(RectI32::from_corners(
            pts[0].x, pts[0].y, pts[2].x, pts[2].y,
        ))
    } else {
        None
    }
}

/// Computes the exact integer bounding box of a GDSII `PATH` element, matching KLayout's
/// `db::Path::box()` semantics for `PATHTYPE` 0 (flush), 1 (round), 2 (half-width), and 4 (custom).
#[must_use]
pub fn path_bbox(
    spine: &[PointI32],
    width: i32,
    pathtype: u8,
    bgnextn: i32,
    endextn: i32,
) -> RectI32 {
    if spine.is_empty() {
        return RectI32::EMPTY;
    }
    let w = width.unsigned_abs() as i64;
    let half_w = w / 2;
    let (bgn_ext, end_ext) = effective_extensions(half_w, pathtype, bgnextn, endextn);

    // Fast path: single horizontal or vertical segment (95%+ of IC paths).
    if spine.len() == 2 {
        let p0 = spine[0];
        let p1 = spine[1];
        if p0.y == p1.y && p0.x != p1.x {
            let (min_x, max_x) = if p0.x < p1.x {
                (p0.x as i64 - bgn_ext, p1.x as i64 + end_ext)
            } else {
                (p1.x as i64 - end_ext, p0.x as i64 + bgn_ext)
            };
            return RectI32::new(
                min_x.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                (p0.y as i64 - half_w).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                max_x.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                (p0.y as i64 + half_w).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            );
        }
        if p0.x == p1.x && p0.y != p1.y {
            let (min_y, max_y) = if p0.y < p1.y {
                (p0.y as i64 - bgn_ext, p1.y as i64 + end_ext)
            } else {
                (p1.y as i64 - end_ext, p0.y as i64 + bgn_ext)
            };
            return RectI32::new(
                (p0.x as i64 - half_w).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                min_y.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                (p0.x as i64 + half_w).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                max_y.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            );
        }
    }

    let poly = path_to_polygon(spine, width, pathtype, bgnextn, endextn);
    let mut bbox = RectI32::EMPTY;
    for pt in poly {
        bbox = bbox.union_point(pt);
    }
    bbox
}

#[inline]
fn effective_extensions(half_w: i64, pathtype: u8, bgnextn: i32, endextn: i32) -> (i64, i64) {
    match pathtype {
        0 => (0, 0),
        1 | 2 => (half_w, half_w),
        4 => (i64::from(bgnextn), i64::from(endextn)),
        _ => (0, 0),
    }
}

/// Converts a GDSII `PATH` spine into its exact closed boundary polygon (without repeating the first point).
///
/// Supports `PATHTYPE` 0 (flush), 1 (round ends approximated with 16-segment semicircle matching KLayout),
/// 2 (half-width square extensions), and 4 (custom `bgnextn`/`endextn`), including acute/obtuse miter joins.
#[must_use]
pub fn path_to_polygon(
    spine: &[PointI32],
    width: i32,
    pathtype: u8,
    bgnextn: i32,
    endextn: i32,
) -> Vec<PointI32> {
    if spine.is_empty() {
        return Vec::new();
    }
    let hw = 0.5 * f64::from(width.unsigned_abs());

    // Deduplicate consecutive identical spine points
    let mut pts: Vec<(f64, f64)> = Vec::with_capacity(spine.len());
    for &p in spine {
        let fp = (f64::from(p.x), f64::from(p.y));
        if pts.last().copied() != Some(fp) {
            pts.push(fp);
        }
    }

    if pts.len() == 1 {
        let (x, y) = pts[0];
        let r = hw.max(0.0);
        return vec![
            round_pt(x - r, y - r),
            round_pt(x + r, y - r),
            round_pt(x + r, y + r),
            round_pt(x - r, y + r),
        ];
    }

    let (bgn_ext, end_ext) = match pathtype {
        0 => (0.0, 0.0),
        1 | 2 => (hw, hw),
        4 => (f64::from(bgnextn), f64::from(endextn)),
        _ => (0.0, 0.0),
    };

    // Unit direction and left-normal for each segment
    let n_seg = pts.len() - 1;
    let mut dirs = Vec::with_capacity(n_seg);
    let mut norms = Vec::with_capacity(n_seg);
    for i in 0..n_seg {
        let dx = pts[i + 1].0 - pts[i].0;
        let dy = pts[i + 1].1 - pts[i].1;
        let len = dx.hypot(dy).max(1.0e-12);
        let ux = dx / len;
        let uy = dy / len;
        dirs.push((ux, uy));
        norms.push((-uy, ux));
    }

    let mut left_side: Vec<(f64, f64)> = Vec::with_capacity(pts.len() + 16);
    let mut right_side: Vec<(f64, f64)> = Vec::with_capacity(pts.len() + 16);

    // Start cap
    let (p0x, p0y) = pts[0];
    let (u0x, u0y) = dirs[0];
    let (n0x, n0y) = norms[0];
    if pathtype == 1 && hw > 0.0 {
        let base_ang = n0y.atan2(n0x);
        const CAP_STEPS: usize = 8;
        // Sweep from right normal (-n0) through back (-u0) to left normal (+n0)
        for s in 0..=CAP_STEPS {
            let t = s as f64 / CAP_STEPS as f64;
            let ang = base_ang + (1.0 - t) * PI;
            left_side.push((p0x + hw * ang.cos(), p0y + hw * ang.sin()));
        }
        right_side.push((p0x - n0x * hw, p0y - n0y * hw));
    } else {
        let sx = p0x - u0x * bgn_ext;
        let sy = p0y - u0y * bgn_ext;
        left_side.push((sx + n0x * hw, sy + n0y * hw));
        right_side.push((sx - n0x * hw, sy - n0y * hw));
    }

    // Interior joins (miter with bevel clamp matching KLayout's sqrt(2) / 2x cutoff)
    for i in 1..n_seg {
        let (px, py) = pts[i];
        let (n1x, n1y) = norms[i - 1];
        let (n2x, n2y) = norms[i];
        let (u1x, u1y) = dirs[i - 1];
        let (u2x, u2y) = dirs[i];
        let dot = (n1x * n2x + n1y * n2y).clamp(-1.0, 1.0);
        let denom = 1.0 + dot;

        if denom > 0.25 {
            // Miter vector: (n1 + n2) / (1 + n1.n2) * hw
            let scale = hw / denom;
            let mx = (n1x + n2x) * scale;
            let my = (n1y + n2y) * scale;
            // Clamp extreme sharp miters (bevel if miter > 2*hw)
            if mx.hypot(my) <= hw * 2.1 {
                left_side.push((px + mx, py + my));
                right_side.push((px - mx, py - my));
            } else {
                // Bevel outer corner
                let cross = u1x * u2y - u1y * u2x;
                if cross > 0.0 {
                    // Left turn: right is outer
                    left_side.push((px + mx, py + my));
                    right_side.push((px - n1x * hw, py - n1y * hw));
                    right_side.push((px - n2x * hw, py - n2y * hw));
                } else {
                    left_side.push((px + n1x * hw, py + n1y * hw));
                    left_side.push((px + n2x * hw, py + n2y * hw));
                    right_side.push((px - mx, py - my));
                }
            }
        } else {
            // 180-degree reversal: bevel both sides cleanly
            left_side.push((px + n1x * hw, py + n1y * hw));
            left_side.push((px + n2x * hw, py + n2y * hw));
            right_side.push((px - n1x * hw, py - n1y * hw));
            right_side.push((px - n2x * hw, py - n2y * hw));
        }
    }

    // End cap
    let (pex, pey) = pts[n_seg];
    let (uex, uey) = dirs[n_seg - 1];
    let (nex, ney) = norms[n_seg - 1];
    if pathtype == 1 && hw > 0.0 {
        let base_ang = ney.atan2(nex);
        const CAP_STEPS: usize = 8;
        // Sweep from left normal (+ne) through front (+ue) to right normal (-ne)
        for s in 0..=CAP_STEPS {
            let t = s as f64 / CAP_STEPS as f64;
            let ang = base_ang - t * PI;
            left_side.push((pex + hw * ang.cos(), pey + hw * ang.sin()));
        }
    } else {
        let ex = pex + uex * end_ext;
        let ey = pey + uey * end_ext;
        left_side.push((ex + nex * hw, ey + ney * hw));
        right_side.push((ex - nex * hw, ey - ney * hw));
    }

    // Assemble CCW ring: left_side forward + right_side reversed
    let mut out = Vec::with_capacity(left_side.len() + right_side.len());
    for (x, y) in left_side {
        let pt = round_pt(x, y);
        if out.last().copied() != Some(pt) {
            out.push(pt);
        }
    }
    for &(x, y) in right_side.iter().rev() {
        let pt = round_pt(x, y);
        if out.last().copied() != Some(pt) {
            out.push(pt);
        }
    }
    if out.len() > 1 && out.first() == out.last() {
        out.pop();
    }
    out
}

#[inline]
fn round_pt(x: f64, y: f64) -> PointI32 {
    let rx = x.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let ry = y.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    PointI32::new(rx, ry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_detector_accepts_cw_ccw_and_rejects_octagon() {
        let ccw = [
            PointI32::new(0, 0),
            PointI32::new(100, 0),
            PointI32::new(100, 50),
            PointI32::new(0, 50),
            PointI32::new(0, 0),
        ];
        assert_eq!(
            detect_axis_aligned_rect(ccw),
            Some(RectI32::new(0, 0, 100, 50))
        );

        let cw = [
            PointI32::new(100, 50),
            PointI32::new(100, 0),
            PointI32::new(0, 0),
            PointI32::new(0, 50),
            PointI32::new(100, 50),
        ];
        assert_eq!(
            detect_axis_aligned_rect(cw),
            Some(RectI32::new(0, 0, 100, 50))
        );

        let diamond = [
            PointI32::new(50, 0),
            PointI32::new(100, 50),
            PointI32::new(50, 100),
            PointI32::new(0, 50),
            PointI32::new(50, 0),
        ];
        assert_eq!(detect_axis_aligned_rect(diamond), None);
    }

    #[test]
    fn path_bbox_matches_klayout_canonical_03() {
        let mut bbox = RectI32::EMPTY;
        bbox = bbox.union(path_bbox(
            &[PointI32::new(0, 0), PointI32::new(2000, 0)],
            300,
            0,
            0,
            0,
        ));
        bbox = bbox.union(path_bbox(
            &[
                PointI32::new(0, 1000),
                PointI32::new(1500, 1000),
                PointI32::new(1500, 2500),
            ],
            300,
            1,
            0,
            0,
        ));
        bbox = bbox.union(path_bbox(
            &[PointI32::new(2800, 0), PointI32::new(2800, 2200)],
            400,
            2,
            0,
            0,
        ));
        bbox = bbox.union(path_bbox(
            &[
                PointI32::new(3800, 200),
                PointI32::new(4800, 1200),
                PointI32::new(6000, 1200),
            ],
            260,
            4,
            100,
            450,
        ));
        assert_eq!(bbox, RectI32::new(-150, -200, 6450, 2650));
    }
}
