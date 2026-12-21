// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RF-PA flow Phase 0 (B1, B10) and Phase 1: explicit, case-insensitive PDK model dispatch in
//! the SDL binder. Thick-oxide MOS bind to their own PCells, unknown or not-yet-generated
//! models fail closed with `RLAYOUT_UNSUPPORTED_DEVICE` naming the exact model (never a silent
//! thin-oxide or plain-MIM substitute), and IHP `cap_cmim` binds from `w` / `l` as well as `c`.
//! Since Phase 1 the RF HBTs, `cap_rfcmim`, and the MOS varactor bind to their own PCells.

#![deny(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rustlayout_sdl::bind::{BindOptions, Binding, UNSUPPORTED_DEVICE, bind, bound_netlist};
use rustlayout_sdl::netlist::{DevKind, Netlist, parse_rschem, parse_spice};

const IHP: &str = "ihp-sg13g2";

fn deck(body: &str) -> Netlist {
    parse_spice(&format!(".subckt top a b c d\n{body}\n.ends top\n")).unwrap()
}

fn bind_one(pdk: &str, line: &str) -> Result<Binding, String> {
    let flat = deck(line).flatten("top").unwrap();
    assert_eq!(flat.devices.len(), 1, "{line}");
    bind(pdk, &flat.devices[0], &BindOptions::default())
}

fn rejects(pdk: &str, line: &str, model: &str) {
    let err = bind_one(pdk, line).expect_err(line);
    assert!(
        err.starts_with(&format!("{UNSUPPORTED_DEVICE}: {model} ")),
        "{line}: {err}"
    );
}

#[test]
fn thick_oxide_mos_bind_to_their_own_pcells() {
    for (line, kind) in [
        ("M1 a b c d sg13_hv_nmos w=2u l=0.45u", "sg13_hv_nmos"),
        ("M1 a b c d SG13_HV_NMOS w=2u l=0.45u", "sg13_hv_nmos"),
        ("M1 a b c d sg13_hv_pmos w=2u l=0.4u", "sg13_hv_pmos"),
        ("M1 a b c d sg13_lv_nmos w=2u l=0.13u", "sg13_lv_nmos"),
        ("M1 a b c d Sg13_Lv_Pmos w=2u l=0.13u", "sg13_lv_pmos"),
        // Documented generic aliases resolve to the PDK's thin-oxide default.
        ("M1 a b c d nmos w=2u l=0.13u", "sg13_lv_nmos"),
        ("XM1 a b c d sg13_hv_nmos w=2u l=0.45u", "sg13_hv_nmos"),
    ] {
        let b = bind_one(IHP, line).unwrap_or_else(|e| panic!("{line}: {e}"));
        assert_eq!((b.class, b.kind.as_str()), (DevKind::Mos, kind), "{line}");
        let g = rustlayout_pcell::generate(IHP, &b.kind, &b.params)
            .unwrap_or_else(|e| panic!("{line}: {e}"));
        let meta = &g.cell.generator.as_ref().unwrap().params;
        assert_eq!(meta["model"], kind, "{line}");
    }
}

#[test]
fn unknown_models_fail_closed_with_the_exact_name() {
    // The B1 regression: an unknown thick-oxide flavour used to become `sg13_lv_nmos`.
    rejects(
        IHP,
        "M1 a b c d sg13_hv_unknown_mos w=2u l=0.45u",
        "sg13_hv_unknown_mos",
    );
    rejects(
        IHP,
        "M1 a b c d sg13_lv_nmos_rf w=2u l=0.13u",
        "sg13_lv_nmos_rf",
    );
    rejects(IHP, "M1 a b c d pmos_5v w=2u l=0.5u", "pmos_5v");
    // Other PDKs keep explicit dispatch and fail closed the same way.
    let b = bind_one("sky130A", "M1 a b c d sky130_fd_pr__nfet_01v8 w=2u l=0.15u").unwrap();
    assert_eq!(b.kind, "sky130_fd_pr__nfet_01v8");
    rejects(
        "sky130A",
        "M1 a b c d sky130_fd_pr__nfet_g5v0d10v5 w=2u l=0.5u",
        "sky130_fd_pr__nfet_g5v0d10v5",
    );
    let b = bind_one("gf180mcuD", "M1 a b c d PFET_03V3 w=2u l=0.28u").unwrap();
    assert_eq!(b.kind, "pfet_03v3");
    rejects("gf180mcuD", "M1 a b c d nfet_06v0 w=2u l=0.7u", "nfet_06v0");
}

