use std::fs;
use std::path::Path;
use std::process::Command;

use rayon::ThreadPoolBuilder;
use rustlayout_benchgen::writer::GdsWriter;
use rustlayout_core::{Affine2D, LayerKey, LayoutUnits, PointI32, RectI32, ResourceLimits};
use rustlayout_db::{ExactXorReport, LayoutDb, XorConfig, XorError, XorLimits, exact_xor};
use serde::Serialize;

const METAL: LayerKey = LayerKey::new(68, 20);
const BOX: [i32; 4] = [10, 10, 20, 20];
type Writer = GdsWriter<Vec<u8>>;

fn gds(write: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = GdsWriter::new(Vec::new());
    w.begin_library("EXACT_XOR_TEST", LayoutUnits::NANOMETER)
        .unwrap();
    write(&mut w);
    w.end_library().unwrap();
    w.into_inner().unwrap()
}

fn cell(w: &mut Writer, name: &str, write: impl FnOnce(&mut Writer)) {
    w.begin_structure(name).unwrap();
    write(w);
    w.end_structure().unwrap();
}

fn rect(w: &mut Writer, layer: LayerKey, [x0, y0, x1, y1]: [i32; 4]) {
    w.write_rect(layer.layer, layer.datatype, RectI32::new(x0, y0, x1, y1))
        .unwrap();
}

fn boxes(rects: &[[i32; 4]]) -> Vec<u8> {
    gds(|w| cell(w, "TOP", |w| rects.iter().for_each(|&r| rect(w, METAL, r))))
}

fn polygon(w: &mut Writer, vertices: &[[i32; 2]]) {
    let points: Vec<_> = vertices.iter().map(|&[x, y]| PointI32::new(x, y)).collect();
    w.write_boundary(METAL.layer, METAL.datatype, &points, &[])
        .unwrap();
}

fn db(bytes: &[u8]) -> LayoutDb {
    LayoutDb::from_gds_bytes(bytes, &ResourceLimits::standard()).unwrap()
}

fn compare(a: &[u8], b: &[u8]) -> ExactXorReport {
    exact_xor(&db(a), &db(b), &XorConfig::default(), &XorLimits::default()).unwrap()
}

#[derive(Debug, Clone, Copy, Serialize)]
struct Expected {
    layer: LayerKey,
    twice_area: u128,
    bbox: [i64; 4],
    pieces: usize,
}

impl Expected {
    fn new(twice_area: u128, bbox: [i64; 4], pieces: usize) -> Self {
        Self {
            layer: METAL,
            twice_area,
            bbox,
            pieces,
        }
    }
}

struct Mutant {
    name: &'static str,
    a: Vec<u8>,
    b: Vec<u8>,
    expected: Vec<Expected>,
}

impl Mutant {
    fn single(name: &'static str, a: Vec<u8>, b: Vec<u8>, expected: Expected) -> Self {
        Self {
            name,
            a,
            b,
            expected: vec![expected],
        }
    }
}

