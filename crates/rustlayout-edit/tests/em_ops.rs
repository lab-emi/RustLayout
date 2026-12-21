// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! EM regions / ports in `.rlayout`: the six atomic EM ops, fail-closed validation, lossless
//! undo / redo (exact revision SHA-256), JSON round trips, and byte-identical legacy documents.

use rustlayout_edit::{
    EditBatch, EditSession, EmFillPolicy, EmPort, EmPortKind, EmRegion, EmRegionGeometry,
    EmSolverTier, EmTerminal, ErrorCode, LayoutDoc, LayoutOp, em_port_doc_json, rustems_ports_json,
};

fn s(v: &str) -> String {
    v.to_owned()
}

fn session() -> EditSession {
    let mut ss = EditSession::new(LayoutDoc::new("TOP", Some(s("ihp-sg13g2")), 1000).expect("doc"))
        .expect("session");
    ss.apply_op(LayoutOp::AddRect {
        cell: s("TOP"),
        uid: None,
        layer: 134,
        purpose: 0,
        rect: [0, 0, 100_000, 10_000],
        net: None,
    })
    .expect("rect");
    ss
}

fn term(layer: &str, edge: [i64; 4], dir: f64) -> EmTerminal {
    EmTerminal {
        layer: s(layer),
        edge_dbu: edge,
        dir_deg: dir,
        net: None,
    }
}

fn port(name: &str, region: &str) -> EmPort {
    EmPort {
        name: s(name),
        region_id: s(region),
        kind: EmPortKind::Edge,
        z0_ohm: [50.0, 0.0],
        positive: term("TopMetal2", [0, 0, 0, 10_000], 180.0),
        negative: None,
        pair_port: None,
        schematic_pin: Some(s(name)),
        reference_net: None,
    }
}

fn region(id: &str) -> EmRegion {
    EmRegion::whole_cell(id)
}

fn code(r: Result<rustlayout_edit::ApplyReport, rustlayout_edit::EditError>) -> ErrorCode {
    r.expect_err("must fail").code
}

#[test]
fn six_ops_apply_and_undo_redo_restore_exact_revisions() {
    let mut ss = session();
    let mut revs = vec![ss.revision().to_owned()];
    let bbox = EmRegion {
        geometry: EmRegionGeometry::BboxDbu {
            rect: [-5_000, -5_000, 105_000, 15_000],
        },
        halo_nm: 2_000,
        tier: EmSolverTier::FullWave,
        fill_policy: EmFillPolicy::Include,
        keep_layers: vec![s("TopMetal2")],
        ..region("R2")
    };
    let mut p2 = port("P2", "default");
    p2.positive = term("TopMetal2", [100_000, 0, 100_000, 10_000], 0.0);
    p2.pair_port = Some(s("P1"));
    let mut p1 = port("P1", "default");
    p1.pair_port = Some(s("P2"));
    let ops = vec![
        LayoutOp::AddEmRegion {
            cell: s("TOP"),
            region: region("default"),
        },
        LayoutOp::AddEmRegion {
            cell: s("TOP"),
            region: bbox,
        },
        LayoutOp::AddEmPort {
            cell: s("TOP"),
            port: port("P1", "default"),
        },
        LayoutOp::AddEmPort {
            cell: s("TOP"),
            port: p2,
        },
        LayoutOp::UpdateEmPort {
            cell: s("TOP"),
            name: s("P1"),
            port: p1,
        },
        // Renaming a region retargets its ports.
        LayoutOp::UpdateEmRegion {
            cell: s("TOP"),
            id: s("default"),
            region: region("main"),
        },
        // Renaming a port retargets its partner's pair_port.
        LayoutOp::UpdateEmPort {
            cell: s("TOP"),
            name: s("P2"),
            port: {
                let mut p = port("PB", "main");
                p.positive = term("TopMetal2", [100_000, 0, 100_000, 10_000], 0.0);
                p.pair_port = Some(s("P1"));
                p
            },
        },
        LayoutOp::DeleteEmRegion {
            cell: s("TOP"),
            id: s("R2"),
            cascade: false,
        },
    ];
    for op in ops {
        ss.apply_op(op).expect("em op");
        revs.push(ss.revision().to_owned());
    }
    {
        let c = ss.doc().cell("TOP").expect("top");
        assert_eq!(c.em_regions.len(), 1);
        assert_eq!(c.em_regions[0].id, "main");
        let names: Vec<&str> = c.em_ports.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["P1", "PB"]);
        assert!(c.em_ports.iter().all(|p| p.region_id == "main"));
        assert_eq!(
            c.em_port("P1").and_then(|p| p.pair_port.as_deref()),
            Some("PB")
        );
    }
    // Deleting a region in use needs `cascade`.
    let rev = ss.revision().to_owned();
    let e = code(ss.apply_op(LayoutOp::DeleteEmRegion {
        cell: s("TOP"),
        id: s("main"),
        cascade: false,
    }));
    assert_eq!(e, ErrorCode::InvalidTarget);
    assert_eq!(ss.revision(), rev, "failed op must not change the revision");
    ss.apply_op(LayoutOp::DeleteEmPort {
        cell: s("TOP"),
        name: s("PB"),
    })
    .expect("delete port");
    revs.push(ss.revision().to_owned());
    ss.apply_op(LayoutOp::DeleteEmRegion {
        cell: s("TOP"),
        id: s("main"),
        cascade: true,
    })
    .expect("cascade delete");
    revs.push(ss.revision().to_owned());
    {
        let c = ss.doc().cell("TOP").expect("top");
        assert!(c.em_ports.is_empty() && c.em_regions.is_empty());
    }
    // The doc without EM data has the original revision again.
    assert_eq!(ss.revision(), revs[0]);

    // Undo walks every revision back exactly, redo forward exactly.
    for want in revs.iter().rev().skip(1) {
        assert!(ss.undo());
        assert_eq!(ss.revision(), want);
    }
    for want in revs.iter().skip(1) {
        assert!(ss.redo());
        assert_eq!(ss.revision(), want);
    }
}

