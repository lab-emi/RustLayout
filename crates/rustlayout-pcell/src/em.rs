// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RustLayout <-> RustEMS bridge kernel (clean-room; `RustEMS` is only ever run as a
//! subprocess, never linked):
//!
//! - [`EmStack`]: GDSII `(layer, datatype)` <-> `RustEMS` stackup layer names of the embedded
//!   `ihp-sg13g2`, `sky130A`, and `gf180mcuD` presets.
//! - [`attach_em`]: deterministic default [`EmRegion`] + [`EmPort`]s of every RF passive PCell
//!   master, derived from the generator's [`crate::rf::EmPortHint`]s.
//! - [`flatten_cell`] / [`flatten_instance`]: exact D4 + translation hierarchy flattening
//!   (arrays included, active device masters optionally stripped).
//! - [`quadize`]: splits every mitred 0/45/90-degree band polygon (spiral turns, bends) into its
//!   exact per-segment quads. `RustEMS` PEEC discretizes 4-vertex conductor shapes along their
//!   current direction; a whole spiral drawn as one polygon is otherwise meshed as a filled
//!   region whose turns short-circuit. The quads tile the polygon exactly (mask-equivalent).
//! - [`em_layout_doc`] / [`ems_shape_ids`]: the flat, byte-deterministic EM GDSII cell and the
//!   1-based `RustEMS` conductor ids of its shapes (stream order: layers ascending, rectangles
//!   then polygons, conductor layers only).
//! - [`resolve_region`]: `export-coupled-gds` region resolution (explicit `EmRegion`s on the
//!   top cell, or a placed RF passive instance by name / master).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rustlayout_core::{Affine2D, PointI64};
use rustlayout_edit::compile::instance_transform;
use rustlayout_edit::model::ring_area2;
use rustlayout_edit::{
    CellDoc, EditError, EditResult, EmPort, EmPortKind, EmRegion, EmRegionGeometry, EmTerminal,
    ErrorCode, GeneratedCell, Geometry, InstanceRec, LayoutDoc, PathEndType, ShapeRec,
};
use rustlayout_tech::canonical_pdk;

use crate::rf::{EmPortHint, Side, em_port_hints_of, is_rf_passive};

/// Id of the region attached to every RF passive master.
pub const DEFAULT_REGION: &str = "default";

/// GDSII layer pair.
pub type Gds = (u16, u16);

/// `RustEMS` stackup preset of a PDK: conductor and via-cut GDSII layers.
#[derive(Debug)]
pub struct EmStack {
    /// `rustems --stackup` preset name.
    pub stackup: &'static str,
    /// Conductor drawing layers and their `RustEMS` names (bottom-up).
    pub conductors: &'static [(Gds, &'static str)],
    /// Via-cut layers.
    pub vias: &'static [Gds],
}

static IHP: EmStack = EmStack {
    stackup: "ihp-sg13g2",
    conductors: &[
        ((5, 0), "GatPoly"),
        ((8, 0), "Metal1"),
        ((10, 0), "Metal2"),
        ((30, 0), "Metal3"),
        ((50, 0), "Metal4"),
        ((67, 0), "Metal5"),
        ((36, 0), "MIM"),
        ((126, 0), "TopMetal1"),
        ((134, 0), "TopMetal2"),
    ],
    vias: &[
        (19, 0),
        (29, 0),
        (49, 0),
        (66, 0),
        (129, 0),
        (125, 0),
        (133, 0),
    ],
};

static SKY130: EmStack = EmStack {
    stackup: "sky130A",
    conductors: &[
        ((68, 20), "met1"),
        ((69, 20), "met2"),
        ((70, 20), "met3"),
        ((71, 20), "met4"),
        ((72, 20), "met5"),
    ],
    vias: &[(68, 44), (69, 44), (70, 44), (71, 44)],
};

static GF180: EmStack = EmStack {
    stackup: "gf180mcuD",
    conductors: &[
        ((34, 0), "Metal1"),
        ((36, 0), "Metal2"),
        ((42, 0), "Metal3"),
        ((46, 0), "Metal4"),
        ((81, 0), "Metal5"),
    ],
    vias: &[(35, 0), (38, 0), (40, 0), (41, 0)],
};

/// `RustEMS` stackup of a PDK alias (`None` for unknown PDKs).
#[must_use]
pub fn em_stack(pdk: &str) -> Option<&'static EmStack> {
    match canonical_pdk(pdk)? {
        "ihp-sg13g2" => Some(&IHP),
        "sky130A" => Some(&SKY130),
        "gf180mcuD" => Some(&GF180),
        _ => None,
    }
}

