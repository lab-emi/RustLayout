// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Passive / structural PCell grids across IHP SG13G2, SKY130A, GF180MCU D: 100% RustDRC
//! clean (main suite) plus RustRCX device type and parameter recovery.

mod common;

use common::{Expect, check_with, meta_m, meta_n, report, scratch, tools};

fn resistors(pdk: &str, kinds: &[&str], rcx_model: &'static str) -> Vec<common::Outcome> {
    let Some(t) = tools() else {
        return Vec::new();
    };
    let dir = scratch(&format!("{pdk}-res"));
    let mut out = Vec::new();
    for &kind in kinds {
        for (w, val) in [
            ("0.5", ("r", "5k")),
            ("1", ("r", "36k")),
            ("2", ("l", "10")),
        ] {
            out.push(check_with(
                &t,
                &dir,
                pdk,
                kind,
                &[("w", w), val],
                false,
                |m| Expect {
                    model: rcx_model,
                    count: meta_n(m, "segments"),
                    params: vec![("w", meta_m(m, "w")), ("l", meta_m(m, "seg_l"))],
                },
            ));
        }
    }
    out
}

fn mims(pdk: &str, kind: &str, model: &'static str) -> Vec<common::Outcome> {
    let Some(t) = tools() else {
        return Vec::new();
    };
    let dir = scratch(&format!("{pdk}-mim"));
    let mut out = Vec::new();
    for params in [
        vec![("c", "6")],
        vec![("c", "50")],
        vec![("w", "3"), ("l", "8")],
    ] {
        out.push(check_with(&t, &dir, pdk, kind, &params, false, |m| {
            Expect {
                model,
                count: 1,
                params: vec![("w", meta_m(m, "w")), ("l", meta_m(m, "l"))],
            }
        }));
    }
    out
}

fn structural(pdk: &str, stacks: &[(&str, &str)]) -> Vec<common::Outcome> {
    let Some(t) = tools() else {
        return Vec::new();
    };
    let dir = scratch(&format!("{pdk}-struct"));
    let none = |_: &std::collections::BTreeMap<String, String>| Expect {
        model: "",
        count: 0,
        params: vec![],
    };
    let mut out = Vec::new();
    for (bot, top) in stacks {
        for (rows, cols) in [("1", "1"), ("2", "2")] {
            out.push(check_with(
                &t,
                &dir,
                pdk,
                "via_stack",
                &[
                    ("bottom", bot),
                    ("top", top),
                    ("rows", rows),
                    ("cols", cols),
                ],
                true,
                none,
            ));
        }
    }
    for tap in ["ptap", "ntap"] {
        for (w, h) in [("4000", "3000"), ("12000", "6000")] {
            out.push(check_with(
                &t,
                &dir,
                pdk,
                "guard_ring",
                &[("tap", tap), ("inner_w", w), ("inner_h", h)],
                true,
                none,
            ));
        }
    }
    for (l, nf) in [("4", "8"), ("10", "16")] {
        out.push(check_with(
            &t,
            &dir,
            pdk,
            "cap_mom",
            &[("l", l), ("nf", nf)],
            false,
            none,
        ));
    }
    out
}

fn matched(pdk: &str, device: &str, model: &'static str, l: &str) -> Vec<common::Outcome> {
    let Some(t) = tools() else {
        return Vec::new();
    };
    let dir = scratch(&format!("{pdk}-matched"));
    let mut out = Vec::new();
    let base = vec![
        ("device", device),
        ("labels", "n1,n2"),
        ("w", "4"),
        ("l", l),
        ("nf", "2"),
        ("net.n1.D", "x1"),
        ("net.n1.G", "inp"),
        ("net.n1.S", "tail"),
        ("net.n1.B", "VB"),
        ("net.n2.D", "x2"),
        ("net.n2.G", "inn"),
        ("net.n2.S", "tail"),
        ("net.n2.B", "VB"),
    ];
    for (style, pattern) in [
        ("common_centroid", "ABBA"),
        ("interdigitate", "ABAB"),
        ("common_centroid", "ABBA-BAAB"),
    ] {
        let mut p = base.clone();
        p.push(("style", style));
        p.push(("pattern", pattern));
        if pattern.contains('-') {
            p.retain(|(k, _)| *k != "nf" && *k != "w");
            p.push(("nf", "4"));
            p.push(("w", "8"));
        }
        let wf = 2e-6;
        let count = if pattern.contains('-') { 8 } else { 4 };
        let lv: f64 = l.parse().unwrap_or(0.0) * 1e-6;
        out.push(check_with(
            &t,
            &dir,
            pdk,
            "matched_array",
            &p,
            false,
            move |_| Expect {
                model,
                count,
                params: vec![("w", wf), ("l", lv)],
            },
        ));
    }
    // Unshared drains force a diffusion break (cp1/cp2-style pair without a common node).
    let mut p = base.clone();
    p.retain(|(k, _)| !k.starts_with("net.n2.S"));
    p.push(("net.n2.S", "tail2"));
    p.push(("style", "interdigitate"));
    p.push(("pattern", "ABAB"));
    let lv: f64 = l.parse().unwrap_or(0.0) * 1e-6;
    out.push(check_with(
        &t,
        &dir,
        pdk,
        "matched_array",
        &p,
        false,
        move |_| Expect {
            model,
            count: 4,
            params: vec![("w", 2e-6), ("l", lv)],
        },
    ));
    out
}

