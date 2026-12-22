// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RF-PA flow Phase 1 (Wave 1B, gate G2): signoff grid of every IHP SG13G2 RF PCell.
//!
//! - Geometry contract (no tools): pure-function determinism, 5 nm manufacturing grid, only
//!   0 / 45 / 90 degree polygon edges, `NoMetFiller` + per-metal `nofill` halo verified by the
//!   fill-keepout checker, and EM port hints that name drawn terminals.
//! - RustDRC main suite: 0 violations on every grid point.
//! - RustRCX device recovery of the RF HBTs, the MOS varactor, and the RF MOS options.
//! - `rustems inspect` meshes `inductor2`, `xfmr_stacked`, and `cpw` with their ports.
//! - KLayout IHP DRC (env-gated: `$IHP_PDK_ROOT` + `klayout` on `PATH` or `$KLAYOUT_BIN`;
//!   `RUSTLAYOUT_REQUIRE_KLAYOUT=1` makes their absence fatal): 0 violations on every point.

#![deny(unsafe_code)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{scratch, tools};
use rustlayout_edit::{GeneratedCell, Geometry};
use rustlayout_pcell::probe::{ProbeDoc, gds_bytes, probe_doc};
use rustlayout_pcell::rf::{em_port_hints, is_rf_passive};
use rustlayout_pcell::{generate, recipe};
use rustlayout_tech::{PexOptions, TechRules, run_drc, run_pex, verify_fill_keepout_doc};

const PDK: &str = "ihp-sg13g2";
/// IHP SG13G2 manufacturing grid (nm).
const GRID: i64 = 5;