impl EmStack {
    /// `RustEMS` name of a conductor drawing layer.
    #[must_use]
    pub fn conductor_name(&self, gds: Gds) -> Option<&'static str> {
        self.conductors
            .iter()
            .find(|(g, _)| *g == gds)
            .map(|(_, n)| *n)
    }

    /// Drawing layer of a `RustEMS` conductor name (case-insensitive).
    #[must_use]
    pub fn conductor_gds(&self, name: &str) -> Option<Gds> {
        self.conductors
            .iter()
            .find(|(_, n)| n.eq_ignore_ascii_case(name))
            .map(|(g, _)| *g)
    }

    /// Whether `gds` is a conductor drawing layer.
    #[must_use]
    pub fn is_conductor(&self, gds: Gds) -> bool {
        self.conductor_name(gds).is_some()
    }

    /// Whether `gds` is a via-cut layer.
    #[must_use]
    pub fn is_via(&self, gds: Gds) -> bool {
        self.vias.contains(&gds)
    }
}

/// Outward port direction of a side (`E = 0`, `N = 90`, `W = 180`, `S = 270`).
#[must_use]
pub const fn side_dir_deg(side: Side) -> f64 {
    match side {
        Side::E => 0.0,
        Side::N => 90.0,
        Side::W => 180.0,
        Side::S => 270.0,
    }
}

fn rect_edge(r: [i64; 4], side: Side) -> [i64; 4] {
    match side {
        Side::W => [r[0], r[1], r[0], r[3]],
        Side::E => [r[2], r[1], r[2], r[3]],
        Side::S => [r[0], r[1], r[2], r[1]],
        Side::N => [r[0], r[3], r[2], r[3]],
    }
}

fn mid2(e: [i64; 4]) -> [i64; 2] {
    [e[0] + e[2], e[1] + e[3]]
}

/// EM ports of `hints` on `cell` (in hint order): the positive terminal is the hint edge, the
/// negative terminal the edge of the first existing reference terminal closest to it (ties:
/// the edge on the port's own side first). Hints on non-conductor layers are skipped.
#[must_use]
pub fn hint_ports(
    stack: &EmStack,
    cell: &CellDoc,
    hints: &[EmPortHint],
    region: &str,
) -> Vec<EmPort> {
    let mut out = Vec::new();
    for h in hints {
        let Some(layer) = stack.conductor_name(h.layer) else {
            continue;
        };
        let dir = side_dir_deg(h.side);
        let negative = h
            .reference
            .iter()
            .find_map(|r| cell.terminal(r).map(|t| (r, t)))
            .and_then(|(rname, t)| {
                let lname = stack.conductor_name((t.layer, t.purpose))?;
                let pm = mid2(h.edge);
                let mut sides = vec![h.side];
                sides.extend(
                    [Side::W, Side::E, Side::S, Side::N]
                        .into_iter()
                        .filter(|s| *s != h.side),
                );
                let best = sides
                    .into_iter()
                    .map(|s| {
                        let e = rect_edge(t.rect, s);
                        let m = mid2(e);
                        let d = i128::from(m[0] - pm[0]).pow(2) + i128::from(m[1] - pm[1]).pow(2);
                        (d, e)
                    })
                    .min_by_key(|(d, _)| *d)?;
                Some(EmTerminal {
                    layer: lname.to_owned(),
                    edge_dbu: best.1,
                    dir_deg: dir,
                    net: Some(rname.clone()),
                })
            });
        let reference_net = negative.as_ref().and_then(|n| n.net.clone());
        out.push(EmPort {
            name: h.name.clone(),
            region_id: region.to_owned(),
            kind: EmPortKind::Edge,
            z0_ohm: [50.0, 0.0],
            positive: EmTerminal {
                layer: layer.to_owned(),
                edge_dbu: h.edge,
                dir_deg: dir,
                net: Some(h.name.clone()),
            },
            negative,
            pair_port: None,
            schematic_pin: Some(h.name.clone()),
            reference_net,
        });
    }
    out
}

/// Attaches the default region and the hint-derived EM ports to a freshly generated RF passive
/// master (no-op for every other kind, an unknown PDK, or a master without port hints). Runs
/// after the content address is computed, so master names never change.
pub fn attach_em(pdk: &str, kind: &str, g: &mut GeneratedCell) {
    if !is_rf_passive(kind) || !g.cell.em_ports.is_empty() {
        return;
    }
    let Some(stack) = em_stack(pdk) else {
        return;
    };
    let ports = hint_ports(stack, &g.cell, &em_port_hints_of(&g.cell), DEFAULT_REGION);
    if ports.is_empty() {
        return;
    }
    g.cell.em_regions = vec![EmRegion::whole_cell(DEFAULT_REGION)];
    g.cell.em_ports = ports;
}

