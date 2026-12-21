// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RF-PA flow Phase 1 (Wave 1B): SDL binding of the IHP SG13G2 RF devices. RF primitives
//! (inductors, transformers, transmission lines, couplers, dividers, pads, ground shields)
//! form their own class and map their signal pins in SPICE order plus one shared ground node,
//! checked against the generated layout's terminals; the RF HBTs bind their substrate node to
//! a drawn `BN` ring only; IHP symbol conventions (`nr_r`, inner diameter `d`, bondpad
//! `shape` / `padtype`) are translated; anything else fails closed by exact model name.

#![deny(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rustlayout_sdl::bind::{BindOptions, Binding, UNSUPPORTED_DEVICE, bind, bound_netlist};
use rustlayout_sdl::netlist::{DevKind, Netlist, parse_rschem, parse_spice};

const IHP: &str = "ihp-sg13g2";

fn deck(body: &str) -> Netlist {
    parse_spice(&format!(".subckt top a b c d e f\n{body}\n.ends top\n")).unwrap()
}

fn bind_one(pdk: &str, line: &str) -> Result<Binding, String> {
    let flat = deck(line).flatten("top").unwrap();
    assert_eq!(flat.devices.len(), 1, "{line}");
    bind(pdk, &flat.devices[0], &BindOptions::default())
}

fn conns(b: &Binding) -> Vec<String> {
    b.conns.iter().map(|(k, v)| format!("{k}={v}")).collect()
}

fn rejects(pdk: &str, line: &str, model: &str) {
    let err = bind_one(pdk, line).expect_err(line);
    assert!(
        err.starts_with(&format!("{UNSUPPORTED_DEVICE}: {model} ")),
        "{line}: {err}"
    );
}

/// Binds, checks class / kind / pin map, and generates the bound PCell.
fn binds(line: &str, kind: &str, want: &[&str]) -> Binding {
    let b = bind_one(IHP, line).unwrap_or_else(|e| panic!("{line}: {e}"));
    assert_eq!(b.kind, kind, "{line}");
    assert_eq!(conns(&b), want, "{line}");
    let g = rustlayout_pcell::generate(IHP, &b.kind, &b.params)
        .unwrap_or_else(|e| panic!("{line}: {e}"));
    for t in b.conns.keys() {
        assert!(
            g.cell.terminals.iter().any(|x| &x.name == t),
            "{line}: bound terminal {t} not drawn"
        );
    }
    b
}

#[test]
fn rf_primitives_bind_with_exact_pin_maps() {
    let b = binds(
        "XL1 a b inductor2 w=5u s=2u d=60u nr_r=2",
        "inductor2",
        &["P1=a", "P2=b"],
    );
    assert_eq!(b.class, DevKind::Rf);
    // IHP symbol convention: `d` is the inner diameter, `nr_r` the turn count.
    assert_eq!(
        (b.params["d_in"].as_str(), b.params["turns"].as_str()),
        ("60u", "2")
    );
    assert!(!b.params.contains_key("d") && !b.params.contains_key("nr_r"));
    binds("XL1 a b IND2 turns=2.5", "inductor2", &["P1=a", "P2=b"]);
    binds(
        "XL1 a b c inductor2 pgs=1",
        "inductor2",
        &["GND=c", "P1=a", "P2=b"],
    );
    binds(
        "XL2 a b c inductor3 w=5u s=2u nr_r=2",
        "inductor3",
        &["CT=c", "P1=a", "P2=b"],
    );
    binds(
        "XT1 a b c d e xfmr_planar ct_p=1",
        "xfmr_planar",
        &["CT_P=c", "P1=a", "P2=b", "P3=d", "P4=e"],
    );
    binds(
        "XT2 a b c d xfmr_stacked",
        "xfmr_stacked",
        &["P1=a", "P2=b", "P3=c", "P4=d"],
    );
}