fn plants() -> Vec<Mutant> {
    let mut cases = Vec::new();
    for (name, edge, shift, bbox) in [
        ("left out", 0, -1, [9, 10, 10, 20]),
        ("left in", 0, 1, [10, 10, 11, 20]),
        ("bottom out", 1, -1, [10, 9, 20, 10]),
        ("bottom in", 1, 1, [10, 10, 20, 11]),
        ("right in", 2, -1, [19, 10, 20, 20]),
        ("right out", 2, 1, [20, 10, 21, 20]),
        ("top in", 3, -1, [10, 19, 20, 20]),
        ("top out", 3, 1, [10, 20, 20, 21]),
    ] {
        let mut shifted = BOX;
        shifted[edge] += shift;
        cases.push(Mutant::single(
            name,
            boxes(&[BOX]),
            boxes(&[shifted]),
            Expected::new(20, bbox, 1),
        ));
    }
    let ring = [
        [10, 10, 20, 13],
        [10, 14, 20, 20],
        [10, 13, 12, 14],
        [13, 13, 20, 14],
    ];
    let mut filled = ring.to_vec();
    filled.push([12, 13, 13, 14]);
    cases.extend([
        Mutant::single(
            "unit box inside a hole",
            boxes(&ring),
            boxes(&filled),
            Expected::new(2, [12, 13, 13, 14], 1),
        ),
        Mutant::single(
            "unit box outside",
            boxes(&[BOX]),
            boxes(&[BOX, [22, 16, 23, 17]]),
            Expected::new(2, [22, 16, 23, 17], 1),
        ),
        Mutant::single(
            "unit box touches edge",
            boxes(&[BOX]),
            boxes(&[BOX, [20, 12, 21, 13]]),
            Expected::new(2, [20, 12, 21, 13], 1),
        ),
        Mutant::single(
            "unit cutout",
            boxes(&[BOX]),
            boxes(&ring),
            Expected::new(2, [12, 13, 13, 14], 1),
        ),
        Mutant::single(
            "deep SREF translation",
            deep_reference(0),
            deep_reference(1),
            Expected::new(4, [80, 120, 83, 121], 2),
        ),
        Mutant::single(
            "rotated SREF",
            reference(false, Some(90.0), 20, 30),
            reference(false, Some(90.0), 20, 31),
            Expected::new(12, [17, 30, 20, 33], 2),
        ),
        Mutant::single(
            "mirrored SREF",
            reference(true, None, 20, 30),
            reference(true, None, 19, 30),
            Expected::new(12, [19, 27, 22, 30], 2),
        ),
        Mutant::single(
            "second AREF element",
            array(8),
            array(10),
            Expected::new(8, [14, 0, 17, 2], 2),
        ),
    ]);
    for (name, layer) in [
        ("datatype", LayerKey::new(68, 21)),
        ("layer", LayerKey::new(69, 20)),
    ] {
        let expected = Expected::new(200, [10, 10, 20, 20], 1);
        cases.push(Mutant {
            name,
            a: boxes(&[BOX]),
            b: gds(|w| cell(w, "TOP", |w| rect(w, layer, BOX))),
            expected: vec![expected, Expected { layer, ..expected }],
        });
    }
    cases.extend([
        Mutant::single(
            "L-shaped notch",
            gds(|w| {
                cell(w, "TOP", |w| {
                    polygon(w, &[[0, 0], [6, 0], [6, 2], [2, 2], [2, 6], [0, 6]])
                })
            }),
            gds(|w| {
                cell(w, "TOP", |w| {
                    polygon(
                        w,
                        &[
                            [0, 0],
                            [6, 0],
                            [6, 1],
                            [5, 1],
                            [5, 2],
                            [2, 2],
                            [2, 6],
                            [0, 6],
                        ],
                    )
                })
            }),
            Expected::new(2, [5, 1, 6, 2], 1),
        ),
        Mutant::single(
            "one-DBU diagonal sliver",
            gds(|w| cell(w, "TOP", |w| polygon(w, &[[0, 0], [10, 0], [0, 3]]))),
            gds(|w| cell(w, "TOP", |w| polygon(w, &[[0, 0], [11, 0], [0, 3]]))),
            Expected::new(3, [0, 0, 11, 3], 1),
        ),
    ]);
    cases
}

fn deep_reference(shift: i32) -> Vec<u8> {
    gds(|w| {
        cell(w, "C0", |w| rect(w, METAL, [0, 0, 2, 1]));
        for depth in 1..=40 {
            cell(w, &format!("C{depth}"), |w| {
                let x = if depth == 1 { 2 + shift } else { 2 };
                w.write_sref(
                    &format!("C{}", depth - 1),
                    PointI32::new(x, 3),
                    false,
                    None,
                    None,
                )
                .unwrap();
            });
        }
    })
}

fn reference(mirror: bool, rotation: Option<f64>, x: i32, y: i32) -> Vec<u8> {
    gds(|w| {
        cell(w, "SHAPE", |w| rect(w, METAL, [0, 0, 2, 3]));
        cell(w, "TOP", |w| {
            w.write_sref("SHAPE", PointI32::new(x, y), mirror, None, rotation)
                .unwrap();
        });
    })
}