/// EM ports of `cell`: its stored ports, else (for a PCell master) the hint-derived ports.
#[must_use]
pub fn cell_ports(stack: &EmStack, cell: &CellDoc) -> Vec<EmPort> {
    if !cell.em_ports.is_empty() {
        return cell.em_ports.clone();
    }
    hint_ports(stack, cell, &em_port_hints_of(cell), DEFAULT_REGION)
}

/// One flattened shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatShape {
    /// GDSII layer pair.
    pub gds: Gds,
    /// Geometry in the flattening frame.
    pub geom: FlatGeom,
}

/// Flattened geometry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlatGeom {
    /// Axis-aligned rectangle `[x0, y0, x1, y1]`.
    Rect([i64; 4]),
    /// Open polygon ring.
    Poly(Vec<[i64; 2]>),
}

impl FlatGeom {
    /// Bounding box.
    #[must_use]
    pub fn bbox(&self) -> [i64; 4] {
        match self {
            Self::Rect(r) => *r,
            Self::Poly(pts) => pts
                .iter()
                .fold([i64::MAX, i64::MAX, i64::MIN, i64::MIN], |b, p| {
                    [
                        b[0].min(p[0]),
                        b[1].min(p[1]),
                        b[2].max(p[0]),
                        b[3].max(p[1]),
                    ]
                }),
        }
    }

    /// Vertex ring (4 corners for a rectangle).
    #[must_use]
    pub fn ring(&self) -> Vec<[i64; 2]> {
        match self {
            Self::Rect(r) => vec![[r[0], r[1]], [r[2], r[1]], [r[2], r[3]], [r[0], r[3]]],
            Self::Poly(p) => p.clone(),
        }
    }
}

fn xf_point(xf: Affine2D, p: [i64; 2]) -> [i64; 2] {
    let q = xf.transform_point_i64(PointI64::new(p[0], p[1]));
    [q.x, q.y]
}

fn xf_rect(xf: Affine2D, r: [i64; 4]) -> [i64; 4] {
    let a = xf_point(xf, [r[0], r[1]]);
    let b = xf_point(xf, [r[2], r[3]]);
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[0].max(b[0]),
        a[1].max(b[1]),
    ]
}

/// Transforms an EM terminal (edge endpoints and direction) by `xf`.
#[must_use]
pub fn xf_terminal(xf: Affine2D, t: &EmTerminal) -> EmTerminal {
    let a = xf_point(xf, [t.edge_dbu[0], t.edge_dbu[1]]);
    let b = xf_point(xf, [t.edge_dbu[2], t.edge_dbu[3]]);
    let rad = t.dir_deg.to_radians();
    let (ox, oy) = xf.transform_point_f64(0.0, 0.0);
    let (dx, dy) = xf.transform_point_f64(rad.cos(), rad.sin());
    let mut deg = (dy - oy).atan2(dx - ox).to_degrees();
    deg = (deg * 1e9).round() / 1e9;
    if deg < 0.0 {
        deg += 360.0;
    }
    if deg >= 360.0 {
        deg -= 360.0;
    }
    EmTerminal {
        layer: t.layer.clone(),
        edge_dbu: [a[0], a[1], b[0], b[1]],
        dir_deg: deg,
        net: t.net.clone(),
    }
}

/// Transforms an EM port by `xf`.
#[must_use]
pub fn xf_port(xf: Affine2D, p: &EmPort) -> EmPort {
    EmPort {
        positive: xf_terminal(xf, &p.positive),
        negative: p.negative.as_ref().map(|n| xf_terminal(xf, n)),
        ..p.clone()
    }
}

/// Quads of a path spine (one rectangle per Manhattan segment, extended by half the width at
/// interior vertices and per the end type at the ends; oblique segments are rounded).
fn path_polys(pts: &[[i64; 2]], width: i64, end: PathEndType) -> Vec<Vec<[i64; 2]>> {
    let hw = width / 2;
    let (bgn, fin) = match end {
        PathEndType::Flush => (0, 0),
        PathEndType::Square | PathEndType::Round => (hw, hw),
        PathEndType::Custom { bgn_ext, end_ext } => (bgn_ext, end_ext),
    };
    let n = pts.len();
    if n == 1 {
        let p = pts[0];
        return vec![vec![
            [p[0] - hw, p[1] - hw],
            [p[0] + hw, p[1] - hw],
            [p[0] + hw, p[1] + hw],
            [p[0] - hw, p[1] + hw],
        ]];
    }
    let mut out = Vec::new();
    for i in 0..n - 1 {
        let (a, b) = (pts[i], pts[i + 1]);
        let (dx, dy) = ((b[0] - a[0]) as f64, (b[1] - a[1]) as f64);
        let len = dx.hypot(dy);
        if len == 0.0 {
            continue;
        }
        let (ux, uy) = (dx / len, dy / len);
        let e0 = if i == 0 { bgn } else { hw } as f64;
        let e1 = if i + 2 == n { fin } else { hw } as f64;
        let (nx, ny) = (-uy * hw as f64, ux * hw as f64);
        let p0 = (a[0] as f64 - ux * e0, a[1] as f64 - uy * e0);
        let p1 = (b[0] as f64 + ux * e1, b[1] as f64 + uy * e1);
        let r = |x: f64, y: f64| [x.round() as i64, y.round() as i64];
        out.push(vec![
            r(p0.0 + nx, p0.1 + ny),
            r(p0.0 - nx, p0.1 - ny),
            r(p1.0 - nx, p1.1 - ny),
            r(p1.0 + nx, p1.1 + ny),
        ]);
    }
    out
}

