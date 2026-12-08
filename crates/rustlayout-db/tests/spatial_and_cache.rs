//! Phase 2 spatial recall, hierarchical picking, and `.rlay` zero-copy cache tests.

use std::collections::BTreeSet;
use std::path::PathBuf;

use rustlayout_core::{Affine2D, LayerKey, PointI64, RectI64, ResourceLimits};
use rustlayout_db::{
    DrawItem, LayoutDb, PickShapeKind, QueryBudget, QueryConfig, pick_point, query_viewport_collect,
};
use rustlayout_gds::CellId;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// Brute-force hierarchical enumerator producing the exact set of overlapping world-space
/// `(LayerKey, RectI64)` rectangles for ground-truth spatial recall validation.
fn brute_force_rects(
    db: &LayoutDb,
    cell_id: CellId,
    tf: Affine2D,
    viewport: RectI64,
    out: &mut BTreeSet<(LayerKey, RectI64)>,
) {
    let cell = &db.cells[cell_id.index()];
    for bucket in &cell.layers {
        for &r in db.bucket_rects(bucket) {
            let wb = tf.transform_rect_i64(r.to_i64());
            if wb.intersects(viewport) {
                out.insert((bucket.layer, wb));
            }
        }
    }
    for sref in &cell.srefs {
        brute_force_rects(db, sref.target, tf.compose(sref.transform), viewport, out);
    }
    for aref in &cell.arefs {
        for r in 0..aref.rows {
            for c in 0..aref.cols {
                let ctf = tf.compose(aref.instance_transform(c, r));
                brute_force_rects(db, aref.target, ctf, viewport, out);
            }
        }
    }
}

