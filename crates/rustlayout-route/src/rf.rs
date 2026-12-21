// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RF routing geometry on the integer DBU grid (clean-room, after Pozar, *Microwave
//! Engineering*, and the usual RFIC layout practice):
//!
//! - [`chamfer_path`]: 45-degree (octagonal) bends replacing every 90-degree corner of a
//!   Manhattan centerline, with exact `|dx| == |dy|` diagonals on the manufacturing grid.
//! - [`mitered_bend90`]: a 90-degree bend polygon whose outer corner is mitered by a fraction of
//!   the corner diagonal (exact 45-degree cut).
//! - [`taper45`]: a width step with 45-degree transitions.
//! - [`symmetric_pair`] / [`coupled_pair`]: differential pairs, either mirror images about an
//!   axis (exactly equal lengths) or coupled at spacing `s` along a centerline with a trombone
//!   that matches the lengths to within a tolerance.
//! - [`fence_pitch`] / [`via_fence`]: via-fence stitching at a pitch no larger than
//!   `lambda / 20` (and the requested pitch), clamped to the via minimum pitch.
//!
//! Lengths are kept exact as `axis + diag * sqrt(2)` ([`ArcLen`]); comparisons against a
//! tolerance are decided exactly in integers.

use std::cmp::Ordering;

use rustlayout_pcell::rf::{Dir8, Off, SQRT2, arc_len, ceil_to, floor_to, offset_path, round_to};

/// A grid point (nm).
pub type Pt = [i64; 2];

/// Exact arc length `axis + diag * sqrt(2)` (nm).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArcLen {
    /// Axis-aligned length (nm).
    pub axis: i64,
    /// Diagonal pieces' per-axis extent (nm); each contributes `diag * sqrt(2)`.
    pub diag: i64,
}

/// Exact sign of `x + y * sqrt(2)`.
fn sign_xy(x: i64, y: i64) -> Ordering {
    match (x.cmp(&0), y.cmp(&0)) {
        (Ordering::Equal, o) | (o, Ordering::Equal) => o,
        (a, b) if a == b => a,
        (Ordering::Greater, _) => {
            (i128::from(x) * i128::from(x)).cmp(&(2 * i128::from(y) * i128::from(y)))
        }
        _ => (2 * i128::from(y) * i128::from(y)).cmp(&(i128::from(x) * i128::from(x))),
    }
}

impl ArcLen {
    /// Arc length of a 0/45/90-degree polyline.
    #[must_use]
    pub fn of(pts: &[Pt]) -> Self {
        let (axis, diag) = arc_len(pts);
        Self { axis, diag }
    }

    /// Length in nm (`f64`, for reporting only).
    #[must_use]
    pub fn nm(self) -> f64 {
        self.axis as f64 + self.diag as f64 * SQRT2
    }

    /// `self - o`.
    #[must_use]
    pub const fn minus(self, o: Self) -> Self {
        Self {
            axis: self.axis - o.axis,
            diag: self.diag - o.diag,
        }
    }

    /// Exact comparison.
    #[must_use]
    pub fn exact_cmp(self, o: Self) -> Ordering {
        let d = self.minus(o);
        sign_xy(d.axis, d.diag)
    }

    /// Exactly `|self - o| <= tol` (nm).
    #[must_use]
    pub fn within(self, o: Self, tol: i64) -> bool {
        let d = self.minus(o);
        sign_xy(d.axis - tol, d.diag) != Ordering::Greater
            && sign_xy(d.axis + tol, d.diag) != Ordering::Less
    }
}

/// `true` when every vertex lies on `grid` and every segment is horizontal, vertical or an
/// exact 45-degree diagonal.
#[must_use]
pub fn is_grid_45(pts: &[Pt], grid: i64) -> bool {
    pts.iter().all(|p| p[0] % grid == 0 && p[1] % grid == 0)
        && pts
            .windows(2)
            .all(|w| Dir8::of(w[0], w[1]).is_some() || w[0] == w[1])
}

/// `true` when every edge of the closed polygon is 0/45/90 degrees and every vertex on `grid`.
#[must_use]
pub fn is_grid_45_ring(ring: &[Pt], grid: i64) -> bool {
    let mut closed = ring.to_vec();
    if let Some(&f) = ring.first() {
        closed.push(f);
    }
    is_grid_45(&closed, grid)
}