fn push_shape(s: &ShapeRec, xf: Affine2D, out: &mut Vec<FlatShape>) {
    let gds = (s.layer, s.purpose);
    match &s.geom {
        Geometry::Rect { x0, y0, x1, y1 } => out.push(FlatShape {
            gds,
            geom: FlatGeom::Rect(xf_rect(xf, [*x0, *y0, *x1, *y1])),
        }),
        Geometry::Polygon { pts } => out.push(FlatShape {
            gds,
            geom: FlatGeom::Poly(pts.iter().map(|p| xf_point(xf, *p)).collect()),
        }),
        Geometry::Path {
            pts,
            width,
            end_type,
        } => {
            for q in path_polys(pts, *width, *end_type) {
                out.push(FlatShape {
                    gds,
                    geom: FlatGeom::Poly(q.into_iter().map(|p| xf_point(xf, p)).collect()),
                });
            }
        }
    }
}

/// Whether a master cell is an active / non-RF device that the passive EM extraction strips
/// (MOS, HBT, varactor, resistor, non-RF MIM, matched arrays). Hand-drawn cells, via stacks,
/// guard rings, and RF passives are kept.
#[must_use]
pub fn is_active_master(cell: &CellDoc) -> bool {
    cell.generator.as_ref().is_some_and(|g| {
        !is_rf_passive(&g.kind) && !matches!(g.kind.as_str(), "via_stack" | "guard_ring")
    })
}

fn cell_of<'a>(doc: &'a LayoutDoc, name: &str) -> EditResult<&'a CellDoc> {
    doc.cell(name)
        .ok_or_else(|| EditError::new(ErrorCode::CellNotFound, format!("cell '{name}' not found")))
}

/// Array element transforms of an instance (`[instance_transform]` without an array).
#[must_use]
pub fn element_transforms(inst: &InstanceRec) -> Vec<Affine2D> {
    let base = instance_transform(inst);
    let Some(a) = inst.array else {
        return vec![base];
    };
    let mut out = Vec::with_capacity(usize::from(a.cols) * usize::from(a.rows));
    for r in 0..i64::from(a.rows) {
        for c in 0..i64::from(a.cols) {
            let t = Affine2D::translation(
                c * a.col_pitch[0] + r * a.row_pitch[0],
                c * a.col_pitch[1] + r * a.row_pitch[1],
            );
            out.push(t.compose(base));
        }
    }
    out
}

/// Flattens `cell` (shapes and, recursively, instances) under `xf` into `out` in record order.
/// With `strip_active`, active device masters ([`is_active_master`]) are skipped.
///
/// # Errors
/// Missing cells or hierarchy deeper than 64.
pub fn flatten_cell(
    doc: &LayoutDoc,
    cell: &str,
    xf: Affine2D,
    strip_active: bool,
    out: &mut Vec<FlatShape>,
) -> EditResult<()> {
    flatten_rec(doc, cell, xf, strip_active, out, 0)
}

fn flatten_rec(
    doc: &LayoutDoc,
    name: &str,
    xf: Affine2D,
    strip_active: bool,
    out: &mut Vec<FlatShape>,
    depth: usize,
) -> EditResult<()> {
    if depth > 64 {
        return Err(EditError::new(
            ErrorCode::HierarchyCycle,
            format!("hierarchy below '{name}' is deeper than 64 levels"),
        ));
    }
    let c = cell_of(doc, name)?;
    for s in &c.shapes {
        push_shape(s, xf, out);
    }
    for inst in &c.instances {
        flatten_instance_rec(doc, inst, xf, strip_active, out, depth + 1)?;
    }
    Ok(())
}