#[test]
fn bvh_and_aref_clamping_achieve_100_percent_recall_against_brute_force() {
    let canon = workspace_root().join("fixtures/canonical");
    let limits = ResourceLimits::standard();
    let fixtures = [
        "01_rects_and_boxes.gds",
        "04_hierarchy_d4_sref.gds",
        "05_aref_transforms.gds",
    ];

    let mut rng = 0x1234_5678_9ABC_DEF0u64;
    let mut next_u64 = || {
        rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    for name in fixtures {
        let db = LayoutDb::open(&canon.join(name), &limits).expect("open fixture");
        let top = db.primary_top_cell().expect("top");
        let full = top.bbox;
        let w = full.width().max(100) as u64;
        let h = full.height().max(100) as u64;

        for trial in 0..40 {
            let x0 = full.min_x + (next_u64() % w) as i64;
            let y0 = full.min_y + (next_u64() % h) as i64;
            let qw = 100 + (next_u64() % (w / 3 + 1)) as i64;
            let qh = 100 + (next_u64() % (h / 3 + 1)) as i64;
            let vp = RectI64::new(x0, y0, x0 + qw, y0 + qh);

            let mut expected = BTreeSet::new();
            brute_force_rects(&db, top.id, Affine2D::IDENTITY, vp, &mut expected);

            let cfg = QueryConfig {
                root_cell: top.id,
                viewport: vp,
                dbu_per_pixel: 0.0,
                lod_threshold_px: 0.0,
                max_depth: usize::MAX,
                visible_layers: None,
                budget: QueryBudget::default(),
            };
            let (items, _) = query_viewport_collect(&db, &cfg);
            let mut got = BTreeSet::new();
            for item in items {
                if let DrawItem::RectSlice {
                    layer,
                    rect_start,
                    rect_len,
                    transform,
                    ..
                } = item
                {
                    let slice =
                        &db.rects.as_slice()[rect_start as usize..(rect_start + rect_len) as usize];
                    for &r in slice {
                        let wb = transform.transform_rect_i64(r.to_i64());
                        if wb.intersects(vp) {
                            got.insert((layer, wb));
                        }
                    }
                }
            }
            assert_eq!(
                got, expected,
                "recall mismatch on {name} trial {trial} vp={vp:?}"
            );
        }
    }
}

#[test]
fn hierarchical_point_picker_reports_full_aref_and_sref_paths() {
    let canon = workspace_root().join("fixtures/canonical");
    let db = LayoutDb::open(
        &canon.join("05_aref_transforms.gds"),
        &ResourceLimits::standard(),
    )
    .expect("open aref");
    let top = db.primary_top_cell().expect("top");

    // Pick inside BITCELL[12, 34] of the 64x64 SRAM bank at (10_000, 0), pitch (400, 700).
    let wx = 10_000 + 12 * 400 + 150;
    let wy = 34 * 700 + 250;
    let hits = pick_point(&db, top.id, PointI64::new(wx, wy), 0, usize::MAX, None, 16);
    assert!(!hits.is_empty(), "expected pick hit inside BITCELL[12,34]");
    assert!(
        hits.iter()
            .any(|h| h.instance_path == "TOP/BITCELL[12,34]" && h.kind == PickShapeKind::Rect),
        "expected TOP/BITCELL[12,34], got: {hits:?}"
    );
}

#[test]
fn rlay_cache_roundtrip_and_corruption_rejection() {
    let canon = workspace_root().join("fixtures/canonical");
    let db = LayoutDb::open(
        &canon.join("05_aref_transforms.gds"),
        &ResourceLimits::standard(),
    )
    .expect("open fixture");

    let tmp_path = std::env::temp_dir().join("rustlayout_test_roundtrip.rlay");
    let written = db.save_rlay(&tmp_path).expect("write rlay");
    assert!(written > 128);

    let mapped = LayoutDb::open_rlay(&tmp_path, &ResourceLimits::standard()).expect("open rlay");
    assert!(mapped.timings.from_cache);
    assert_eq!(mapped.cells.len(), db.cells.len());
    assert_eq!(mapped.rects.as_slice(), db.rects.as_slice());
    assert_eq!(mapped.bvh_nodes.as_slice(), db.bvh_nodes.as_slice());
    assert_eq!(mapped.points.as_slice(), db.points.as_slice());

    // Corrupt a byte inside the header and verify checksum catches it cleanly
    let mut raw = std::fs::read(&tmp_path).expect("read rlay");
    raw[20] ^= 0xFF;
    let corrupt_path = std::env::temp_dir().join("rustlayout_test_corrupt.rlay");
    std::fs::write(&corrupt_path, &raw).expect("write corrupt");
    assert!(LayoutDb::open_rlay(&corrupt_path, &ResourceLimits::standard()).is_err());

    let _ = std::fs::remove_file(&tmp_path);
    let _ = std::fs::remove_file(&corrupt_path);
}

#[test]
fn sref_bvh_matches_linear_scan_and_subpixel_bucket_lod() {
    use rustlayout_core::{LayoutUnits, PointI32, RectI32};

    let mut gds = Vec::new();
    {
        let mut w = rustlayout_benchgen::GdsWriter::new(&mut gds);
        w.begin_library("SREF_BVH_TEST", LayoutUnits::NANOMETER)
            .expect("begin lib");
        w.begin_structure("STDCELL").expect("begin stdcell");
        // Large metal rail (2000 x 300 nm)
        w.write_rect(8, 0, RectI32::new(0, 0, 2000, 300))
            .expect("metal rect");
        // Two tiny contacts (160 x 160 nm) spread across the 2000 nm cell width so bucket.bbox
        // spans 2000 nm while bucket.rect_max_extent == 160 nm!
        w.write_rect(6, 0, RectI32::new(100, 70, 260, 230))
            .expect("cont 1");
        w.write_rect(6, 0, RectI32::new(1740, 70, 1900, 230))
            .expect("cont 2");
        w.end_structure().expect("end stdcell");

        w.begin_structure("TOP").expect("begin top");
        // 32 x 32 = 1024 SREFs (above SREF_BVH_THRESHOLD = 256)
        for ry in 0..32 {
            for rx in 0..32 {
                w.write_sref(
                    "STDCELL",
                    PointI32::new(rx * 2500, ry * 1000),
                    (ry & 1) == 1,
                    None,
                    None,
                )
                .expect("sref");
            }
        }
        w.end_structure().expect("end top");
        w.end_library().expect("end lib");
    }

    let mut db = LayoutDb::from_gds_bytes(&gds, &ResourceLimits::standard()).expect("parse gds");
    let top_id = db.primary_top_cell().expect("top").id;
    assert!(
        !db.cells[top_id.index()].sref_bvh.is_empty(),
        "expected SREF BVH to be populated for 1024-SREF root cell"
    );
    assert_eq!(db.cells[top_id.index()].sref_order.len(), 1024);

    let full = db.cells[top_id.index()].bbox;
    let cx = (full.min_x + full.max_x) / 2;
    let cy = (full.min_y + full.max_y) / 2;
    let hw = (full.width() / 10) as i64;
    let hh = (full.height() / 10) as i64;
    let vp = RectI64::new(cx - hw, cy - hh, cx + hw, cy + hh);

    let exact_cfg = QueryConfig {
        root_cell: top_id,
        viewport: vp,
        dbu_per_pixel: 0.0,
        lod_threshold_px: 0.0,
        max_depth: usize::MAX,
        visible_layers: None,
        budget: QueryBudget::default(),
    };
    let (bvh_items, bvh_stats) = query_viewport_collect(&db, &exact_cfg);
    let bvh_picks = pick_point(
        &db,
        top_id,
        PointI64::new(cx, cy),
        400,
        usize::MAX,
        None,
        16,
    );

    // Sub-pixel bucket LOD test: at dbu_per_pixel=400, lod_threshold_px=0.65 (lod_dbu=260 nm),
    // the 160 nm contact bucket (layer 6/0) must collapse to LodQuad while the 2000 nm metal
    // bucket (layer 8/0) remains exact RectSlice!
    let lod_cfg = QueryConfig {
        root_cell: top_id,
        viewport: vp,
        dbu_per_pixel: 400.0,
        lod_threshold_px: 0.65,
        max_depth: usize::MAX,
        visible_layers: None,
        budget: QueryBudget::default(),
    };
    let (lod_items, _) = query_viewport_collect(&db, &lod_cfg);
    assert!(
        lod_items.iter().any(
            |it| matches!(it, DrawItem::LodQuad { layer, .. } if *layer == LayerKey::new(6, 0))
        ),
        "sub-pixel contact bucket must collapse to LodQuad"
    );
    assert!(
        lod_items.iter().any(
            |it| matches!(it, DrawItem::RectSlice { layer, .. } if *layer == LayerKey::new(8, 0))
        ),
        "macro metal bucket must stay exact RectSlice"
    );

    // Disable SREF BVH and verify exact parity against linear scan for both viewport query & pick
    db.cells[top_id.index()].sref_bvh.clear();
    let (lin_items, lin_stats) = query_viewport_collect(&db, &exact_cfg);
    let lin_picks = pick_point(
        &db,
        top_id,
        PointI64::new(cx, cy),
        400,
        usize::MAX,
        None,
        16,
    );

    assert_eq!(bvh_stats.srefs_visited, lin_stats.srefs_visited);
    assert_eq!(bvh_stats.rects_referenced, lin_stats.rects_referenced);
    assert_eq!(bvh_items.len(), lin_items.len());
    assert_eq!(bvh_picks.len(), lin_picks.len());
}
