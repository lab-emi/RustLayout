// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Exact integer-DBU Manhattan geometry helpers shared by the local DRC, the PCell generators,
//! and the router: hierarchy flattening to rectangles and compressed-grid regions.

use std::collections::BTreeMap;

use rustlayout_core::{PointI64, RectI64, TransformD4};
use rustlayout_edit::{Geometry, InstanceRec, LayoutDoc, PathEndType, cell_bboxes};

/// `[x0, y0, x1, y1]` with `x0 < x1`, `y0 < y1`.
pub type Rect = [i64; 4];

/// Whether two closed rectangles touch or overlap.
#[must_use]
pub const fn touches(a: Rect, b: Rect) -> bool {
    a[0] <= b[2] && b[0] <= a[2] && a[1] <= b[3] && b[1] <= a[3]
}

/// Whether two rectangles overlap with positive area.
#[must_use]
pub const fn overlaps(a: Rect, b: Rect) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

/// Rectangle grown by `d` on every side.
#[must_use]
pub const fn grow(r: Rect, d: i64) -> Rect {
    [r[0] - d, r[1] - d, r[2] + d, r[3] + d]
}

/// Bounding box of rectangles (`None` when empty).
#[must_use]
pub fn bbox_of(rects: impl IntoIterator<Item = Rect>) -> Option<Rect> {
    rects.into_iter().fold(None, |acc, r| {
        Some(match acc {
            None => r,
            Some(a) => [
                a[0].min(r[0]),
                a[1].min(r[1]),
                a[2].max(r[2]),
                a[3].max(r[3]),
            ],
        })
    })
}

/// Euclidean-free (Chebyshev-like) separation: max of the x and y gaps (0 when touching).
#[must_use]
pub fn gap(a: Rect, b: Rect) -> (i64, i64) {
    let gx = (b[0] - a[2]).max(a[0] - b[2]).max(0);
    let gy = (b[1] - a[3]).max(a[1] - b[3]).max(0);
    (gx, gy)
}

/// Rectangles covering a Manhattan path (interior joints extended by half the width,
/// matching the RustDRC / RustRCX path conversion).
#[must_use]
pub fn path_rects(pts: &[[i64; 2]], width: i64, end: PathEndType) -> Vec<Rect> {
    let hw = width / 2;
    let (bgn, endx) = match end {
        PathEndType::Flush | PathEndType::Round => (0, 0),
        PathEndType::Square => (hw, hw),
        PathEndType::Custom { bgn_ext, end_ext } => (bgn_ext, end_ext),
    };
    let n = pts.len();
    let mut out = Vec::with_capacity(n.saturating_sub(1));
    for i in 0..n.saturating_sub(1) {
        let [ax, ay] = pts[i];
        let [bx, by] = pts[i + 1];
        let e0 = if i == 0 { bgn } else { hw };
        let e1 = if i + 2 == n { endx } else { hw };
        let r = if ay == by {
            let (lo, hi, elo, ehi) = if ax <= bx {
                (ax, bx, e0, e1)
            } else {
                (bx, ax, e1, e0)
            };
            [lo - elo, ay - hw, hi + ehi, ay + hw]
        } else if ax == bx {
            let (lo, hi, elo, ehi) = if ay <= by {
                (ay, by, e0, e1)
            } else {
                (by, ay, e1, e0)
            };
            [ax - hw, lo - elo, ax + hw, hi + ehi]
        } else {
            // Non-Manhattan segment: conservative bounding box.
            [
                ax.min(bx) - hw,
                ay.min(by) - hw,
                ax.max(bx) + hw,
                ay.max(by) + hw,
            ]
        };
        if r[0] < r[2] && r[1] < r[3] {
            out.push(r);
        }
    }
    out
}

