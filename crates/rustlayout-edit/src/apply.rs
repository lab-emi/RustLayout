// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! All-or-nothing application of `rustlayout.edit.v1` batches.
//!
//! A batch runs against a cheap copy-on-write clone of the document (`O(cells)` `Arc` copies);
//! the first failing op aborts and the clone is dropped, so the caller's document is untouched.

use std::collections::BTreeSet;
use std::sync::Arc;

use rustlayout_core::{PointI64, TransformD4};

use crate::canonical::derive_uid;
use crate::error::{EditError, EditResult, ErrorCode};
use crate::import::import_gds_hierarchy;
use crate::model::{
    CellDoc, ConstraintRec, Geometry, InstanceRec, LayoutDoc, PcellRef, PinRec, RecordKind,
    ShapeRec, TextRec, check_array, check_cell_name, check_coord, check_geometry, check_rect,
    check_uid_syntax, normalize_angle,
};
use crate::ops::{ApplyContext, CreatedRecord, Edge, EditBatch, LayoutOp, MirrorAxis};

/// Outcome of a successful batch on the working copy.
#[derive(Debug)]
pub(crate) struct BatchOutcome {
    pub doc: LayoutDoc,
    pub created: Vec<CreatedRecord>,
    pub touched: BTreeSet<String>,
    pub flylines: Vec<crate::ops::Flyline>,
}

/// Applies `batch` on top of `doc` (whose current revision is `base_rev`).
pub(crate) fn apply_batch(
    doc: &LayoutDoc,
    batch: &EditBatch,
    base_rev: &str,
    ctx: &ApplyContext,
) -> EditResult<BatchOutcome> {
    if batch.ops.is_empty() {
        return Err(EditError::new(
            ErrorCode::InvalidOp,
            "edit batch has no ops",
        ));
    }
    let mut out = BatchOutcome {
        doc: doc.clone(),
        created: Vec::new(),
        touched: BTreeSet::new(),
        flylines: Vec::new(),
    };
    for (idx, op) in batch.ops.iter().enumerate() {
        apply_op(&mut out, idx, op, base_rev, ctx).map_err(|e| e.at_op(idx))?;
    }
    // Cross-record EM references (`region_id`, `pair_port`) are checked once per batch so a
    // differential pair (or a region rename) can be built across several ops.
    for name in &out.touched {
        if let Some(cell) = out.doc.cell(name) {
            crate::em::validate_cell_em(name, cell)?;
        }
    }
    Ok(out)
}

/// Affine D4 map `p -> lin(p) + t`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Xf {
    pub(crate) lin: TransformD4,
    pub(crate) t: [i64; 2],
}

impl Xf {
    pub(crate) fn translate(dx: i64, dy: i64) -> Self {
        Self {
            lin: TransformD4::R0,
            t: [dx, dy],
        }
    }

    fn point(self, p: [i64; 2]) -> EditResult<[i64; 2]> {
        let q = self.lin.apply_point(PointI64::new(p[0], p[1]));
        let x = q.x.checked_add(self.t[0]);
        let y = q.y.checked_add(self.t[1]);
        match (x, y) {
            (Some(x), Some(y)) => {
                check_coord(x, "transformed")?;
                check_coord(y, "transformed")?;
                Ok([x, y])
            }
            _ => Err(EditError::new(
                ErrorCode::CoordRange,
                "transformed coordinate overflows",
            )),
        }
    }

    fn vector(self, v: [i64; 2]) -> [i64; 2] {
        let q = self.lin.apply_point(PointI64::new(v[0], v[1]));
        [q.x, q.y]
    }

    fn rect(self, r: [i64; 4]) -> EditResult<[i64; 4]> {
        let a = self.point([r[0], r[1]])?;
        let b = self.point([r[2], r[3]])?;
        Ok([
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[0].max(b[0]),
            a[1].max(b[1]),
        ])
    }
}

pub(crate) fn cell_ref<'a>(doc: &'a LayoutDoc, name: &str) -> EditResult<&'a CellDoc> {
    doc.cell(name)
        .ok_or_else(|| EditError::new(ErrorCode::CellNotFound, format!("cell '{name}' not found")))
}