/// Flattens one placed instance (all array elements) under the parent frame `xf`.
///
/// # Errors
/// See [`flatten_cell`].
pub fn flatten_instance(
    doc: &LayoutDoc,
    inst: &InstanceRec,
    xf: Affine2D,
    strip_active: bool,
    out: &mut Vec<FlatShape>,
) -> EditResult<()> {
    flatten_instance_rec(doc, inst, xf, strip_active, out, 1)
}

fn flatten_instance_rec(
    doc: &LayoutDoc,
    inst: &InstanceRec,
    xf: Affine2D,
    strip_active: bool,
    out: &mut Vec<FlatShape>,
    depth: usize,
) -> EditResult<()> {
    let master = cell_of(doc, &inst.cell)?;
    if strip_active && is_active_master(master) {
        return Ok(());
    }
    for e in element_transforms(inst) {
        flatten_rec(doc, &inst.cell, xf.compose(e), strip_active, out, depth)?;
    }
    Ok(())
}

fn dir8(a: [i64; 2], b: [i64; 2]) -> Option<(i64, i64)> {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    if (dx == 0 && dy == 0) || (dx != 0 && dy != 0 && dx.abs() != dy.abs()) {
        return None;
    }
    Some((dx.signum(), dy.signum()))
}

fn convex(q: &[[i64; 2]; 4], sign: i128) -> bool {
    (0..4).all(|i| {
        let (a, b, c) = (q[i], q[(i + 1) % 4], q[(i + 2) % 4]);
        let cross = i128::from(b[0] - a[0]) * i128::from(c[1] - b[1])
            - i128::from(b[1] - a[1]) * i128::from(c[0] - b[0]);
        cross == 0 || cross.signum() == sign
    })
}

/// Splits a mitred 0/45/90-degree band polygon (`[L0 .. Ln-1, Rn-1 .. R0]` with every left edge
/// parallel to its right edge) into its `n - 1` per-segment quads `[Li, Li+1, Ri+1, Ri]`.
/// Returns `None` unless the quads are convex, consistently oriented, and tile the polygon
/// exactly (summed area equals the polygon's).
#[must_use]
pub fn band_quads(pts: &[[i64; 2]]) -> Option<Vec<[[i64; 2]; 4]>> {
    let m = pts.len();
    if m < 6 || !m.is_multiple_of(2) {
        return None;
    }
    let n = m / 2;
    let total = ring_area2(pts);
    if total == 0 {
        return None;
    }
    let sign = total.signum();
    let at = |k: usize, i: usize| pts[(k + i) % m];
    'start: for k in 0..m {
        let mut quads = Vec::with_capacity(n - 1);
        let mut sum: i128 = 0;
        for i in 0..n - 1 {
            let (l0, l1) = (at(k, i), at(k, i + 1));
            let (r0, r1) = (at(k, m - 1 - i), at(k, m - 2 - i));
            match (dir8(l0, l1), dir8(r0, r1)) {
                (Some(a), Some(b)) if a == b => {}
                _ => continue 'start,
            }
            let q = [l0, l1, r1, r0];
            let a = ring_area2(&q);
            if a == 0 || a.signum() != sign || !convex(&q, sign) {
                continue 'start;
            }
            sum += a;
            quads.push(q);
        }
        if sum == total {
            return Some(quads);
        }
    }
    None
}

/// Replaces every band polygon on a conductor layer of `stack` by its exact quads (order
/// preserved; rectangles, quads, and non-band polygons pass through unchanged).
#[must_use]
pub fn quadize(stack: &EmStack, shapes: &[FlatShape]) -> Vec<FlatShape> {
    let mut out = Vec::with_capacity(shapes.len());
    for s in shapes {
        if let FlatGeom::Poly(pts) = &s.geom {
            if stack.is_conductor(s.gds) {
                if let Some(qs) = band_quads(pts) {
                    out.extend(qs.into_iter().map(|q| FlatShape {
                        gds: s.gds,
                        geom: FlatGeom::Poly(q.to_vec()),
                    }));
                    continue;
                }
            }
        }
        out.push(s.clone());
    }
    out
}

/// Flat cell holding `shapes` in order (uids `e000000..`), ready for GDSII export.
#[must_use]
pub fn flat_cell(shapes: &[FlatShape]) -> CellDoc {
    let mut cell = CellDoc::default();
    for (i, s) in shapes.iter().enumerate() {
        let geom = match &s.geom {
            FlatGeom::Rect(r) => Geometry::Rect {
                x0: r[0],
                y0: r[1],
                x1: r[2],
                y1: r[3],
            },
            FlatGeom::Poly(p) => Geometry::Polygon { pts: p.clone() },
        };
        cell.shapes.push(ShapeRec {
            uid: format!("e{i:06}"),
            layer: s.gds.0,
            purpose: s.gds.1,
            net: None,
            locked: false,
            geom,
            attach: Vec::new(),
        });
    }
    cell
}

