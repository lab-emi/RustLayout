// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Shared PCell signoff harness: generate -> GDSII -> real `rustdrc` (main suite) and
//! `rustrcx extract-gds --mode devices --strict-ports` -> device type / parameter recovery.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rustlayout_pcell::probe::{gds_bytes, probe_doc};
use rustlayout_pcell::{generate, recipe};
use rustlayout_tech::{PexOptions, ToolPaths, run_drc, run_pex};

/// Expected recovered devices.
#[derive(Debug, Clone)]
pub struct Expect {
    /// Model name of every recovered device.
    pub model: &'static str,
    /// Device count.
    pub count: usize,
    /// Parameters (SI units) every device must carry (1% tolerance).
    pub params: Vec<(&'static str, f64)>,
}

/// One grid point result.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// Label.
    pub label: String,
    /// DRC violations (main suite).
    pub drc: u64,
    /// Rule counts.
    pub rules: BTreeMap<String, u64>,
    /// Recovery verdict.
    pub recovered: Result<(), String>,
}

impl Outcome {
    /// Pass.
    pub fn ok(&self) -> bool {
        self.drc == 0 && self.recovered.is_ok()
    }
}

/// Located tools, or `None` (test skipped) when the binaries are absent and
/// `RUSTLAYOUT_REQUIRE_TOOLS` is unset.
pub fn tools() -> Option<ToolPaths> {
    let t = ToolPaths::discover(Some(Path::new(env!("CARGO_MANIFEST_DIR"))));
    if t.rustdrc.is_some() && t.rustrcx.is_some() {
        return Some(t);
    }
    assert!(
        std::env::var_os("RUSTLAYOUT_REQUIRE_TOOLS").is_none(),
        "rustdrc/rustrcx binaries required but not found: {t:?}"
    );
    eprintln!("SKIP: rustdrc/rustrcx not built (.work/target/RustDRC|RustRCX/release)");
    None
}

/// Scratch directory unique to this test process.
pub fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rustlayout-pcell-{}-{}", std::process::id(), tag));
    std::fs::create_dir_all(&d).unwrap_or_else(|e| panic!("{e}"));
    d
}

/// Runs one grid point with a fixed expectation.
pub fn check(
    tools: &ToolPaths,
    dir: &Path,
    pdk: &str,
    kind: &str,
    params: &[(&str, &str)],
    expect: &Expect,
) -> Outcome {
    check_with(tools, dir, pdk, kind, params, false, |_| expect.clone())
}

/// Runs one grid point; the expectation is derived from the generator's normalized params.
/// `one_port` labels only the first terminal (for single-net cells such as via stacks).
pub fn check_with(
    tools: &ToolPaths,
    dir: &Path,
    pdk: &str,
    kind: &str,
    params: &[(&str, &str)],
    one_port: bool,
    expect_of: impl Fn(&BTreeMap<String, String>) -> Expect,
) -> Outcome {
    let map: BTreeMap<String, String> = params
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let label = format!(
        "{pdk}/{kind}[{}]",
        params
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let rc = recipe(pdk).unwrap_or_else(|e| panic!("{e}"));
    let generated = match generate(pdk, kind, &map) {
        Ok(g) => g,
        Err(e) => {
            return Outcome {
                label,
                drc: u64::MAX,
                rules: BTreeMap::new(),
                recovered: Err(format!("generate: {e}")),
            };
        }
    };
    // Determinism: a second run is byte-identical.
    let again = generate(pdk, kind, &map).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        generated, again,
        "{label}: generator is not a pure function"
    );
    let meta = generated
        .cell
        .generator
        .as_ref()
        .map(|g| g.params.clone())
        .unwrap_or_default();
    let expect = &expect_of(&meta);
    let mut generated = generated;
    if one_port {
        generated.cell.terminals.truncate(1);
    }
    let probe = probe_doc(rc, &generated).unwrap_or_else(|e| panic!("{label}: {e}"));
    let stem: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let gds = dir.join(format!("{stem}.gds"));
    std::fs::write(
        &gds,
        gds_bytes(&probe.doc).unwrap_or_else(|e| panic!("{e}")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let drc =
        run_drc(tools, &gds, pdk, Some("TOP"), None).unwrap_or_else(|e| panic!("{label}: {e}"));
    let spice = dir.join(format!("{stem}.sp"));
    let recovered = run_pex(
        tools,
        &gds,
        pdk,
        &PexOptions {
            cell: Some("TOP"),
            expected_ports: Some(&probe.ports),
            mode: Some("devices"),
            out_spice: Some(&spice),
            out_spef: None,
        },
    )
    .and_then(|rep| {
        let net = rep.netlist.ok_or("no netlist")?;
        let devs: Vec<_> = net
            .devices
            .iter()
            .filter(|d| !d.name.to_ascii_lowercase().starts_with("rp"))
            .collect();
        if devs.len() != expect.count {
            return Err(format!(
                "expected {} devices, recovered {}: {:?}",
                expect.count,
                devs.len(),
                devs.iter().map(|d| (&d.name, &d.model)).collect::<Vec<_>>()
            ));
        }
        for d in &devs {
            if !d.model.eq_ignore_ascii_case(expect.model) {
                return Err(format!("{}: model {} != {}", d.name, d.model, expect.model));
            }
            for (k, v) in &expect.params {
                let got = d.params.get(*k).copied().unwrap_or(f64::NAN);
                if (got - v).abs() > v.abs() * 0.01 + 1e-15 || got.is_nan() {
                    return Err(format!("{}: {k} = {got:e}, expected {v:e}", d.name));
                }
            }
        }
        if net.ports.len() != probe.ports.len() {
            return Err(format!(
                "ports {:?} != expected {:?}",
                net.ports, probe.ports
            ));
        }
        Ok(())
    });
    Outcome {
        label,
        drc: drc.total,
        rules: drc.rule_counts,
        recovered,
    }
}

/// Prints a pass/fail table and asserts all passed.
pub fn report(title: &str, outcomes: &[Outcome]) {
    let pass = outcomes.iter().filter(|o| o.ok()).count();
    eprintln!("== {title}: {pass}/{} pass", outcomes.len());
    for o in outcomes {
        eprintln!(
            "  {} {:<70} drc={} {}",
            if o.ok() { "PASS" } else { "FAIL" },
            o.label,
            if o.drc == u64::MAX {
                "-".into()
            } else {
                o.drc.to_string()
            },
            match &o.recovered {
                Ok(()) => "recovered".to_owned(),
                Err(e) => e.clone(),
            }
        );
        if o.drc != 0 && o.drc != u64::MAX {
            eprintln!("       rules: {:?}", o.rules);
        }
    }
    assert_eq!(pass, outcomes.len(), "{title}: PCell grid failures");
}

/// Micrometre string from normalized params, as SI metres.
pub fn meta_m(meta: &BTreeMap<String, String>, key: &str) -> f64 {
    meta.get(key)
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(f64::NAN)
        * 1e-6
}

/// Integer from normalized params.
pub fn meta_n(meta: &BTreeMap<String, String>, key: &str) -> usize {
    meta.get(key)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
}