fn array(span: i32) -> Vec<u8> {
    gds(|w| {
        cell(w, "SHAPE", |w| rect(w, METAL, [0, 0, 2, 2]));
        cell(w, "TOP", |w| {
            w.write_aref(
                "SHAPE",
                2,
                1,
                PointI32::new(10, 0),
                PointI32::new(10 + span, 0),
                PointI32::new(10, 0),
                false,
                None,
                None,
            )
            .unwrap();
        });
    })
}

#[test]
fn detects_all_twenty_planted_gds_defects() {
    let cases = plants();
    assert_eq!(cases.len(), 20);
    for Mutant {
        name,
        a,
        b,
        expected,
    } in cases
    {
        let report = compare(&a, &b);
        assert!(!report.identical, "{name}");
        assert!(!report.truncated, "{name}");
        assert_eq!(report.diff_layers.len(), expected.len(), "{name}");
        let mut twice_total = 0;
        let mut total_boxes = 0;
        for Expected {
            layer,
            twice_area,
            bbox,
            pieces,
        } in expected
        {
            let got = &report.diff_layers[&layer.to_string()];
            assert_eq!(got.bbox_dbu, bbox, "{name}");
            assert_eq!(got.diff_area_dbu2, twice_area / 2, "{name}");
            assert_eq!(got.diff_boxes, pieces, "{name}");
            if twice_area.is_multiple_of(2) {
                assert!(got.diff_area_fraction_dbu2.is_none(), "{name}");
            } else {
                let fraction = got.diff_area_fraction_dbu2.as_ref().unwrap();
                assert_eq!(
                    (&*fraction.numerator, &*fraction.denominator),
                    ("1", "2"),
                    "{name}"
                );
            }
            if pieces == 1 {
                let piece = report
                    .diffs
                    .iter()
                    .find(|r| (r.layer, r.datatype) == (layer.layer, layer.datatype))
                    .unwrap();
                assert_eq!(piece.bbox_dbu, bbox, "{name}");
                assert_eq!(piece.area_dbu2, got.diff_area_dbu2, "{name}");
                assert_eq!(
                    piece.area_fraction_dbu2, got.diff_area_fraction_dbu2,
                    "{name}"
                );
            }
            twice_total += twice_area;
            total_boxes += pieces;
        }
        assert_eq!(report.total_diff_area_dbu2, twice_total / 2, "{name}");
        assert_eq!(report.total_diff_boxes, total_boxes, "{name}");
        assert_eq!(report.diffs.len(), total_boxes, "{name}");
    }
}

#[test]
fn equivalent_unions_ignore_decomposition_duplicates_and_hidden_additions() {
    let whole = boxes(&[BOX]);
    let cases = [
        boxes(&[[10, 10, 15, 20], [15, 10, 20, 20]]),
        boxes(&[
            [10, 10, 18, 20],
            [12, 10, 20, 20],
            [12, 10, 20, 20],
            [12, 13, 13, 14],
        ]),
        gds(|w| {
            cell(w, "LEFT", |w| rect(w, METAL, [0, 0, 5, 10]));
            cell(w, "TOP", |w| {
                w.write_sref("LEFT", PointI32::new(10, 10), false, None, None)
                    .unwrap();
                rect(w, METAL, [15, 10, 20, 20]);
            });
        }),
        gds(|w| {
            cell(w, "TOP", |w| {
                polygon(w, &[[10, 10], [20, 10], [20, 20]]);
                polygon(w, &[[10, 10], [20, 20], [10, 20]]);
            });
        }),
    ];
    for case in cases {
        let report = compare(&whole, &case);
        assert!(report.identical);
        assert_eq!(report.total_diff_area_dbu2, 0);
        assert!(report.diffs.is_empty());
    }
    let overlap = compare(&whole, &boxes(&[BOX, [18, 12, 21, 13]]));
    assert_eq!(overlap.total_diff_area_dbu2, 1);
    assert_eq!(overlap.diffs[0].bbox_dbu, [20, 12, 21, 13]);

    let keyhole = gds(|w| {
        cell(w, "TOP", |w| {
            polygon(
                w,
                &[
                    [0, 0],
                    [8, 0],
                    [8, 8],
                    [0, 8],
                    [0, 4],
                    [2, 4],
                    [2, 6],
                    [6, 6],
                    [6, 2],
                    [2, 2],
                    [2, 4],
                    [0, 4],
                ],
            );
        })
    });
    assert!(
        compare(
            &keyhole,
            &boxes(&[[0, 0, 8, 2], [0, 6, 8, 8], [0, 2, 2, 6], [6, 2, 8, 6]])
        )
        .identical
    );
}

