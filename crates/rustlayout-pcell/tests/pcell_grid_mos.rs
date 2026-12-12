// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! MOS parameter grids across IHP SG13G2, SKY130A, GF180MCU D: 100% RustDRC-clean (main
//! suite) and RustRCX device type / W / L / finger-count recovery.

mod common;

use common::{Expect, check, report, scratch, tools};

fn grid(pdk: &str, nmos: &'static str, pmos: &'static str, ws: &[&str], ls: &[&str]) {
    let Some(t) = tools() else { return };
    let dir = scratch(pdk);
    let mut out = Vec::new();
    for (kind, model) in [(nmos, nmos), (pmos, pmos)] {
        for &w in ws {
            for &l in ls {
                for (nf, m, dummies) in [("1", "1", "0"), ("2", "1", "1"), ("4", "2", "2")] {
                    let wv: f64 = w.parse().unwrap_or(0.0);
                    let nfv: f64 = nf.parse().unwrap_or(1.0);
                    let mv: usize = m.parse().unwrap_or(1);
                    let lv: f64 = l.parse().unwrap_or(0.0);
                    let wf = wv / nfv;
                    let count = nf.parse::<usize>().unwrap_or(1) * mv;
                    out.push(check(
                        &t,
                        &dir,
                        pdk,
                        kind,
                        &[
                            ("w", w),
                            ("l", l),
                            ("nf", nf),
                            ("m", m),
                            ("dummies", dummies),
                        ],
                        &Expect {
                            model,
                            count,
                            params: vec![("w", wf * 1e-6), ("l", lv * 1e-6)],
                        },
                    ));
                }
            }
        }
    }
    report(&format!("{pdk} MOS grid"), &out);
}

#[test]
fn ihp_sg13g2_mos_grid() {
    grid(
        "ihp-sg13g2",
        "sg13_lv_nmos",
        "sg13_lv_pmos",
        &["2", "8"],
        &["0.13", "0.5", "1"],
    );
}

#[test]
fn sky130a_mos_grid() {
    grid(
        "sky130A",
        "sky130_fd_pr__nfet_01v8",
        "sky130_fd_pr__pfet_01v8",
        &["2", "8"],
        &["0.15", "0.5", "1"],
    );
}

#[test]
fn gf180mcud_mos_grid() {
    grid(
        "gf180mcuD",
        "nfet_03v3",
        "pfet_03v3",
        &["2", "8"],
        &["0.28", "0.5", "1"],
    );
}