#[test]
fn tline_couplers_dividers_pads_and_shields() {
    for (line, kind, sig) in [
        ("XW1 a b c cpw len=200", "cpw", 2),
        ("XW1 a b c gcpw len=200", "gcpw", 2),
        ("XW1 a b c msline len=200", "msline", 2),
        ("XW1 a b c d cpw variant=tee", "cpw", 3),
        ("XW1 a b c d e msline variant=cross", "msline", 4),
        ("XK1 a b c d e coupler_90", "coupler_90", 4),
        ("XK1 a b c d e coupler_90 style=lange", "coupler_90", 4),
        ("XD1 a b c d wilkinson", "wilkinson", 3),
    ] {
        let b = bind_one(IHP, line).unwrap_or_else(|e| panic!("{line}: {e}"));
        assert_eq!((b.class, b.kind.as_str()), (DevKind::Rf, kind), "{line}");
        let nodes = ["a", "b", "c", "d", "e"];
        for (i, p) in ["P1", "P2", "P3", "P4"].iter().take(sig).enumerate() {
            assert_eq!(b.conns[*p], nodes[i], "{line}");
        }
        let gnd = nodes[sig];
        let grounds: Vec<_> = b.conns.keys().filter(|k| k.starts_with("GND")).collect();
        assert!(!grounds.is_empty(), "{line}");
        assert!(grounds.iter().all(|g| b.conns[*g] == gnd), "{line}");
    }
    binds(
        "XPAD1 a bondpad size=80u shape=0 padtype=0",
        "bondpad",
        &["PAD=a"],
    );
    let b = binds(
        "XPAD1 a bondpad size=60u shape=1 padtype=dc",
        "bondpad",
        &["PAD=a"],
    );
    assert_eq!(
        (b.params["shape"].as_str(), b.params["padtype"].as_str()),
        ("oct", "dc")
    );
    binds("XPAD1 a b bondpad sub=1", "bondpad", &["PAD=a", "SUB=b"]);
    binds(
        "XPAD2 a b c d pad_gsg sub=1",
        "pad_gsg",
        &["G1=a", "G2=c", "S=b", "SUB=d"],
    );
    binds("XPAD2 a b c pad_gsg", "pad_gsg", &["G1=a", "G2=c", "S=b"]);
    binds("XS1 a pgs", "pgs", &["GND=a"]);
}

#[test]
fn rf_bindings_fail_closed() {
    // Wrong node counts name the generated pin order.
    let err = bind_one(IHP, "XL1 a b inductor2 pgs=1").unwrap_err();
    assert!(err.contains("connects 3 nodes (P1 P2 GND), got 2"), "{err}");
    let err = bind_one(IHP, "XW1 a b msline").unwrap_err();
    assert!(err.contains("connects 3 nodes (P1 P2 GND)"), "{err}");
    assert!(bind_one(IHP, "XT1 a b c d e xfmr_planar").is_err());
    // Unknown family members, other PDKs, arrays, and ungenerated pad options.
    rejects(IHP, "XL1 a b inductor4", "inductor4");
    rejects(IHP, "XK1 a b c d e coupler_lange", "coupler_lange");
    rejects("sky130A", "XL1 a b inductor2", "inductor2");
    rejects(IHP, "XL1 a b inductor2 m=2", "inductor2");
    rejects(IHP, "XPAD1 a bondpad shape=2", "bondpad");
    rejects(IHP, "XPAD1 a bondpad padtype=1", "bondpad");
    assert!(bind_one(IHP, "XL1 a b inductor2 d=40u d_out=100u").is_err());
}

