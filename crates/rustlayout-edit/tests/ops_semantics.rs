// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Transaction semantics of `rustlayout.edit.v1`: optimistic locking, all-or-nothing batches,
//! deterministic uids, geometry transforms, locks, hierarchy cycles, and import guards.

mod common;

use rustlayout_edit::{
    ApplyContext, EDIT_SCHEMA, Edge, EditBatch, EditSession, ErrorCode, Geometry, LayoutDoc,
    LayoutOp, MirrorAxis, derive_uid,
};

fn s(v: &str) -> String {
    v.to_owned()
}

fn rect_op(cell: &str, uid: Option<&str>, r: [i64; 4]) -> LayoutOp {
    LayoutOp::AddRect {
        cell: s(cell),
        uid: uid.map(s),
        layer: 1,
        purpose: 0,
        rect: r,
        net: None,
    }
}

fn session() -> EditSession {
    EditSession::new(LayoutDoc::new("TOP", None, 1000).expect("doc")).expect("session")
}

fn rect_of(session: &EditSession, cell: &str, uid: &str) -> [i64; 4] {
    match &session
        .doc()
        .cell(cell)
        .expect("cell")
        .shape(uid)
        .expect("shape")
        .geom
    {
        Geometry::Rect { x0, y0, x1, y1 } => [*x0, *y0, *x1, *y1],
        g => panic!("not a rect: {g:?}"),
    }
}

#[test]
fn stale_base_rev_is_rejected_without_change() {
    let mut sess = session();
    let rev0 = sess.revision().to_owned();
    sess.apply_op(rect_op("TOP", Some("a"), [0, 0, 10, 10]))
        .expect("add");
    let rev1 = sess.revision().to_owned();
    let err = sess
        .apply_batch(EditBatch::new(
            rev0,
            vec![rect_op("TOP", Some("b"), [0, 0, 5, 5])],
        ))
        .expect_err("stale");
    assert_eq!(err.code, ErrorCode::RevMismatch);
    assert_eq!(err.code.as_str(), "RLAYOUT_REV_MISMATCH");
    assert_eq!(err.op_index, None);
    assert_eq!(sess.revision(), rev1);
    assert_eq!(sess.undo_depth(), 1);
}

#[test]
fn failing_op_three_rolls_back_the_whole_batch() {
    let mut sess = session();
    sess.apply_op(rect_op("TOP", Some("keep"), [0, 0, 10, 10]))
        .expect("seed");
    let rev = sess.revision().to_owned();
    let bytes = sess.doc().to_canonical_bytes().expect("bytes");
    let batch = EditBatch::new(
        rev.clone(),
        vec![
            LayoutOp::CreateCell { name: s("SUB") },
            rect_op("SUB", None, [0, 0, 100, 100]),
            LayoutOp::Move {
                cell: s("TOP"),
                uids: vec![s("keep")],
                dx: 7,
                dy: 0,
            },
            // Op #3: the uid already exists.
            rect_op("TOP", Some("keep"), [1, 1, 2, 2]),
            rect_op("TOP", None, [5, 5, 6, 6]),
        ],
    );
    let err = sess.dry_run(&batch).expect_err("dry run sees the failure");
    assert_eq!((err.code, err.op_index), (ErrorCode::UidConflict, Some(3)));
    let err = sess.apply_batch(batch).expect_err("op 3 fails");
    assert_eq!((err.code, err.op_index), (ErrorCode::UidConflict, Some(3)));
    assert_eq!(sess.revision(), rev);
    assert_eq!(sess.doc().to_canonical_bytes().expect("bytes"), bytes);
    assert!(sess.doc().cell("SUB").is_none());
    assert_eq!(rect_of(&sess, "TOP", "keep"), [0, 0, 10, 10]);
    assert_eq!(sess.undo_depth(), 1);
}