pub(crate) fn cell_mut<'a>(out: &'a mut BatchOutcome, name: &str) -> EditResult<&'a mut CellDoc> {
    let arc = out.doc.cells.get_mut(name).ok_or_else(|| {
        EditError::new(ErrorCode::CellNotFound, format!("cell '{name}' not found"))
    })?;
    out.touched.insert(name.to_owned());
    Ok(Arc::make_mut(arc))
}

pub(crate) fn resolve_uid(
    cell: &CellDoc,
    given: Option<&String>,
    base_rev: &str,
    idx: usize,
    kind: &str,
) -> EditResult<String> {
    let uid = match given {
        Some(u) => {
            check_uid_syntax(u)?;
            u.clone()
        }
        None => derive_uid(base_rev, idx, kind),
    };
    if cell.kind_of(&uid).is_some() {
        return Err(EditError::new(
            ErrorCode::UidConflict,
            format!("uid '{uid}' already exists in the cell"),
        ));
    }
    Ok(uid)
}

pub(crate) fn unique_uids(uids: &[String]) -> EditResult<Vec<String>> {
    if uids.is_empty() {
        return Err(EditError::new(
            ErrorCode::InvalidOp,
            "uids must not be empty",
        ));
    }
    let set: BTreeSet<&String> = uids.iter().collect();
    Ok(set.into_iter().cloned().collect())
}

pub(crate) fn non_empty(v: Option<&String>) -> Option<String> {
    v.filter(|s| !s.is_empty()).cloned()
}

pub(crate) fn uid_missing(uid: &str, cell: &str) -> EditError {
    EditError::new(
        ErrorCode::UidNotFound,
        format!("uid '{uid}' not found in cell '{cell}'"),
    )
}

fn locked(uid: &str) -> EditError {
    EditError::new(ErrorCode::Locked, format!("record '{uid}' is locked"))
}

pub(crate) fn insert_shape(cell: &mut CellDoc, rec: ShapeRec) {
    let pos = cell.shape_index(&rec.uid).unwrap_or_else(|p| p);
    cell.shapes.insert(pos, rec);
}

pub(crate) fn push_created(
    out: &mut BatchOutcome,
    idx: usize,
    cell: &str,
    uid: &str,
    kind: RecordKind,
) {
    out.created.push(CreatedRecord {
        op_index: idx,
        cell: cell.to_owned(),
        uid: uid.to_owned(),
        kind: Some(kind),
    });
}

