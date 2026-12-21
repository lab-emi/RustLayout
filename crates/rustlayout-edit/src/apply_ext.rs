// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! High-level `rustlayout.edit.v1` ops (Phase 6): parametric placement, relative placement,
//! matched arrays, guard rings, terminal-attached routing, and via stacks.
//!
//! Generation and routing are delegated to the providers in [`ApplyContext`]; everything else
//! is exact integer DBU arithmetic on the copy-on-write working document, so these ops share the
//! all-or-nothing, deterministic-uid, 512-step-undo semantics of the primitive op set.

use std::collections::{BTreeMap, BTreeSet};

use rustlayout_core::{PointI64, RectI64};

use crate::apply::{
    BatchOutcome, Xf, apply_op, cell_mut, cell_ref, non_empty, push_created, resolve_uid,
    transform_records, uid_missing, unique_uids,
};
use crate::compile::instance_d4;
use crate::error::{EditError, EditResult, ErrorCode};
use crate::model::{
    ArraySpec, CellDoc, Geometry, InstanceRec, PathEndType, PcellRef, RecordKind, RouteEnd,
    ShapeRec, TermRef, TerminalRec, check_array, check_coord, check_geometry, normalize_angle,
};
use crate::ops::{AlignEdge, ApplyContext, CrossAlign, Flyline, LayoutOp, MatchedDevice, Side};
use crate::pick::record_bbox;
use crate::provider::GeneratedCell;

fn invalid(msg: impl Into<String>) -> EditError {
    EditError::new(ErrorCode::InvalidOp, msg)
}

fn pdk_of(out: &BatchOutcome, params: &BTreeMap<String, String>) -> EditResult<String> {
    params
        .get("pdk")
        .cloned()
        .or_else(|| out.doc.pdk.clone())
        .filter(|p| !p.is_empty())
        .ok_or_else(|| invalid("parametric ops need a document `pdk` (or a `pdk` parameter)"))
}

fn generate(
    out: &BatchOutcome,
    ctx: &ApplyContext,
    kind: &str,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    let provider = ctx.devices.as_ref().ok_or_else(|| {
        EditError::new(
            ErrorCode::NoProvider,
            format!("'{kind}' needs a device generator (rustlayout-pcell) in the apply context"),
        )
    })?;
    let pdk = pdk_of(out, params)?;
    provider.generate(&pdk, kind, params)
}

/// Inserts (or reuses an identical) content-addressed master. Returns its name.
fn ensure_master(
    out: &mut BatchOutcome,
    idx: usize,
    generated: GeneratedCell,
) -> EditResult<String> {
    let GeneratedCell { name, mut cell } = generated;
    cell.sort_records();
    cell.terminals.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(existing) = out.doc.cells.get(&name) {
        // EM regions / ports are user-editable metadata on top of the generated geometry: an
        // existing master whose only difference is its EM annotation (edited ports, or a master
        // stored before EM ports were attached) is reused as-is.
        if existing.eq_ignoring_em(&cell) {
            return Ok(name);
        }
        return Err(EditError::new(
            ErrorCode::CellExists,
            format!("cell '{name}' exists with different content than its generator output"),
        ));
    }
    for inst in &cell.instances {
        if !out.doc.cells.contains_key(&inst.cell) {
            return Err(EditError::new(
                ErrorCode::CellNotFound,
                format!(
                    "generated master '{name}' references missing cell '{}'",
                    inst.cell
                ),
            ));
        }
    }
    out.doc
        .cells
        .insert(name.clone(), std::sync::Arc::new(cell));
    out.touched.insert(name.clone());
    out.created.push(crate::ops::CreatedRecord {
        op_index: idx,
        cell: name.clone(),
        uid: name.clone(),
        kind: None,
    });
    Ok(name)
}

