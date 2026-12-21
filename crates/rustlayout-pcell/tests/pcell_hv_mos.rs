// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! IHP SG13G2 thick-gate-oxide (3.3 V) MOS PCells: a RustDRC-clean (main suite) and
//! RustRCX-recovered (`sg13_hv_nmos` / `sg13_hv_pmos` via the ThickGateOx marker) parameter
//! grid, plus geometric checks of the thick-oxide rules the RustDRC deck does not encode
//! (`TGO.a` / `TGO.c` / `TGO.f`, `pSD.i1`, `NW.c1` / `NW.e1`, `Gat.a3` / `Gat.a4`).

#![deny(unsafe_code)]

mod common;

use std::collections::BTreeMap;

use common::{Expect, Outcome, check, report, scratch, tools};
use rustlayout_edit::{GeneratedCell, Geometry};
use rustlayout_pcell::mos::hv_rules;
use rustlayout_pcell::{generate, kinds, recipe};

const PDK: &str = "ihp-sg13g2";

fn params(w: &str, l: &str, nf: &str, m: &str, dummies: &str) -> BTreeMap<String, String> {
    [
        ("w", w),
        ("l", l),
        ("nf", nf),
        ("m", m),
        ("dummies", dummies),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

fn rects(g: &GeneratedCell, layer: (u16, u16)) -> Vec<[i64; 4]> {
    g.cell
        .shapes
        .iter()
        .filter(|s| (s.layer, s.purpose) == layer)
        .filter_map(|s| match s.geom {
            Geometry::Rect { x0, y0, x1, y1 } => Some([x0, y0, x1, y1]),
            _ => None,
        })
        .collect()
}

/// Smallest enclosure margin of `inner` by `outer` (negative when not enclosed).
fn margin(outer: [i64; 4], inner: [i64; 4]) -> i64 {
    (inner[0] - outer[0])
        .min(inner[1] - outer[1])
        .min(outer[2] - inner[2])
        .min(outer[3] - inner[3])
}

/// The grid: every polarity at its own thick-oxide minimum length and above.
fn points() -> Vec<(
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
)> {
    let mut v = Vec::new();
    for (kind, lmin) in [("sg13_hv_nmos", "0.45"), ("sg13_hv_pmos", "0.4")] {
        for w in ["2", "8"] {
            for l in [lmin, "1"] {
                for (nf, m, dummies) in [("1", "1", "0"), ("2", "1", "1"), ("4", "2", "2")] {
                    v.push((kind, w, l, nf, m, dummies));
                }
            }
        }
    }
    v
}

#[test]
fn hv_kinds_are_offered_and_lengths_fail_closed_below_minimum() {
    let offered = kinds(PDK);
    for kind in [
        "sg13_hv_nmos",
        "sg13_hv_pmos",
        "sg13_lv_nmos",
        "sg13_lv_pmos",
    ] {
        assert!(offered.contains(&kind), "{kind} missing from {offered:?}");
    }
    for (kind, l) in [("sg13_hv_nmos", "0.4"), ("sg13_hv_pmos", "0.35")] {
        let err = generate(PDK, kind, &params("2", l, "1", "1", "0")).unwrap_err();
        assert!(
            err.to_string().contains("thick-oxide minimum"),
            "{kind}: {err}"
        );
    }
    // The thin-oxide devices keep their own (shorter) minimum and never carry the marker.
    let rc = recipe(PDK).unwrap_or_else(|e| panic!("{e}"));
    let tgo = rc.t.thick_gate_ox().expect("ThickGateOx layer");
    for kind in ["sg13_lv_nmos", "sg13_lv_pmos"] {
        let g = generate(PDK, kind, &params("2", "0.13", "1", "1", "0"))
            .unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert!(
            rects(&g, tgo).is_empty(),
            "{kind} must not draw ThickGateOx"
        );
    }
}

#[test]
fn hv_geometry_meets_thick_oxide_rules() {
    let rc = recipe(PDK).unwrap_or_else(|e| panic!("{e}"));
    let tgo = rc.t.thick_gate_ox().expect("ThickGateOx layer");
    for (kind, w, l, nf, m, dummies) in points() {
        let label = format!("{kind} w={w} l={l} nf={nf} m={m} dummies={dummies}");
        let g = generate(PDK, kind, &params(w, l, nf, m, dummies))
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        let meta = &g.cell.generator.as_ref().expect("generator meta").params;
        assert_eq!(meta.get("model").map(String::as_str), Some(kind), "{label}");
        let oxide = rects(&g, tgo);
        assert_eq!(oxide.len(), 1, "{label}: one ThickGateOx rectangle");
        let ox = oxide[0];
        assert!(
            ox[2] - ox[0] >= hv_rules::TGO_W && ox[3] - ox[1] >= hv_rules::TGO_W,
            "{label}: TGO.f"
        );
        let actives = rects(&g, rc.active);
        assert!(!actives.is_empty());
        for a in &actives {
            // TGO.a (270) and TGO.c (340 over gates, which lie inside the diffusion).
            assert!(
                margin(ox, *a) >= hv_rules::TGO_ENC,
                "{label}: ThickGateOx encloses {a:?} by {}",
                margin(ox, *a)
            );
            assert_eq!(ox[0] % rc.grid + ox[1] % rc.grid, 0, "{label}: off grid");
        }
        if kind.ends_with("pmos") {
            // Device diffusion = the P+ row (the N+ tap row sits above it, outside pSD).
            let psd = rects(&g, rc.pimp);
            let well = rects(&g, rc.nwell);
            assert_eq!(well.len(), 1, "{label}");
            let device: Vec<_> = actives
                .iter()
                .filter(|a| psd.iter().any(|p| margin(*p, **a) >= 0))
                .collect();
            assert!(!device.is_empty(), "{label}: P+ diffusion");
            for a in device {
                assert!(
                    psd.iter().any(|p| margin(*p, *a) >= hv_rules::PSD_ENC_GATE),
                    "{label}: pSD.i1"
                );
            }
            for a in &actives {
                assert!(
                    margin(well[0], *a) >= hv_rules::NWELL_ENC,
                    "{label}: NW.c1/NW.e1 for {a:?}"
                );
            }
        }
    }
}

#[test]
fn ihp_sg13g2_hv_mos_grid_is_drc_clean_and_extracts_as_hv() {
    let Some(t) = tools() else { return };
    let dir = scratch("ihp-hv");
    let out: Vec<Outcome> = points()
        .into_iter()
        .map(|(kind, w, l, nf, m, dummies)| {
            let (wv, lv, nfv, mv): (f64, f64, usize, usize) = (
                w.parse().unwrap_or(0.0),
                l.parse().unwrap_or(0.0),
                nf.parse().unwrap_or(1),
                m.parse().unwrap_or(1),
            );
            check(
                &t,
                &dir,
                PDK,
                kind,
                &[
                    ("w", w),
                    ("l", l),
                    ("nf", nf),
                    ("m", m),
                    ("dummies", dummies),
                ],
                &Expect {
                    model: kind,
                    count: nfv * mv,
                    params: vec![("w", wv / nfv as f64 * 1e-6), ("l", lv * 1e-6)],
                },
            )
        })
        .collect();
    report("ihp-sg13g2 thick-oxide MOS grid", &out);
}
