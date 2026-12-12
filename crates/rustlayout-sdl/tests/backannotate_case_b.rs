// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Case B (layout -> schematic): a finger split `ng = 4 -> 8` plus one dummy stripe per side
//! made in the layout back-annotates to a `rustschem.edit.v2` batch holding only ops that
//! schema accepts, with the parameter update carried by `param_updates` / the v1 batch.

use std::collections::BTreeSet;

use rustlayout_edit::{LayoutDoc, LayoutOp};
use rustlayout_sdl::backannotate::backannotate;
use rustlayout_sdl::build::apply;
use serde_json::{Value, json};

const CELL: &str = "amp";

fn layout(m1: &[(&str, &str)]) -> LayoutDoc {
    let doc =
        LayoutDoc::new(CELL, Some("ihp-sg13g2".into()), 1000).unwrap_or_else(|e| panic!("{e}"));
    let place = |uid: &str, su: &str, origin: [i64; 2], params: &[(&str, &str)]| -> LayoutOp {
        serde_json::from_value(json!({
            "op": "place_pcell", "cell": CELL, "uid": uid, "name": uid.to_uppercase(),
            "kind": "sg13_lv_nmos", "origin": origin, "schem_uid": su,
            "params": params.iter().map(|(k, v)| ((*k).to_owned(), json!(v))).collect::<serde_json::Map<_, _>>(),
            "conns": {"D": "o", "G": "i", "S": "vss", "B": "vss"}
        }))
        .unwrap_or_else(|e| panic!("{e}"))
    };
    let ops = vec![
        place("m1", "u-m1", [0, 0], m1),
        place(
            "m2",
            "u-m2",
            [20_000, 0],
            &[("w", "2"), ("l", "0.13"), ("nf", "2")],
        ),
    ];
    apply(&doc, &ops).unwrap_or_else(|e| panic!("{e}"))
}

fn sheet(m1_ng: &str, dummies: bool) -> String {
    let mos = |uid: &str, refdes: &str, w: &str, ng: &str| {
        json!({"uid": uid, "refdes": refdes, "symbol": "ihp:sg13_lv_nmos",
               "params": {"w": w, "l": "0.13u", "ng": ng},
               "pin_nets": {"D": "o", "G": "i", "S": "vss", "B": "vss"}})
    };
    let mut insts = vec![mos("u-m1", "M1", "8u", m1_ng), mos("u-m2", "M2", "2u", "2")];
    if dummies {
        for k in 0..2 {
            insts.push(
                json!({"uid": format!("u-d{k}"), "refdes": format!("M1_DUM{k}"),
                "symbol": "ihp:sg13_lv_nmos", "params": {"w": "1u", "l": "0.13u", "ng": "1"},
                "pin_nets": {"D": "vss", "G": "vss", "S": "vss", "B": "vss"}, "lvs_ignore": true}),
            );
        }
    }
    json!({"schema": "rustschem.sheet.v2", "name": CELL, "pdk": "ihp-sg13g2",
           "instances": insts, "ports": [{"name": "i"}, {"name": "o"}, {"name": "vss"}]})
    .to_string()
}

/// Field names `rustschem.edit.v2` `InstanceRec` accepts (`deny_unknown_fields`).
const V2_INSTANCE_FIELDS: &[&str] = &[
    "uid",
    "refdes",
    "symbol",
    "cell_id",
    "view_override",
    "domain_id",
    "testbench_only",
    "params",
    "pin_nets",
    "origin",
    "transform",
    "variant",
    "subsheet",
    "label_offset",
    "em_block",
    "locked",
    "spice_ignore",
    "lvs_ignore",
];

/// The `rustschem.edit.v2` op tags.
const V2_OPS: &[&str] = &[
    "put_cell",
    "add_instance",
    "rename",
    "add_wire",
    "add_tap",
    "add_port",
    "bind_view",
];