#[allow(clippy::too_many_lines)]
pub(crate) fn apply_op(
    out: &mut BatchOutcome,
    idx: usize,
    op: &LayoutOp,
    base_rev: &str,
    ctx: &ApplyContext,
) -> EditResult<()> {
    let kind = op.name();
    match op {
        LayoutOp::CreateCell { name } => {
            check_cell_name(name)?;
            if out.doc.cells.contains_key(name) {
                return Err(EditError::new(
                    ErrorCode::CellExists,
                    format!("cell '{name}' already exists"),
                ));
            }
            out.doc
                .cells
                .insert(name.clone(), Arc::new(CellDoc::default()));
            out.touched.insert(name.clone());
            out.created.push(CreatedRecord {
                op_index: idx,
                cell: name.clone(),
                uid: name.clone(),
                kind: None,
            });
        }
        LayoutOp::SetTopCell { cell } => {
            cell_ref(&out.doc, cell)?;
            out.doc.top_cell.clone_from(cell);
        }
        LayoutOp::AddRect {
            cell,
            uid,
            layer,
            purpose,
            rect,
            net,
        } => {
            let r = [
                rect[0].min(rect[2]),
                rect[1].min(rect[3]),
                rect[0].max(rect[2]),
                rect[1].max(rect[3]),
            ];
            check_rect(r, kind)?;
            let uid = resolve_uid(cell_ref(&out.doc, cell)?, uid.as_ref(), base_rev, idx, kind)?;
            let rec = ShapeRec {
                uid: uid.clone(),
                layer: *layer,
                purpose: *purpose,
                net: non_empty(net.as_ref()),
                locked: false,
                attach: Vec::new(),
                geom: Geometry::Rect {
                    x0: r[0],
                    y0: r[1],
                    x1: r[2],
                    y1: r[3],
                },
            };
            insert_shape(cell_mut(out, cell)?, rec);
            push_created(out, idx, cell, &uid, RecordKind::Shape);
        }
        LayoutOp::AddPolygon {
            cell,
            uid,
            layer,
            purpose,
            pts,
            net,
        } => {
            let geom = Geometry::Polygon { pts: pts.clone() };
            check_geometry(&geom, kind)?;
            let uid = resolve_uid(cell_ref(&out.doc, cell)?, uid.as_ref(), base_rev, idx, kind)?;
            let rec = ShapeRec {
                uid: uid.clone(),
                layer: *layer,
                purpose: *purpose,
                net: non_empty(net.as_ref()),
                locked: false,
                attach: Vec::new(),
                geom,
            };
            insert_shape(cell_mut(out, cell)?, rec);
            push_created(out, idx, cell, &uid, RecordKind::Shape);
        }
        LayoutOp::AddPath {
            cell,
            uid,
            layer,
            purpose,
            pts,
            width,
            end_type,
            net,
        } => {
            let geom = Geometry::Path {
                pts: pts.clone(),
                width: *width,
                end_type: *end_type,
            };
            check_geometry(&geom, kind)?;
            let uid = resolve_uid(cell_ref(&out.doc, cell)?, uid.as_ref(), base_rev, idx, kind)?;
            let rec = ShapeRec {
                uid: uid.clone(),
                layer: *layer,
                purpose: *purpose,
                net: non_empty(net.as_ref()),
                locked: false,
                attach: Vec::new(),
                geom,
            };
            insert_shape(cell_mut(out, cell)?, rec);
            push_created(out, idx, cell, &uid, RecordKind::Shape);
        }
        LayoutOp::AddPin {
            cell,
            uid,
            name,
            layer,
            purpose,
            rect,
            direction,
            pin_use,
            net,
        } => {
            if name.is_empty() {
                return Err(EditError::new(
                    ErrorCode::InvalidOp,
                    "pin name must not be empty",
                ));
            }
            let r = [
                rect[0].min(rect[2]),
                rect[1].min(rect[3]),
                rect[0].max(rect[2]),
                rect[1].max(rect[3]),
            ];
            check_rect(r, kind)?;
            let uid = resolve_uid(cell_ref(&out.doc, cell)?, uid.as_ref(), base_rev, idx, kind)?;
            let rec = PinRec {
                uid: uid.clone(),
                name: name.clone(),
                layer: *layer,
                purpose: *purpose,
                rect: r,
                direction: *direction,
                pin_use: *pin_use,
                net: non_empty(net.as_ref()),
            };
            let c = cell_mut(out, cell)?;
            let pos = c.pin_index(&uid).unwrap_or_else(|p| p);
            c.pins.insert(pos, rec);
            push_created(out, idx, cell, &uid, RecordKind::Pin);
        }
        LayoutOp::AddText {
            cell,
            uid,
            text,
            layer,
            purpose,
            pos,
        } => {
            if text.is_empty() {
                return Err(EditError::new(
                    ErrorCode::InvalidOp,
                    "text must not be empty",
                ));
            }
            check_coord(pos[0], kind)?;
            check_coord(pos[1], kind)?;
            let uid = resolve_uid(cell_ref(&out.doc, cell)?, uid.as_ref(), base_rev, idx, kind)?;
            let rec = TextRec {
                uid: uid.clone(),
                text: text.clone(),
                layer: *layer,
                purpose: *purpose,
                pos: *pos,
            };
            let c = cell_mut(out, cell)?;
            let p = c.text_index(&uid).unwrap_or_else(|p| p);
            c.texts.insert(p, rec);
            push_created(out, idx, cell, &uid, RecordKind::Text);
        }
        LayoutOp::PlaceInstance {
            cell,
            uid,
            name,
            master,
            origin,
            mirror_x,
            angle_deg,
            schem_uid,
            pcell,
            array,
            conns,
        } => {
            cell_ref(&out.doc, master)?;
            let parent = cell_ref(&out.doc, cell)?;
            if out.doc.reaches(master, cell) {
                return Err(EditError::new(
                    ErrorCode::HierarchyCycle,
                    format!("placing '{master}' inside '{cell}' would create a hierarchy cycle"),
                ));
            }
            let angle = normalize_angle(i64::from(*angle_deg))?;
            check_coord(origin[0], kind)?;
            check_coord(origin[1], kind)?;
            if let Some(a) = array {
                check_array(a, *origin, kind)?;
            }
            let uid = resolve_uid(parent, uid.as_ref(), base_rev, idx, kind)?;
            let inst_name = name.clone().unwrap_or_else(|| format!("I_{uid}"));
            if inst_name.is_empty() {
                return Err(EditError::new(
                    ErrorCode::InvalidOp,
                    "instance name must not be empty",
                ));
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
                cell: master.clone(),
                origin: *origin,
                mirror_x: *mirror_x,
                angle_deg: angle,
                locked: false,
                schem_uid: non_empty(schem_uid.as_ref()),
                pcell: pcell.clone(),
                array: *array,
                conns: conns
                    .iter()
                    .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                attach: None,
            };
            let c = cell_mut(out, cell)?;
            let p = c.instance_index(&uid).unwrap_or_else(|p| p);
            c.instances.insert(p, rec);
            push_created(out, idx, cell, &uid, RecordKind::Instance);
        }
        LayoutOp::SetInstanceParams {
            cell,
            uid,
            kind: pkind,
            params,
            schem_uid,
            name,
            conns,
        } => {
            let parent = cell_ref(&out.doc, cell)?;
            let i = parent
                .instance_index(uid)
                .map_err(|_| uid_missing(uid, cell))?;
            if let Some(n) = name {
                if n.is_empty() {
                    return Err(EditError::new(
                        ErrorCode::InvalidOp,
                        "instance name must not be empty",
                    ));
                }
                if parent
                    .instances
                    .iter()
                    .any(|other| other.uid != *uid && other.name == *n)
                {
                    return Err(EditError::new(
                        ErrorCode::NameConflict,
                        format!("instance name '{n}' already used in '{cell}'"),
                    ));
                }
            }
            if pkind.is_none()
                && params.is_empty()
                && schem_uid.is_none()
                && name.is_none()
                && conns.is_empty()
            {
                return Err(EditError::new(
                    ErrorCode::InvalidOp,
                    "set_instance_params needs kind, params, schem_uid, name, or conns",
                ));
            }
            let c = cell_mut(out, cell)?;
            let inst = &mut c.instances[i];
            if let Some(k) = pkind {
                if k.is_empty() {
                    return Err(EditError::new(
                        ErrorCode::InvalidOp,
                        "pcell kind must not be empty",
                    ));
                }
                let pc = inst.pcell.get_or_insert_with(PcellRef::default);
                pc.kind.clone_from(k);
            }
            if !params.is_empty() {
                let Some(pc) = inst.pcell.as_mut() else {
                    return Err(EditError::new(
                        ErrorCode::InvalidOp,
                        format!("instance '{uid}' has no pcell; set `kind` first"),
                    ));
                };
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
            }
            if let Some(s) = schem_uid {
                inst.schem_uid = (!s.is_empty()).then(|| s.clone());
            }
            if let Some(n) = name {
                inst.name.clone_from(n);
            }
            for (t, net) in conns {
                match net.as_ref().filter(|n| !n.is_empty()) {
                    Some(n) => {
                        inst.conns.insert(t.clone(), n.clone());
                    }
                    None => {
                        inst.conns.remove(t);
                    }
                }
            }
        }
        LayoutOp::Move { cell, uids, dx, dy } => {
            transform_records(out, cell, uids, Xf::translate(*dx, *dy))?;
        }
        LayoutOp::Mirror {
            cell,
            uids,
            axis,
            about,
        } => {
            let two = about
                .checked_mul(2)
                .ok_or_else(|| EditError::new(ErrorCode::CoordRange, "mirror axis overflows"))?;
            let xf = match axis {
                MirrorAxis::X => Xf {
                    lin: TransformD4::MX,
                    t: [0, two],
                },
                MirrorAxis::Y => Xf {
                    lin: TransformD4::MY,
                    t: [two, 0],
                },
            };
            transform_records(out, cell, uids, xf)?;
        }
        LayoutOp::Rotate {
            cell,
            uids,
            angle_deg,
            center,
        } => {
            let angle = normalize_angle(i64::from(*angle_deg))?;
            let lin = TransformD4::from_reflect_and_quarters(false, (angle / 90) as u8);
            let rc = lin.apply_point(PointI64::new(center[0], center[1]));
            let xf = Xf {
                lin,
                t: [center[0] - rc.x, center[1] - rc.y],
            };
            transform_records(out, cell, uids, xf)?;
        }
        LayoutOp::StretchEdge {
            cell,
            uid,
            edge,
            delta,
        } => stretch_edge(out, cell, uid, *edge, *delta)?,
        LayoutOp::SetNet { cell, uids, net } => {
            let uids = unique_uids(uids)?;
            let net = non_empty(net.as_ref());
            let c = cell_mut(out, cell)?;
            for uid in &uids {
                if let Ok(i) = c.shape_index(uid) {
                    c.shapes[i].net.clone_from(&net);
                } else if let Ok(i) = c.pin_index(uid) {
                    c.pins[i].net.clone_from(&net);
                } else if c.kind_of(uid).is_some() {
                    return Err(EditError::new(
                        ErrorCode::InvalidTarget,
                        format!("set_net applies to shapes and pins only ('{uid}')"),
                    ));
                } else {
                    return Err(uid_missing(uid, cell));
                }
            }
        }
        LayoutOp::SetConstraint { cell, uid, rule } => {
            if let crate::model::Constraint::Keepout { rect, .. } = rule {
                check_rect(*rect, kind)?;
            }
            let existing = uid
                .as_ref()
                .and_then(|u| cell_ref(&out.doc, cell).ok()?.constraint_index(u).ok());
            if let Some(i) = existing {
                cell_mut(out, cell)?.constraints[i].rule = rule.clone();
            } else {
                let uid =
                    resolve_uid(cell_ref(&out.doc, cell)?, uid.as_ref(), base_rev, idx, kind)?;
                let c = cell_mut(out, cell)?;
                let p = c.constraint_index(&uid).unwrap_or_else(|p| p);
                c.constraints.insert(
                    p,
                    ConstraintRec {
                        uid: uid.clone(),
                        rule: rule.clone(),
                    },
                );
                push_created(out, idx, cell, &uid, RecordKind::Constraint);
            }
        }
        LayoutOp::SetLock {
            cell,
            uids,
            locked: state,
        } => {
            let uids = unique_uids(uids)?;
            let c = cell_mut(out, cell)?;
            for uid in &uids {
                if let Ok(i) = c.shape_index(uid) {
                    c.shapes[i].locked = *state;
                } else if let Ok(i) = c.instance_index(uid) {
                    c.instances[i].locked = *state;
                } else if c.kind_of(uid).is_some() {
                    return Err(EditError::new(
                        ErrorCode::InvalidTarget,
                        format!("set_lock applies to shapes and instances only ('{uid}')"),
                    ));
                } else {
                    return Err(uid_missing(uid, cell));
                }
            }
        }
        LayoutOp::Delete { cell, uids } => {
            let uids = unique_uids(uids)?;
            let c = cell_mut(out, cell)?;
            for uid in &uids {
                match c.kind_of(uid) {
                    Some(RecordKind::Shape) => {
                        let i = c.shape_index(uid).map_err(|_| uid_missing(uid, cell))?;
                        if c.shapes[i].locked {
                            return Err(locked(uid));
                        }
                        c.shapes.remove(i);
                    }
                    Some(RecordKind::Pin) => {
                        let i = c.pin_index(uid).map_err(|_| uid_missing(uid, cell))?;
                        c.pins.remove(i);
                    }
                    Some(RecordKind::Text) => {
                        let i = c.text_index(uid).map_err(|_| uid_missing(uid, cell))?;
                        c.texts.remove(i);
                    }
                    Some(RecordKind::Instance) => {
                        let i = c.instance_index(uid).map_err(|_| uid_missing(uid, cell))?;
                        if c.instances[i].locked {
                            return Err(locked(uid));
                        }
                        c.instances.remove(i);
                    }
                    Some(RecordKind::Constraint) => {
                        let i = c
                            .constraint_index(uid)
                            .map_err(|_| uid_missing(uid, cell))?;
                        c.constraints.remove(i);
                    }
                    None => return Err(uid_missing(uid, cell)),
                }
            }
        }
        LayoutOp::ImportCell {
            path,
            source_cell,
            prefix,
            as_name,
        } => {
            let created = import_gds_hierarchy(
                &mut out.doc,
                path,
                source_cell.as_deref(),
                prefix.as_deref(),
                as_name.as_deref(),
                ctx,
            )?;
            for name in created {
                out.touched.insert(name.clone());
                out.created.push(CreatedRecord {
                    op_index: idx,
                    cell: name.clone(),
                    uid: name,
                    kind: None,
                });
            }
        }
        LayoutOp::PlacePcell { .. }
        | LayoutOp::SetPcellParams { .. }
        | LayoutOp::PlaceRelative { .. }
        | LayoutOp::Abut { .. }
        | LayoutOp::Align { .. }
        | LayoutOp::Array { .. }
        | LayoutOp::CommonCentroid { .. }
        | LayoutOp::Interdigitate { .. }
        | LayoutOp::GuardRing { .. }
        | LayoutOp::AddRoute { .. }
        | LayoutOp::RouteNet { .. }
        | LayoutOp::AddViaStack { .. } => {
            crate::apply_ext::apply_ext_op(out, idx, op, base_rev, ctx)?;
        }
        LayoutOp::AddEmRegion { .. }
        | LayoutOp::UpdateEmRegion { .. }
        | LayoutOp::DeleteEmRegion { .. }
        | LayoutOp::AddEmPort { .. }
        | LayoutOp::UpdateEmPort { .. }
        | LayoutOp::DeleteEmPort { .. } => {
            crate::apply_em::apply_em_op(out, op)?;
        }
        LayoutOp::SetContract { contract } => {
            if let Some(c) = contract {
                for slot in &c.pins {
                    check_rect(slot.rect, "contract pin slot")?;
                }
                if let Some([w, h]) = c.size_dbu {
                    if w <= 0 || h <= 0 {
                        return Err(EditError::new(
                            ErrorCode::InvalidGeometry,
                            "contract size_dbu must be positive",
                        ));
                    }
                }
            }
            out.doc.contract.clone_from(contract);
        }
    }
    Ok(())
}