#[allow(clippy::too_many_arguments)]
fn insert_instance(
    out: &mut BatchOutcome,
    idx: usize,
    base_rev: &str,
    op_kind: &str,
    cell: &str,
    uid: Option<&String>,
    name: Option<&String>,
    master: &str,
    origin: [i64; 2],
    mirror_x: bool,
    angle_deg: i16,
    schem_uid: Option<&String>,
    pcell: Option<PcellRef>,
    conns: BTreeMap<String, String>,
    attach: Option<TermRef>,
) -> EditResult<String> {
    if out.doc.reaches(master, cell) {
        return Err(EditError::new(
            ErrorCode::HierarchyCycle,
            format!("placing '{master}' inside '{cell}' would create a hierarchy cycle"),
        ));
    }
    let angle = normalize_angle(i64::from(angle_deg))?;
    check_coord(origin[0], op_kind)?;
    check_coord(origin[1], op_kind)?;
    let parent = cell_ref(&out.doc, cell)?;
    let uid = resolve_uid(parent, uid, base_rev, idx, op_kind)?;
    let inst_name = name.cloned().unwrap_or_else(|| format!("I_{uid}"));
    if inst_name.is_empty() {
        return Err(invalid("instance name must not be empty"));
    }
    if parent.instances.iter().any(|i| i.name == inst_name) {
        return Err(EditError::new(
            ErrorCode::NameConflict,
            format!("instance name '{inst_name}' already used in '{cell}'"),
        ));
    }
    let rec = InstanceRec {
        uid: uid.clone(),
        name: inst_name,
        cell: master.to_owned(),
        origin,
        mirror_x,
        angle_deg: angle,
        locked: false,
        schem_uid: non_empty(schem_uid),
        pcell,
        array: None,
        conns,
        attach,
    };
    let c = cell_mut(out, cell)?;
    let p = c.instance_index(&uid).unwrap_or_else(|p| p);
    c.instances.insert(p, rec);
    push_created(out, idx, cell, &uid, RecordKind::Instance);
    Ok(uid)
}

/// Exact placement transform `p -> d4(p) + origin`.
fn inst_point(inst: &InstanceRec, p: [i64; 2]) -> [i64; 2] {
    let q = instance_d4(inst).apply_point(PointI64::new(p[0], p[1]));
    [q.x + inst.origin[0], q.y + inst.origin[1]]
}

/// A master terminal rectangle in parent coordinates.
pub(crate) fn terminal_in_parent(inst: &InstanceRec, t: &TerminalRec) -> [i64; 4] {
    let a = inst_point(inst, [t.rect[0], t.rect[1]]);
    let b = inst_point(inst, [t.rect[2], t.rect[3]]);
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[0].max(b[0]),
        a[1].max(b[1]),
    ]
}

fn inside(p: [i64; 2], r: [i64; 4]) -> bool {
    p[0] >= r[0] && p[0] <= r[2] && p[1] >= r[1] && p[1] <= r[3]
}

fn center(r: [i64; 4]) -> [i64; 2] {
    [(r[0] + r[2]).div_euclid(2), (r[1] + r[3]).div_euclid(2)]
}

fn bbox_of(out: &BatchOutcome, cell: &str, uid: &str) -> EditResult<RectI64> {
    let c = cell_ref(&out.doc, cell)?;
    if c.kind_of(uid).is_none() {
        return Err(uid_missing(uid, cell));
    }
    record_bbox(&out.doc, cell, uid)
        .filter(|r| !r.is_empty())
        .ok_or_else(|| invalid(format!("record '{uid}' has an empty bounding box")))
}

fn translate(out: &mut BatchOutcome, cell: &str, uid: &str, dx: i64, dy: i64) -> EditResult<()> {
    if dx == 0 && dy == 0 {
        return Ok(());
    }
    transform_records(out, cell, &[uid.to_owned()], Xf::translate(dx, dy))
}

/// Garbage-collects generated (PCell) masters that are no longer referenced anywhere.
fn gc_generated(out: &mut BatchOutcome, candidates: &BTreeSet<String>) {
    for name in candidates {
        let generated = out
            .doc
            .cells
            .get(name)
            .is_some_and(|c| c.generator.is_some());
        let referenced = out
            .doc
            .cells
            .values()
            .any(|c| c.instances.iter().any(|i| &i.cell == name));
        if generated && !referenced && *name != out.doc.top_cell {
            out.doc.cells.remove(name);
            out.touched.insert(name.clone());
        }
    }
}