/// Scanline decomposition of a simple Manhattan polygon ring into disjoint rectangles
/// (non-Manhattan rings fall back to their bounding box).
#[must_use]
pub fn polygon_rects(pts: &[[i64; 2]]) -> Vec<Rect> {
    let n = pts.len();
    if n < 3 {
        return Vec::new();
    }
    let manhattan = (0..n).all(|i| {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        a[0] == b[0] || a[1] == b[1]
    });
    if !manhattan {
        let xs = pts.iter().map(|p| p[0]);
        let ys = pts.iter().map(|p| p[1]);
        let (x0, x1) = (xs.clone().min().unwrap_or(0), xs.max().unwrap_or(0));
        let (y0, y1) = (ys.clone().min().unwrap_or(0), ys.max().unwrap_or(0));
        return if x0 < x1 && y0 < y1 {
            vec![[x0, y0, x1, y1]]
        } else {
            Vec::new()
        };
    }
    let mut ys: Vec<i64> = pts.iter().map(|p| p[1]).collect();
    ys.sort_unstable();
    ys.dedup();
    let mut out: Vec<Rect> = Vec::new();
    for w in ys.windows(2) {
        let (y0, y1) = (w[0], w[1]);
        let mut xs: Vec<i64> = Vec::new();
        for i in 0..n {
            let a = pts[i];
            let b = pts[(i + 1) % n];
            if a[0] == b[0] && a[1].min(b[1]) <= y0 && a[1].max(b[1]) >= y1 {
                xs.push(a[0]);
            }
        }
        xs.sort_unstable();
        for pair in xs.as_chunks::<2>().0 {
            if pair[0] < pair[1] {
                // Merge with an identical slab directly below.
                if let Some(prev) = out
                    .iter_mut()
                    .rev()
                    .find(|r| r[3] == y0 && r[0] == pair[0] && r[2] == pair[1])
                {
                    prev[3] = y1;
                } else {
                    out.push([pair[0], y0, pair[1], y1]);
                }
            }
        }
    }
    out
}

/// Rectangles covering a geometry.
#[must_use]
pub fn geometry_rects(g: &Geometry) -> Vec<Rect> {
    match g {
        Geometry::Rect { x0, y0, x1, y1 } => vec![[*x0, *y0, *x1, *y1]],
        Geometry::Polygon { pts } => polygon_rects(pts),
        Geometry::Path {
            pts,
            width,
            end_type,
        } => path_rects(pts, *width, *end_type),
    }
}

/// Exact placement transform: D4 then translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// Orientation.
    pub d4: TransformD4,
    /// X offset.
    pub dx: i64,
    /// Y offset.
    pub dy: i64,
}

impl Placement {
    /// Identity.
    pub const IDENTITY: Self = Self {
        d4: TransformD4::R0,
        dx: 0,
        dy: 0,
    };

    /// Placement of an instance element.
    #[must_use]
    pub fn of_instance(inst: &InstanceRec, col: u16, row: u16) -> Self {
        let d4 = TransformD4::from_reflect_and_quarters(
            inst.mirror_x,
            (inst.angle_deg.rem_euclid(360) / 90) as u8,
        );
        let (mut dx, mut dy) = (inst.origin[0], inst.origin[1]);
        if let Some(a) = &inst.array {
            dx += i64::from(col) * a.col_pitch[0] + i64::from(row) * a.row_pitch[0];
            dy += i64::from(col) * a.col_pitch[1] + i64::from(row) * a.row_pitch[1];
        }
        Self { d4, dx, dy }
    }

    /// `self ∘ inner` (apply `inner` first).
    #[must_use]
    pub fn then_inner(self, inner: Self) -> Self {
        let p = self.d4.apply_point(PointI64::new(inner.dx, inner.dy));
        Self {
            d4: self.d4.compose(inner.d4),
            dx: p.x + self.dx,
            dy: p.y + self.dy,
        }
    }

    /// Applies to a point.
    #[must_use]
    pub fn point(self, p: [i64; 2]) -> [i64; 2] {
        let q = self.d4.apply_point(PointI64::new(p[0], p[1]));
        [q.x + self.dx, q.y + self.dy]
    }