fn unit(a: Pt, b: Pt) -> Pt {
    [(b[0] - a[0]).signum(), (b[1] - a[1]).signum()]
}

/// Replaces every 90-degree corner of the Manhattan centerline `pts` by a 45-degree chamfer
/// cutting `chamfer` nm (rounded down to `grid`) off both legs.
///
/// # Errors
/// Non-Manhattan input or legs shorter than the chamfers they carry.
pub fn chamfer_path(pts: &[Pt], chamfer: i64, grid: i64) -> Result<Vec<Pt>, String> {
    let c = floor_to(chamfer, grid);
    let mut v: Vec<Pt> = Vec::new();
    for &p in pts {
        if v.last() != Some(&p) {
            v.push(p);
        }
    }
    if v.len() < 2 {
        return Err("path needs two distinct points".into());
    }
    for w in v.windows(2) {
        if w[0][0] != w[1][0] && w[0][1] != w[1][1] {
            return Err(format!("segment {:?} -> {:?} is not Manhattan", w[0], w[1]));
        }
    }
    let n = v.len();
    // Each leg carries at most one chamfer per end.
    for i in 0..n - 1 {
        let len = (v[i + 1][0] - v[i][0]).abs() + (v[i + 1][1] - v[i][1]).abs();
        let ends = i64::from(i > 0) + i64::from(i + 2 < n);
        if len < ends * c {
            return Err(format!(
                "leg {i} ({len} nm) too short for {ends} chamfer(s) of {c} nm"
            ));
        }
    }
    let mut out = vec![v[0]];
    for i in 1..n - 1 {
        let (din, dout) = (unit(v[i - 1], v[i]), unit(v[i], v[i + 1]));
        if din == dout || c == 0 {
            out.push(v[i]);
            continue;
        }
        out.push([v[i][0] - din[0] * c, v[i][1] - din[1] * c]);
        out.push([v[i][0] + dout[0] * c, v[i][1] + dout[1] * c]);
    }
    out.push(v[n - 1]);
    Ok(out)
}

/// Quarter turns of an axis direction from +x.
fn quarter(d: Pt) -> Option<u8> {
    match d {
        [1, 0] => Some(0),
        [0, 1] => Some(1),
        [-1, 0] => Some(2),
        [0, -1] => Some(3),
        _ => None,
    }
}

fn rot(p: Pt, q: u8) -> Pt {
    rustlayout_pcell::rf::rot(p, q)
}

/// 90-degree bend polygon of a trace of width `w` arriving along `din` and leaving along `dout`
/// (unit axis vectors) at `corner`, legs `lead` nm long, the outer corner cut at 45 degrees by
/// the fraction `miter` (0..1) of the corner diagonal (`miter = 0` is a square corner).
///
/// # Errors
/// Non-perpendicular directions, an odd width or a miter cutting through the inner edge.
pub fn mitered_bend90(
    corner: Pt,
    din: Pt,
    dout: Pt,
    w: i64,
    lead: i64,
    miter: f64,
    grid: i64,
) -> Result<Vec<Pt>, String> {
    if w <= 0 || w % (2 * grid) != 0 {
        return Err(format!(
            "width {w} must be a positive multiple of {}",
            2 * grid
        ));
    }
    let (Some(qi), Some(qo)) = (quarter(din), quarter(dout)) else {
        return Err("directions must be unit axis vectors".into());
    };
    let turn = (i16::from(qo) - i16::from(qi)).rem_euclid(4);
    if turn != 1 && turn != 3 {
        return Err("bend directions must be perpendicular".into());
    }
    if !(0.0..1.0).contains(&miter) {
        return Err("miter must be within [0, 1)".into());
    }
    let h = w / 2;
    // Corner-diagonal fraction -> leg of the cut triangle (2 * miter * w), on the grid.
    let c = floor_to((2.0 * miter * w as f64).round() as i64, grid);
    if lead < h + c {
        return Err(format!(
            "lead {lead} nm shorter than the bend needs ({} nm)",
            h + c
        ));
    }
    // Canonical bend: arriving east, leaving north (left turn); mirrored for right turns.
    let mut ring: Vec<Pt> = vec![[-lead, -h], [h - c, -h]];
    if c > 0 {
        ring.push([h, -h + c]);
    }
    ring.extend([[h, lead], [-h, lead], [-h, h], [-lead, h]]);
    if turn == 3 {
        ring = ring.iter().rev().map(|p| [p[0], -p[1]]).collect();
    }
    Ok(ring
        .into_iter()
        .map(|p| {
            let r = rot(p, qi);
            [corner[0] + r[0], corner[1] + r[1]]
        })
        .collect())
}

