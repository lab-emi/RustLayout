//! Integration tests for GDSII parser parity, hostile safety, and 600-case fuzzing.

use std::path::PathBuf;

use rustlayout_core::{LayerKey, LayoutError, RectI64, ResourceLimits};
use rustlayout_gds::{parse_gds_bytes, parse_gds_file};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn canonical_fixtures_match_klayout_exact_dbu_and_counts() {
    let root = workspace_root();
    let canon = root.join("fixtures/canonical");
    let limits = ResourceLimits::standard();

    // 01: rects and boxes
    let l1 = parse_gds_file(&canon.join("01_rects_and_boxes.gds"), &limits).expect("parse 01");
    assert_eq!(l1.cells.len(), 1);
    assert_eq!(
        l1.primary_top_cell().expect("top").bbox,
        RectI64::new(-3000, -1500, 4000, 3000)
    );
    assert_eq!(l1.cells[0].layers[&LayerKey::new(1, 0)].rects.len(), 2);
    assert_eq!(l1.cells[0].layers[&LayerKey::new(3, 0)].rects.len(), 1);
    assert_eq!(l1.cells[0].layers[&LayerKey::new(4, 0)].rects.len(), 12);

    // 02: polygons and keyholes
    let l2 =
        parse_gds_file(&canon.join("02_polygons_and_keyholes.gds"), &limits).expect("parse 02");
    assert_eq!(
        l2.primary_top_cell().expect("top").bbox,
        RectI64::new(0, 0, 5500, 5400)
    );
    for layer in [1, 2, 3, 5] {
        assert_eq!(l2.cells[0].layers[&LayerKey::new(layer, 0)].polys.len(), 1);
    }

    // 03: paths all types
    let l3 = parse_gds_file(&canon.join("03_paths_all_types.gds"), &limits).expect("parse 03");
    assert_eq!(
        l3.primary_top_cell().expect("top").bbox,
        RectI64::new(-150, -200, 6450, 2650)
    );
    for layer in [1, 2, 3, 5] {
        assert_eq!(l3.cells[0].layers[&LayerKey::new(layer, 0)].paths.len(), 1);
    }

    // 04: hierarchy D4 SREF + MAG/ANGLE
    let l4 = parse_gds_file(&canon.join("04_hierarchy_d4_sref.gds"), &limits).expect("parse 04");
    assert_eq!(l4.cells.len(), 3);
    assert_eq!(
        l4.primary_top_cell().expect("top").bbox,
        RectI64::new(-750, -2800, 8500, 4000)
    );
    let sref_total: usize = l4.cells.iter().map(|c| c.srefs.len()).sum();
    assert_eq!(sref_total, 12);

    // 05: AREF transforms
    let l5 = parse_gds_file(&canon.join("05_aref_transforms.gds"), &limits).expect("parse 05");
    assert_eq!(l5.cells.len(), 2);
    assert_eq!(
        l5.primary_top_cell().expect("top").bbox,
        RectI64::new(0, -3200, 35500, 44700)
    );
    let aref_total: usize = l5.cells.iter().map(|c| c.arefs.len()).sum();
    assert_eq!(aref_total, 4);

    // 06: text and extreme coordinates
    let l6 =
        parse_gds_file(&canon.join("06_text_and_extreme_coords.gds"), &limits).expect("parse 06");
    assert_eq!(
        l6.primary_top_cell().expect("top").bbox,
        RectI64::new(-500_000_000, -500_000_000, 100_000_100, 100_000_100)
    );
    assert_eq!(l6.cells[0].layers[&LayerKey::new(68, 16)].texts.len(), 2);

    // 07: props, datatypes, node, empty cell
    let l7 = parse_gds_file(&canon.join("07_props_and_datatypes.gds"), &limits).expect("parse 07");
    assert_eq!(l7.cells.len(), 3);
    let top_id = l7.cell_id("TOP").expect("TOP");
    assert_eq!(l7.cells[top_id.index()].bbox, RectI64::new(0, 0, 1000, 500));
    assert_eq!(
        l7.cells[top_id.index()].layers[&LayerKey::new(68, 20)].total_shapes(),
        1
    );
    assert_eq!(
        l7.cells[top_id.index()].layers[&LayerKey::new(68, 20)]
            .properties
            .len(),
        2
    );
}

