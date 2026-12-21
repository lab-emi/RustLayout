// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Shared RF construction kernel (clean-room, textbook geometry):
//!
//! - **Exact 0/45/90-degree thick paths** ([`path45`], [`band_path`]): every edge of a trace
//!   lies on a *support line* `x = c`, `y = c`, `x - y = c` or `x + y = c` with `c` on the
//!   manufacturing grid, so every vertex (the intersection of two consecutive support lines) is
//!   an exact integer on the grid and every diagonal edge has `|dx| == |dy|`. Diagonal offsets
//!   are rounded *up* (`ceil_grid(d * sqrt 2)`), so diagonal widths and gaps are never below
//!   their axis-aligned values.
//! - **Octagons and Archimedean octagonal spirals** ([`octagon`], [`spiral_centerline`]).
//! - Cut arrays filling an overlap region ([`via_fill`], [`via_stack_fill`]), contacted
//!   substrate (`ptap`) rings ([`ptap_ring`]), fill-exclusion halos ([`fill_exclusion`]).
//! - **EmPort hints** ([`EmPortHint`], [`em_port_hints`]): every RF PCell records, in its
//!   normalized parameters under `em_ports`, which edge of which terminal is the port edge and
//!   which terminals are its return, so the RustLayout <-> RustEMS bridge can derive ports
//!   without re-deriving PCell geometry.

use std::collections::BTreeMap;

use rustlayout_edit::{EditResult, GeneratedCell};
use rustlayout_tech::Gds;

use crate::builder::{Builder, R, gen_err};
use crate::recipe::Recipe;

/// `sqrt(2)`.
pub const SQRT2: f64 = std::f64::consts::SQRT_2;

/// Rounds up to a multiple of `g`.
#[must_use]
pub fn ceil_to(v: i64, g: i64) -> i64 {
    let g = g.max(1);
    v.div_euclid(g) * g + if v.rem_euclid(g) == 0 { 0 } else { g }
}

/// Rounds down to a multiple of `g`.
#[must_use]
pub fn floor_to(v: i64, g: i64) -> i64 {
    let g = g.max(1);
    v.div_euclid(g) * g
}

/// Rounds to the nearest multiple of `g`.
#[must_use]
pub fn round_to(v: i64, g: i64) -> i64 {
    let g = g.max(1);
    floor_to(v + g / 2, g)
}

/// `ceil_grid(d * sqrt(2))`: the support-line constant shift of a diagonal edge moved by a
/// perpendicular distance `d`.
#[must_use]
pub fn diag_shift(d: i64, g: i64) -> i64 {
    if d <= 0 {
        return 0;
    }
    // Exact integer ceil of d*sqrt(2): smallest k with k^2 >= 2 d^2, then up to the grid.
    let target = 2 * i128::from(d) * i128::from(d);
    let mut k = (d as f64 * SQRT2).floor() as i64;
    while i128::from(k) * i128::from(k) < target {
        k += 1;
    }
    while k > 0 && i128::from(k - 1) * i128::from(k - 1) >= target {
        k -= 1;
    }
    ceil_to(k, g)
}

/// `floor_grid(d * sqrt(2))`: the largest grid multiple `k` with `k <= d * sqrt(2)`.
#[must_use]
pub fn diag_floor(d: i64, g: i64) -> i64 {
    if d <= 0 {
        return 0;
    }
    let target = 2 * i128::from(d) * i128::from(d);
    let mut k = (d as f64 * SQRT2).floor() as i64 + 1;
    while k > 0 && i128::from(k) * i128::from(k) > target {
        k -= 1;
    }
    floor_to(k, g)
}

/// Diagonal half-width shift of a trace of width `w` on a metal of minimum width `min_w`:
/// floor-rounded (perpendicular width in `(w - 1.5 g, w]`, so a trace drawn at a wide-metal
/// threshold never crosses it on its 45-degree pieces) unless `w` is the minimum width, where
/// it is ceil-rounded so the diagonal never drops below the minimum.
#[must_use]
pub fn trace_half_diag(w: i64, min_w: i64, g: i64) -> i64 {
    if w > min_w {
        diag_floor(w / 2, g)
    } else {
        diag_shift(w / 2, g)
    }
}

/// Mitred 0/45/90-degree trace of width `w` (multiple of `2 g`) on a metal of minimum width
/// `min_w`; see [`trace_half_diag`].
///
/// # Errors
/// See [`band_path`].
pub fn trace45(pts: &[[i64; 2]], w: i64, min_w: i64, g: i64) -> Result<Vec<[i64; 2]>, String> {
    if w <= 0 || w % (2 * g) != 0 {
        return Err(format!(
            "width {w} must be a positive multiple of {}",
            2 * g
        ));
    }
    let k = trace_half_diag(w, min_w, g);
    band_path(
        pts,
        Off {
            axis: w / 2,
            diag: k,
        },
        Off {
            axis: -w / 2,
            diag: -k,
        },
    )
}

/// Direction of a straight piece (multiples of 45 degrees).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir8 {
    /// +x.
    E,
    /// +x +y.
    NE,
    /// +y.
    N,
    /// -x +y.
    NW,
    /// -x.
    W,
    /// -x -y.
    SW,
    /// -y.
    S,
    /// +x -y.
    SE,
}