/// Taper polygon from width `w0` at `start` to width `w1` along the axis direction `dir`,
/// `len` nm long, with 45-degree transitions (both widths multiples of `2 * grid`).
///
/// # Errors
/// Bad widths, a non-axis direction, or `len` shorter than the transition.
pub fn taper45(
    start: Pt,
    dir: Pt,
    len: i64,
    w0: i64,
    w1: i64,
    grid: i64,
) -> Result<Vec<Pt>, String> {
    for w in [w0, w1] {
        if w <= 0 || w % (2 * grid) != 0 {
            return Err(format!(
                "width {w} must be a positive multiple of {}",
                2 * grid
            ));
        }
    }
    let q = quarter(dir).ok_or("direction must be a unit axis vector")?;
    let t = (w1 - w0).abs() / 2;
    if len < t {
        return Err(format!(
            "taper length {len} nm shorter than its 45-degree transition {t} nm"
        ));
    }
    let (h0, h1) = (w0 / 2, w1 / 2);
    let ring: Vec<Pt> = if t == 0 {
        vec![[0, -h0], [len, -h0], [len, h0], [0, h0]]
    } else {
        vec![[0, -h0], [t, -h1], [len, -h1], [len, h1], [t, h1], [0, h0]]
    };
    Ok(ring
        .into_iter()
        .map(|p| {
            let r = rot(p, q);
            [start[0] + r[0], start[1] + r[1]]
        })
        .collect())
}

/// Mirror axis of a symmetric pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorAxis {
    /// The vertical line `x = c`.
    X(i64),
    /// The horizontal line `y = c`.
    Y(i64),
}

/// Mirror image of `pts` about `axis`.
#[must_use]
pub fn mirror(pts: &[Pt], axis: MirrorAxis) -> Vec<Pt> {
    pts.iter()
        .map(|p| match axis {
            MirrorAxis::X(c) => [2 * c - p[0], p[1]],
            MirrorAxis::Y(c) => [p[0], 2 * c - p[1]],
        })
        .collect()
}

/// A length-matching meander inserted into one conductor of a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trombone {
    /// Inserted into the `p` conductor (else `n`).
    pub on_p: bool,
    /// Excursion height (nm); adds exactly `2 * height` of axis length.
    pub height: i64,
    /// Bump width along the segment (nm).
    pub width: i64,
}

/// A routed differential pair (centerlines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffPair {
    /// Positive conductor centerline.
    pub p: Vec<Pt>,
    /// Negative conductor centerline.
    pub n: Vec<Pt>,
    /// Exact lengths.
    pub len_p: ArcLen,
    /// Exact lengths.
    pub len_n: ArcLen,
    /// Length-matching meander, when one was needed.
    pub trombone: Option<Trombone>,
}

impl DiffPair {
    /// `len_p - len_n` in nm (`f64`, reporting).
    #[must_use]
    pub fn mismatch_nm(&self) -> f64 {
        self.len_p.minus(self.len_n).nm()
    }
}

/// Smallest distance (nm, `f64`) from `p` to the mirror axis over every vertex.
fn axis_distance(pts: &[Pt], axis: MirrorAxis) -> i64 {
    pts.iter()
        .map(|p| match axis {
            MirrorAxis::X(c) => (p[0] - c).abs(),
            MirrorAxis::Y(c) => (p[1] - c).abs(),
        })
        .min()
        .unwrap_or(0)
}