#[test]
fn em_ops_fail_closed_and_leave_the_document_untouched() {
    let mut ss = session();
    ss.apply_op(LayoutOp::AddEmRegion {
        cell: s("TOP"),
        region: region("default"),
    })
    .expect("region");
    ss.apply_op(LayoutOp::AddEmPort {
        cell: s("TOP"),
        port: port("P1", "default"),
    })
    .expect("port");
    let rev = ss.revision().to_owned();
    let bad_z0 = EmPort {
        z0_ohm: [0.0, 0.0],
        ..port("P2", "default")
    };
    let bad_dir = EmPort {
        positive: term("TopMetal2", [0, 0, 0, 10_000], f64::NAN),
        ..port("P3", "default")
    };
    let degenerate = EmPort {
        positive: term("TopMetal2", [5, 5, 5, 5], 0.0),
        ..port("P4", "default")
    };
    let empty_layer = EmPort {
        positive: term("", [0, 0, 0, 10_000], 0.0),
        ..port("P5", "default")
    };
    let bad_sweep = EmRegion {
        f_start_ghz: 10.0,
        f_stop_ghz: 1.0,
        ..region("R9")
    };
    let bad_points = EmRegion {
        points: 0,
        ..region("R8")
    };
    let bad_bbox = EmRegion {
        geometry: EmRegionGeometry::BboxDbu {
            rect: [10, 10, 0, 0],
        },
        ..region("R7")
    };
    let bad_poly = EmRegion {
        geometry: EmRegionGeometry::PolygonDbu {
            points: vec![[0, 0], [1, 1]],
        },
        ..region("R6")
    };
    let cases: Vec<(LayoutOp, ErrorCode)> = vec![
        (
            LayoutOp::AddEmPort {
                cell: s("TOP"),
                port: port("P1", "default"),
            },
            ErrorCode::NameConflict,
        ),
        (
            LayoutOp::AddEmPort {
                cell: s("TOP"),
                port: port("P2", "nope"),
            },
            ErrorCode::UidNotFound,
        ),
        (
            LayoutOp::AddEmPort {
                cell: s("NOCELL"),
                port: port("P2", "default"),
            },
            ErrorCode::CellNotFound,
        ),
        (
            LayoutOp::AddEmRegion {
                cell: s("TOP"),
                region: region("default"),
            },
            ErrorCode::NameConflict,
        ),
        (
            LayoutOp::UpdateEmPort {
                cell: s("TOP"),
                name: s("ghost"),
                port: port("ghost", "default"),
            },
            ErrorCode::UidNotFound,
        ),
        (
            LayoutOp::DeleteEmPort {
                cell: s("TOP"),
                name: s("ghost"),
            },
            ErrorCode::UidNotFound,
        ),
        (
            LayoutOp::DeleteEmRegion {
                cell: s("TOP"),
                id: s("ghost"),
                cascade: true,
            },
            ErrorCode::UidNotFound,
        ),
        (
            LayoutOp::UpdateEmRegion {
                cell: s("TOP"),
                id: s("ghost"),
                region: region("x"),
            },
            ErrorCode::UidNotFound,
        ),
    ];
    for (op, want) in cases {
        let name = op.name();
        let got = code(ss.apply_op(op));
        assert_eq!(got, want, "{name}");
        assert_eq!(ss.revision(), rev, "{name} changed the revision");
    }
    for p in [bad_z0, bad_dir, degenerate, empty_layer] {
        let n = p.name.clone();
        assert!(
            ss.apply_op(LayoutOp::AddEmPort {
                cell: s("TOP"),
                port: p
            })
            .is_err(),
            "{n} accepted"
        );
        assert_eq!(ss.revision(), rev);
    }
    for r in [bad_sweep, bad_points, bad_bbox, bad_poly] {
        let id = r.id.clone();
        assert!(
            ss.apply_op(LayoutOp::AddEmRegion {
                cell: s("TOP"),
                region: r
            })
            .is_err(),
            "{id} accepted"
        );
        assert_eq!(ss.revision(), rev);
    }
    // A batch whose last op fails rolls back the earlier EM ops (all-or-nothing).
    let batch = EditBatch::new(
        rev.clone(),
        vec![
            LayoutOp::AddEmPort {
                cell: s("TOP"),
                port: port("P9", "default"),
            },
            LayoutOp::AddEmPort {
                cell: s("TOP"),
                port: port("P9", "default"),
            },
        ],
    );
    assert!(ss.apply_batch(batch).is_err());
    assert_eq!(ss.revision(), rev);
    // A dangling pair_port is rejected at batch end.
    let dangling = EmPort {
        pair_port: Some(s("ghost")),
        ..port("P2", "default")
    };
    assert!(
        ss.apply_op(LayoutOp::AddEmPort {
            cell: s("TOP"),
            port: dangling
        })
        .is_err()
    );
    assert_eq!(ss.revision(), rev);
}