pub(crate) fn transform_records(
    out: &mut BatchOutcome,
    cell: &str,
    uids: &[String],
    xf: Xf,
) -> EditResult<()> {
    let uids = unique_uids(uids)?;
    let c = cell_mut(out, cell)?;
    for uid in &uids {
        if let Ok(i) = c.shape_index(uid) {
            let s = &mut c.shapes[i];
            if s.locked {
                return Err(locked(uid));
            }
            s.geom = match &s.geom {
                Geometry::Rect { x0, y0, x1, y1 } => {
                    let r = xf.rect([*x0, *y0, *x1, *y1])?;
                    Geometry::Rect {
                        x0: r[0],
                        y0: r[1],
                        x1: r[2],
                        y1: r[3],
                    }
                }
                Geometry::Polygon { pts } => Geometry::Polygon {
                    pts: pts
                        .iter()
                        .map(|&p| xf.point(p))
                        .collect::<EditResult<_>>()?,
                },
                Geometry::Path {
                    pts,
                    width,
                    end_type,
                } => Geometry::Path {
                    pts: pts
                        .iter()
                        .map(|&p| xf.point(p))
                        .collect::<EditResult<_>>()?,
                    width: *width,
                    end_type: *end_type,
                },
            };
        } else if let Ok(i) = c.pin_index(uid) {
            c.pins[i].rect = xf.rect(c.pins[i].rect)?;
        } else if let Ok(i) = c.text_index(uid) {
            c.texts[i].pos = xf.point(c.texts[i].pos)?;
        } else if let Ok(i) = c.instance_index(uid) {
            let inst = &mut c.instances[i];
            if inst.locked {
                return Err(locked(uid));
            }
            let old = TransformD4::from_reflect_and_quarters(
                inst.mirror_x,
                (inst.angle_deg.rem_euclid(360) / 90) as u8,
            );
            let new = xf.lin.compose(old);
            inst.mirror_x = new.is_mirrored();
            inst.angle_deg = i16::from(new.rotation_quarters()) * 90;
            inst.origin = xf.point(inst.origin)?;
            if let Some(a) = inst.array.as_mut() {
                a.col_pitch = xf.vector(a.col_pitch);
                a.row_pitch = xf.vector(a.row_pitch);
                check_array(a, inst.origin, uid)?;
            }
        } else if c.constraint_index(uid).is_ok() {
            return Err(EditError::new(
                ErrorCode::InvalidTarget,
                format!("constraint '{uid}' cannot be transformed"),
            ));
        } else {
            return Err(uid_missing(uid, cell));
        }
    }
    Ok(())
}