fn place_pcell_impl(
    out: &mut BatchOutcome,
    idx: usize,
    base_rev: &str,
    ctx: &ApplyContext,
    spec: PlaceSpec<'_>,
) -> EditResult<String> {
    let generated = generate(out, ctx, spec.kind, spec.params)?;
    let master = ensure_master(out, idx, generated)?;
    let pcell = PcellRef {
        kind: spec.kind.to_owned(),
        params: spec.params.clone(),
    };
    insert_instance(
        out,
        idx,
        base_rev,
        spec.op_kind,
        spec.cell,
        spec.uid,
        spec.name,
        &master,
        spec.origin,
        spec.mirror_x,
        spec.angle_deg,
        spec.schem_uid,
        Some(pcell),
        spec.conns,
        None,
    )
}

struct PlaceSpec<'a> {
    op_kind: &'a str,
    cell: &'a str,
    uid: Option<&'a String>,
    name: Option<&'a String>,
    kind: &'a str,
    params: &'a BTreeMap<String, String>,
    origin: [i64; 2],
    mirror_x: bool,
    angle_deg: i16,
    schem_uid: Option<&'a String>,
    conns: BTreeMap<String, String>,
}

/// Encodes matched-array devices into flat generator parameters (`dev.<label>.<key>`,
/// `net.<label>.<terminal>`, `uid.<label>`).
fn matched_params(
    device: &str,
    pattern: &str,
    devices: &[MatchedDevice],
    shared: &BTreeMap<String, String>,
) -> EditResult<(BTreeMap<String, String>, BTreeMap<String, String>)> {
    if devices.is_empty() {
        return Err(invalid("matched arrays need at least one device"));
    }
    let mut labels = BTreeSet::new();
    let mut params = shared.clone();
    params.insert("device".into(), device.to_owned());
    params.insert("pattern".into(), pattern.to_owned());
    let mut conns = BTreeMap::new();
    for d in devices {
        if d.label.is_empty()
            || !d
                .label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || !labels.insert(d.label.clone())
        {
            return Err(invalid(format!(
                "invalid or duplicate device label '{}'",
                d.label
            )));
        }
        for (k, v) in &d.params {
            params.insert(format!("dev.{}.{k}", d.label), v.clone());
        }
        for (t, net) in &d.conns {
            params.insert(format!("net.{}.{t}", d.label), net.clone());
            conns.insert(net.clone(), net.clone());
        }
        if let Some(u) = &d.schem_uid {
            params.insert(format!("uid.{}", d.label), u.clone());
        }
    }
    params.insert(
        "labels".into(),
        labels.into_iter().collect::<Vec<_>>().join(","),
    );
    Ok((params, conns))
}

fn check_manhattan(pts: &[[i64; 2]]) -> EditResult<()> {
    if pts.len() < 2 {
        return Err(EditError::new(
            ErrorCode::InvalidGeometry,
            "add_route needs at least two spine points",
        ));
    }
    for w in pts.windows(2) {
        if w[0][0] != w[1][0] && w[0][1] != w[1][1] {
            return Err(EditError::new(
                ErrorCode::InvalidGeometry,
                format!(
                    "add_route segment {:?} -> {:?} is not Manhattan",
                    w[0], w[1]
                ),
            ));
        }
    }
    Ok(())
}