impl Dir8 {
    /// Direction of the segment `a -> b` (`None` unless axis-aligned or exactly diagonal).
    #[must_use]
    pub fn of(a: [i64; 2], b: [i64; 2]) -> Option<Self> {
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        Some(match (dx.signum(), dy.signum()) {
            (1, 0) => Self::E,
            (-1, 0) => Self::W,
            (0, 1) => Self::N,
            (0, -1) => Self::S,
            (sx, sy) if dx.abs() == dy.abs() => match (sx, sy) {
                (1, 1) => Self::NE,
                (-1, 1) => Self::NW,
                (-1, -1) => Self::SW,
                _ => Self::SE,
            },
            _ => return None,
        })
    }

    /// Index in 45-degree steps counter-clockwise from +x.
    #[must_use]
    pub const fn idx(self) -> i64 {
        match self {
            Self::E => 0,
            Self::NE => 1,
            Self::N => 2,
            Self::NW => 3,
            Self::W => 4,
            Self::SW => 5,
            Self::S => 6,
            Self::SE => 7,
        }
    }

    /// Whether the direction is axis-aligned.
    #[must_use]
    pub const fn axis(self) -> bool {
        self.idx() % 2 == 0
    }

    /// Support-line family `(a, b)` of lines parallel to this direction (`a x + b y = c`).
    #[must_use]
    pub const fn family(self) -> (i64, i64) {
        match self {
            Self::E | Self::W => (0, 1),
            Self::N | Self::S => (1, 0),
            Self::NE | Self::SW => (1, -1),
            Self::NW | Self::SE => (1, 1),
        }
    }

    /// Sign of the change of `a x + b y` when moving to the left of the direction of travel.
    #[must_use]
    pub const fn left_sign(self) -> i64 {
        match self {
            Self::E | Self::S | Self::SW | Self::SE => 1,
            Self::W | Self::N | Self::NE | Self::NW => -1,
        }
    }
}

/// A support line `a x + b y = c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Line {
    /// x coefficient.
    pub a: i64,
    /// y coefficient.
    pub b: i64,
    /// Constant.
    pub c: i64,
}

impl Line {
    /// Line of family `(a, b)` through `p`.
    #[must_use]
    pub const fn through(fam: (i64, i64), p: [i64; 2]) -> Self {
        Self {
            a: fam.0,
            b: fam.1,
            c: fam.0 * p[0] + fam.1 * p[1],
        }
    }

    /// Exact intersection (`Err` when parallel or not an integer point).
    ///
    /// # Errors
    /// Parallel lines or a non-integer intersection.
    pub fn meet(self, o: Self) -> Result<[i64; 2], String> {
        let det = self.a * o.b - o.a * self.b;
        if det == 0 {
            return Err("parallel support lines".into());
        }
        let xn = self.c * o.b - o.c * self.b;
        let yn = self.a * o.c - o.a * self.c;
        if xn % det != 0 || yn % det != 0 {
            return Err(format!(
                "support lines {self:?} and {o:?} do not meet on an integer point"
            ));
        }
        Ok([xn / det, yn / det])
    }
}

/// A signed edge offset from a centerline: `axis` (nm) for axis-aligned pieces, `diag`
/// (support-line constant shift, `~ axis * sqrt 2`) for diagonal pieces. Positive = left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Off {
    /// Offset of axis-aligned pieces (nm).
    pub axis: i64,
    /// Constant shift of diagonal pieces.
    pub diag: i64,
}

impl Off {
    /// Offset by a perpendicular distance `d` (diagonal shift rounded away from zero).
    #[must_use]
    pub fn dist(d: i64, g: i64) -> Self {
        let s = d.signum();
        Self {
            axis: d,
            diag: s * diag_shift(d.abs(), g),
        }
    }

    /// Sum of two offsets.
    #[must_use]
    pub const fn plus(self, o: Self) -> Self {
        Self {
            axis: self.axis + o.axis,
            diag: self.diag + o.diag,
        }
    }

    /// Negated offset.
    #[must_use]
    pub const fn neg(self) -> Self {
        Self {
            axis: -self.axis,
            diag: -self.diag,
        }
    }
}

fn offset_line(d: Dir8, center: Line, off: Off) -> Line {
    let v = if d.axis() { off.axis } else { off.diag };
    Line {
        c: center.c + d.left_sign() * v,
        ..center
    }
}

fn cap_line(d: Dir8, p: [i64; 2]) -> Line {
    // Perpendicular family through p.
    let perp = match d {
        Dir8::E | Dir8::W => (1, 0),
        Dir8::N | Dir8::S => (0, 1),
        Dir8::NE | Dir8::SW => (1, 1),
        Dir8::NW | Dir8::SE => (1, -1),
    };
    Line::through(perp, p)
}

/// One straight centerline run: start, end, direction.
type Run = ([i64; 2], [i64; 2], Dir8);