/// Symmetric pair: `n` is the mirror image of `p` about `axis`, so both lengths are exactly
/// equal. `p` must stay on one side of the axis, at least `(s + w) / 2` away from it.
///
/// # Errors
/// A `p` crossing or approaching the axis, or a non-0/45/90 path.
pub fn symmetric_pair(
    p: &[Pt],
    axis: MirrorAxis,
    s: i64,
    w: i64,
    grid: i64,
) -> Result<DiffPair, String> {
    if !is_grid_45(p, grid) {
        return Err("p must be a 0/45/90-degree grid path".into());
    }
    let side = |q: &Pt| match axis {
        MirrorAxis::X(c) => (q[0] - c).signum(),
        MirrorAxis::Y(c) => (q[1] - c).signum(),
    };
    let s0 = p.first().map_or(0, side);
    if s0 == 0 || p.iter().any(|q| side(q) != s0) {
        return Err("p must stay strictly on one side of the mirror axis".into());
    }
    // Diagonal pieces approach the axis no closer than their end vertices (straight lines).
    if axis_distance(p, axis) * 2 < s + w {
        return Err(format!(
            "p comes closer than (s + w) / 2 = {} nm to the axis",
            (s + w) / 2
        ));
    }
    let n = mirror(p, axis);
    let (len_p, len_n) = (ArcLen::of(p), ArcLen::of(&n));
    Ok(DiffPair {
        p: p.to_vec(),
        n,
        len_p,
        len_n,
        trombone: None,
    })
}

/// Coupled pair along the 0/45/90 centerline `center`: `p` left and `n` right of travel at
/// centre-to-centre distance `s + w` (diagonal pieces rounded outward, so the edge gap never
/// drops below `s`); the shorter conductor gets an outward trombone in its longest axis piece
/// so that `|len_p - len_n| <= tol` holds exactly.
///
/// # Errors
/// Bad paths, odd spacing, or no axis piece long enough for the trombone.
pub fn coupled_pair(
    center: &[Pt],
    s: i64,
    w: i64,
    tol: i64,
    grid: i64,
) -> Result<DiffPair, String> {
    let pitch = s + w;
    if pitch <= 0 || pitch % (2 * grid) != 0 {
        return Err(format!(
            "s + w = {pitch} must be a positive multiple of {}",
            2 * grid
        ));
    }
    let off = Off::dist(pitch / 2, grid);
    let p = offset_path(center, off)?;
    let n = offset_path(center, off.neg())?;
    let (len_p, len_n) = (ArcLen::of(&p), ArcLen::of(&n));
    let mut pair = DiffPair {
        p,
        n,
        len_p,
        len_n,
        trombone: None,
    };
    if len_p.within(len_n, tol) {
        return Ok(pair);
    }
    let on_p = len_p.exact_cmp(len_n) == Ordering::Less;
    let delta = if on_p {
        len_n.minus(len_p)
    } else {
        len_p.minus(len_n)
    };
    let height = round_to((delta.nm() / 2.0).round() as i64, grid).max(grid);
    let bw = ceil_to(2 * pitch + w, 2 * grid);
    let path = if on_p { &pair.p } else { &pair.n };
    // Longest axis piece with room for the bump plus one pitch either side.
    let best = path
        .windows(2)
        .enumerate()
        .filter(|(_, s)| s[0][0] == s[1][0] || s[0][1] == s[1][1])
        .map(|(i, s)| (i, (s[1][0] - s[0][0]).abs() + (s[1][1] - s[0][1]).abs()))
        .filter(|&(_, l)| l >= bw + 2 * pitch)
        .max_by_key(|&(i, l)| (l, std::cmp::Reverse(i)));
    let Some((i, _)) = best else {
        return Err("no straight piece long enough for the length-matching trombone".into());
    };
    let (a, b) = (path[i], path[i + 1]);
    let d = unit(a, b);
    // Outward = away from the partner: left of travel for p, right for n.
    let left = [-d[1], d[0]];
    let o = if on_p { left } else { [-left[0], -left[1]] };
    let mid = [
        floor_to((a[0] + b[0]) / 2, grid),
        floor_to((a[1] + b[1]) / 2, grid),
    ];
    let m0 = [mid[0] - d[0] * bw / 2, mid[1] - d[1] * bw / 2];
    let m1 = [mid[0] + d[0] * bw / 2, mid[1] + d[1] * bw / 2];
    let bump = [
        m0,
        [m0[0] + o[0] * height, m0[1] + o[1] * height],
        [m1[0] + o[0] * height, m1[1] + o[1] * height],
        m1,
    ];
    let mut np: Vec<Pt> = path[..=i].to_vec();
    np.extend(bump);
    np.extend_from_slice(&path[i + 1..]);
    if on_p {
        pair.p = np;
        pair.len_p = ArcLen::of(&pair.p);
    } else {
        pair.n = np;
        pair.len_n = ArcLen::of(&pair.n);
    }
    pair.trombone = Some(Trombone {
        on_p,
        height,
        width: bw,
    });
    if !pair.len_p.within(pair.len_n, tol) {
        return Err(format!(
            "length matching left {:.1} nm > {tol} nm",
            pair.mismatch_nm().abs()
        ));
    }
    Ok(pair)
}

