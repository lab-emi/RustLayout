// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Router smoke test on IHP SG13G2: PCells placed by `place_pcell`, nets routed by `route_net`
//! through the real `via_stack` generator; the geometric audit must report zero opens and
//! zero shorts, and the real `rustdrc` main suite (when available) must report 0 violations.

use std::collections::BTreeMap;
use std::sync::Arc;

use rustlayout_edit::{ApplyContext, EditBatch, EditSession, LayoutDoc, LayoutOp, RouteOptions};
use rustlayout_pcell::PcellProvider;
use rustlayout_route::{GridRouter, audit};
use rustlayout_tech::{ToolPaths, run_drc};

fn map(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
    kv.iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn place(
    uid: &str,
    kind: &str,
    params: &[(&str, &str)],
    at: [i64; 2],
    conns: &[(&str, &str)],
) -> LayoutOp {
    LayoutOp::PlacePcell {
        cell: "TOP".into(),
        uid: Some(uid.into()),
        name: Some(uid.to_ascii_uppercase()),
        kind: kind.into(),
        params: map(params),
        origin: at,
        mirror_x: false,
        angle_deg: 0,
        schem_uid: None,
        conns: map(conns),
    }
}

fn route(net: &str, opts: RouteOptions) -> LayoutOp {
    LayoutOp::RouteNet {
        cell: "TOP".into(),
        net: net.into(),
        options: opts,
    }
}

fn session() -> EditSession {
    let doc =
        LayoutDoc::new("TOP", Some("ihp-sg13g2".into()), 1000).unwrap_or_else(|e| panic!("{e}"));
    let mut s = EditSession::new(doc).unwrap_or_else(|e| panic!("{e}"));
    s.set_context(ApplyContext {
        devices: Some(Arc::new(PcellProvider)),
        router: Some(Arc::new(GridRouter)),
        ..ApplyContext::default()
    });
    s
}

fn build() -> EditSession {
    let mut s = session();
    let ops = vec![
        place(
            "m1",
            "sg13_lv_nmos",
            &[("w", "2"), ("l", "0.13"), ("nf", "2")],
            [0, 0],
            &[("D", "a"), ("G", "inp"), ("S", "vss"), ("B", "vss")],
        ),
        place(
            "m2",
            "sg13_lv_nmos",
            &[("w", "2"), ("l", "0.13"), ("nf", "2")],
            [9000, 0],
            &[("D", "out"), ("G", "a"), ("S", "vss"), ("B", "vss")],
        ),
        place(
            "r1",
            "rhigh",
            &[("w", "0.5"), ("r", "5k")],
            [0, 12000],
            &[("PLUS", "out"), ("MINUS", "a")],
        ),
        route("a", RouteOptions::default()),
        route("vss", RouteOptions::default()),
        route("out", RouteOptions::default()),
    ];
    s.apply_batch(EditBatch::new(String::new(), ops))
        .unwrap_or_else(|e| panic!("{e}"));
    s
}

#[test]
fn routes_are_connected_short_free_and_deterministic() {
    let a = build();
    let b = build();
    assert_eq!(a.revision(), b.revision(), "routing must be deterministic");
    let au = audit(a.doc(), "TOP").unwrap_or_else(|e| panic!("{e}"));
    assert!(au.shorts.is_empty(), "shorts: {:?}", au.shorts);
    let open: Vec<_> = au
        .opens
        .iter()
        .filter(|(n, _)| ["a", "vss", "out"].contains(&n.as_str()))
        .collect();
    assert!(open.is_empty(), "opens: {open:?}");
    let tools = ToolPaths::discover(None);
    if tools.rustdrc.is_none() {
        assert!(
            std::env::var_os("RUSTLAYOUT_REQUIRE_TOOLS").is_none(),
            "rustdrc required"
        );
        return;
    }
    let dir = std::env::temp_dir().join(format!("rustlayout-route-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    let gds = dir.join("route_smoke.gds");
    std::fs::write(
        &gds,
        a.doc().to_gds_bytes().unwrap_or_else(|e| panic!("{e}")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let drc =
        run_drc(&tools, &gds, "ihp-sg13g2", Some("TOP"), None).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        drc.clean,
        "DRC: {:?} {:?}",
        drc.rule_counts,
        drc.violations.iter().take(8).collect::<Vec<_>>()
    );
}