/// Simplifies a centerline: drops duplicate points and merges collinear same-direction runs.
fn simplify(pts: &[[i64; 2]]) -> Result<Vec<Run>, String> {
    let mut v: Vec<[i64; 2]> = Vec::new();
    for &p in pts {
        if v.last() != Some(&p) {
            v.push(p);
        }
    }
    if v.len() < 2 {
        return Err("path needs two distinct points".into());
    }
    let mut segs: Vec<([i64; 2], [i64; 2], Dir8)> = Vec::new();
    for w in v.windows(2) {
        let d = Dir8::of(w[0], w[1])
            .ok_or_else(|| format!("segment {:?} -> {:?} is not 0/45/90 degrees", w[0], w[1]))?;
        if let Some(last) = segs.last_mut()
            && last.2 == d
        {
            last.1 = w[1];
            continue;
        }
        segs.push((w[0], w[1], d));
    }
    for w in segs.windows(2) {
        let turn = (w[1].2.idx() - w[0].2.idx()).rem_euclid(8);
        if turn == 3 || turn == 4 || turn == 5 {
            return Err(format!(
                "turn {:?} -> {:?} at {:?} is sharper than 90 degrees",
                w[0].2, w[1].2, w[0].1
            ));
        }
    }
    Ok(segs)
}

/// Polygon of a band following the centerline `pts` between the edge offsets `left` and
/// `right` (signed, positive = left of travel; `left` must exceed `right`). Ends are cut
/// perpendicular to the first / last piece.
///
/// # Errors
/// Non-0/45/90 segments, turns sharper than 90 degrees, or a vertex off the integer grid.
pub fn band_path(pts: &[[i64; 2]], left: Off, right: Off) -> Result<Vec<[i64; 2]>, String> {
    if left.axis <= right.axis || left.diag <= right.diag {
        return Err("band edges must satisfy left > right".into());
    }
    let segs = simplify(pts)?;
    let lines: Vec<(Line, Line)> = segs
        .iter()
        .map(|&(a, _, d)| {
            let c = Line::through(d.family(), a);
            (offset_line(d, c, left), offset_line(d, c, right))
        })
        .collect();
    let first = &segs[0];
    let last = &segs[segs.len() - 1];
    let cap0 = cap_line(first.2, first.0);
    let cap1 = cap_line(last.2, last.1);
    let mut l = vec![cap0.meet(lines[0].0)?];
    let mut r = vec![cap0.meet(lines[0].1)?];
    for i in 1..segs.len() {
        l.push(lines[i - 1].0.meet(lines[i].0)?);
        r.push(lines[i - 1].1.meet(lines[i].1)?);
    }
    l.push(cap1.meet(lines[segs.len() - 1].0)?);
    r.push(cap1.meet(lines[segs.len() - 1].1)?);
    r.reverse();
    l.extend(r);
    Ok(l)
}

/// The 0/45/90-degree centerline `pts` offset by `off` (positive = left of travel): support
/// lines of every piece shifted exactly, consecutive pieces joined at their exact (integer)
/// intersection, ends cut perpendicular to the first / last piece.
///
/// # Errors
/// See [`band_path`].
pub fn offset_path(pts: &[[i64; 2]], off: Off) -> Result<Vec<[i64; 2]>, String> {
    let segs = simplify(pts)?;
    let lines: Vec<Line> = segs
        .iter()
        .map(|&(a, _, d)| offset_line(d, Line::through(d.family(), a), off))
        .collect();
    let first = &segs[0];
    let last = &segs[segs.len() - 1];
    let mut v = vec![cap_line(first.2, first.0).meet(lines[0])?];
    for i in 1..segs.len() {
        v.push(lines[i - 1].meet(lines[i])?);
    }
    v.push(cap_line(last.2, last.1).meet(lines[segs.len() - 1])?);
    Ok(v)
}

/// Polygon of a trace of width `w` (a multiple of `2 * grid`) along the 0/45/90-degree
/// centerline `pts` (grid points), mitered at every corner.
///
/// # Errors
/// See [`band_path`]; also an odd width.
pub fn path45(pts: &[[i64; 2]], w: i64, grid: i64) -> Result<Vec<[i64; 2]>, String> {
    if w <= 0 || w % (2 * grid) != 0 {
        return Err(format!(
            "width {w} must be a positive multiple of {}",
            2 * grid
        ));
    }
    let h = Off::dist(w / 2, grid);
    band_path(pts, h, h.neg())
}