/// Single-cell EM document `name` holding `shapes` (validated; GDSII via
/// [`LayoutDoc::to_gds_bytes`]).
///
/// # Errors
/// Invalid geometry (degenerate shapes, coordinates beyond 32 bits).
pub fn em_layout_doc(
    pdk: Option<&str>,
    dbu_per_um: u32,
    name: &str,
    shapes: &[FlatShape],
) -> EditResult<LayoutDoc> {
    let mut doc = LayoutDoc::new(name, pdk.map(str::to_owned), dbu_per_um)?;
    doc.cells
        .insert(name.to_owned(), Arc::new(flat_cell(shapes)));
    doc.validate()?;
    Ok(doc)
}

/// 1-based `RustEMS` conductor id of every shape of a flat cell (`None` off the conductor
/// layers) and its via-cut count, following the GDSII stream order `RustEMS` reads: layers
/// ascending, rectangles then polygons, shapes in uid order.
#[must_use]
pub fn ems_shape_ids(stack: &EmStack, cell: &CellDoc) -> (Vec<Option<u32>>, usize) {
    let mut by_layer: BTreeMap<Gds, (Vec<usize>, Vec<usize>)> = BTreeMap::new();
    for (i, s) in cell.shapes.iter().enumerate() {
        let e = by_layer.entry((s.layer, s.purpose)).or_default();
        match s.geom {
            Geometry::Rect { .. } => e.0.push(i),
            _ => e.1.push(i),
        }
    }
    let mut ids = vec![None; cell.shapes.len()];
    let mut next = 1u32;
    let mut vias = 0usize;
    for (gds, (rects, polys)) in &by_layer {
        if stack.is_conductor(*gds) {
            for &i in rects.iter().chain(polys) {
                ids[i] = Some(next);
                next += 1;
            }
        } else if stack.is_via(*gds) {
            vias += rects.len() + polys.len();
        }
    }
    (ids, vias)
}

/// Counts of an EM shape set: `(conductor shapes, via cuts)`.
#[must_use]
pub fn ems_counts(stack: &EmStack, shapes: &[FlatShape]) -> (usize, usize) {
    let c = shapes.iter().filter(|s| stack.is_conductor(s.gds)).count();
    let v = shapes.iter().filter(|s| stack.is_via(s.gds)).count();
    (c, v)
}

/// Flat EM export of one cell: quadized GDSII document, ports, and `RustEMS` counts.
#[derive(Debug, Clone)]
pub struct EmExport {
    /// Single-cell EM document (GDSII via [`LayoutDoc::to_gds_bytes`]).
    pub doc: LayoutDoc,
    /// EM cell name (`--top-cell`).
    pub cell: String,
    /// Ports in the EM cell frame.
    pub ports: Vec<EmPort>,
    /// Conductor shapes `RustEMS` will import.
    pub conductors: usize,
    /// Via cuts `RustEMS` will import.
    pub vias: usize,
}

impl EmExport {
    /// The flat EM cell.
    #[must_use]
    pub fn flat(&self) -> &CellDoc {
        self.doc
            .cell(&self.cell)
            .unwrap_or_else(|| unreachable!("EM export always holds its cell"))
    }

    /// `rustems.ports.v1` JSON of the export.
    #[must_use]
    pub fn ports_json(&self) -> serde_json::Value {
        rustlayout_edit::rustems_ports_json(&self.ports, self.doc.dbu_per_um)
    }

    /// `(conductors, vias, ports)` counts.
    #[must_use]
    pub fn counts(&self) -> (usize, usize, usize) {
        (self.conductors, self.vias, self.ports.len())
    }
}

/// Builds the flat, quadized EM export of `cell` (all hierarchy, nothing stripped) with `ports`
/// (default: [`cell_ports`]) in the cell frame.
///
/// # Errors
/// Missing cells, invalid geometry.
pub fn export_cell(
    stack: &EmStack,
    doc: &LayoutDoc,
    cell: &str,
    out_cell: &str,
    ports: Option<Vec<EmPort>>,
) -> EditResult<EmExport> {
    let mut shapes = Vec::new();
    flatten_cell(doc, cell, Affine2D::IDENTITY, false, &mut shapes)?;
    let shapes = quadize(stack, &shapes);
    let (conductors, vias) = ems_counts(stack, &shapes);
    let ports = match ports {
        Some(p) => p,
        None => cell_ports(stack, cell_of(doc, cell)?),
    };
    Ok(EmExport {
        doc: em_layout_doc(doc.pdk.as_deref(), doc.dbu_per_um, out_cell, &shapes)?,
        cell: out_cell.to_owned(),
        ports,
        conductors,
        vias,
    })
}

