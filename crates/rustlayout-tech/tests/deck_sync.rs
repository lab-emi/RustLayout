// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! The vendored decks must stay byte-identical to the RustDRC fixtures (the single source of
//! rule values). Skipped when the sibling RustDRC checkout is absent (standalone clone).

use std::path::PathBuf;

#[test]
fn vendored_decks_match_rustdrc_fixtures() {
    let here = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let upstream = here.join("../../../RustDRC/fixtures/pdk");
    if !upstream.is_dir() {
        eprintln!("RustDRC fixtures not present; skipping deck sync check");
        return;
    }
    for name in [
        "ihp-sg13g2-drc-deck.json",
        "sky130A-drc-deck.json",
        "gf180mcuD-drc-deck.json",
    ] {
        let ours = std::fs::read(here.join("decks").join(name))
            .unwrap_or_else(|e| panic!("vendored {name}: {e}"));
        let theirs =
            std::fs::read(upstream.join(name)).unwrap_or_else(|e| panic!("upstream {name}: {e}"));
        assert!(
            ours == theirs,
            "{name} drifted from RustDRC/fixtures/pdk; re-copy it into crates/rustlayout-tech/decks"
        );
    }
}

#[test]
fn every_builtin_pdk_parses() {
    for pdk in ["ihp-sg13g2", "sky130A", "gf180mcuD"] {
        let t = rustlayout_tech::TechRules::builtin(pdk).unwrap_or_else(|e| panic!("{pdk}: {e}"));
        assert!(!t.metals.is_empty() && !t.cuts.is_empty(), "{pdk}");
        assert_eq!(t.grid, 5, "{pdk}");
    }
}