/// Every RF PCell grid point: `(kind, "k=v,k=v")`.
const POINTS: &[(&str, &str)] = &[
    // Spiral inductors.
    ("inductor2", ""),
    ("inductor2", "turns=2.5"),
    ("inductor2", "shape=square,turns=3"),
    ("inductor2", "pgs=1,guard_ring=1"),
    ("inductor2", "w=2u,s=2.1u,d_in=25.35u,turns=1"),
    ("inductor3", ""),
    ("inductor3", "turns=1"),
    ("inductor3", "turns=3"),
    ("inductor3", "turns=4,d_out=200"),
    ("inductor3", "shape=square,turns=3"),
    ("inductor3", "w=2u,s=2.1u,d_in=25.35u,turns=1"),
    // Transformers.
    ("xfmr_planar", ""),
    ("xfmr_planar", "turns_p=2.5,turns_s=1.5"),
    ("xfmr_planar", "ct_p=1,ct_s=1"),
    ("xfmr_stacked", ""),
    (
        "xfmr_stacked",
        "turns_p=1.5,turns_s=1.5,ct_p=1,ct_s=1,d_out=150",
    ),
    ("xfmr_stacked", "turns_p=3,turns_s=2"),
    // RF MIM, pads, ground shield.
    ("cap_rfcmim", ""),
    ("cap_rfcmim", "w=20,l=15,bottom_shield=1"),
    ("bondpad", ""),
    (
        "bondpad",
        "shape=oct,padtype=dc,m1_shield=1,sub=1,lead_len=20",
    ),
    ("pad_gsg", ""),
    ("pad_gsg", "shape=oct,sub=1"),
    ("pgs", ""),
    ("pgs", "layer=gatpoly"),
    // Transmission lines (all variants).
    ("cpw", "variant=straight"),
    ("cpw", "variant=bend_45"),
    ("cpw", "variant=bend_miter_90"),
    ("cpw", "variant=tee"),
    ("cpw", "variant=cross"),
    ("cpw", "variant=open_stub"),
    ("cpw", "variant=short_stub"),
    ("cpw", "variant=meander"),
    ("cpw", "variant=meander,turns=3"),
    ("gcpw", "variant=straight"),
    ("gcpw", "variant=bend_45"),
    ("gcpw", "variant=bend_miter_90"),
    ("gcpw", "variant=tee"),
    ("gcpw", "variant=cross"),
    ("gcpw", "variant=short_stub"),
    ("gcpw", "variant=meander,turns=2"),
    ("msline", "variant=straight"),
    ("msline", "variant=bend_45"),
    ("msline", "variant=bend_45,w=20"),
    ("msline", "variant=bend_miter_90"),
    ("msline", "variant=tee"),
    ("msline", "variant=cross"),
    ("msline", "variant=open_stub"),
    ("msline", "variant=short_stub"),
    ("msline", "variant=meander"),
    // Couplers and dividers.
    ("coupler_90", "style=edge"),
    ("coupler_90", "style=edge,ref_plane=1"),
    ("coupler_90", "style=broadside"),
    ("coupler_90", "style=lange"),
    ("coupler_90", "style=lange,len=150,w=3,s=2"),
    ("wilkinson", ""),
    ("wilkinson", "w=5,len=300"),
    ("wilkinson", "r_l=3"),
    ("wilkinson", "r_model=rppd,r_iso=400"),
    // RF HBTs (rf=1: thermal tiling options + BN ring).
    ("npn13G2", "rf=1"),
    ("npn13G2", "m=2,top_metal=m2,rf=1"),
    ("npn13G2", "m=4,rows=2,top_metal=tm2,rf=1"),
    ("npn13G2", "m=3,ballast_r=10,top_metal=m1,rf=1"),
    ("npn13G2", "m=8,top_metal=tm1,taper=3,rf=1"),
    ("npn13G2", "m=6,rows=3,top_metal=m3,ballast_r=15,rf=1"),
    ("npn13G2", "nx=2,topology=cbebc,rf=1"),
    ("npn13G2l", "rf=1,nx=2"),
    ("npn13G2l", "m=2,ballast_r=20,top_metal=m5,rf=1"),
    ("npn13G2l", "m=4,rows=2,top_metal=m2,nx=3,rf=1"),
    ("npn13G2v", "nx=2,m=4,top_metal=tm2,rf=1"),
    ("npn13G2v", "le=5,nx=4,m=16,rows=4,top_metal=tm2,rf=1"),
    // RF MOS options.
    ("sg13_lv_nmos", "w=4,l=0.13,nf=4,dual_gate=1"),
    ("sg13_lv_nmos", "w=4,l=0.13,nf=4,rows=2,cols=2"),
    ("sg13_lv_nmos", "w=4,l=0.13,nf=4,top_metal=tm2"),
    ("sg13_lv_nmos", "w=4,l=0.13,nf=4,guard_ring=double"),
    (
        "sg13_lv_nmos",
        "w=40,l=0.13,nf=20,top_metal=tm2,cols=4,guard_ring=single",
    ),
    ("sg13_lv_pmos", "w=4,l=0.13,nf=4,guard_ring=single"),
    (
        "sg13_lv_pmos",
        "w=4,l=0.13,nf=4,guard_ring=double,top_metal=m5",
    ),
    (
        "sg13_hv_nmos",
        "w=4,l=0.45,nf=4,dual_gate=1,rows=2,cols=2,top_metal=tm2,guard_ring=double",
    ),
    ("sg13_hv_pmos", "w=4,l=0.4,nf=4,rows=2,guard_ring=single"),
    // MOS varactor.
    ("sg13_hv_svaricap", ""),
    ("sg13_hv_svaricap", "w=9.74,l=0.45,nx=4"),
    ("sg13_hv_svaricap", "nx=2,ny=2,m=2"),
];

fn params(spec: &str) -> BTreeMap<String, String> {
    spec.split(',')
        .filter(|s| !s.is_empty())
        .map(|kv| {
            let (k, v) = kv
                .split_once('=')
                .unwrap_or_else(|| panic!("bad param '{kv}'"));
            (k.to_owned(), v.to_owned())
        })
        .collect()
}

fn label(kind: &str, spec: &str) -> String {
    format!("{kind}[{spec}]")
}

fn gen_point(kind: &str, spec: &str) -> GeneratedCell {
    generate(PDK, kind, &params(spec)).unwrap_or_else(|e| panic!("{}: {e}", label(kind, spec)))
}

/// Writes the labelled `TOP` probe of a grid point.
fn write_probe(dir: &Path, kind: &str, spec: &str) -> (PathBuf, ProbeDoc) {
    let rc = recipe(PDK).unwrap_or_else(|e| panic!("{e}"));
    let g = gen_point(kind, spec);
    let probe = probe_doc(rc, &g).unwrap_or_else(|e| panic!("{}: {e}", label(kind, spec)));
    let stem: String = label(kind, spec)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let gds = dir.join(format!("{stem}.gds"));
    std::fs::write(
        &gds,
        gds_bytes(&probe.doc).unwrap_or_else(|e| panic!("{e}")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    (gds, probe)
}

/// Runs `f` over `items` on a small worker pool, keeping input order.
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<Option<R>>> = Mutex::new(items.iter().map(|_| None).collect());
    let workers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(1, 8);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let r = f(item);
                    out.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)[i] = Some(r);
                }
            });
        }
    });
    out.into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .into_iter()
        .map(|r| r.unwrap_or_else(|| panic!("worker result missing")))
        .collect()
}