#[test]
fn hostile_fixtures_return_typed_errors_and_never_expand_extreme_aref() {
    let root = workspace_root();
    let hostile = root.join("fixtures/hostile");
    let limits = ResourceLimits::strict_hostile();

    let must_err = [
        "01_zero_bytes.gds",
        "02_truncated_header.gds",
        "03_record_len_lt4.gds",
        "04_odd_record_len.gds",
        "05_truncated_mid_xy.gds",
        "09_unclosed_structure.gds",
    ];
    for name in must_err {
        let res = parse_gds_file(&hostile.join(name), &limits);
        assert!(res.is_err(), "expected error on hostile fixture {name}");
    }

    for cyc in ["06_cyclic_sref_ab.gds", "07_self_cyclic_sref.gds"] {
        let err = parse_gds_file(&hostile.join(cyc), &limits).expect_err("must detect cycle");
        assert!(
            matches!(err, LayoutError::CyclicHierarchy { .. }),
            "expected CyclicHierarchy for {cyc}, got {err:?}"
        );
    }

    // 32767 x 32767 AREF (1.07 billion virtual instances) must parse instantaneously with tiny RAM!
    let extreme = parse_gds_file(&hostile.join("08_extreme_aref_32767.gds"), &limits)
        .expect("extreme AREF is valid unexpanded");
    assert!(extreme.estimated_memory_bytes() < 64 * 1024);
    assert_eq!(
        extreme.primary_top_cell().expect("top").bbox,
        RectI64::new(0, 0, 32_766 * 20 + 10, 32_766 * 20 + 10)
    );
}

#[test]
fn fuzz_600_mutated_inputs_produce_zero_panics() {
    let root = workspace_root();
    let seeds = [
        std::fs::read(root.join("fixtures/canonical/01_rects_and_boxes.gds")).expect("seed1"),
        std::fs::read(root.join("fixtures/canonical/04_hierarchy_d4_sref.gds")).expect("seed4"),
        std::fs::read(root.join("fixtures/canonical/05_aref_transforms.gds")).expect("seed5"),
    ];
    let limits = ResourceLimits::strict_hostile();
    let mut state: u64 = 0xDEAD_BEEF_CAFE_1234;
    let mut next_u64 = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    for case in 0..600 {
        let mut buf = seeds[case % seeds.len()].clone();
        let mode = case % 5;
        match mode {
            0 => {
                // Random truncation
                let new_len = (next_u64() as usize) % (buf.len() + 1);
                buf.truncate(new_len);
            }
            1 => {
                // Random bit flips
                let flips = 1 + (next_u64() as usize % 8);
                for _ in 0..flips {
                    if !buf.is_empty() {
                        let idx = (next_u64() as usize) % buf.len();
                        buf[idx] ^= 1u8 << (next_u64() % 8);
                    }
                }
            }
            2 => {
                // Corrupt random bytes
                for _ in 0..4 {
                    if !buf.is_empty() {
                        let idx = (next_u64() as usize) % buf.len();
                        buf[idx] = next_u64() as u8;
                    }
                }
            }
            3 => {
                // Completely random garbage bytes
                let len = (next_u64() as usize) % 512;
                buf.resize(len, 0);
                for b in &mut buf {
                    *b = next_u64() as u8;
                }
            }
            _ => {
                // Duplicate random slice
                if buf.len() > 16 {
                    let cut = (next_u64() as usize) % buf.len();
                    let tail = buf[cut..].to_vec();
                    buf.extend_from_slice(&tail);
                }
            }
        }
        // Must never panic; Ok or Err are both acceptable depending on mutation validity.
        let _ = parse_gds_bytes(&buf, &limits);
    }
}

#[test]
fn gzip_gds_roundtrip_and_hostile_oasis_fuzz_zero_panics() {
    use std::io::Write;

    let root = workspace_root();
    let raw =
        std::fs::read(root.join("fixtures/canonical/04_hierarchy_d4_sref.gds")).expect("read");
    let limits = ResourceLimits::standard();
    let expected = parse_gds_bytes(&raw, &limits).expect("parse raw");

    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&raw).expect("gz write");
    let gz_bytes = enc.finish().expect("gz finish");

    let from_gz = parse_gds_bytes(&gz_bytes, &limits).expect("parse .gds.gz");
    assert_eq!(expected.cells.len(), from_gz.cells.len());
    assert_eq!(
        expected.primary_top_cell().expect("top").bbox,
        from_gz.primary_top_cell().expect("top").bbox
    );

    // Hostile/mutated OASIS streams must return typed errors with zero panics!
    let strict = ResourceLimits::strict_hostile();
    let mut seed: u64 = 0x1234_5678_9ABC_DEF0;
    for i in 0..200 {
        let mut buf = b"%SEMI-OASIS\r\n".to_vec();
        let extra = (i % 64) + 1;
        for _ in 0..extra {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            buf.push((seed >> 32) as u8);
        }
        let _ = parse_gds_bytes(&buf, &strict);
    }
}