#[test]
fn crossing_edges_keep_the_exact_fractional_area() {
    let a = gds(|w| cell(w, "TOP", |w| polygon(w, &[[0, 0], [2, 0], [0, 1]])));
    let b = gds(|w| cell(w, "TOP", |w| polygon(w, &[[0, 0], [1, 0], [0, 2]])));
    let report = compare(&a, &b);
    assert!(!report.identical);
    assert_eq!(report.total_diff_area_dbu2, 0);
    let fraction = report.total_diff_area_fraction_dbu2.unwrap();
    assert_eq!(
        (fraction.numerator.as_str(), fraction.denominator.as_str()),
        ("2", "3")
    );
    assert_eq!(report.diff_layers["68/20"].bbox_dbu, [0, 0, 2, 2]);
}

#[test]
fn nested_rotated_and_mirrored_array_equals_flat_geometry() {
    let nested = gds(|w| {
        cell(w, "LEAF", |w| rect(w, METAL, [1, 2, 4, 6]));
        cell(w, "ARRAY", |w| {
            w.write_aref(
                "LEAF",
                2,
                2,
                PointI32::new(20, 40),
                PointI32::new(20, 60),
                PointI32::new(40, 40),
                true,
                None,
                Some(270.0),
            )
            .unwrap();
        });
        cell(w, "TOP", |w| {
            w.write_sref("ARRAY", PointI32::new(100, 100), false, None, Some(180.0))
                .unwrap();
        });
    });
    let flat = boxes(&[
        [82, 61, 86, 64],
        [82, 51, 86, 54],
        [72, 61, 76, 64],
        [72, 51, 76, 54],
    ]);
    assert!(compare(&nested, &flat).identical);
}

#[test]
fn large_world_coordinates_are_exact_and_overflow_is_coded() {
    let gds = reference(false, None, 0, 0);
    let (mut a, mut b) = (db(&gds), db(&gds));
    let top = a.cell_id("TOP").unwrap().index();
    let x = i64::MAX - 10;
    let y = i64::MIN + 10;
    a.cells[top].srefs[0].transform = Affine2D::translation(x, y);
    b.cells[top].srefs[0].transform = Affine2D::translation(x + 1, y);
    let config = XorConfig::default();
    let limits = XorLimits::default();
    let report = exact_xor(&a, &b, &config, &limits).unwrap();
    assert_eq!(report.total_diff_area_dbu2, 6);
    assert_eq!(report.diff_layers["68/20"].bbox_dbu, [x, y, x + 3, y + 3]);
    b.cells[top].srefs[0].transform = Affine2D::translation(i64::MAX, y);
    assert!(matches!(
        exact_xor(&a, &b, &config, &limits),
        Err(XorError::CoordinateOverflow)
    ));
}

#[test]
fn orthogonal_path_has_the_same_mask_as_rectangles() {
    let stroke = gds(|w| {
        cell(w, "TOP", |w| {
            w.write_path(
                68,
                20,
                2,
                4,
                None,
                None,
                &[
                    PointI32::new(0, 0),
                    PointI32::new(10, 0),
                    PointI32::new(10, 10),
                ],
            )
            .unwrap();
        })
    });
    assert!(compare(&stroke, &boxes(&[[-2, -2, 12, 2], [8, 2, 12, 12]])).identical);
}