fn on_grid(p: [i64; 2]) -> bool {
    p[0] % GRID == 0 && p[1] % GRID == 0
}

fn edge_ok(a: [i64; 2], b: [i64; 2]) -> bool {
    let (dx, dy) = ((b[0] - a[0]).abs(), (b[1] - a[1]).abs());
    dx == 0 || dy == 0 || dx == dy
}

#[test]
fn every_rf_kind_is_offered_and_covered() {
    let offered = rustlayout_pcell::kinds(PDK);
    for kind in [
        "npn13G2l",
        "npn13G2v",
        "sg13_hv_svaricap",
        "inductor2",
        "inductor3",
        "xfmr_planar",
        "xfmr_stacked",
        "cap_rfcmim",
        "bondpad",
        "pad_gsg",
        "pgs",
        "cpw",
        "gcpw",
        "msline",
        "coupler_90",
        "wilkinson",
    ] {
        assert!(offered.contains(&kind), "{kind} not offered");
        assert!(
            POINTS.iter().any(|(k, _)| *k == kind),
            "{kind} not in the grid"
        );
    }
}

#[test]
fn rf_geometry_contract() {
    let rules = TechRules::builtin(PDK).unwrap_or_else(|e| panic!("{e}"));
    let rc = recipe(PDK).unwrap_or_else(|e| panic!("{e}"));
    let nmf = rules.gds("nometfiller");
    let ind = rules.gds("ind");
    let metals: Vec<(u16, u16)> = rules.metals.iter().map(|m| rules.gds(&m.name)).collect();
    let mut polys = 0usize;
    for (kind, spec) in POINTS {
        let lb = label(kind, spec);
        let g = gen_point(kind, spec);
        assert_eq!(g, gen_point(kind, spec), "{lb}: not a pure function");
        for s in &g.cell.shapes {
            match &s.geom {
                Geometry::Rect { x0, y0, x1, y1 } => {
                    assert!(
                        on_grid([*x0, *y0]) && on_grid([*x1, *y1]),
                        "{lb}: off-grid rect {:?}",
                        s.geom
                    );
                }
                Geometry::Polygon { pts } => {
                    polys += 1;
                    assert!(pts.len() >= 3, "{lb}: degenerate polygon");
                    for (i, p) in pts.iter().enumerate() {
                        assert!(on_grid(*p), "{lb}: off-grid vertex {p:?}");
                        let q = pts[(i + 1) % pts.len()];
                        assert!(edge_ok(*p, q), "{lb}: non-45 edge {p:?} -> {q:?}");
                    }
                }
                other => panic!("{lb}: unexpected geometry {other:?}"),
            }
        }
        for t in &g.cell.terminals {
            assert!(
                on_grid([t.rect[0], t.rect[1]]) && on_grid([t.rect[2], t.rect[3]]),
                "{lb}: off-grid terminal {}",
                t.name
            );
        }
        if !is_rf_passive(kind) {
            continue;
        }
        let has = |l: (u16, u16)| g.cell.shapes.iter().any(|s| (s.layer, s.purpose) == l);
        assert!(has(nmf), "{lb}: no NoMetFiller");
        if kind.starts_with("inductor") || kind.starts_with("xfmr") {
            assert!(has(ind), "{lb}: no IND marker");
        }
        // Fill keepout over the whole conductor body.
        let probe = probe_doc(rc, &g).unwrap_or_else(|e| panic!("{lb}: {e}"));
        let mut protect = [i64::MAX, i64::MAX, i64::MIN, i64::MIN];
        for s in &g.cell.shapes {
            if !metals.contains(&(s.layer, s.purpose)) {
                continue;
            }
            for r in rustlayout_tech::geom::geometry_rects(&s.geom) {
                protect = [
                    protect[0].min(r[0]),
                    protect[1].min(r[1]),
                    protect[2].max(r[2]),
                    protect[3].max(r[3]),
                ];
            }
        }
        let rep = verify_fill_keepout_doc(&rules, &probe.doc, "TOP", protect);
        assert_eq!(rep.issues(), 0, "{lb}: {:?}", rep.overlay.markers);
        assert!(rep.layers >= 7, "{lb}: {} layers checked", rep.layers);
        // EM ports name drawn terminals and drawn return terminals.
        let hints = em_port_hints(&g);
        assert!(
            !hints.is_empty() || *kind == "pgs",
            "{lb}: no EM port hints"
        );
        let term = |n: &str| g.cell.terminals.iter().any(|t| t.name == n);
        for h in &hints {
            assert!(term(&h.name), "{lb}: EM port {} is not a terminal", h.name);
            for r in &h.reference {
                assert!(term(r), "{lb}: EM reference {r} is not a terminal");
            }
            let e = h.edge;
            assert!(
                e[0] == e[2] || e[1] == e[3],
                "{lb}: EM port {} edge {e:?} is not degenerate",
                h.name
            );
        }
    }
    assert!(polys > 0, "no 45-degree geometry exercised");
}