    /// Applies to a rectangle.
    #[must_use]
    pub fn rect(self, r: Rect) -> Rect {
        let q = self
            .d4
            .apply_rect(RectI64::from_corners(r[0], r[1], r[2], r[3]));
        [
            q.min_x + self.dx,
            q.min_y + self.dy,
            q.max_x + self.dx,
            q.max_y + self.dy,
        ]
    }
}

/// A flattened rectangle with its owning net annotation (if any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatRect {
    /// GDSII layer.
    pub layer: u16,
    /// GDSII datatype.
    pub purpose: u16,
    /// Geometry.
    pub rect: Rect,
    /// Net annotation of the source record (shape `net`, pin name, or instance `conns`).
    pub net: Option<String>,
    /// Hierarchical instance path (`""` for top-level records).
    pub path: String,
}

/// Flattens `cell` of `doc` into rectangles, pruning instances outside `clip` (when given).
/// Pins are included as rectangles; texts are not.
#[must_use]
pub fn flatten(doc: &LayoutDoc, cell: &str, clip: Option<Rect>) -> Vec<FlatRect> {
    let bboxes = cell_bboxes(doc);
    let mut out = Vec::new();
    flatten_into(
        doc,
        &bboxes,
        cell,
        Placement::IDENTITY,
        clip,
        "",
        &mut out,
        0,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn flatten_into(
    doc: &LayoutDoc,
    bboxes: &BTreeMap<String, RectI64>,
    cell: &str,
    xf: Placement,
    clip: Option<Rect>,
    path: &str,
    out: &mut Vec<FlatRect>,
    depth: usize,
) {
    let Some(c) = doc.cell(cell) else { return };
    if depth > 64 {
        return;
    }
    let keep = |r: Rect| clip.is_none_or(|k| touches(k, r));
    for s in &c.shapes {
        for r in geometry_rects(&s.geom) {
            let r = xf.rect(r);
            if keep(r) {
                out.push(FlatRect {
                    layer: s.layer,
                    purpose: s.purpose,
                    rect: r,
                    net: s.net.clone(),
                    path: path.to_owned(),
                });
            }
        }
    }
    for p in &c.pins {
        let r = xf.rect(p.rect);
        if keep(r) {
            out.push(FlatRect {
                layer: p.layer,
                purpose: p.purpose,
                rect: r,
                net: Some(p.net.clone().unwrap_or_else(|| p.name.clone())),
                path: path.to_owned(),
            });
        }
    }
    for inst in &c.instances {
        let (cols, rows) = inst.array.as_ref().map_or((1, 1), |a| (a.cols, a.rows));
        let child_bbox = bboxes.get(&inst.cell).copied();
        for col in 0..cols {
            for row in 0..rows {
                let px = xf.then_inner(Placement::of_instance(inst, col, row));
                if let (Some(k), Some(b)) = (clip, child_bbox) {
                    if b.is_empty() {
                        continue;
                    }
                    let r = px.rect([b.min_x, b.min_y, b.max_x, b.max_y]);
                    if !touches(k, r) {
                        continue;
                    }
                }
                let child_path = if path.is_empty() {
                    inst.name.clone()
                } else {
                    format!("{path}/{}", inst.name)
                };
                let before = out.len();
                flatten_into(
                    doc,
                    bboxes,
                    &inst.cell,
                    px,
                    clip,
                    &child_path,
                    out,
                    depth + 1,
                );
                // Instance connectivity: a single-terminal device (`net`/`B` conns) or a via
                // stack names the net of all of its geometry.
                if let Some(net) = inst.conns.get("net") {
                    for f in &mut out[before..] {
                        f.net.get_or_insert_with(|| net.clone());
                    }
                }
            }
        }
    }
}

/// Coordinate-compressed grid over a window.
#[derive(Debug, Clone)]
pub struct Grid {
    /// Sorted unique x breakpoints.
    pub xs: Vec<i64>,
    /// Sorted unique y breakpoints.
    pub ys: Vec<i64>,
}

impl Grid {
    /// Builds the grid of `window` refined by all rectangle edges inside it.
    #[must_use]
    pub fn new<'a>(window: Rect, rects: impl IntoIterator<Item = &'a Rect>) -> Self {
        let mut xs = vec![window[0], window[2]];
        let mut ys = vec![window[1], window[3]];
        for r in rects {
            for x in [r[0], r[2]] {
                if x > window[0] && x < window[2] {
                    xs.push(x);
                }
            }
            for y in [r[1], r[3]] {
                if y > window[1] && y < window[3] {
                    ys.push(y);
                }
            }
        }
        xs.sort_unstable();
        xs.dedup();
        ys.sort_unstable();
        ys.dedup();
        Self { xs, ys }
    }

    /// Column count.
    #[must_use]
    pub fn nx(&self) -> usize {
        self.xs.len().saturating_sub(1)
    }

    /// Row count.
    #[must_use]
    pub fn ny(&self) -> usize {
        self.ys.len().saturating_sub(1)
    }

    /// Rasterizes rectangles (clipped to the window).
    #[must_use]
    pub fn region<'a>(&self, rects: impl IntoIterator<Item = &'a Rect>) -> Region {
        let (nx, ny) = (self.nx(), self.ny());
        let mut cells = vec![false; nx * ny];
        for r in rects {
            let i0 = self.xs.partition_point(|&x| x < r[0]);
            let i1 = self.xs.partition_point(|&x| x < r[2]);
            let j0 = self.ys.partition_point(|&y| y < r[1]);
            let j1 = self.ys.partition_point(|&y| y < r[3]);
            for j in j0..j1.min(ny) {
                for i in i0..i1.min(nx) {
                    cells[j * nx + i] = true;
                }
            }
        }
        Region { nx, ny, cells }
    }
}