/// Via-fence pitch: the requested pitch, no larger than `lambda / 20` at `f_ghz` in a medium of
/// effective permittivity `eps_eff`, rounded down to `grid` and clamped to at least
/// `min_pitch`. Returns `(pitch_nm, lambda_nm)`.
#[must_use]
pub fn fence_pitch(req_nm: i64, f_ghz: f64, eps_eff: f64, min_pitch: i64, grid: i64) -> (i64, f64) {
    let lambda_nm = 299_792_458.0 / (f_ghz.max(1e-6) * eps_eff.max(1.0).sqrt());
    let p = (req_nm as f64).min(lambda_nm / 20.0).max(0.0) as i64;
    (floor_to(p, grid).max(ceil_to(min_pitch, grid)), lambda_nm)
}

/// Largest grid multiple `k` with `k * sqrt(2) <= pitch` (exact), at least one grid step.
fn diag_step(pitch: i64, grid: i64) -> i64 {
    let mut k = floor_to((pitch as f64 / SQRT2) as i64 + grid, grid);
    while k > grid && 2 * i128::from(k) * i128::from(k) > i128::from(pitch) * i128::from(pitch) {
        k -= grid;
    }
    k.max(grid)
}

/// Via-fence sites (cut-array centres) on both sides of the 0/45/90 centerline `path`, at a
/// perpendicular distance `offset`, every `pitch` nm of arc (diagonal pieces step
/// `floor(pitch / sqrt 2)` per axis so the arc pitch never exceeds `pitch`). Each piece keeps
/// half a pitch clear of its ends. Sites are on `grid`, sorted and unique.
///
/// # Errors
/// A non-0/45/90 path or a non-positive pitch.
pub fn via_fence(path: &[Pt], offset: i64, pitch: i64, grid: i64) -> Result<Vec<Pt>, String> {
    if pitch <= 0 {
        return Err("fence pitch must be positive".into());
    }
    if !is_grid_45(path, grid) {
        return Err("fence path must be a 0/45/90-degree grid path".into());
    }
    let mut sites = Vec::new();
    for w in path.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a == b {
            continue;
        }
        let d = unit(a, b);
        let diag = d[0] != 0 && d[1] != 0;
        // Diagonal pieces: per-axis step k with k * sqrt(2) <= pitch (exact), and the
        // perpendicular offset rounded to the grid per axis.
        let (step, len, o) = if diag {
            (
                diag_step(pitch, grid),
                (b[0] - a[0]).abs(),
                round_to((offset as f64 / SQRT2).round() as i64, grid),
            )
        } else {
            (
                floor_to(pitch, grid),
                (b[0] - a[0]).abs() + (b[1] - a[1]).abs(),
                offset,
            )
        };
        let n = [-d[1], d[0]];
        let margin = floor_to(step / 2, grid);
        let mut t = margin;
        while t <= len - margin {
            let c = [a[0] + d[0] * t, a[1] + d[1] * t];
            for sgn in [1, -1] {
                sites.push([c[0] + sgn * n[0] * o, c[1] + sgn * n[1] * o]);
            }
            t += step;
        }
    }
    sites.sort_unstable();
    sites.dedup();
    Ok(sites)
}