#[test]
fn rf_pcells_rustdrc_clean() {
    let Some(t) = tools() else { return };
    let dir = scratch("rf-drc");
    let rows = par_map(POINTS, |(kind, spec)| {
        let (gds, _) = write_probe(&dir, kind, spec);
        let rep = run_drc(&t, &gds, PDK, Some("TOP"), None)
            .unwrap_or_else(|e| panic!("{}: {e}", label(kind, spec)));
        (label(kind, spec), rep.total, rep.rule_counts)
    });
    let bad: Vec<_> = rows.iter().filter(|r| r.1 != 0).collect();
    eprintln!(
        "== RF PCells RustDRC: {}/{} clean",
        rows.len() - bad.len(),
        rows.len()
    );
    for (lb, n, rules) in &rows {
        eprintln!("  {lb:<80} drc={n} {rules:?}");
    }
    assert!(bad.is_empty(), "RustDRC violations: {bad:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Expected RustRCX recovery: `(kind, spec, [(model, count)], params every device of the
/// first model carries)`.
type Recovery = (
    &'static str,
    &'static str,
    &'static [(&'static str, usize)],
    &'static [(&'static str, f64)],
);

const RECOVERY: &[Recovery] = &[
    (
        "npn13G2l",
        "rf=1,nx=2,m=2",
        &[("npn13G2l", 2)],
        &[("le", 1.0e-6), ("we", 0.07e-6), ("m", 2.0)],
    ),
    (
        "npn13G2v",
        "nx=2,m=4,top_metal=tm2,rf=1",
        &[("npn13G2v", 4)],
        &[("le", 1.0e-6), ("we", 0.12e-6), ("m", 2.0)],
    ),
    (
        "npn13G2",
        "m=3,ballast_r=10,top_metal=m1,rf=1",
        &[("npn13G2", 3), ("rhigh", 3)],
        &[("le", 0.9e-6), ("we", 0.07e-6)],
    ),
    (
        "npn13G2",
        "m=4,rows=2,top_metal=tm2,rf=1",
        &[("npn13G2", 4)],
        &[("le", 0.9e-6)],
    ),
    (
        "sg13_hv_svaricap",
        "nx=2,ny=2",
        &[("sg13_hv_svaricap", 2)],
        &[("w", 3.74e-6), ("l", 0.8e-6), ("nx", 2.0)],
    ),
    (
        "sg13_hv_svaricap",
        "w=9.74,l=0.45,nx=4",
        &[("sg13_hv_svaricap", 1)],
        &[("w", 9.74e-6), ("l", 0.45e-6), ("nx", 4.0)],
    ),
    (
        "sg13_lv_nmos",
        "w=4,l=0.13,nf=4,dual_gate=1,guard_ring=single",
        &[("sg13_lv_nmos", 8)],
        &[("w", 1.0e-6), ("l", 0.13e-6)],
    ),
    (
        "sg13_lv_nmos",
        "w=4,l=0.13,nf=4,rows=2,cols=2,top_metal=tm2",
        &[("sg13_lv_nmos", 16)],
        &[("w", 1.0e-6), ("l", 0.13e-6)],
    ),
];