#[test]
fn derived_uids_are_deterministic_and_reported() {
    let mut a = session();
    let mut b = session();
    let base = a.revision().to_owned();
    let ops = vec![
        rect_op("TOP", None, [0, 0, 10, 10]),
        rect_op("TOP", None, [20, 0, 30, 10]),
    ];
    let ra = a
        .apply_batch(EditBatch::new(base.clone(), ops.clone()))
        .expect("a");
    let rb = b.apply_batch(EditBatch::new(base.clone(), ops)).expect("b");
    assert_eq!(ra.revision, rb.revision);
    let uids: Vec<_> = ra.created.iter().map(|c| c.uid.clone()).collect();
    assert_eq!(
        uids,
        [
            derive_uid(&base, 0, "add_rect"),
            derive_uid(&base, 1, "add_rect")
        ]
    );
    assert_eq!(uids[0].len(), 16);
    assert!(uids[0].bytes().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn transforms_are_exact_and_reversible() {
    let mut sess = session();
    sess.apply_op(rect_op("TOP", Some("r"), [0, 0, 40, 10]))
        .expect("add");
    let rev0 = sess.revision().to_owned();
    sess.apply_op(LayoutOp::Rotate {
        cell: s("TOP"),
        uids: vec![s("r")],
        angle_deg: 90,
        center: [0, 0],
    })
    .expect("rotate");
    assert_eq!(rect_of(&sess, "TOP", "r"), [-10, 0, 0, 40]);
    sess.apply_op(LayoutOp::Mirror {
        cell: s("TOP"),
        uids: vec![s("r")],
        axis: MirrorAxis::Y,
        about: 100,
    })
    .expect("mirror");
    assert_eq!(rect_of(&sess, "TOP", "r"), [200, 0, 210, 40]);
    sess.apply_op(LayoutOp::StretchEdge {
        cell: s("TOP"),
        uid: s("r"),
        edge: Edge::Top,
        delta: 5,
    })
    .expect("stretch");
    assert_eq!(rect_of(&sess, "TOP", "r"), [200, 0, 210, 45]);
    let err = sess
        .apply_op(LayoutOp::StretchEdge {
            cell: s("TOP"),
            uid: s("r"),
            edge: Edge::Left,
            delta: 10,
        })
        .expect_err("collapse");
    assert_eq!(err.code, ErrorCode::InvalidGeometry);
    for _ in 0..3 {
        assert!(sess.undo());
    }
    assert_eq!(sess.revision(), rev0);
}

#[test]
fn locks_cycles_and_unknown_targets_are_rejected() {
    let mut sess = session();
    let base = sess.revision().to_owned();
    sess.apply_batch(EditBatch::new(
        base,
        vec![
            LayoutOp::CreateCell { name: s("A") },
            rect_op("TOP", Some("r"), [0, 0, 10, 10]),
            LayoutOp::PlaceInstance {
                cell: s("TOP"),
                uid: Some(s("ia")),
                name: None,
                master: s("A"),
                origin: [0, 0],
                mirror_x: false,
                angle_deg: 0,
                schem_uid: None,
                pcell: None,
                array: None,
                conns: Default::default(),
            },
            LayoutOp::SetLock {
                cell: s("TOP"),
                uids: vec![s("r")],
                locked: true,
            },
        ],
    ))
    .expect("setup");
    assert_eq!(
        sess.doc()
            .cell("TOP")
            .expect("top")
            .instance("ia")
            .expect("ia")
            .name,
        "I_ia"
    );
    let cases = [
        (
            LayoutOp::Move {
                cell: s("TOP"),
                uids: vec![s("r")],
                dx: 1,
                dy: 1,
            },
            ErrorCode::Locked,
        ),
        (
            LayoutOp::Delete {
                cell: s("TOP"),
                uids: vec![s("r")],
            },
            ErrorCode::Locked,
        ),
        (
            LayoutOp::PlaceInstance {
                cell: s("A"),
                uid: None,
                name: None,
                master: s("TOP"),
                origin: [0, 0],
                mirror_x: false,
                angle_deg: 0,
                schem_uid: None,
                pcell: None,
                array: None,
                conns: Default::default(),
            },
            ErrorCode::HierarchyCycle,
        ),
        (
            LayoutOp::Move {
                cell: s("TOP"),
                uids: vec![s("nope")],
                dx: 1,
                dy: 1,
            },
            ErrorCode::UidNotFound,
        ),
        (
            rect_op("MISSING", None, [0, 0, 1, 1]),
            ErrorCode::CellNotFound,
        ),
        (
            rect_op("TOP", None, [0, 0, 0, 10]),
            ErrorCode::InvalidGeometry,
        ),
        (
            rect_op("TOP", None, [0, 0, 10, 3_000_000_000]),
            ErrorCode::CoordRange,
        ),
        (LayoutOp::CreateCell { name: s("A") }, ErrorCode::CellExists),
    ];
    for (op, code) in cases {
        let rev = sess.revision().to_owned();
        let name = op.name();
        let err = sess.apply_op(op).expect_err(name);
        assert_eq!(err.code, code, "{name}: {err}");
        assert_eq!(sess.revision(), rev);
    }
    sess.apply_op(LayoutOp::SetLock {
        cell: s("TOP"),
        uids: vec![s("r")],
        locked: false,
    })
    .expect("unlock");
    sess.apply_op(LayoutOp::Delete {
        cell: s("TOP"),
        uids: vec![s("r")],
    })
    .expect("delete after unlock");
}

#[test]
fn import_guards_dbu_and_name_collisions() {
    let l_b = common::l_b_gds();
    let import = |as_name: &str| LayoutOp::ImportCell {
        path: l_b.display().to_string(),
        source_cell: None,
        prefix: None,
        as_name: Some(s(as_name)),
    };
    let mut sess = session();
    sess.apply_op(import("L_b")).expect("import");
    let err = sess.apply_op(import("L_b")).expect_err("duplicate");
    assert_eq!(err.code, ErrorCode::CellExists);

    let mut coarse =
        EditSession::new(LayoutDoc::new("TOP", None, 2000).expect("doc")).expect("session");
    let err = coarse.apply_op(import("L_b")).expect_err("dbu mismatch");
    assert_eq!(err.code, ErrorCode::DbuMismatch);

    // Relative import paths resolve against the session's base directory.
    let mut rel = session();
    rel.set_context(ApplyContext {
        base_dir: l_b.parent().map(std::path::Path::to_path_buf),
        ..ApplyContext::default()
    });
    rel.apply_op(LayoutOp::ImportCell {
        path: l_b
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned(),
        source_cell: Some(s("LB")),
        prefix: Some(s("ems_")),
        as_name: None,
    })
    .expect("relative import");
    assert!(rel.doc().cell("ems_LB").is_some());
}

#[test]
fn batch_json_and_rlayout_text_are_canonical() {
    let scratch = common::Scratch::new("canon");
    let doc = common::showcase_doc(&common::l_b_gds());
    let path = scratch.path("d.rlayout");
    let rev = doc.save(&path).expect("save");
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(text.starts_with("{\n"));
    assert!(text.ends_with("}\n"));
    assert!(text.contains("\"schema\": \"rustlayout.design.v1\""));
    assert!(rev.starts_with("sha256:") && rev.len() == 7 + 64);
    // Re-ordering keys / whitespace in the input does not change the revision.
    let value: serde_json::Value = serde_json::from_str(&text).expect("json");
    let compact = serde_json::to_vec(&value).expect("compact");
    let reparsed = LayoutDoc::from_json_slice(&compact).expect("parse compact");
    assert_eq!(reparsed.revision_sha256().expect("rev"), rev);

    let batch = EditBatch::new(rev, vec![rect_op("TOP", None, [0, 0, 1, 1])]);
    let bytes = batch.to_canonical_bytes().expect("batch json");
    let back = EditBatch::from_json_slice(&bytes).expect("parse batch");
    assert_eq!(back, batch);
    assert_eq!(back.schema, EDIT_SCHEMA);
    let bare = serde_json::to_vec(&batch.ops).expect("ops");
    let bare = EditBatch::from_json_slice(&bare).expect("bare op array");
    assert!(bare.base_rev.is_empty());
    assert_eq!(bare.ops, batch.ops);
    let err =
        EditBatch::from_json_slice(br#"{"schema":"rustlayout.edit.v1","ops":[{"op":"warp"}]}"#)
            .expect_err("unknown op");
    assert_eq!(err.code, ErrorCode::Parse);
}