fn stretch_rect(mut r: [i64; 4], edge: Edge, delta: i64) -> EditResult<[i64; 4]> {
    let slot = match edge {
        Edge::Left => 0,
        Edge::Bottom => 1,
        Edge::Right => 2,
        Edge::Top => 3,
    };
    r[slot] = r[slot]
        .checked_add(delta)
        .ok_or_else(|| EditError::new(ErrorCode::CoordRange, "stretch overflows"))?;
    check_rect(r, "stretched")?;
    Ok(r)
}

fn stretch_edge(
    out: &mut BatchOutcome,
    cell: &str,
    uid: &str,
    edge: Edge,
    delta: i64,
) -> EditResult<()> {
    let c = cell_mut(out, cell)?;
    if let Ok(i) = c.shape_index(uid) {
        let s = &mut c.shapes[i];
        if s.locked {
            return Err(locked(uid));
        }
        match &mut s.geom {
            Geometry::Rect { x0, y0, x1, y1 } => {
                let r = stretch_rect([*x0, *y0, *x1, *y1], edge, delta)?;
                *x0 = r[0];
                *y0 = r[1];
                *x1 = r[2];
                *y1 = r[3];
            }
            Geometry::Polygon { pts } => {
                let axis = usize::from(matches!(edge, Edge::Bottom | Edge::Top));
                let take_min = matches!(edge, Edge::Left | Edge::Bottom);
                let coords: BTreeSet<i64> = pts.iter().map(|p| p[axis]).collect();
                let (Some(&lo), Some(&hi)) = (coords.first(), coords.last()) else {
                    return Err(EditError::new(ErrorCode::InvalidGeometry, "empty polygon"));
                };
                let target = if take_min { lo } else { hi };
                let moved = target
                    .checked_add(delta)
                    .ok_or_else(|| EditError::new(ErrorCode::CoordRange, "stretch overflows"))?;
                let limit_ok = if take_min {
                    coords.iter().nth(1).is_none_or(|&next| moved < next)
                } else {
                    coords.iter().rev().nth(1).is_none_or(|&prev| moved > prev)
                };
                if !limit_ok {
                    return Err(EditError::new(
                        ErrorCode::InvalidGeometry,
                        format!("stretching '{uid}' by {delta} would fold the polygon"),
                    ));
                }
                for p in pts.iter_mut() {
                    if p[axis] == target {
                        p[axis] = moved;
                    }
                }
                check_geometry(&s.geom, uid)?;
            }
            Geometry::Path { .. } => {
                return Err(EditError::new(
                    ErrorCode::InvalidTarget,
                    format!("stretch_edge does not apply to path '{uid}'"),
                ));
            }
        }
        Ok(())
    } else if let Ok(i) = c.pin_index(uid) {
        c.pins[i].rect = stretch_rect(c.pins[i].rect, edge, delta)?;
        Ok(())
    } else if c.kind_of(uid).is_some() {
        Err(EditError::new(
            ErrorCode::InvalidTarget,
            format!("stretch_edge applies to rect/polygon shapes and pins only ('{uid}')"),
        ))
    } else {
        Err(uid_missing(uid, cell))
    }
}