#[test]
fn rf_devices_recovered_by_rustrcx() {
    let Some(t) = tools() else { return };
    let dir = scratch("rf-pex");
    for (kind, spec, models, want) in RECOVERY {
        let lb = label(kind, spec);
        let (gds, probe) = write_probe(&dir, kind, spec);
        let sp = gds.with_extension("sp");
        let rep = run_pex(
            &t,
            &gds,
            PDK,
            &PexOptions {
                cell: Some("TOP"),
                expected_ports: Some(&probe.ports),
                mode: Some("devices"),
                out_spice: Some(&sp),
                out_spef: None,
            },
        )
        .unwrap_or_else(|e| panic!("{lb}: {e}"));
        let net = rep.netlist.unwrap_or_else(|| panic!("{lb}: no netlist"));
        let devs: Vec<_> = net
            .devices
            .iter()
            .filter(|d| !d.name.to_ascii_lowercase().starts_with("rp"))
            .collect();
        let mut got: BTreeMap<String, usize> = BTreeMap::new();
        for d in &devs {
            *got.entry(d.model.to_ascii_lowercase()).or_default() += 1;
        }
        let expect: BTreeMap<String, usize> = models
            .iter()
            .map(|(m, n)| (m.to_ascii_lowercase(), *n))
            .collect();
        eprintln!("PEX {lb}: {got:?}");
        assert_eq!(got, expect, "{lb}");
        for d in devs
            .iter()
            .filter(|d| d.model.eq_ignore_ascii_case(models[0].0))
        {
            for (k, v) in *want {
                let x = d
                    .params
                    .iter()
                    .find(|(pk, _)| pk.eq_ignore_ascii_case(k))
                    .map_or(f64::NAN, |(_, x)| *x);
                assert!(
                    (x - v).abs() <= v.abs() * 0.01,
                    "{lb}: {} {k} = {x:e}, expected {v:e}",
                    d.name
                );
            }
        }
        if spec.contains("dual_gate=1") {
            // Cascode stack: G1 devices sit between S and the internal node, G2 between the
            // internal node and D.
            for d in &devs {
                let (sd, g) = ([&d.nodes[0], &d.nodes[2]], d.nodes[1].as_str());
                let want = match g {
                    "G1" => "S",
                    "G2" => "D",
                    other => panic!("{lb}: {} gate on {other}", d.name),
                };
                assert!(
                    sd.iter().any(|n| *n == want),
                    "{lb}: {} {:?}",
                    d.name,
                    d.nodes
                );
                assert!(
                    sd.iter()
                        .all(|n| !["S", "D"].contains(&n.as_str()) || *n == want),
                    "{lb}: {} shorts the stack {:?}",
                    d.name,
                    d.nodes
                );
            }
        }
        assert_eq!(net.ports.len(), probe.ports.len(), "{lb}: ports");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `$RUSTLAYOUT_RUSTEMS`, then `<ancestor>/.work/target/RustEMS/release/rustems`, then `PATH`.
fn rustems_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RUSTLAYOUT_RUSTEMS").map(PathBuf::from) {
        return p.is_file().then_some(p);
    }
    let exe = if cfg!(windows) {
        "rustems.exe"
    } else {
        "rustems"
    };
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .ancestors()
        .map(|d| d.join(".work/target/RustEMS/release").join(exe))
        .find(|p| p.is_file())
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|d| d.join(exe))
                .find(|p| p.is_file())
        })
}

