// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 5 exit gate 1: a multi-cell `.rlayout` (rects, polygons, all path end types, pins,
//! texts, mirrored / rotated SREFs, an AREF, and an `ImportCell` of the `RustEMS` `L_b.gds`
//! inductor) exports byte-identical GDSII across runs and save/load cycles, and reads back
//! through `rustlayout-gds` with an exact DBU XOR of zero.

mod common;

use std::fs;

use rustlayout_core::ResourceLimits;
use rustlayout_db::{LayoutDb, XorConfig, XorLimits, exact_xor};
use rustlayout_edit::{
    EditBatch, EditSession, Geometry, LayoutDoc, LayoutOp, RecordKind, sha256_tagged,
};
use rustlayout_gds::{parse_gds_bytes, parsed_layout_to_gds_bytes};

fn db_from_gds(bytes: &[u8]) -> LayoutDb {
    let parsed = parse_gds_bytes(bytes, &ResourceLimits::standard()).expect("parse exported gds");
    LayoutDb::from_parsed(parsed)
}

fn xor_by_name(
    a: &LayoutDb,
    top_a: &str,
    b: &LayoutDb,
    top_b: &str,
) -> rustlayout_db::ExactXorReport {
    let config = XorConfig {
        top_a: Some(a.cell_id(top_a).expect("top a")),
        top_b: Some(b.cell_id(top_b).expect("top b")),
        layers: None,
    };
    exact_xor(a, b, &config, &XorLimits::default()).expect("exact xor")
}

#[test]
fn showcase_exports_byte_identical_and_xor_clean() {
    let scratch = common::Scratch::new("gate1");
    let l_b = common::l_b_gds();
    let doc = common::showcase_doc(&l_b);

    // Coverage of the showcase itself.
    assert_eq!(
        doc.cells.keys().map(String::as_str).collect::<Vec<_>>(),
        ["L_b", "NMOS_UNIT", "ROUTE", "TOP"]
    );
    let top = doc.cell("TOP").expect("TOP");
    assert_eq!(top.instances.len(), 8);
    assert!(
        top.instances
            .iter()
            .any(|i| i.mirror_x && i.angle_deg == 270)
    );
    assert!(top.instances.iter().any(|i| i.array.is_some()));
    let imported = doc.cell("L_b").expect("imported L_b");
    let origin = imported.origin.as_ref().expect("import provenance");
    assert_eq!(origin.source_cell, "LB");
    assert_eq!(
        origin.gds_sha256,
        sha256_tagged(&fs::read(&l_b).expect("read L_b"))
    );
    assert_eq!(imported.shapes.len(), 12, "7 + 1 rects and 4 polygons");
    let route = doc.cell("ROUTE").expect("ROUTE");
    assert_eq!(
        route
            .shapes
            .iter()
            .filter(|s| matches!(s.geom, Geometry::Path { .. }))
            .count(),
        4
    );
    assert_eq!(
        doc.cell("NMOS_UNIT").expect("unit").kind_of("l_shape"),
        Some(RecordKind::Shape)
    );

    // 1. Export twice -> byte-identical SHA-256 (fresh compile each time, plus file export).
    let bytes_a = doc.to_gds_bytes().expect("export a");
    let bytes_b = doc.to_gds_bytes().expect("export b");
    assert_eq!(bytes_a, bytes_b);
    let path_a = scratch.path("showcase_a.gds");
    let path_b = scratch.path("showcase_b.gds");
    let sha_a = doc.export_gds(&path_a).expect("export file a");
    let sha_b = doc.export_gds(&path_b).expect("export file b");
    assert_eq!(sha_a, sha_b);
    assert_eq!(fs::read(&path_a).expect("read a"), bytes_a);
    assert_eq!(fs::read(&path_b).expect("read b"), bytes_a);
    assert_eq!(sha_a, sha256_tagged(&bytes_a));

    // 2. Save -> load -> export is still byte-identical; the .rlayout itself is a fixed point.
    let rlayout = scratch.path("showcase.rlayout");
    let rev = doc.save(&rlayout).expect("save");
    assert_eq!(rev, doc.revision_sha256().expect("rev"));
    let reloaded = LayoutDoc::load(&rlayout).expect("load");
    assert_eq!(reloaded, doc);
    assert_eq!(reloaded.revision_sha256().expect("rev"), rev);
    assert_eq!(
        reloaded.to_canonical_bytes().expect("bytes"),
        fs::read(&rlayout).expect("read")
    );
    assert_eq!(reloaded.to_gds_bytes().expect("export reloaded"), bytes_a);

    // 3. Read back through rustlayout-gds and exact-XOR against the in-memory compile.
    let readback = parse_gds_bytes(&bytes_a, &ResourceLimits::standard()).expect("readback");
    assert_eq!(readback.lib_name, "TOP");
    assert_eq!(readback.units.nanometers_per_dbu(), 1.0);
    for name in ["TOP", "NMOS_UNIT", "ROUTE", "L_b"] {
        assert!(
            readback.cell_id(name).is_some(),
            "{name} missing from readback"
        );
    }
    // Writer fixed point: re-serialising the parsed readback reproduces the same bytes.
    assert_eq!(
        parsed_layout_to_gds_bytes(&readback).expect("rewrite"),
        bytes_a
    );

    let doc_db = doc.to_layout_db().expect("doc db");
    let gds_db = LayoutDb::from_parsed(readback);
    for top in ["TOP", "NMOS_UNIT", "ROUTE", "L_b"] {
        let report = xor_by_name(&doc_db, top, &gds_db, top);
        assert!(report.identical, "{top}: {report:?}");
        assert_eq!(report.total_diff_boxes, 0, "{top}");
        assert_eq!(report.total_diff_area_dbu2, 0, "{top}");
        assert!(report.total_diff_area_fraction_dbu2.is_none(), "{top}");
        assert!(report.layers_checked > 0, "{top}");
    }

    // 4. The imported cell is geometrically identical to the original RustEMS spiral.
    let original = db_from_gds(&fs::read(&l_b).expect("read L_b"));
    let report = xor_by_name(&gds_db, "L_b", &original, "LB");
    assert!(report.identical, "import drifted: {report:?}");
    assert_eq!(report.total_diff_area_dbu2, 0);
    assert_eq!(report.layers_checked, 2);
    eprintln!(
        "gate1: rev {rev} gds {sha_a} ({} bytes, {} cells, XOR 0 on TOP/NMOS_UNIT/ROUTE/L_b)",
        bytes_a.len(),
        doc.cells.len()
    );
}