/// Whether a 45-degree edge of the counter-clockwise polygon `poly` is *ambiguous* for a
/// non-Manhattan wide-metal body test of `(width, run)` (IHP `TM2.bR`: wider than 5 um with a
/// 50 um parallel run): the edge is at least `run` long, the nearest anti-parallel inward edge
/// is closer than `width` (the band is not wide), but every such edge with a projected overlap
/// of at least `run` is `width` or farther away (a run-limited body test would call it wide).
/// Mitred octagonal bands whose outer diagonal edge falls just above `run` while the inner one
/// stays below it hit this; generators nudge their geometry by whole grid steps until no edge
/// is ambiguous.
#[must_use]
pub fn wide_body_ambiguous(poly: &[[i64; 2]], width: i64, run: i64) -> bool {
    let n = poly.len();
    let w2 = i128::from(width) * i128::from(width);
    let r2 = i128::from(run) * i128::from(run);
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        let v = [i128::from(b[0] - a[0]), i128::from(b[1] - a[1])];
        if v[0] == 0 || v[1] == 0 {
            continue;
        }
        let len2 = v[0] * v[0] + v[1] * v[1];
        if len2 < r2 {
            continue;
        }
        let mut near: Option<i128> = None; // min side^2 / len2 over all facing edges (scaled)
        let mut far: Option<i128> = None; // same over facing edges with overlap >= run
        for j in 0..n {
            if j == i {
                continue;
            }
            let c = poly[j];
            let d = poly[(j + 1) % n];
            let u = [i128::from(d[0] - c[0]), i128::from(d[1] - c[1])];
            if v[0] * u[1] - v[1] * u[0] != 0 || v[0] * u[0] + v[1] * u[1] >= 0 {
                continue;
            }
            let side =
                |q: [i64; 2]| v[0] * i128::from(q[1] - a[1]) - v[1] * i128::from(q[0] - a[0]);
            let sd = side(c);
            if sd <= 0 {
                continue;
            }
            let dot = |q: [i64; 2]| v[0] * i128::from(q[0] - a[0]) + v[1] * i128::from(q[1] - a[1]);
            let (u0, u1) = (dot(c), dot(d));
            let overlap = u0.max(u1).min(len2) - u0.min(u1).max(0);
            if overlap <= 0 {
                continue;
            }
            // distance^2 = sd^2 / len2; compare via sd^2 against width^2 * len2.
            let d2 = sd * sd;
            near = Some(near.map_or(d2, |m: i128| m.min(d2)));
            // span^2 = overlap^2 / len2 >= run^2  <=>  overlap^2 >= run^2 * len2
            if overlap * overlap >= r2 * len2 {
                far = Some(far.map_or(d2, |m: i128| m.min(d2)));
            }
        }
        if let (Some(nr), Some(fr)) = (near, far)
            && nr < w2 * len2
            && fr >= w2 * len2
        {
            return true;
        }
    }
    false
}

/// [`wide_body_ambiguous`] against every wide-spacing tier of the deck metal `metal`.
#[must_use]
pub fn wide_tiers_ambiguous(rc: &Recipe, metal: &str, polys: &[Vec<[i64; 2]>]) -> bool {
    let Some(m) = rc.t.metal(metal) else {
        return false;
    };
    polys.iter().any(|p| {
        let ring = crate::builder::canonical_ring(p).unwrap_or_default();
        m.wide
            .iter()
            .any(|t| wide_body_ambiguous(&ring, t.0, t.1.max(t.0)))
    })
}

/// Exact centerline length as `(axis_nm, diagonal_steps)`: total = `axis + diag * sqrt(2)`.
#[must_use]
pub fn arc_len(pts: &[[i64; 2]]) -> (i64, i64) {
    let mut ax = 0;
    let mut dg = 0;
    for w in pts.windows(2) {
        let (dx, dy) = ((w[1][0] - w[0][0]).abs(), (w[1][1] - w[0][1]).abs());
        if dx == 0 || dy == 0 {
            ax += dx + dy;
        } else {
            dg += dx.min(dy);
            ax += (dx - dy).abs();
        }
    }
    (ax, dg)
}

/// Arc length in nm (`f64`).
#[must_use]
pub fn arc_len_nm(pts: &[[i64; 2]]) -> f64 {
    let (a, d) = arc_len(pts);
    a as f64 + d as f64 * SQRT2
}

/// Rotates a point by `q` quarter turns counter-clockwise about the origin.
#[must_use]
pub const fn rot(p: [i64; 2], q: u8) -> [i64; 2] {
    match q % 4 {
        0 => p,
        1 => [-p[1], p[0]],
        2 => [-p[0], -p[1]],
        _ => [p[1], -p[0]],
    }
}

/// Rotates a rectangle by `q` quarter turns about the origin.
#[must_use]
pub fn rot_rect(r: R, q: u8) -> R {
    let a = rot([r[0], r[1]], q);
    let b = rot([r[2], r[3]], q);
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[0].max(b[0]),
        a[1].max(b[1]),
    ]
}

/// Outer-edge support constants of an octagon of apothem `r`: `(r, d)` with `d = round(r *
/// sqrt 2)` on the grid.
#[must_use]
pub fn oct_d(r: i64, g: i64) -> i64 {
    round_to((r as f64 * SQRT2).round() as i64, g)
}

/// Closed octagon ring (apothem `r`, diagonal constant `d`) centred at the origin,
/// counter-clockwise.
#[must_use]
pub fn octagon(r: i64, d: i64) -> Vec<[i64; 2]> {
    vec![
        [d - r, -r],
        [r, r - d],
        [r, d - r],
        [d - r, r],
        [r - d, r],
        [-r, d - r],
        [-r, r - d],
        [r - d, -r],
    ]
}

/// Centerline radius pair `(axis, diag)` of side `j` of an Archimedean octagonal spiral that
/// starts with radius `(r0, d0)` and shrinks by the axis pitch `p` / diagonal pitch `pd` per
/// full turn (eight sides).
#[must_use]
pub fn spiral_radius(j: i64, r0: i64, d0: i64, p: i64, pd: i64, g: i64) -> (i64, i64) {
    (r0 - floor_to(j * p / 8, g), d0 - floor_to(j * pd / 8, g))
}