#[test]
fn passives_and_hbts_dispatch_explicitly() {
    for (line, kind) in [
        ("XR1 a b rppd r=2k w=0.5u", "rppd"),
        ("XR1 a b RSIL r=20 w=0.5u", "rsil"),
        ("XR1 a b rhigh r=10k w=0.5u", "rhigh"),
        ("R1 a b 10k", "rhigh"),
        ("XQ1 a b c npn13G2 Nx=2", "npn13G2"),
        ("XQ1 a b c npn13G2l Nx=1", "npn13G2l"),
        ("XQ1 a b c NPN13G2V Nx=2 le=2.5u", "npn13G2v"),
        ("XC1 a b c sg13_hv_svaricap w=3u l=0.6u", "sg13_hv_svaricap"),
    ] {
        let b = bind_one(IHP, line).unwrap_or_else(|e| panic!("{line}: {e}"));
        assert_eq!(b.kind, kind, "{line}");
        rustlayout_pcell::generate(IHP, &b.kind, &b.params)
            .unwrap_or_else(|e| panic!("{line}: {e}"));
    }
    // An explicit resistor model is never replaced by the default high-R poly.
    rejects(IHP, "XR1 a b rpoly_x r=1k w=0.5u", "rpoly_x");
    // Recognized device families without a generator still fail closed by exact name.
    rejects(IHP, "XQ1 a b c npn13G2x Nx=1", "npn13G2x");
    rejects(IHP, "XQ1 a b c d e npn13G2v_5t Nx=1", "npn13G2v_5t");
    rejects(
        IHP,
        "XC1 a b c sg13_lv_svaricap w=3u l=0.6u",
        "sg13_lv_svaricap",
    );
}

#[test]
fn cap_cmim_binds_from_w_l_and_cap_rfcmim_binds_its_own_pcell() {
    // B10: `w` / `l` (PDK MIM convention) as well as `c`.
    let b = bind_one(IHP, "XC1 a b cap_cmim w=10u l=12u").unwrap();
    assert_eq!(b.kind, "cap_cmim");
    assert_eq!(
        (b.params["w"].as_str(), b.params["l"].as_str()),
        ("10", "12")
    );
    let c: f64 = b.params["c"].parse().unwrap();
    assert!(c > 0.0);
    let by_value = bind_one(IHP, "XC1 a b CAP_CMIM c=150f").unwrap();
    assert_eq!(by_value.kind, "cap_cmim");
    assert_eq!(by_value.params["c"], "150");
    // m = 1 is accepted; arrays are not silently collapsed into one plate.
    assert!(bind_one(IHP, "XC1 a b cap_cmim w=10u l=12u m=1").is_ok());
    rejects(IHP, "XC1 a b cap_cmim w=10u l=12u m=2", "cap_cmim");
    // The bound-value check targets the nominal C of the requested plate.
    let (text, checks) = bound_netlist(
        IHP,
        &deck("XC1 a b cap_cmim w=10u l=12u"),
        &BindOptions::default(),
    )
    .unwrap();
    assert!(text.contains("XC1 a b cap_cmim w=10u l=12u"), "{text}");
    assert_eq!(checks.len(), 1);
    assert!(checks[0].ok && checks[0].rel_err < 1e-6, "{:?}", checks[0]);
    assert!((checks[0].target - c).abs() < 1e-9);
    // `cap_rfcmim` binds its own PCell (never a plain MIM) from the exact plate `w` / `l`.
    let b = bind_one(IHP, "XC1 a b cap_rfcmim w=10u l=12u").unwrap();
    assert_eq!(b.kind, "cap_rfcmim");
    assert_eq!(
        (b.params["w"].as_str(), b.params["l"].as_str()),
        ("10", "12")
    );
    assert!(!b.conns.contains_key("BN"));
    let b = bind_one(IHP, "XC1 a b c cap_rfcmim w=10u l=12u").unwrap();
    assert_eq!(b.conns["BN"], "c");
    assert!(bind_one(IHP, "XC1 a b cap_rfcmim c=150f").is_err());
    rejects(IHP, "XC1 a b cap_rfcmim w=10u l=12u m=2", "cap_rfcmim");
    let (text, checks) = bound_netlist(
        IHP,
        &deck("XC1 a b c cap_rfcmim w=10u l=12u"),
        &BindOptions::default(),
    )
    .unwrap();
    // RustRCX extracts the RF MIM plate as `cap_cmim` with the exact generated w / l.
    assert!(text.contains("XC1 a b cap_cmim w=10u l=12u"), "{text}");
    assert!(checks[0].ok && checks[0].rel_err < 1e-3, "{:?}", checks[0]);
}