/// Re-snaps routes and via stacks attached to `inst_uid` after its master changed from
/// `old_master` to the instance's current master. Returns detached attachments as flylines.
fn resnap(
    out: &mut BatchOutcome,
    cell: &str,
    inst_uid: &str,
    old_master: &CellDoc,
) -> EditResult<()> {
    let parent = cell_ref(&out.doc, cell)?;
    let inst = parent
        .instance(inst_uid)
        .cloned()
        .ok_or_else(|| uid_missing(inst_uid, cell))?;
    let new_master = cell_ref(&out.doc, &inst.cell)?.clone();
    let old_inst = inst.clone();
    // Old and new terminal rectangles in parent coordinates.
    let mut moved: BTreeMap<String, ([i64; 4], Option<[i64; 4]>)> = BTreeMap::new();
    for t in &old_master.terminals {
        let old_r = terminal_in_parent(&old_inst, t);
        let new_r = new_master
            .terminal(&t.name)
            .map(|nt| terminal_in_parent(&inst, nt));
        if new_r != Some(old_r) {
            moved.insert(t.name.clone(), (old_r, new_r));
        }
    }
    if moved.is_empty() {
        return Ok(());
    }
    let mut via_moves: Vec<(String, [i64; 2])> = Vec::new();
    let mut flylines = Vec::new();
    let c = cell_mut(out, cell)?;
    for s in &mut c.shapes {
        if s.attach.is_empty() {
            continue;
        }
        let Geometry::Path { pts, .. } = &mut s.geom else {
            continue;
        };
        for a in &s.attach {
            if a.inst != inst_uid {
                continue;
            }
            let Some((old_r, new_r)) = moved.get(&a.terminal) else {
                continue;
            };
            let n = pts.len();
            let (pi, qi) = match a.end {
                RouteEnd::Start => (0, 1),
                RouteEnd::End => (n - 1, n - 2),
            };
            let p = pts[pi];
            let snapped = new_r.and_then(|nr| {
                if inside(p, nr) {
                    return Some(p);
                }
                let q = pts[qi];
                let (oc, nc) = (center(*old_r), center(nr));
                if q[0] == p[0] {
                    // Vertical end segment: slide along Y with the terminal.
                    let np = [p[0], p[1] + (nc[1] - oc[1])];
                    inside(np, nr).then_some(np)
                } else {
                    let np = [p[0] + (nc[0] - oc[0]), p[1]];
                    inside(np, nr).then_some(np)
                }
            });
            match snapped {
                Some(np) if np == p => {}
                Some(np) => {
                    pts[pi] = np;
                    via_moves.push((format!("{}|{}|{},{}", a.inst, a.terminal, p[0], p[1]), np));
                }
                None => flylines.push(Flyline {
                    cell: cell.to_owned(),
                    net: s.net.clone().unwrap_or_default(),
                    route_uid: s.uid.clone(),
                    from: p,
                    to: new_r.map_or(center(*old_r), center),
                    inst: a.inst.clone(),
                    terminal: a.terminal.clone(),
                }),
            }
        }
    }
    for v in &mut c.instances {
        let Some(a) = &v.attach else { continue };
        if a.inst != inst_uid {
            continue;
        }
        let key = format!("{}|{}|{},{}", a.inst, a.terminal, v.origin[0], v.origin[1]);
        if let Some((_, np)) = via_moves.iter().find(|(k, _)| *k == key) {
            v.origin = *np;
        }
    }
    out.flylines.extend(flylines);
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub(crate) fn apply_ext_op(
    out: &mut BatchOutcome,
    idx: usize,
    op: &LayoutOp,
    base_rev: &str,
    ctx: &ApplyContext,
) -> EditResult<()> {
    let kind = op.name();
    match op {
        LayoutOp::PlacePcell {
            cell,
            uid,
            name,
            kind: pkind,
            params,
            origin,
            mirror_x,
            angle_deg,
            schem_uid,
            conns,
        } => {
            place_pcell_impl(
                out,
                idx,
                base_rev,
                ctx,
                PlaceSpec {
                    op_kind: kind,
                    cell,
                    uid: uid.as_ref(),
                    name: name.as_ref(),
                    kind: pkind,
                    params,
                    origin: *origin,
                    mirror_x: *mirror_x,
                    angle_deg: *angle_deg,
                    schem_uid: schem_uid.as_ref(),
                    conns: conns.clone(),
                },
            )?;
        }
        LayoutOp::SetPcellParams {
            cell,
            uid,
            kind: new_kind,
            params,
        } => {
            let parent = cell_ref(&out.doc, cell)?;
            let inst = parent
                .instance(uid)
                .cloned()
                .ok_or_else(|| uid_missing(uid, cell))?;
            if inst.locked {
                return Err(EditError::new(
                    ErrorCode::Locked,
                    format!("record '{uid}' is locked"),
                ));
            }
            let mut pc = inst.pcell.clone().ok_or_else(|| {
                EditError::new(
                    ErrorCode::InvalidTarget,
                    format!("instance '{uid}' is not a parametric cell"),
                )
            })?;
            if let Some(k) = new_kind {
                if k.is_empty() {
                    return Err(invalid("pcell kind must not be empty"));
                }
                pc.kind.clone_from(k);
            }
            for (k, v) in params {
                match v {
                    Some(val) => {
                        pc.params.insert(k.clone(), val.clone());
                    }
                    None => {
                        pc.params.remove(k);
                    }
                }
            }
            let old_master = cell_ref(&out.doc, &inst.cell)?.clone();
            let generated = generate(out, ctx, &pc.kind, &pc.params)?;
            let master = ensure_master(out, idx, generated)?;
            {
                let c = cell_mut(out, cell)?;
                let i = c.instance_index(uid).map_err(|_| uid_missing(uid, cell))?;
                c.instances[i].cell.clone_from(&master);
                c.instances[i].pcell = Some(pc);
            }
            if master != inst.cell {
                resnap(out, cell, uid, &old_master)?;
                let mut gc = BTreeSet::new();
                gc.insert(inst.cell.clone());
                gc_generated(out, &gc);
            }
        }
        LayoutOp::PlaceRelative {
            cell,
            uid,
            reference,
            side,
            gap,
            align,
        } => {
            if uid == reference {
                return Err(invalid("place_relative needs two different records"));
            }
            let me = bbox_of(out, cell, uid)?;
            let rf = bbox_of(out, cell, reference)?;
            let cross = |lo: i64, hi: i64, rlo: i64, rhi: i64| match align {
                CrossAlign::Start => rlo - lo,
                CrossAlign::End => rhi - hi,
                CrossAlign::Center => (rlo + rhi).div_euclid(2) - (lo + hi).div_euclid(2),
            };
            let (dx, dy) = match side {
                Side::Right => (
                    rf.max_x + gap - me.min_x,
                    cross(me.min_y, me.max_y, rf.min_y, rf.max_y),
                ),
                Side::Left => (
                    rf.min_x - gap - me.max_x,
                    cross(me.min_y, me.max_y, rf.min_y, rf.max_y),
                ),
                Side::Above => (
                    cross(me.min_x, me.max_x, rf.min_x, rf.max_x),
                    rf.max_y + gap - me.min_y,
                ),
                Side::Below => (
                    cross(me.min_x, me.max_x, rf.min_x, rf.max_x),
                    rf.min_y - gap - me.max_y,
                ),
            };
            translate(out, cell, uid, dx, dy)?;
        }
        LayoutOp::Abut {
            cell,
            uids,
            direction,
            overlap,
        } => {
            if uids.len() < 2 {
                return Err(invalid("abut needs at least two records"));
            }
            let set: BTreeSet<&String> = uids.iter().collect();
            if set.len() != uids.len() {
                return Err(invalid("abut uids must be distinct"));
            }
            for w in uids.windows(2) {
                let prev = bbox_of(out, cell, &w[0])?;
                let me = bbox_of(out, cell, &w[1])?;
                let (dx, dy) = match direction {
                    Side::Right => (prev.max_x - overlap - me.min_x, prev.min_y - me.min_y),
                    Side::Left => (prev.min_x + overlap - me.max_x, prev.min_y - me.min_y),
                    Side::Above => (prev.min_x - me.min_x, prev.max_y - overlap - me.min_y),
                    Side::Below => (prev.min_x - me.min_x, prev.min_y + overlap - me.max_y),
                };
                translate(out, cell, &w[1], dx, dy)?;
            }
        }
        LayoutOp::Align {
            cell,
            uids,
            edge,
            to,
        } => {
            let uids = if to.is_some() {
                unique_uids(uids)?
            } else {
                if uids.len() < 2 {
                    return Err(invalid("align without `to` needs at least two records"));
                }
                let set: BTreeSet<&String> = uids.iter().collect();
                if set.len() != uids.len() {
                    return Err(invalid("align uids must be distinct"));
                }
                uids.clone()
            };
            let value = |r: RectI64| match edge {
                AlignEdge::Left => r.min_x,
                AlignEdge::Right => r.max_x,
                AlignEdge::Bottom => r.min_y,
                AlignEdge::Top => r.max_y,
                AlignEdge::CenterX => (r.min_x + r.max_x).div_euclid(2),
                AlignEdge::CenterY => (r.min_y + r.max_y).div_euclid(2),
            };
            let target = match to {
                Some(v) => *v,
                None => value(bbox_of(out, cell, &uids[0])?),
            };
            let horizontal = matches!(
                edge,
                AlignEdge::Left | AlignEdge::Right | AlignEdge::CenterX
            );
            for uid in &uids {
                let d = target - value(bbox_of(out, cell, uid)?);
                if horizontal {
                    translate(out, cell, uid, d, 0)?;
                } else {
                    translate(out, cell, uid, 0, d)?;
                }
            }
        }
        LayoutOp::Array {
            cell,
            uid,
            cols,
            rows,
            col_pitch,
            row_pitch,
        } => {
            let c = cell_mut(out, cell)?;
            let i = c.instance_index(uid).map_err(|_| uid_missing(uid, cell))?;
            let inst = &mut c.instances[i];
            if inst.locked {
                return Err(EditError::new(
                    ErrorCode::Locked,
                    format!("record '{uid}' is locked"),
                ));
            }
            if *cols == 1 && *rows == 1 {
                inst.array = None;
            } else {
                let a = ArraySpec {
                    cols: *cols,
                    rows: *rows,
                    col_pitch: *col_pitch,
                    row_pitch: *row_pitch,
                };
                check_array(&a, inst.origin, uid)?;
                inst.array = Some(a);
            }
        }
        LayoutOp::CommonCentroid {
            cell,
            uid,
            name,
            device,
            pattern,
            devices,
            params,
            origin,
        }
        | LayoutOp::Interdigitate {
            cell,
            uid,
            name,
            device,
            pattern,
            devices,
            params,
            origin,
        } => {
            let style = if matches!(op, LayoutOp::CommonCentroid { .. }) {
                "common_centroid"
            } else {
                "interdigitate"
            };
            let pattern = if pattern.is_empty() {
                devices.iter().map(|d| d.label.as_str()).collect::<String>()
            } else {
                pattern.clone()
            };
            let (mut gp, conns) = matched_params(device, &pattern, devices, params)?;
            gp.insert("style".into(), style.to_owned());
            place_pcell_impl(
                out,
                idx,
                base_rev,
                ctx,
                PlaceSpec {
                    op_kind: kind,
                    cell,
                    uid: uid.as_ref(),
                    name: name.as_ref(),
                    kind: "matched_array",
                    params: &gp,
                    origin: *origin,
                    mirror_x: false,
                    angle_deg: 0,
                    schem_uid: None,
                    conns,
                },
            )?;
        }
        LayoutOp::GuardRing {
            cell,
            uid,
            name,
            tap,
            around,
            rect,
            margin,
            net,
            params,
        } => {
            if *margin < 0 {
                return Err(invalid("guard_ring margin must be non-negative"));
            }
            let inner = if around.is_empty() {
                let r = rect.ok_or_else(|| invalid("guard_ring needs `around` or `rect`"))?;
                RectI64::new(
                    r[0].min(r[2]),
                    r[1].min(r[3]),
                    r[0].max(r[2]),
                    r[1].max(r[3]),
                )
            } else {
                let mut acc = RectI64::EMPTY;
                for u in unique_uids(around)? {
                    acc = acc.union(bbox_of(out, cell, &u)?);
                }
                acc
            };
            let (x0, y0) = (inner.min_x - margin, inner.min_y - margin);
            let (w, h) = (
                inner.max_x - inner.min_x + 2 * margin,
                inner.max_y - inner.min_y + 2 * margin,
            );
            if w <= 0 || h <= 0 {
                return Err(invalid("guard_ring inner box is empty"));
            }
            let mut gp = params.clone();
            gp.insert("tap".into(), tap.clone());
            gp.insert("inner_w".into(), w.to_string());
            gp.insert("inner_h".into(), h.to_string());
            let mut conns = BTreeMap::new();
            if let Some(n) = net.as_ref().filter(|n| !n.is_empty()) {
                conns.insert("B".to_owned(), n.clone());
            }
            place_pcell_impl(
                out,
                idx,
                base_rev,
                ctx,
                PlaceSpec {
                    op_kind: kind,
                    cell,
                    uid: uid.as_ref(),
                    name: name.as_ref(),
                    kind: "guard_ring",
                    params: &gp,
                    origin: [x0, y0],
                    mirror_x: false,
                    angle_deg: 0,
                    schem_uid: None,
                    conns,
                },
            )?;
        }
        LayoutOp::AddRoute {
            cell,
            uid,
            net,
            layer,
            purpose,
            width,
            pts,
            attach,
        } => {
            if net.is_empty() {
                return Err(invalid("add_route needs a net"));
            }
            if *width <= 0 || width % 2 != 0 {
                return Err(EditError::new(
                    ErrorCode::InvalidGeometry,
                    format!("add_route width {width} must be positive and even"),
                ));
            }
            check_manhattan(pts)?;
            let geom = Geometry::Path {
                pts: pts.clone(),
                width: *width,
                end_type: PathEndType::Square,
            };
            check_geometry(&geom, kind)?;
            let parent = cell_ref(&out.doc, cell)?;
            for a in attach {
                let inst = parent
                    .instance(&a.inst)
                    .ok_or_else(|| uid_missing(&a.inst, cell))?;
                let master = cell_ref(&out.doc, &inst.cell)?;
                if master.terminal(&a.terminal).is_none() {
                    return Err(invalid(format!(
                        "instance '{}' has no terminal '{}'",
                        a.inst, a.terminal
                    )));
                }
            }
            let uid = resolve_uid(parent, uid.as_ref(), base_rev, idx, kind)?;
            let mut attach = attach.clone();
            attach.sort();
            attach.dedup();
            let rec = ShapeRec {
                uid: uid.clone(),
                layer: *layer,
                purpose: *purpose,
                net: Some(net.clone()),
                locked: false,
                geom,
                attach,
            };
            crate::apply::insert_shape(cell_mut(out, cell)?, rec);
            push_created(out, idx, cell, &uid, RecordKind::Shape);
        }
        LayoutOp::RouteNet { cell, net, options } => {
            let router = ctx.router.clone().ok_or_else(|| {
                EditError::new(
                    ErrorCode::NoProvider,
                    "route_net needs a router (rustlayout-route) in the apply context",
                )
            })?;
            cell_ref(&out.doc, cell)?;
            let ops = router.route(&out.doc, cell, std::slice::from_ref(net), options)?;
            for (k, sub) in ops.iter().enumerate() {
                if matches!(sub, LayoutOp::RouteNet { .. }) {
                    return Err(EditError::new(
                        ErrorCode::Route,
                        "router returned a nested route_net op",
                    ));
                }
                let sub_rev = format!("{base_rev}#{idx}.{k}");
                apply_op(out, idx, sub, &sub_rev, ctx)?;
            }
        }
        LayoutOp::AddViaStack {
            cell,
            uid,
            at,
            bottom,
            top,
            rows,
            cols,
            net,
            attach,
        } => {
            if *rows == 0 || *cols == 0 {
                return Err(invalid("add_via_stack rows/cols must be positive"));
            }
            let mut gp = BTreeMap::new();
            gp.insert("bottom".to_owned(), bottom.clone());
            gp.insert("top".to_owned(), top.clone());
            gp.insert("rows".to_owned(), rows.to_string());
            gp.insert("cols".to_owned(), cols.to_string());
            let generated = generate(out, ctx, "via_stack", &gp)?;
            let master = ensure_master(out, idx, generated)?;
            let mut conns = BTreeMap::new();
            if let Some(n) = net.as_ref().filter(|n| !n.is_empty()) {
                conns.insert("net".to_owned(), n.clone());
            }
            insert_instance(
                out,
                idx,
                base_rev,
                kind,
                cell,
                uid.as_ref(),
                None,
                &master,
                *at,
                false,
                0,
                None,
                Some(PcellRef {
                    kind: "via_stack".into(),
                    params: gp,
                }),
                conns,
                attach.clone(),
            )?;
        }
        _ => {
            return Err(invalid(format!("op '{kind}' is not a high-level op")));
        }
    }
    Ok(())
}