/// Corner between spiral side `j` and side `j + 1` (sides run clockwise starting with the
/// left side heading north).
#[must_use]
pub fn spiral_corner(j: i64, r0: i64, d0: i64, p: i64, pd: i64, g: i64) -> [i64; 2] {
    let (rj, dj) = spiral_radius(j, r0, d0, p, pd, g);
    let (rn, dn) = spiral_radius(j + 1, r0, d0, p, pd, g);
    match j.rem_euclid(8) {
        0 => [-rj, -rj + dn],
        1 => [rn - dj, rn],
        2 => [dn - rj, rj],
        3 => [rn, dj - rn],
        4 => [rj, rj - dn],
        5 => [dj - rn, -rn],
        6 => [rj - dn, -rj],
        _ => [-rn, rn - dj],
    }
}

/// Centerline of an Archimedean octagonal spiral: sides `0..=last` (clockwise from the left
/// side heading north), returning the corner points between consecutive sides (the caller
/// supplies the start point on side 0 and the end point on side `last`).
#[must_use]
pub fn spiral_centerline(last: i64, r0: i64, d0: i64, p: i64, pd: i64, g: i64) -> Vec<[i64; 2]> {
    (0..last)
        .map(|j| spiral_corner(j, r0, d0, p, pd, g))
        .collect()
}

/// Fills `region` (which both metals must cover) with an array of `cut` between the deck metals
/// `below` and `above`; returns the number of cuts placed.
///
/// # Errors
/// No cut between the metals or a region too small for one enclosed cut.
pub fn via_fill(
    rc: &Recipe,
    b: &mut Builder,
    below: &str,
    above: &str,
    region: R,
) -> EditResult<i64> {
    let cut =
        rc.t.cut_between(below, above)
            .ok_or_else(|| gen_err("via_fill", format!("no cut between {below} and {above}")))?;
    let enc = cut
        .enc_below
        .first()
        .map_or(0, |e| e.0.max(e.1))
        .max(cut.enc_above.0.max(cut.enc_above.1));
    let pitch = cut.size + cut.space;
    let (w, h) = (
        region[2] - region[0] - 2 * enc,
        region[3] - region[1] - 2 * enc,
    );
    let nx = (w + cut.space) / pitch;
    let ny = (h + cut.space) / pitch;
    if nx < 1 || ny < 1 {
        return Err(gen_err(
            "via_fill",
            format!(
                "{below}->{above} region {region:?} too small for one {} cut (needs {} nm)",
                cut.name,
                cut.size + 2 * enc
            ),
        ));
    }
    let tx = nx * cut.size + (nx - 1) * cut.space;
    let ty = ny * cut.size + (ny - 1) * cut.space;
    let ox = region[0] + floor_to((region[2] - region[0] - tx) / 2, rc.grid);
    let oy = region[1] + floor_to((region[3] - region[1] - ty) / 2, rc.grid);
    for i in 0..nx {
        for j in 0..ny {
            let x = ox + i * pitch;
            let y = oy + j * pitch;
            b.rect(cut.gds, [x, y, x + cut.size, y + cut.size]);
        }
    }
    Ok(nx * ny)
}

/// Stacked cut arrays from metal `bot` to metal `top` (deck names) over `region`, drawing the
/// intermediate metals as landing rectangles equal to `region`.
///
/// # Errors
/// Unknown metals or a region too small.
pub fn via_stack_fill(
    rc: &Recipe,
    b: &mut Builder,
    bot: &str,
    top: &str,
    region: R,
) -> EditResult<()> {
    let lo =
        rc.t.metal_index(bot)
            .ok_or_else(|| gen_err("via_stack_fill", format!("unknown metal '{bot}'")))?;
    let hi =
        rc.t.metal_index(top)
            .ok_or_else(|| gen_err("via_stack_fill", format!("unknown metal '{top}'")))?;
    let (lo, hi) = (lo.min(hi), lo.max(hi));
    for i in lo..hi {
        let a = rc.t.metals[i].name.clone();
        let c = rc.t.metals[i + 1].name.clone();
        if i > lo {
            b.rect(rc.t.metals[i].gds, region);
        }
        via_fill(rc, b, &a, &c, region)?;
    }
    Ok(())
}

/// Minimum square landing side able to carry one cut between two adjacent metals.
#[must_use]
pub fn via_land(rc: &Recipe, below: &str, above: &str) -> i64 {
    rc.t.cut_between(below, above).map_or(0, |cut| {
        let enc = cut
            .enc_below
            .first()
            .map_or(0, |e| e.0.max(e.1))
            .max(cut.enc_above.0.max(cut.enc_above.1));
        cut.size + 2 * enc
    })
}

/// Largest single-cut landing needed anywhere in the stack `bot..=top`, plus every metal's
/// own minimum width.
#[must_use]
pub fn stack_land(rc: &Recipe, bot: &str, top: &str) -> i64 {
    let (Some(lo), Some(hi)) = (rc.t.metal_index(bot), rc.t.metal_index(top)) else {
        return 0;
    };
    let (lo, hi) = (lo.min(hi), lo.max(hi));
    let mut side = 0;
    for i in lo..=hi {
        side = side.max(rc.t.metals[i].width);
        if i < hi {
            side = side.max(via_land(rc, &rc.t.metals[i].name, &rc.t.metals[i + 1].name));
        }
    }
    ceil_to(side, 2 * rc.grid)
}

