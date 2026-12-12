// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Shared helpers for `rustlayout-edit` integration tests.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use rustlayout_edit::{
    ArraySpec, Constraint, ContractMeta, ContractPinSlot, EditBatch, EditSession, LayoutDoc,
    LayoutOp, PathEndType, PinDirection, PinUse, SymmetryAxis,
};

/// `RustEMS` inductor GDS: the sibling monorepo checkout when present (asserting the vendored
/// copy has not drifted), else the vendored fixture for standalone RustLayout checkouts.
pub fn l_b_gds() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sibling = manifest.join("../../../RustEMS/examples/ihp_28ghz_lna_rsi/evolved/L_b.gds");
    let vendored = manifest.join("tests/fixtures/L_b.gds");
    if sibling.is_file() {
        assert_eq!(
            fs::read(&sibling).expect("read sibling L_b.gds"),
            fs::read(&vendored).expect("read vendored L_b.gds"),
            "vendored tests/fixtures/L_b.gds drifted from RustEMS"
        );
        sibling
    } else {
        vendored
    }
}

/// Unique scratch directory removed on drop.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rustlayout-edit-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn s(v: &str) -> String {
    v.to_owned()
}

/// Multi-cell analog-style showcase: rects, polygons, paths (all end types), pins, texts,
/// mirrored / rotated SREFs, an AREF, an imported `RustEMS` spiral, constraints, and a contract.
pub fn showcase_ops(l_b: &Path) -> Vec<LayoutOp> {
    let mut ops = vec![
        LayoutOp::CreateCell {
            name: s("NMOS_UNIT"),
        },
        LayoutOp::AddRect {
            cell: s("NMOS_UNIT"),
            uid: None,
            layer: 1,
            purpose: 0,
            rect: [0, 0, 2000, 1000],
            net: None,
        },
        LayoutOp::AddRect {
            cell: s("NMOS_UNIT"),
            uid: None,
            layer: 5,
            purpose: 0,
            rect: [1100, 1200, 900, -200],
            net: Some(s("G")),
        },
        LayoutOp::AddPolygon {
            cell: s("NMOS_UNIT"),
            uid: Some(s("l_shape")),
            layer: 8,
            purpose: 0,
            pts: vec![
                [0, 1200],
                [600, 1200],
                [600, 1500],
                [200, 1500],
                [200, 2000],
                [0, 2000],
            ],
            net: Some(s("D")),
        },
        LayoutOp::AddPin {
            cell: s("NMOS_UNIT"),
            uid: None,
            name: s("D"),
            layer: 8,
            purpose: 2,
            rect: [0, 1200, 200, 1400],
            direction: PinDirection::Inout,
            pin_use: PinUse::Analog,
            net: Some(s("D")),
        },
        LayoutOp::AddText {
            cell: s("NMOS_UNIT"),
            uid: None,
            text: s("nmos_unit"),
            layer: 63,
            purpose: 0,
            pos: [1000, 500],
        },
        LayoutOp::CreateCell { name: s("ROUTE") },
        LayoutOp::AddPath {
            cell: s("ROUTE"),
            uid: None,
            layer: 10,
            purpose: 0,
            pts: vec![[0, 0], [4000, 0], [4000, 3000]],
            width: 400,
            end_type: PathEndType::Flush,
            net: Some(s("OUT")),
        },
        LayoutOp::AddPath {
            cell: s("ROUTE"),
            uid: None,
            layer: 10,
            purpose: 0,
            pts: vec![[0, 1000], [3000, 1000]],
            width: 300,
            end_type: PathEndType::Square,
            net: None,
        },
        LayoutOp::AddPath {
            cell: s("ROUTE"),
            uid: None,
            layer: 30,
            purpose: 0,
            pts: vec![[0, 2000], [2000, 2000], [2000, 4000]],
            width: 200,
            end_type: PathEndType::Custom {
                bgn_ext: 50,
                end_ext: 120,
            },
            net: None,
        },
        LayoutOp::AddPath {
            cell: s("ROUTE"),
            uid: None,
            layer: 31,
            purpose: 0,
            pts: vec![[0, 5000], [1500, 5000]],
            width: 260,
            end_type: PathEndType::Round,
            net: None,
        },
        LayoutOp::ImportCell {
            path: l_b.display().to_string(),
            source_cell: None,
            prefix: None,
            as_name: Some(s("L_b")),
        },
    ];
    let placements: [(&str, &str, [i64; 2], bool, i16); 7] = [
        ("m1", "NMOS_UNIT", [0, 0], false, 0),
        ("m2", "NMOS_UNIT", [5000, 0], true, 0),
        ("m3", "NMOS_UNIT", [10000, 0], false, 90),
        ("m4", "NMOS_UNIT", [15000, 0], true, 270),
        ("m5", "NMOS_UNIT", [20000, 0], false, 180),
        ("r1", "ROUTE", [0, 5000], true, 90),
        ("ind", "L_b", [200_000, 200_000], false, 90),
    ];
    for (uid, master, origin, mirror_x, angle) in placements {
        ops.push(LayoutOp::PlaceInstance {
            cell: s("TOP"),
            uid: Some(s(uid)),
            name: Some(uid.to_uppercase()),
            master: s(master),
            origin,
            mirror_x,
            angle_deg: angle,
            schem_uid: Some(format!("schem:{uid}")),
            pcell: None,
            array: None,
            conns: Default::default(),
        });
    }
    ops.extend([
        LayoutOp::PlaceInstance {
            cell: s("TOP"),
            uid: Some(s("arr")),
            name: Some(s("ARR")),
            master: s("NMOS_UNIT"),
            origin: [0, -10_000],
            mirror_x: true,
            angle_deg: 90,
            schem_uid: None,
            pcell: None,
            array: Some(ArraySpec {
                cols: 3,
                rows: 2,
                col_pitch: [3000, 0],
                row_pitch: [0, 2500],
            }),
            conns: Default::default(),
        },
        LayoutOp::SetInstanceParams {
            cell: s("TOP"),
            uid: s("m1"),
            kind: Some(s("ihp_sg13g2.nmos")),
            params: [(s("w"), Some(s("2u"))), (s("l"), Some(s("0.13u")))]
                .into_iter()
                .collect(),
            schem_uid: None,
            name: None,
            conns: Default::default(),
        },
        LayoutOp::AddRect {
            cell: s("TOP"),
            uid: None,
            layer: 134,
            purpose: 0,
            rect: [-5000, -20_000, 30_000, -18_000],
            net: Some(s("VSS")),
        },
        LayoutOp::AddPin {
            cell: s("TOP"),
            uid: None,
            name: s("VSS"),
            layer: 134,
            purpose: 2,
            rect: [-5000, -20_000, -3000, -18_000],
            direction: PinDirection::Inout,
            pin_use: PinUse::Ground,
            net: None,
        },
        LayoutOp::AddText {
            cell: s("TOP"),
            uid: None,
            text: s("phase5_showcase"),
            layer: 63,
            purpose: 0,
            pos: [0, 30_000],
        },
        LayoutOp::SetConstraint {
            cell: s("TOP"),
            uid: Some(s("sym_m1_m2")),
            rule: Constraint::Symmetry {
                axis: SymmetryAxis::Vertical,
                coord: 2500,
                members: vec![s("m1"), s("m2")],
            },
        },
        LayoutOp::SetConstraint {
            cell: s("TOP"),
            uid: None,
            rule: Constraint::Keepout {
                rect: [190_000, 190_000, 300_000, 300_000],
                layers: vec![[8, 0]],
            },
        },
        LayoutOp::SetContract {
            contract: Some(ContractMeta {
                size_dbu: Some([400_000, 400_000]),
                pins: vec![ContractPinSlot {
                    name: s("VSS"),
                    layer: 134,
                    purpose: 2,
                    rect: [-5000, -20_000, -3000, -18_000],
                    locked: true,
                    direction: Some(PinDirection::Inout),
                }],
                interface_rev: None,
                source: None,
            }),
        },
    ]);
    ops
}

/// Builds the showcase document through a real session (one batch).
pub fn showcase_doc(l_b: &Path) -> LayoutDoc {
    let doc = LayoutDoc::new("TOP", Some(s("ihp-sg13g2")), 1000).expect("doc");
    let mut session = EditSession::new(doc).expect("session");
    let base = session.revision().to_owned();
    session
        .apply_batch(EditBatch::new(base, showcase_ops(l_b)))
        .expect("showcase batch");
    session.into_doc()
}