/// Boolean raster on a [`Grid`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    nx: usize,
    ny: usize,
    cells: Vec<bool>,
}

/// One maximal covered run inside a grid row (or column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    /// Band index (row for horizontal runs, column for vertical runs).
    pub band: usize,
    /// First covered cell index along the band.
    pub lo: usize,
    /// One past the last covered cell.
    pub hi: usize,
}

impl Region {
    /// Cell state.
    #[must_use]
    pub fn get(&self, i: usize, j: usize) -> bool {
        self.cells[j * self.nx + i]
    }

    /// Boolean combination.
    #[must_use]
    pub fn zip(&self, other: &Self, f: impl Fn(bool, bool) -> bool) -> Self {
        Self {
            nx: self.nx,
            ny: self.ny,
            cells: self
                .cells
                .iter()
                .zip(&other.cells)
                .map(|(&a, &b)| f(a, b))
                .collect(),
        }
    }

    /// Whether nothing is covered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.cells.iter().any(|&c| c)
    }

    /// 4-connected component labels (`usize::MAX` for empty cells) and the component count.
    #[must_use]
    pub fn components(&self) -> (Vec<usize>, usize) {
        let mut label = vec![usize::MAX; self.cells.len()];
        let mut next = 0;
        let mut stack = Vec::new();
        for start in 0..self.cells.len() {
            if !self.cells[start] || label[start] != usize::MAX {
                continue;
            }
            label[start] = next;
            stack.push(start);
            while let Some(k) = stack.pop() {
                let (i, j) = (k % self.nx, k / self.nx);
                let mut nb = [usize::MAX; 4];
                if i > 0 {
                    nb[0] = k - 1;
                }
                if i + 1 < self.nx {
                    nb[1] = k + 1;
                }
                if j > 0 {
                    nb[2] = k - self.nx;
                }
                if j + 1 < self.ny {
                    nb[3] = k + self.nx;
                }
                for n in nb {
                    if n != usize::MAX && self.cells[n] && label[n] == usize::MAX {
                        label[n] = next;
                        stack.push(n);
                    }
                }
            }
            next += 1;
        }
        (label, next)
    }

    /// Components of `self` that touch (share an edge or a cell with) `other`.
    #[must_use]
    pub fn interacting(&self, other: &Self) -> Self {
        let (label, n) = self.components();
        let mut hit = vec![false; n];
        for k in 0..self.cells.len() {
            if label[k] == usize::MAX {
                continue;
            }
            let (i, j) = (k % self.nx, k / self.nx);
            let near = other.cells[k]
                || (i > 0 && other.cells[k - 1])
                || (i + 1 < self.nx && other.cells[k + 1])
                || (j > 0 && other.cells[k - self.nx])
                || (j + 1 < self.ny && other.cells[k + self.nx]);
            if near {
                hit[label[k]] = true;
            }
        }
        Self {
            nx: self.nx,
            ny: self.ny,
            cells: label.iter().map(|&l| l != usize::MAX && hit[l]).collect(),
        }
    }

    /// Horizontal runs per row.
    #[must_use]
    pub fn h_runs(&self) -> Vec<Run> {
        let mut out = Vec::new();
        for j in 0..self.ny {
            let mut i = 0;
            while i < self.nx {
                if self.get(i, j) {
                    let lo = i;
                    while i < self.nx && self.get(i, j) {
                        i += 1;
                    }
                    out.push(Run { band: j, lo, hi: i });
                } else {
                    i += 1;
                }
            }
        }
        out
    }

    /// Vertical runs per column.
    #[must_use]
    pub fn v_runs(&self) -> Vec<Run> {
        let mut out = Vec::new();
        for i in 0..self.nx {
            let mut j = 0;
            while j < self.ny {
                if self.get(i, j) {
                    let lo = j;
                    while j < self.ny && self.get(i, j) {
                        j += 1;
                    }
                    out.push(Run { band: i, lo, hi: j });
                } else {
                    j += 1;
                }
            }
        }
        out
    }

    /// Bounding boxes and areas of 4-connected components, with a flag telling whether the
    /// component touches the window border.
    #[must_use]
    pub fn component_boxes(&self, grid: &Grid) -> Vec<(Rect, i128, bool)> {
        let (label, n) = self.components();
        let mut out: Vec<(Rect, i128, bool)> =
            vec![([i64::MAX, i64::MAX, i64::MIN, i64::MIN], 0, false); n];
        for k in 0..self.cells.len() {
            let l = label[k];
            if l == usize::MAX {
                continue;
            }
            let (i, j) = (k % self.nx, k / self.nx);
            let r = [grid.xs[i], grid.ys[j], grid.xs[i + 1], grid.ys[j + 1]];
            let e = &mut out[l];
            e.0 = [
                e.0[0].min(r[0]),
                e.0[1].min(r[1]),
                e.0[2].max(r[2]),
                e.0[3].max(r[3]),
            ];
            e.1 += i128::from(r[2] - r[0]) * i128::from(r[3] - r[1]);
            if i == 0 || j == 0 || i + 1 == self.nx || j + 1 == self.ny {
                e.2 = true;
            }
        }
        out
    }
}