#[test]
fn ihp_sg13g2_passive_grid() {
    let mut out = resistors("ihp-sg13g2", &["rhigh", "rppd", "rsil"], "rhigh");
    out.extend(mims("ihp-sg13g2", "cap_cmim", "cap_cmim"));
    out.extend(structural(
        "ihp-sg13g2",
        &[("m1", "m2"), ("m2", "m5"), ("m1", "tm1")],
    ));
    out.extend(matched("ihp-sg13g2", "sg13_lv_nmos", "sg13_lv_nmos", "0.5"));
    if !out.is_empty() {
        report("ihp-sg13g2 passive/structural grid", &out);
    }
}

#[test]
fn sky130a_passive_grid() {
    let mut out = resistors(
        "sky130A",
        &["sky130_fd_pr__res_high_po"],
        "sky130_fd_pr__res_high_po",
    );
    out.extend(mims(
        "sky130A",
        "sky130_fd_pr__cap_mim_m3_1",
        "sky130_fd_pr__cap_mim_m3_1",
    ));
    out.extend(structural("sky130A", &[("li1", "m1"), ("m1", "m4")]));
    out.extend(matched(
        "sky130A",
        "sky130_fd_pr__nfet_01v8",
        "sky130_fd_pr__nfet_01v8",
        "0.5",
    ));
    if !out.is_empty() {
        report("sky130A passive/structural grid", &out);
    }
}

#[test]
fn gf180mcud_passive_grid() {
    let mut out = resistors("gf180mcuD", &["ppolyf_u"], "ppolyf_u");
    out.extend(mims("gf180mcuD", "cap_mim_2f0fF", "cap_mim_2f0fF"));
    out.extend(structural("gf180mcuD", &[("m1", "m2"), ("m1", "m5")]));
    out.extend(matched("gf180mcuD", "nfet_03v3", "nfet_03v3", "0.5"));
    if !out.is_empty() {
        report("gf180mcuD passive/structural grid", &out);
    }
}

#[test]
fn ihp_sg13g2_hbt_grid() {
    let Some(t) = tools() else { return };
    let dir = scratch("ihp-hbt");
    let mut out = Vec::new();
    for (le, nx) in [("0.9", "1"), ("2.5", "1"), ("0.9", "2")] {
        out.push(check_with(
            &t,
            &dir,
            "ihp-sg13g2",
            "npn13G2",
            &[("le", le), ("nx", nx)],
            false,
            |m| Expect {
                model: "npn13G2",
                count: 1,
                params: vec![
                    ("we", meta_m(m, "we")),
                    ("le", meta_m(m, "le")),
                    ("m", meta_n(m, "nx") as f64),
                ],
            },
        ));
    }
    report("ihp-sg13g2 npn13G2 grid", &out);
}

/// MOM value recovery: `c` targets sized by the calibrated coupling density land within 20%
/// of the coupling RustRCX extracts (`--mode rcc`), on every PDK.
#[test]
fn mom_value_recovery_all_pdks() {
    use rustlayout_pcell::probe::{gds_bytes, probe_doc};
    use rustlayout_tech::{PexOptions, coupling_ff, run_pex};
    let Some(t) = tools() else { return };
    let dir = scratch("mom-value");
    let mut rows = Vec::new();
    for pdk in ["ihp-sg13g2", "sky130A", "gf180mcuD"] {
        for c in ["10", "40"] {
            let mut p = std::collections::BTreeMap::new();
            p.insert("c".to_owned(), c.to_owned());
            p.insert("l".to_owned(), "6".to_owned());
            let g =
                rustlayout_pcell::generate(pdk, "cap_mom", &p).unwrap_or_else(|e| panic!("{e}"));
            let rc = rustlayout_pcell::recipe(pdk).unwrap_or_else(|e| panic!("{e}"));
            let probe = probe_doc(rc, &g).unwrap_or_else(|e| panic!("{e}"));
            let gds = dir.join(format!("{pdk}_{c}.gds"));
            std::fs::write(
                &gds,
                gds_bytes(&probe.doc).unwrap_or_else(|e| panic!("{e}")),
            )
            .unwrap_or_else(|e| panic!("{e}"));
            let sp = dir.join(format!("{pdk}_{c}.sp"));
            run_pex(
                &t,
                &gds,
                pdk,
                &PexOptions {
                    cell: Some("TOP"),
                    expected_ports: Some(&probe.ports),
                    mode: Some("rcc"),
                    out_spice: Some(&sp),
                    out_spef: None,
                },
            )
            .unwrap_or_else(|e| panic!("{e}"));
            let text = std::fs::read_to_string(&sp).unwrap_or_default();
            let got = coupling_ff(&text, "PLUS", "MINUS");
            let want: f64 = c.parse().unwrap_or(0.0);
            let err = (got - want) / want;
            eprintln!(
                "  MOM {pdk} c={want} fF -> extracted {got:.2} fF ({:+.1}%)",
                err * 100.0
            );
            rows.push((pdk, want, got, err));
        }
    }
    for (pdk, want, got, err) in rows {
        assert!(
            err.abs() <= 0.20,
            "{pdk}: MOM target {want} fF extracted {got} fF"
        );
    }
}