#[test]
fn finger_split_and_dummies_back_annotate() {
    let doc = layout(&[("w", "8"), ("l", "0.13"), ("nf", "8"), ("dummies", "1")]);
    let ba = backannotate(&doc, CELL, &sheet("4", false), "sha256:abc")
        .unwrap_or_else(|e| panic!("{e}"));

    let changes: Vec<_> = ba
        .changes
        .iter()
        .map(|c| {
            (
                c.refdes.as_str(),
                c.key.as_str(),
                c.from.as_str(),
                c.to.as_str(),
            )
        })
        .collect();
    assert_eq!(
        changes,
        vec![("M1", "ng", "4", "8"), ("M1", "dummies", "0", "2")]
    );
    assert_eq!(ba.param_updates.len(), 1);
    assert_eq!(ba.param_updates[0].uid, "u-m1");
    assert_eq!(ba.param_updates[0].value, "8");
    assert_eq!(ba.dummies_added, 2);

    // v2: only schema-valid ops, every instance field known to InstanceRec.
    assert_eq!(ba.batch_v2["schema"], "rustschem.edit.v2");
    assert_eq!(ba.batch_v2["base_rev"], "sha256:abc");
    let ops = ba.batch_v2["ops"].as_array().cloned().unwrap_or_default();
    assert_eq!(ops.len(), 2);
    let known: BTreeSet<&str> = V2_INSTANCE_FIELDS.iter().copied().collect();
    for (k, op) in ops.iter().enumerate() {
        assert!(V2_OPS.contains(&op["op"].as_str().unwrap_or_default()));
        assert_eq!(op["op"], "add_instance");
        let keys: BTreeSet<&str> = op
            .as_object()
            .map(|m| m.keys().map(String::as_str).collect())
            .unwrap_or_default();
        assert_eq!(keys, BTreeSet::from(["op", "instance"]));
        let inst = &op["instance"];
        for f in inst.as_object().into_iter().flat_map(|m| m.keys()) {
            assert!(known.contains(f.as_str()), "unknown InstanceRec field {f}");
        }
        assert_eq!(inst["refdes"], format!("M1_DUM{k}"));
        assert_eq!(inst["symbol"], "ihp:sg13_lv_nmos");
        assert_eq!(inst["lvs_ignore"], true);
        assert_eq!(inst["params"], json!({"w": "1u", "l": "0.13u", "ng": "1"}));
        assert_eq!(
            inst["pin_nets"],
            json!({"D": "vss", "G": "vss", "S": "vss", "B": "vss"})
        );
        assert!(
            inst["params"]
                .as_object()
                .is_some_and(|m| m.values().all(Value::is_string))
        );
    }

    // v1: set_param + (place, connect) per dummy.
    let v1: Vec<&str> = ba.batch_v1["ops"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["op"].as_str())
        .collect();
    assert_eq!(v1, ["set_param", "place", "connect", "place", "connect"]);
    assert_eq!(
        ba.batch_v1["ops"][0],
        json!({"op": "set_param", "refdes": "M1", "key": "ng", "value": "8"})
    );
    assert_eq!(
        ba.batch_v1["ops"][2]["pins"],
        json!(["M1_DUM0.D", "M1_DUM0.G", "M1_DUM0.S", "M1_DUM0.B"])
    );
    assert_eq!(ba.notes.len(), 2);

    // Once the schematic carries the split and the dummies, nothing is left to annotate.
    let again = backannotate(&doc, CELL, &sheet("8", true), "").unwrap_or_else(|e| panic!("{e}"));
    assert!(again.changes.is_empty(), "{:?}", again.changes);
    assert_eq!(again.batch_v2["ops"], json!([]));
    assert_eq!(again.batch_v2["base_rev"], Value::Null);

    // An unchanged layout produces no changes.
    let plain = layout(&[("w", "8"), ("l", "0.13"), ("nf", "4")]);
    let none = backannotate(&plain, CELL, &sheet("4", false), "").unwrap_or_else(|e| panic!("{e}"));
    assert!(none.changes.is_empty(), "{:?}", none.changes);
}