#[test]
fn xor_detects_a_one_dbu_edit() {
    let l_b = common::l_b_gds();
    let doc = common::showcase_doc(&l_b);
    let mut session = EditSession::new(doc.clone()).expect("session");
    let unit = doc.cell("NMOS_UNIT").expect("unit");
    let rect_uid = unit
        .shapes
        .iter()
        .find(|s| s.layer == 1)
        .map(|s| s.uid.clone())
        .expect("layer-1 rect");
    let base = session.revision().to_owned();
    session
        .apply_batch(EditBatch::new(
            base,
            vec![LayoutOp::StretchEdge {
                cell: "NMOS_UNIT".into(),
                uid: rect_uid,
                edge: rustlayout_edit::Edge::Right,
                delta: 1,
            }],
        ))
        .expect("stretch");
    let before = db_from_gds(&doc.to_gds_bytes().expect("before"));
    let after = db_from_gds(&session.doc().to_gds_bytes().expect("after"));
    let report = xor_by_name(&before, "TOP", &after, "TOP");
    assert!(!report.identical);
    // 1 DBU x 1000 DBU sliver, instantiated by 5 SREFs and a 3x2 AREF = 11 placements.
    assert_eq!(report.total_diff_area_dbu2, 11 * 1000);
    assert_ne!(
        sha256_tagged(&doc.to_gds_bytes().expect("before")),
        sha256_tagged(&session.doc().to_gds_bytes().expect("after"))
    );
}

#[test]
fn design_top_stays_primary_with_several_top_cells() {
    // "AAA" and "L_b" sort before "TOP" and are unplaced, so the library has three top cells.
    let mut session =
        EditSession::new(LayoutDoc::new("TOP", None, 1000).expect("doc")).expect("session");
    let l_b = common::l_b_gds();
    let base = session.revision().to_owned();
    session
        .apply_batch(EditBatch::new(
            base,
            vec![
                LayoutOp::CreateCell { name: "AAA".into() },
                LayoutOp::AddRect {
                    cell: "AAA".into(),
                    uid: None,
                    layer: 1,
                    purpose: 0,
                    rect: [0, 0, 5, 5],
                    net: None,
                },
                LayoutOp::ImportCell {
                    path: l_b.display().to_string(),
                    source_cell: None,
                    prefix: None,
                    as_name: Some("L_b".into()),
                },
                LayoutOp::AddRect {
                    cell: "TOP".into(),
                    uid: None,
                    layer: 2,
                    purpose: 0,
                    rect: [0, 0, 10, 10],
                    net: None,
                },
            ],
        ))
        .expect("batch");
    let compiled = session.doc().to_parsed_layout().expect("compile");
    let names = |l: &rustlayout_gds::ParsedLayout| -> Vec<String> {
        l.top_cells
            .iter()
            .map(|id| l.cells[id.index()].name.clone())
            .collect()
    };
    assert_eq!(names(&compiled)[0], "TOP");
    let bytes = session.doc().to_gds_bytes().expect("gds");
    let readback = parse_gds_bytes(&bytes, &ResourceLimits::standard()).expect("parse");
    assert_eq!(names(&readback), names(&compiled));
    assert_eq!(
        readback.primary_top_cell().map(|c| c.name.as_str()),
        Some("TOP")
    );
    assert_eq!(
        parsed_layout_to_gds_bytes(&readback).expect("rewrite"),
        bytes
    );
}