#[test]
fn rustems_inspects_rf_passives() {
    let Some(bin) = rustems_bin() else {
        assert!(
            std::env::var_os("RUSTLAYOUT_REQUIRE_TOOLS").is_none(),
            "rustems binary required but not found"
        );
        eprintln!("SKIP: rustems not built (.work/target/RustEMS/release)");
        return;
    };
    let dir = scratch("rf-ems");
    for (kind, spec) in [
        ("inductor2", ""),
        ("xfmr_stacked", ""),
        ("cpw", "variant=straight"),
    ] {
        let lb = label(kind, spec);
        let (gds, probe) = write_probe(&dir, kind, spec);
        let out = Command::new(&bin)
            .args([
                "inspect",
                "--stackup",
                "ihp-sg13g2",
                "--top-cell",
                "TOP",
                "--format",
                "json",
                "-q",
            ])
            .arg(&gds)
            .output()
            .unwrap_or_else(|e| panic!("{lb}: cannot run rustems: {e}"));
        let text = String::from_utf8_lossy(&out.stdout);
        let v: serde_json::Value = serde_json::from_str(&text[text.find('{').unwrap_or(0)..])
            .unwrap_or_else(|e| {
                panic!(
                    "{lb}: rustems JSON: {e}: {text} {}",
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        assert_eq!(v["ok"], serde_json::Value::Bool(true), "{lb}: {v}");
        let p = &v["payload"];
        let n = |k: &str| p[k].as_u64().unwrap_or(0);
        eprintln!(
            "RUSTEMS {lb}: conductors={} vias={} ports={} (labels {}) triangles={} unknowns={}",
            n("conductors"),
            n("vias"),
            n("ports"),
            probe.ports.len(),
            n("mesh_triangles"),
            n("total_unknowns")
        );
        let g = gen_point(kind, spec);
        let signal = em_port_hints(&g).len() as u64;
        assert!(n("conductors") >= 1, "{lb}: {p}");
        assert!(n("ports") >= signal, "{lb}: {p}");
        assert!(n("total_unknowns") > 0, "{lb}: {p}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// KLayout and the IHP deck, or `None` (skipped) unless `RUSTLAYOUT_REQUIRE_KLAYOUT` is set.
fn klayout_setup() -> Option<(PathBuf, PathBuf)> {
    let deck = std::env::var_os("IHP_PDK_ROOT")
        .map(|r| PathBuf::from(r).join("libs.tech/klayout/tech/drc/ihp-sg13g2.drc"))
        .filter(|p| p.is_file());
    let bin = std::env::var_os("KLAYOUT_BIN")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|d| d.join("klayout"))
                .find(|p| p.is_file())
        });
    match (bin, deck) {
        (Some(b), Some(d)) => Some((b, d)),
        _ => {
            assert!(
                std::env::var_os("RUSTLAYOUT_REQUIRE_KLAYOUT").is_none(),
                "klayout and $IHP_PDK_ROOT required but not found"
            );
            eprintln!("SKIP: KLayout IHP DRC needs $IHP_PDK_ROOT and klayout");
            None
        }
    }
}

/// Category counts of a KLayout report database.
fn lyrdb_counts(path: &Path) -> BTreeMap<String, u64> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    let items = text.split_once("<items>").map_or("", |(_, r)| r);
    let mut out = BTreeMap::new();
    for chunk in items.split("<category>").skip(1) {
        let cat = chunk.split("</category>").next().unwrap_or("");
        *out.entry(cat.trim_matches('\'').to_owned()).or_default() += 1;
    }
    out
}

#[test]
fn rf_pcells_klayout_ihp_drc() {
    let Some((bin, deck)) = klayout_setup() else {
        return;
    };
    let dir = scratch("rf-klayout");
    let rows = par_map(POINTS, |(kind, spec)| {
        let (gds, _) = write_probe(&dir, kind, spec);
        let report = gds.with_extension("lyrdb");
        let mut cmd = Command::new(&bin);
        cmd.arg("-b").arg("-r").arg(&deck);
        for (k, v) in [
            ("input", gds.to_string_lossy().into_owned()),
            ("topcell", "TOP".to_owned()),
            ("report", report.to_string_lossy().into_owned()),
            ("feol", "true".to_owned()),
            ("beol", "true".to_owned()),
            ("density", "false".to_owned()),
            ("offgrid", "true".to_owned()),
            ("sanityRules", "false".to_owned()),
            ("table_name", "all".to_owned()),
            // The points already run in parallel, and KLayout's thread pool can lock up.
            ("threads", "1".to_owned()),
        ] {
            cmd.arg("-rd").arg(format!("{k}={v}"));
        }
        let out = cmd
            .output()
            .unwrap_or_else(|e| panic!("{}: cannot run klayout: {e}", label(kind, spec)));
        assert!(
            report.is_file(),
            "{}: klayout wrote no report: {}",
            label(kind, spec),
            String::from_utf8_lossy(&out.stderr)
        );
        let counts = lyrdb_counts(&report);
        (label(kind, spec), counts.values().sum::<u64>(), counts)
    });
    let bad: Vec<_> = rows.iter().filter(|r| r.1 != 0).collect();
    eprintln!(
        "== RF PCells KLayout IHP DRC: {}/{} clean",
        rows.len() - bad.len(),
        rows.len()
    );
    for (lb, n, c) in &rows {
        eprintln!("  KLAYOUT {lb:<80} {n} {c:?}");
    }
    assert!(bad.is_empty(), "KLayout IHP DRC violations: {bad:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