/// Minimum spacing of the deck metal `name` for shapes of width `w` with long parallel runs
/// (the largest wide-metal tier that `w` triggers).
#[must_use]
pub fn metal_space(rc: &Recipe, name: &str, w: i64) -> i64 {
    rc.t.metal(name).map_or(0, |m| {
        m.wide
            .iter()
            .filter(|t| w >= t.0)
            .map(|t| t.2)
            .max()
            .unwrap_or(0)
            .max(m.space)
    })
}

/// Contacted substrate (`ptap`) ring around `inner` (gap already included by the caller):
/// P+ Activ ring of width `tw`, pSD, contacts along every side, and a Metal1 ring over it.
/// Returns the outer box of the Metal1 ring; declares terminal `name` on the Metal1 ring's
/// bottom side.
pub fn ptap_ring(rc: &Recipe, b: &mut Builder, inner: R, name: &str) -> R {
    tap_ring(rc, b, inner, false, name)
}

/// Contacted tap ring around `inner`: `ntap = false` draws the P+ substrate ring of
/// [`ptap_ring`]; `ntap = true` draws an N+ ring (N implant where the PDK has one) inside an
/// N-well annulus enclosing the ring by the well enclosure on both sides. Returns the outer box
/// of the Metal1 ring; declares terminal `name` on its bottom side.
pub fn tap_ring(rc: &Recipe, b: &mut Builder, inner: R, ntap: bool, name: &str) -> R {
    let tw = ceil_to(
        (rc.cont_w + 2 * rc.act_enc)
            .max(rc.act_w)
            .max(rc.strap_w + 2 * 20),
        2 * rc.grid,
    );
    let o = [inner[0] - tw, inner[1] - tw, inner[2] + tw, inner[3] + tw];
    let sides: [R; 4] = [
        [o[0], o[1], o[2], inner[1]],
        [o[0], inner[3], o[2], o[3]],
        [o[0], inner[1], inner[0], inner[3]],
        [inner[2], inner[1], o[2], inner[3]],
    ];
    for s in &sides {
        b.rect(rc.tap, *s);
        b.rect(rc.strap, *s);
    }
    // Implant (pSD for a P+ tie in PWell) / N-well annulus, as four bands around the ring.
    let band = |b: &mut Builder, layer: Gds, e: i64| {
        let og = [o[0] - e, o[1] - e, o[2] + e, o[3] + e];
        let ig = [inner[0] + e, inner[1] + e, inner[2] - e, inner[3] - e];
        if ig[0] < ig[2] && ig[1] < ig[3] {
            b.rect(layer, [og[0], og[1], og[2], ig[1]]);
            b.rect(layer, [og[0], ig[3], og[2], og[3]]);
            b.rect(layer, [og[0], ig[1], ig[0], ig[3]]);
            b.rect(layer, [ig[2], ig[1], og[2], ig[3]]);
        } else {
            b.rect(layer, og);
        }
    };
    if ntap {
        if let Some(n) = rc.nimp {
            band(b, n, rc.imp_enc);
        }
        band(b, rc.nwell, rc.nwell_enc);
    } else {
        band(b, rc.pimp, rc.imp_enc);
    }
    // Contacts on the ring centre line.
    let pitch = rc.cont_w + rc.cont_s;
    let mid = tw / 2;
    let mut place = |a0: i64, a1: i64, fixed: i64, horizontal: bool| {
        let span = a1 - a0 - 2 * rc.act_enc;
        let n = (span + rc.cont_s) / pitch;
        if n <= 0 {
            return;
        }
        let total = n * rc.cont_w + (n - 1) * rc.cont_s;
        let s0 = a0 + rc.act_enc + floor_to((span - total) / 2, rc.grid);
        for k in 0..n {
            let c0 = s0 + k * pitch;
            let r = if horizontal {
                [
                    c0,
                    fixed - rc.cont_w / 2,
                    c0 + rc.cont_w,
                    fixed + rc.cont_w / 2,
                ]
            } else {
                [
                    fixed - rc.cont_w / 2,
                    c0,
                    fixed + rc.cont_w / 2,
                    c0 + rc.cont_w,
                ]
            };
            b.rect(rc.cont, r);
        }
    };
    place(o[0], o[2], o[1] + mid, true);
    place(o[0], o[2], o[3] - mid, true);
    let gap_y = rc.cont_s + rc.cont_w / 2;
    place(
        inner[1] + gap_y - rc.act_enc,
        inner[3] - gap_y + rc.act_enc,
        o[0] + mid,
        false,
    );
    place(
        inner[1] + gap_y - rc.act_enc,
        inner[3] - gap_y + rc.act_enc,
        o[2] - mid,
        false,
    );
    b.terminal(name, rc.strap, [o[0], o[1], o[2], inner[1]]);
    o
}

/// Draws the fill-exclusion halo: `<layer>_nofill` (datatype 23) on every metal of the stack
/// (and IHP `NoMetFiller`), plus Activ / GatPoly `nofill` when the box stays below the 400 um
/// GatPoly:nofill limit (`GFil.i`). Returns the halo box.
pub fn fill_exclusion(rc: &Recipe, b: &mut Builder, bbox: R, halo: i64) -> R {
    let h = [
        bbox[0] - halo,
        bbox[1] - halo,
        bbox[2] + halo,
        bbox[3] + halo,
    ];
    let h = [
        floor_to(h[0], rc.grid),
        floor_to(h[1], rc.grid),
        ceil_to(h[2], rc.grid),
        ceil_to(h[3], rc.grid),
    ];
    for m in &rc.t.metals {
        if let Some(nf) = rc.t.nofill(&m.name) {
            b.rect(nf, h);
        }
    }
    if let Some(g) = rc.t.deck.gds("nometfiller") {
        b.rect(g, h);
    }
    let small = (h[2] - h[0]).max(h[3] - h[1]) < 399_000;
    if small {
        for l in ["active", "poly"] {
            if let Some(nf) = rc.t.nofill(l) {
                b.rect(nf, h);
            }
        }
    }
    h
}