/// Whether the union of `cover` fully covers `r`.
#[must_use]
pub fn covered(r: Rect, cover: &[Rect]) -> bool {
    let local: Vec<Rect> = cover.iter().copied().filter(|c| overlaps(*c, r)).collect();
    if local.is_empty() {
        return false;
    }
    let grid = Grid::new(r, local.iter());
    let reg = grid.region(local.iter());
    !reg.cells.iter().any(|&c| !c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_rects_extend_interior_joints() {
        let r = path_rects(&[[0, 0], [1000, 0], [1000, 500]], 200, PathEndType::Flush);
        assert_eq!(r, vec![[0, -100, 1100, 100], [900, -100, 1100, 500]]);
    }

    #[test]
    fn polygon_l_shape() {
        let r = polygon_rects(&[
            [0, 0],
            [300, 0],
            [300, 100],
            [100, 100],
            [100, 300],
            [0, 300],
        ]);
        assert_eq!(r, vec![[0, 0, 300, 100], [0, 100, 100, 300]]);
    }

    #[test]
    fn coverage_union() {
        assert!(covered([0, 0, 10, 10], &[[0, 0, 5, 10], [5, 0, 10, 10]]));
        assert!(!covered([0, 0, 10, 10], &[[0, 0, 5, 10], [6, 0, 10, 10]]));
    }
}