#[test]
fn rschem_pdk_symbols_keep_their_models() {
    let sheet = |symbol: &str, params: &str| {
        format!(
            r#"{{"schema":"rustschem.sheet.v1","name":"top","pdk":"ihp-sg13g2",
               "instances":[{{"refdes":"C1","symbol":"{symbol}","params":{params},
               "pin_nets":{{"P":"a","N":"b"}}}}]}}"#
        )
    };
    let one = |symbol: &str, params: &str| {
        let nl = parse_rschem(&sheet(symbol, params)).unwrap();
        let flat = nl.flatten("top").unwrap();
        assert_eq!(flat.devices.len(), 1, "{symbol}");
        bind(IHP, &flat.devices[0], &BindOptions::default())
    };
    let b = one("ihp:cmim", r#"{"w":"10u","l":"12u"}"#).unwrap();
    assert_eq!(b.kind, "cap_cmim");
    let b = one("ihp:rfcmim", r#"{"w":"10u","l":"12u"}"#).unwrap();
    assert_eq!(b.kind, "cap_rfcmim");
    // `ihp:svaricap` pins `G1 W G2 BN` (not `P` / `N`).
    let nl = parse_rschem(
        r#"{"schema":"rustschem.sheet.v1","name":"top","pdk":"ihp-sg13g2",
            "instances":[{"refdes":"C1","symbol":"ihp:svaricap",
            "params":{"w":"3u","l":"0.6u","Nx":"2"},
            "pin_nets":{"G1":"g1","W":"w","G2":"g2","BN":"sub"}}]}"#,
    )
    .unwrap();
    let flat = nl.flatten("top").unwrap();
    let b = bind(IHP, &flat.devices[0], &BindOptions::default()).unwrap();
    assert_eq!(b.kind, "sg13_hv_svaricap");
    assert_eq!(
        b.conns
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>(),
        ["BN=sub", "G1=g1", "G2=g2", "W=w"]
    );
    assert_eq!(b.params["nx"], "2");
    let err = one("ihp:svaricap_x", r#"{"w":"3u","l":"0.6u"}"#).unwrap_err();
    assert!(
        err.starts_with(&format!("{UNSUPPORTED_DEVICE}: svaricap_x ")),
        "{err}"
    );
    // Generic schematic capacitors stay ideal and bind to the PDK MIM.
    let b = one("analog_basic:cap", r#"{"c":"200f"}"#).unwrap();
    assert_eq!(
        (b.kind.as_str(), b.params["c"].as_str()),
        ("cap_cmim", "200")
    );
}