#[test]
fn em_data_round_trips_and_legacy_documents_stay_byte_identical() {
    let legacy = session().doc().clone();
    let legacy_json = legacy.to_canonical_bytes().expect("json");
    let text = String::from_utf8(legacy_json.clone()).expect("utf8");
    assert!(!text.contains("em_regions") && !text.contains("em_ports"));
    let reparsed = LayoutDoc::from_json_slice(&legacy_json).expect("parse");
    assert_eq!(reparsed.to_canonical_bytes().expect("json"), legacy_json);
    assert_eq!(
        reparsed.revision_sha256().expect("rev"),
        legacy.revision_sha256().expect("rev")
    );

    let mut ss = session();
    ss.apply_op(LayoutOp::AddEmRegion {
        cell: s("TOP"),
        region: EmRegion {
            fill_policy: EmFillPolicy::Include,
            ..region("default")
        },
    })
    .expect("region");
    ss.apply_op(LayoutOp::AddEmPort {
        cell: s("TOP"),
        port: port("P1", "default"),
    })
    .expect("port");
    let doc = ss.doc().clone();
    let bytes = doc.to_canonical_bytes().expect("json");
    let back = LayoutDoc::from_json_slice(&bytes).expect("parse");
    assert_eq!(back.to_canonical_bytes().expect("json"), bytes);
    assert_eq!(
        back.revision_sha256().expect("rev"),
        doc.revision_sha256().expect("rev")
    );
    // Contract / RustEMS JSON: exact nm, include_dummy alias, tier names.
    let ports = &back.cell("TOP").expect("top").em_ports;
    let rp = rustems_ports_json(ports, 1000);
    assert_eq!(rp["schema"], "rustems.ports.v1");
    assert_eq!(
        rp["ports"][0]["positive"]["edge_nm"],
        serde_json::json!([0, 0, 0, 10_000])
    );
    let c = em_port_doc_json(
        "TOP",
        "ihp-sg13g2",
        1000,
        &back.cell("TOP").expect("top").em_regions,
        ports,
    );
    assert_eq!(c["schema"], "rusteda.em-port.v1");
    assert_eq!(c["regions"][0]["tier"], "peec");
    let alias: EmRegion = serde_json::from_str(
        r#"{"id":"r","fill_policy":"include_dummy","geometry":{"kind":"cell_bounds"}}"#,
    )
    .expect("alias");
    assert_eq!(alias.fill_policy, EmFillPolicy::Include);
}