#[test]
fn rf_hbts_bind_the_substrate_to_a_drawn_ring_only() {
    // Default npn13G2 has no ring: `bn` stays a schematic-only node.
    binds(
        "XQ1 a b c d npn13G2 Nx=1",
        "npn13G2",
        &["B=b", "C=a", "E=c"],
    );
    binds(
        "XQ1 a b c d npn13G2 Nx=2 rf=1",
        "npn13G2",
        &["B=b", "BN=d", "C=a", "E=c"],
    );
    binds(
        "XQ2 a b c d npn13G2l Nx=2 le=2u rf=1",
        "npn13G2l",
        &["B=b", "BN=d", "C=a", "E=c"],
    );
    binds(
        "XQ3 a b c d npn13G2v Nx=2 le=2.5u m=4 top_metal=tm2 bn_ring=1",
        "npn13G2v",
        &["B=b", "BN=d", "C=a", "E=c"],
    );
    binds(
        "XQ3 a b c npn13G2v Nx=1",
        "npn13G2v",
        &["B=b", "C=a", "E=c"],
    );
    // Varactor: `G1 W G2 [BN]`, exact w / l, Nx / Ny / m.
    let b = binds(
        "XC1 a b c d sg13_hv_svaricap w=3.74u l=0.8u Nx=2 Ny=2 m=1",
        "sg13_hv_svaricap",
        &["BN=d", "G1=a", "G2=c", "W=b"],
    );
    assert_eq!(
        [
            &b.params["w"],
            &b.params["l"],
            &b.params["nx"],
            &b.params["ny"]
        ],
        ["3.74", "0.8", "2", "2"]
    );
    assert!(bind_one(IHP, "XC1 a b c sg13_hv_svaricap l=0.8u").is_err());
    assert!(bind_one(IHP, "XC1 a b sg13_hv_svaricap w=3u l=0.8u").is_err());
}

#[test]
fn rf_bound_netlist_and_rschem_symbols() {
    let (text, checks) = bound_netlist(
        IHP,
        &deck(
            "XL1 a b inductor2 w=5u d=40u nr_r=2\n\
             XC1 a b c d sg13_hv_svaricap w=3.74u l=0.8u Nx=1\n\
             XQ1 a b c d npn13G2l Nx=2 rf=1\n\
             XPAD1 e bondpad size=80u shape=0 padtype=0",
        ),
        &BindOptions::default(),
    )
    .unwrap();
    for line in [
        "XL1 a b inductor2 d=40u nr_r=2 w=5u",
        "XC1 a b c d sg13_hv_svaricap l=0.8u nx=1 w=3.74u",
        "XQ1 a b c d npn13G2l nx=2 rf=1",
        "XPAD1 e bondpad padtype=0 shape=0 size=80u",
    ] {
        assert!(text.contains(line), "{line}\n{text}");
    }
    assert!(checks.is_empty(), "{checks:?}");
    // IHP RustSchem symbols: inductor `P N [CT]`, bondpad `PAD` (+ un-netlisted `SUB`).
    let nl = parse_rschem(
        r#"{"schema":"rustschem.sheet.v1","name":"top","pdk":"ihp-sg13g2","instances":[
            {"refdes":"L1","symbol":"ihp:inductor3","params":{"w":"5u","s":"2u","nr_r":"2"},
             "pin_nets":{"P":"x","N":"y","CT":"vdd"}},
            {"refdes":"PAD1","symbol":"ihp:bondpad","params":{"size":"80u"},
             "pin_nets":{"PAD":"rfout","SUB":"sub"}},
            {"refdes":"T1","symbol":"ihp:xfmr_planar","params":{"ct_p":"1"},
             "pin_nets":{"P1":"i1","P2":"i2","CTP":"vdd","P3":"o1","P4":"o2"}}]}"#,
    )
    .unwrap();
    let flat = nl.flatten("top").unwrap();
    let got: Vec<Vec<String>> = flat
        .devices
        .iter()
        .map(|d| conns(&bind(IHP, d, &BindOptions::default()).unwrap()))
        .collect();
    assert_eq!(
        got,
        [
            vec!["CT=vdd", "P1=x", "P2=y"],
            vec!["PAD=rfout"],
            vec!["CT_P=vdd", "P1=i1", "P2=i2", "P3=o1", "P4=o2"],
        ]
    );
}