/// Inductor recognition marker (`IND`) over `bbox`, when the PDK defines one.
pub fn ind_marker(rc: &Recipe, b: &mut Builder, bbox: R) {
    if let Some(g) = rc.t.deck.gds("ind") {
        b.rect(g, bbox);
    }
}

/// Parses a boolean-ish parameter string.
#[must_use]
pub fn truthy(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Outward normal of an EM port edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Side {
    /// -x.
    W,
    /// +x.
    E,
    /// -y.
    S,
    /// +y.
    N,
}

impl Side {
    /// Parses `w`/`e`/`s`/`n`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "w" => Some(Self::W),
            "e" => Some(Self::E),
            "s" => Some(Self::S),
            "n" => Some(Self::N),
            _ => None,
        }
    }

    /// Code letter.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::W => "w",
            Self::E => "e",
            Self::S => "s",
            Self::N => "n",
        }
    }

    /// Rotated by `q` quarter turns counter-clockwise.
    #[must_use]
    pub const fn rot(self, q: u8) -> Self {
        let i = match self {
            Self::E => 0,
            Self::N => 1,
            Self::W => 2,
            Self::S => 3,
        };
        match (i + q) % 4 {
            0 => Self::E,
            1 => Self::N,
            2 => Self::W,
            _ => Self::S,
        }
    }
}

/// Deterministic EM port hint derived from a PCell terminal: the port edge is the `side` edge
/// of the terminal's landing rectangle on its exact layer; `reference` names the return
/// terminals (empty = ground at infinity / caller-defined reference).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmPortHint {
    /// Port (= terminal) name.
    pub name: String,
    /// Landing layer `(layer, datatype)`.
    pub layer: Gds,
    /// Outward normal of the port edge.
    pub side: Side,
    /// Port edge as a degenerate rectangle `[x0, y0, x1, y1]` (zero width across the edge).
    pub edge: [i64; 4],
    /// Return terminals.
    pub reference: Vec<String>,
}