/// Single-cell document holding a generated master `cell` as `name` (for EM export).
///
/// # Errors
/// Invalid DBU / name.
pub fn standalone_doc(
    pdk: Option<&str>,
    dbu_per_um: u32,
    name: &str,
    cell: CellDoc,
) -> EditResult<LayoutDoc> {
    let mut doc = LayoutDoc::new(name, pdk.map(str::to_owned), dbu_per_um)?;
    doc.cells.insert(name.to_owned(), Arc::new(cell));
    Ok(doc)
}

/// Passive geometry and ports of one resolved region (ports in the top cell's frame, unrenamed).
#[derive(Debug, Clone)]
pub struct RegionSelection {
    /// Requested region id.
    pub id: String,
    /// How the id was resolved (`region:cell_bounds`, `region:bbox_dbu`, `instance`, ...).
    pub resolved_as: String,
    /// Flattened passive shapes (unquadized).
    pub shapes: Vec<FlatShape>,
    /// Ports in the top-cell frame.
    pub ports: Vec<EmPort>,
}

fn intersects(a: [i64; 4], b: [i64; 4]) -> bool {
    a[0] <= b[2] && b[0] <= a[2] && a[1] <= b[3] && b[1] <= a[3]
}

fn grow(r: [i64; 4], d: i64) -> [i64; 4] {
    [r[0] - d, r[1] - d, r[2] + d, r[3] + d]
}

fn not_found(msg: String) -> EditError {
    EditError::new(ErrorCode::UidNotFound, msg)
}

/// Instance of `top` named `name`, else the unique instance whose master is `name`.
fn find_instance<'a>(
    top: &'a CellDoc,
    name: &str,
    master: Option<&str>,
) -> EditResult<Option<&'a InstanceRec>> {
    if let Some(i) = top.instances.iter().find(|i| i.name == name) {
        return Ok(Some(i));
    }
    let Some(m) = master else {
        return Ok(None);
    };
    let hits: Vec<&InstanceRec> = top.instances.iter().filter(|i| i.cell == m).collect();
    match hits.len() {
        0 => Ok(None),
        1 => Ok(Some(hits[0])),
        n => Err(EditError::new(
            ErrorCode::InvalidTarget,
            format!("region '{name}': {n} instances of master '{m}' (name the instance)"),
        )),
    }
}

fn instance_ports(stack: &EmStack, doc: &LayoutDoc, inst: &InstanceRec) -> EditResult<Vec<EmPort>> {
    let master = cell_of(doc, &inst.cell)?;
    let xf = instance_transform(inst);
    Ok(cell_ports(stack, master)
        .iter()
        .map(|p| xf_port(xf, p))
        .collect())
}