#[test]
fn full_layer_totals_and_record_order_are_deterministic_across_threads() {
    let grid: Vec<_> = (0..100)
        .flat_map(|y| (0..32).map(move |x| [x * 4, y * 4, x * 4 + 2, y * 4 + 2]))
        .collect();
    let mut changed = grid.clone();
    changed[42][2] += 1;
    changed.push([-3, 1, -2, 125]);
    let (a, b) = (db(&boxes(&grid)), db(&boxes(&changed)));
    let limits = XorLimits {
        max_diff_records: 1,
        ..XorLimits::default()
    };
    let mut baseline = None;
    for threads in [1, 2, 4, 8] {
        let pool = ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        let report = pool
            .install(|| exact_xor(&a, &b, &XorConfig::default(), &limits))
            .unwrap();
        assert_eq!(report.total_diff_area_dbu2, 126);
        assert_eq!(report.total_diff_boxes, 2);
        assert_eq!(report.diffs[0].bbox_dbu, [-3, 1, -2, 125]);
        assert!(report.truncated);
        assert!(report.tiles_checked > 1);
        assert!(report.tiles_pruned_identical > 0);
        let json = serde_json::to_string(&report).unwrap();
        if let Some(expected) = &baseline {
            assert_eq!(&json, expected, "{threads} threads");
        } else {
            baseline = Some(json);
        }
    }
}

#[test]
fn reports_limits_and_unsupported_geometry_as_unverified() {
    let tiny = db(&boxes(&[BOX]));
    for (limits, expected) in [
        (
            XorLimits {
                max_shapes: 1,
                ..XorLimits::default()
            },
            "max_shapes",
        ),
        (
            XorLimits {
                max_tiles: 0,
                ..XorLimits::default()
            },
            "max_tiles",
        ),
        (
            XorLimits {
                max_memory_bytes: 32,
                ..XorLimits::default()
            },
            "max_memory_bytes",
        ),
        (
            XorLimits {
                max_work: 1,
                ..XorLimits::default()
            },
            "max_work",
        ),
    ] {
        let error = exact_xor(&tiny, &tiny, &XorConfig::default(), &limits).unwrap_err();
        assert!(matches!(error, XorError::LimitExceeded { limit, .. } if limit == expected));
        assert_eq!(
            serde_json::to_value(error).unwrap()["code"],
            "limit_exceeded"
        );
    }
    let config = XorConfig::default();
    let limits = XorLimits::default();
    for b in [
        reference(false, Some(1.0e-8), 0, 0),
        reference(false, Some(30.0), 0, 0),
        array(9),
    ] {
        let b = db(&b);
        assert!(matches!(
            exact_xor(&b, &b, &config, &limits),
            Err(XorError::UnsupportedTransform { .. })
        ));
    }
    let mut near_unit = reference(false, Some(90.0), 0, 0);
    let strans = near_unit
        .windows(6)
        .position(|w| w == [0, 6, 0x1a, 1, 0, 0])
        .unwrap();
    // The IBM value 1 - 2^-56 becomes exactly 1 when decoded to IEEE double.
    near_unit.splice(
        strans + 6..strans + 6,
        [
            0, 12, 0x1b, 5, 0x40, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ],
    );
    let b = db(&near_unit);
    assert!(matches!(
        exact_xor(&b, &b, &config, &limits),
        Err(XorError::UnsupportedTransform { .. })
    ));
    let mut absolute_angle = reference(false, Some(90.0), 0, 0);
    absolute_angle[strans + 5] = 0x02;
    let b = db(&absolute_angle);
    assert!(matches!(
        exact_xor(&b, &b, &config, &limits),
        Err(XorError::UnsupportedTransform { .. })
    ));

    let opaque = db(&gds(|w| {
        cell(w, "TOP", |w| {
            w.write_path(
                68,
                20,
                1,
                4,
                None,
                None,
                &[PointI32::new(0, 0), PointI32::new(10, 0)],
            )
            .unwrap();
        })
    }));
    assert!(matches!(
        exact_xor(&tiny, &opaque, &config, &limits),
        Err(XorError::UnsupportedPath { .. })
    ));
}