/// Encodes port hints for the normalized parameter `em_ports`: `P1:w@GND,P2:e@GND`.
#[must_use]
pub fn encode_ports(ports: &[(&str, Side, &[&str])]) -> String {
    ports
        .iter()
        .map(|(n, s, r)| {
            if r.is_empty() {
                format!("{n}:{}", s.code())
            } else {
                format!("{n}:{}@{}", s.code(), r.join("|"))
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// EM port hints of a generated cell (empty when it carries no `em_ports` record).
#[must_use]
pub fn em_port_hints(cell: &GeneratedCell) -> Vec<EmPortHint> {
    em_port_hints_of(&cell.cell)
}

/// EM port hints of a generated master cell (empty without generator `em_ports` metadata).
#[must_use]
pub fn em_port_hints_of(cell: &rustlayout_edit::CellDoc) -> Vec<EmPortHint> {
    let Some(meta) = cell.generator.as_ref() else {
        return Vec::new();
    };
    let Some(spec) = meta.params.get("em_ports") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in spec.split(',').filter(|s| !s.is_empty()) {
        let (head, refs) = item.split_once('@').unwrap_or((item, ""));
        let Some((name, side)) = head.split_once(':') else {
            continue;
        };
        let Some(side) = Side::parse(side) else {
            continue;
        };
        let Some(t) = cell.terminals.iter().find(|t| t.name == name) else {
            continue;
        };
        let r = t.rect;
        let edge = match side {
            Side::W => [r[0], r[1], r[0], r[3]],
            Side::E => [r[2], r[1], r[2], r[3]],
            Side::S => [r[0], r[1], r[2], r[1]],
            Side::N => [r[0], r[3], r[2], r[3]],
        };
        out.push(EmPortHint {
            name: name.to_owned(),
            layer: (t.layer, t.purpose),
            side,
            edge,
            reference: refs
                .split('|')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
        });
    }
    out
}

/// Whether `kind` is an RF passive / structure PCell that must carry a fill-exclusion halo.
#[must_use]
pub fn is_rf_passive(kind: &str) -> bool {
    matches!(
        kind,
        "inductor2"
            | "inductor3"
            | "xfmr_planar"
            | "xfmr_stacked"
            | "cap_rfcmim"
            | "cpw"
            | "gcpw"
            | "msline"
            | "coupler_90"
            | "wilkinson"
            | "pad_gsg"
            | "bondpad"
            | "pgs"
    )
}

/// Subtracts `holes` from `outer`, returning disjoint rectangles (coordinate-compressed).
#[must_use]
pub fn rect_minus(outer: R, holes: &[R]) -> Vec<R> {
    let mut xs = vec![outer[0], outer[2]];
    let mut ys = vec![outer[1], outer[3]];
    for h in holes {
        for x in [h[0], h[2]] {
            if x > outer[0] && x < outer[2] {
                xs.push(x);
            }
        }
        for y in [h[1], h[3]] {
            if y > outer[1] && y < outer[3] {
                ys.push(y);
            }
        }
    }
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();
    let covered = |x0: i64, y0: i64, x1: i64, y1: i64| {
        holes
            .iter()
            .any(|h| h[0] <= x0 && h[1] <= y0 && h[2] >= x1 && h[3] >= y1)
    };
    // Row-merged cells.
    let mut rows: Vec<Vec<R>> = Vec::new();
    for yw in ys.windows(2) {
        let mut row: Vec<R> = Vec::new();
        for xw in xs.windows(2) {
            if covered(xw[0], yw[0], xw[1], yw[1]) {
                continue;
            }
            if let Some(last) = row.last_mut()
                && last[2] == xw[0]
            {
                last[2] = xw[1];
                continue;
            }
            row.push([xw[0], yw[0], xw[1], yw[1]]);
        }
        rows.push(row);
    }
    // Merge identical spans of consecutive rows vertically.
    let mut out: Vec<R> = Vec::new();
    for row in rows {
        for r in row {
            if let Some(prev) = out
                .iter_mut()
                .find(|p| p[3] == r[1] && p[0] == r[0] && p[2] == r[2])
            {
                prev[3] = r[3];
            } else {
                out.push(r);
            }
        }
    }
    out
}

/// Normalized-parameter helper.
#[derive(Debug, Default)]
pub struct Norm(pub BTreeMap<String, String>);

impl Norm {
    /// Inserts a value.
    pub fn set(&mut self, k: &str, v: impl ToString) -> &mut Self {
        self.0.insert(k.to_owned(), v.to_string());
        self
    }

    /// Inserts a micrometre length.
    pub fn um(&mut self, k: &str, nm: i64) -> &mut Self {
        self.0.insert(k.to_owned(), crate::params::um_str(nm));
        self
    }

    /// Inserts a boolean as `0` / `1`.
    pub fn flag(&mut self, k: &str, v: bool) -> &mut Self {
        self.0.insert(k.to_owned(), u8::from(v).to_string());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diag_shift_is_exact_ceil() {
        assert_eq!(diag_shift(1000, 5), 1415);
        assert_eq!(diag_shift(5000, 5), 7075);
        assert_eq!(diag_shift(0, 5), 0);
        assert_eq!(diag_floor(2500, 5), 3535);
        assert_eq!(trace_half_diag(5000, 2000, 5), 3535);
        assert_eq!(trace_half_diag(2000, 2000, 5), 1415);
        for d in [5, 10, 995, 1640, 2000, 12_345] {
            let k = diag_shift(d, 5);
            assert!((k as f64) >= d as f64 * SQRT2 - 1e-9, "{d}");
            assert!((k - 5) as f64 <= d as f64 * SQRT2 + 1e-9, "{d}");
        }
    }

    #[test]
    fn path45_is_on_grid_with_45_degree_edges() {
        let pts = [
            [0, 0],
            [10_000, 0],
            [15_000, 5000],
            [15_000, 20_000],
            [5000, 30_000],
            [0, 30_000],
        ];
        let poly = path45(&pts, 2000, 5).unwrap_or_else(|e| panic!("{e}"));
        let n = poly.len();
        for i in 0..n {
            let a = poly[i];
            let b = poly[(i + 1) % n];
            assert_eq!(a[0] % 5, 0);
            assert_eq!(a[1] % 5, 0);
            let (dx, dy) = ((b[0] - a[0]).abs(), (b[1] - a[1]).abs());
            assert!(dx == 0 || dy == 0 || dx == dy, "{a:?}->{b:?}");
        }
        assert!(path45(&[[0, 0], [10, 0], [0, 5]], 10, 5).is_err());
        assert!(path45(&[[0, 0], [100, 0], [0, 0]], 10, 5).is_err());
    }

    #[test]
    fn wide_body_window_detected() {
        // A 5 um octagonal ring band (diagonal perpendicular width 4.999 um): at r = 60 um its
        // outer diagonal edges are just over 50 um while the mitred inner ones are below it.
        let ring_of = |r: i64| {
            let d = oct_d(r, 5);
            let pts = [
                [-r, 0],
                [-r, d - r],
                [r - d, r],
                [d - r, r],
                [r, d - r],
                [r, r - d],
                [d - r, -r],
                [r - d, -r],
                [-r, r - d],
                [-r, -10_000],
            ];
            let poly = trace45(&pts, 5000, 2000, 5).unwrap_or_else(|e| panic!("{e}"));
            crate::builder::canonical_ring(&poly).unwrap_or_default()
        };
        assert!(wide_body_ambiguous(&ring_of(60_000), 5001, 50_001));
        assert!(!wide_body_ambiguous(&ring_of(40_000), 5001, 50_001));
        assert!(!wide_body_ambiguous(&ring_of(90_000), 5001, 50_001));
    }

    #[test]
    fn rect_minus_partitions() {
        let parts = rect_minus([0, 0, 10, 10], &[[2, 2, 4, 8], [6, 0, 8, 10]]);
        let area: i64 = parts.iter().map(|r| (r[2] - r[0]) * (r[3] - r[1])).sum();
        assert_eq!(area, 100 - 12 - 20);
    }
}