/// Resolves region `reg_id` of `top` (see the module docs and `rustlayout em
/// export-coupled-gds`): an explicit [`EmRegion`] of `top` (cell bounds of a placed instance /
/// the whole top, or a DBU box / polygon selecting top-level and passive-subcell shapes), else a
/// placed RF passive instance of `top` whose name or master is `reg_id`. Active device masters
/// are always stripped. Ports: `top`'s ports of the region, else the instance master's ports.
///
/// # Errors
/// `RLAYOUT_UID_NOT_FOUND` when `reg_id` resolves to nothing (fail-closed), missing cells.
pub fn resolve_region(
    stack: &EmStack,
    doc: &LayoutDoc,
    top: &str,
    reg_id: &str,
) -> EditResult<RegionSelection> {
    let tc = cell_of(doc, top)?;
    let own_ports: Vec<EmPort> = tc
        .em_ports
        .iter()
        .filter(|p| p.region_id == reg_id)
        .cloned()
        .collect();
    let id = Affine2D::IDENTITY;
    if let Some(region) = tc.em_region(reg_id) {
        let target = region.target_cell(top).to_owned();
        let dbu_halo = region.halo_nm.max(0) * i64::from(doc.dbu_per_um) / 1000;
        let mut shapes = Vec::new();
        let (resolved_as, inst_ports) = match &region.geometry {
            EmRegionGeometry::CellBounds => {
                let master = (target != top).then_some(target.as_str());
                if let Some(inst) = find_instance(tc, reg_id, master)? {
                    flatten_instance(doc, inst, id, true, &mut shapes)?;
                    (
                        "region:cell_bounds:instance",
                        instance_ports(stack, doc, inst)?,
                    )
                } else if target == top {
                    flatten_cell(doc, top, id, true, &mut shapes)?;
                    ("region:cell_bounds:top", Vec::new())
                } else {
                    return Err(not_found(format!(
                        "region '{reg_id}' of '{top}': no instance named '{reg_id}' or of master '{target}'"
                    )));
                }
            }
            geom => {
                let Some(b) = geom.bbox() else {
                    return Err(not_found(format!("region '{reg_id}' has no geometry")));
                };
                let win = grow(b, dbu_halo);
                let mut all = Vec::new();
                flatten_cell(doc, top, id, true, &mut all)?;
                shapes = all
                    .into_iter()
                    .filter(|s| intersects(s.geom.bbox(), win))
                    .collect();
                let kind = if matches!(geom, EmRegionGeometry::BboxDbu { .. }) {
                    "region:bbox_dbu"
                } else {
                    "region:polygon_dbu"
                };
                (kind, Vec::new())
            }
        };
        let ports = if own_ports.is_empty() {
            inst_ports
        } else {
            own_ports
        };
        return Ok(RegionSelection {
            id: reg_id.to_owned(),
            resolved_as: resolved_as.to_owned(),
            shapes,
            ports,
        });
    }
    // No explicit region: a placed RF passive instance by name, else by master name.
    let inst = tc
        .instances
        .iter()
        .find(|i| i.name == reg_id)
        .or_else(|| tc.instances.iter().find(|i| i.cell == reg_id));
    let Some(inst) = inst else {
        return Err(not_found(format!(
            "region '{reg_id}' does not resolve to an EmRegion or a placed instance of '{top}'"
        )));
    };
    let master = cell_of(doc, &inst.cell)?;
    if is_active_master(master) {
        return Err(EditError::new(
            ErrorCode::InvalidTarget,
            format!(
                "region '{reg_id}' resolves to active device master '{}'",
                inst.cell
            ),
        ));
    }
    let mut shapes = Vec::new();
    flatten_instance(doc, inst, id, true, &mut shapes)?;
    let ports = if own_ports.is_empty() {
        instance_ports(stack, doc, inst)?
    } else {
        own_ports
    };
    Ok(RegionSelection {
        id: reg_id.to_owned(),
        resolved_as: "instance".to_owned(),
        shapes,
        ports,
    })
}

/// Prefixes every port with `{reg}_` (and `pair_port` partners inside the same port set).
#[must_use]
pub fn prefix_ports(reg: &str, ports: &[EmPort]) -> Vec<EmPort> {
    let names: BTreeSet<&str> = ports.iter().map(|p| p.name.as_str()).collect();
    ports
        .iter()
        .map(|p| EmPort {
            name: format!("{reg}_{}", p.name),
            region_id: reg.to_owned(),
            pair_port: p.pair_port.as_ref().map(|q| {
                if names.contains(q.as_str()) {
                    format!("{reg}_{q}")
                } else {
                    q.clone()
                }
            }),
            ..p.clone()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l_band_splits_into_two_exact_quads() {
        // 2-segment band: (0,0)->(100,0)->(100,100), width 20, mitred.
        let poly = vec![
            [0, -10],
            [110, -10],
            [110, 100],
            [90, 100],
            [90, 10],
            [0, 10],
        ];
        let q = band_quads(&poly).unwrap_or_else(|| panic!("not a band"));
        assert_eq!(q.len(), 2);
        let sum: i128 = q.iter().map(|x| ring_area2(x)).sum();
        assert_eq!(sum, ring_area2(&poly));
        assert!(band_quads(&[[0, 0], [10, 0], [10, 10], [0, 10]]).is_none());
    }

    #[test]
    fn ihp_layers_map_to_rustems_names() {
        let s = em_stack("ihp-sg13g2").unwrap_or_else(|| panic!("ihp"));
        assert_eq!(s.conductor_name((134, 0)), Some("TopMetal2"));
        assert_eq!(s.conductor_name((126, 0)), Some("TopMetal1"));
        assert_eq!(s.conductor_name((67, 0)), Some("Metal5"));
        assert_eq!(s.conductor_name((8, 0)), Some("Metal1"));
        assert_eq!(s.conductor_gds("topmetal2"), Some((134, 0)));
        assert!(s.is_via((133, 0)));
        assert!(em_stack("sky130A").is_some() && em_stack("nope").is_none());
    }

    #[test]
    fn terminal_transform_rotates_direction() {
        let t = EmTerminal {
            layer: "TopMetal2".into(),
            edge_dbu: [-10, -5, -10, 5],
            dir_deg: 180.0,
            net: None,
        };
        let xf = Affine2D::from_d4(rustlayout_core::TransformD4::R90, 100, 0);
        let r = xf_terminal(xf, &t);
        assert_eq!(r.edge_dbu, [105, -10, 95, -10]);
        assert!((r.dir_deg - 270.0).abs() < 1e-9, "{}", r.dir_deg);
    }
}