#[test]
fn canonical_fixture_self_comparisons_and_hostile_array_limit() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let resources = ResourceLimits::standard();
    let limits = XorLimits::default();
    for entry in fs::read_dir(root.join("canonical")).unwrap() {
        let file = entry.unwrap().path();
        if file.extension().is_none_or(|ext| ext != "gds") {
            continue;
        }
        let a = LayoutDb::open(&file, &resources).unwrap();
        let b = LayoutDb::open(&file, &resources).unwrap();
        let report = exact_xor(&a, &b, &XorConfig::default(), &limits);
        if file.file_name().unwrap() == "04_hierarchy_d4_sref.gds" {
            assert!(matches!(report, Err(XorError::UnsupportedTransform { .. })));
            let config = XorConfig {
                top_a: a.cell_id("F_CELL"),
                top_b: b.cell_id("F_CELL"),
                ..XorConfig::default()
            };
            assert!(exact_xor(&a, &b, &config, &limits).unwrap().identical);
        } else {
            assert!(report.unwrap().identical, "{}", file.display());
        }
    }
    let large =
        LayoutDb::open(&root.join("hostile/08_extreme_aref_32767.gds"), &resources).unwrap();
    assert!(matches!(
        exact_xor(&large, &large, &XorConfig::default(), &limits),
        Err(XorError::LimitExceeded { .. })
    ));
}

#[test]
#[ignore = "requires the KLayout executable on PATH"]
fn klayout_confirms_all_twenty_plants() {
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let scratch = Scratch(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.work")
            .join(format!("exact-xor-oracle-{}", std::process::id())),
    );
    fs::create_dir_all(&scratch.0).unwrap();
    let mut manifest = Vec::new();
    for (i, case) in plants().into_iter().enumerate() {
        fs::write(scratch.0.join(format!("{i}-a.gds")), case.a).unwrap();
        fs::write(scratch.0.join(format!("{i}-b.gds")), case.b).unwrap();
        manifest.push((case.name, case.expected));
    }
    fs::write(
        scratch.0.join("expected.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let script = scratch.0.join("oracle.py");
    fs::write(
        &script,
        r#"
from pathlib import Path
import json
import pya

root = Path(directory)
for i, (name, expected) in enumerate(json.loads((root / "expected.json").read_text())):
    layouts = [pya.Layout(), pya.Layout()]
    for layout, tag in zip(layouts, "ab"):
        layout.read(str(root / f"{i}-{tag}.gds"))
    # KLayout snaps away the native-grid tapered sliver. Refine the coordinate
    # grid before its boolean operation and compare against the scaled exact area.
    scale = 16 if name == "one-DBU diagonal sliver" else 1
    layers = {(info.layer, info.datatype) for layout in layouts for info in layout.layer_infos()}
    actual = {}
    for layer, datatype in layers:
        regions = []
        for layout in layouts:
            index = layout.find_layer(layer, datatype)
            regions.append(pya.Region() if index is None or index < 0 else
                           pya.Region(layout.top_cell().begin_shapes_rec(index)))
        if scale != 1:
            for region in regions:
                region.transform(pya.ICplxTrans(scale, 0, False, 0, 0))
        xor = (regions[0] ^ regions[1]).merged()
        if not xor.is_empty():
            bbox = xor.bbox()
            actual[(layer, datatype)] = (sum(poly.area2() for poly in xor.each()),
                                          [bbox.left, bbox.bottom, bbox.right, bbox.top])
    wanted = {(e["layer"]["layer"], e["layer"]["datatype"]):
              (e["twice_area"] * scale**2, [v * scale for v in e["bbox"]])
              for e in expected}
    assert actual == wanted, f"{name}: {actual} != {wanted}"
print("KLayout XOR parity: 20/20")
"#,
    )
    .unwrap();
    let output = Command::new("klayout")
        .env("KLAYOUT_HOME", scratch.0.join("klayout"))
        .args(["-b", "-r"])
        .arg(script)
        .arg("-rd")
        .arg(format!("directory={}", scratch.0.display()))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("20/20"));
}
