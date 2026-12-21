// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Dummy-fill keepout verifier for RF structures.
//!
//! An RF passive (inductor, transformer, transmission line, pad) must keep the foundry dummy
//! fill out of its body: every metal of the stack needs fill-exclusion coverage
//! (`<metal>_nofill`, or the PDK-wide `nometfiller` for metals) over the protected box, and no
//! dummy-fill shape (`<layer>_filler`) may sit inside any keepout or inside the protected box.
//! Findings are `rustlayout.overlay.v1` markers of category `fill_keepout_missing` /
//! `fill_in_keepout`.

use rustlayout_core::{
    LayoutOverlay, MarkerSeverity, OverlayKind, OverlayMarker, overlay::OverlaySchema,
};
use rustlayout_edit::LayoutDoc;

use crate::geom::{Rect, flatten};
use crate::rules::{Gds, TechRules};

/// Result of [`verify_fill_keepout`].
#[derive(Debug, Clone)]
pub struct FillKeepoutReport {
    /// `rustlayout.overlay.v1` markers (kind `generic`).
    pub overlay: LayoutOverlay,
    /// Layers checked for keepout coverage.
    pub layers: usize,
    /// Filler shapes examined.
    pub fillers: usize,
}

impl FillKeepoutReport {
    /// Issue count.
    #[must_use]
    pub fn issues(&self) -> usize {
        self.overlay.markers.len()
    }
}

fn clip(a: Rect, b: Rect) -> Option<Rect> {
    let r = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (r[0] < r[2] && r[1] < r[3]).then_some(r)
}

/// `true` when the union of `rects` covers `target` (coordinate compression).
fn covers(rects: &[Rect], target: Rect) -> bool {
    let parts: Vec<Rect> = rects.iter().filter_map(|&r| clip(r, target)).collect();
    let mut xs: Vec<i64> = parts.iter().flat_map(|r| [r[0], r[2]]).collect();
    xs.extend([target[0], target[2]]);
    xs.sort_unstable();
    xs.dedup();
    let mut ys: Vec<i64> = parts.iter().flat_map(|r| [r[1], r[3]]).collect();
    ys.extend([target[1], target[3]]);
    ys.sort_unstable();
    ys.dedup();
    for wx in xs.windows(2) {
        for wy in ys.windows(2) {
            let (cx, cy) = (wx[0], wy[0]);
            if !parts
                .iter()
                .any(|r| r[0] <= cx && cx < r[2] && r[1] <= cy && cy < r[3])
            {
                return false;
            }
        }
    }
    true
}

/// Verifies the fill keepout of `shapes` (flattened `(layer, rect)` pairs) around `protect`.
#[must_use]
pub fn verify_fill_keepout(
    rules: &TechRules,
    shapes: &[(Gds, Rect)],
    protect: Rect,
) -> FillKeepoutReport {
    let of = |g: Option<Gds>| -> Vec<Rect> {
        g.map(|g| {
            shapes
                .iter()
                .filter(|(l, _)| *l == g)
                .map(|(_, r)| *r)
                .collect()
        })
        .unwrap_or_default()
    };
    let global = of(rules.deck.gds("nometfiller"));
    let mut markers = Vec::new();
    let mut layers = 0;
    let mut fillers = 0;
    let names: Vec<(String, bool)> = rules
        .metals
        .iter()
        .map(|m| (m.name.clone(), true))
        .chain([("active".to_owned(), false), ("poly".to_owned(), false)])
        .collect();
    for (name, is_metal) in &names {
        let mut keep = of(rules.nofill(name));
        if *is_metal {
            keep.extend(global.iter().copied());
        }
        if *is_metal && rules.nofill(name).is_some() {
            layers += 1;
            if !covers(&keep, protect) {
                markers.push(OverlayMarker {
                    bbox_dbu: protect,
                    severity: MarkerSeverity::Error,
                    category: "fill_keepout_missing".into(),
                    label: format!("{name}: fill exclusion does not cover the RF structure"),
                    value: None,
                });
            }
        }
        for f in of(rules.filler(name)) {
            fillers += 1;
            if clip(f, protect).is_some() || keep.iter().any(|&k| clip(f, k).is_some()) {
                markers.push(OverlayMarker {
                    bbox_dbu: f,
                    severity: MarkerSeverity::Error,
                    category: "fill_in_keepout".into(),
                    label: format!("{name}: dummy fill inside the RF keepout"),
                    value: None,
                });
            }
        }
    }
    FillKeepoutReport {
        overlay: LayoutOverlay {
            schema: OverlaySchema::V1,
            kind: OverlayKind::Generic,
            title: "RF fill keepout".into(),
            dbu_per_micron: 1000.0,
            heatmap: None,
            markers,
            frames: Vec::new(),
        },
        layers,
        fillers,
    }
}

/// [`verify_fill_keepout`] over the flattened `cell` of `doc`.
#[must_use]
pub fn verify_fill_keepout_doc(
    rules: &TechRules,
    doc: &LayoutDoc,
    cell: &str,
    protect: Rect,
) -> FillKeepoutReport {
    let shapes: Vec<(Gds, Rect)> = flatten(doc, cell, None)
        .into_iter()
        .map(|f| ((f.layer, f.purpose), f.rect))
        .collect();
    verify_fill_keepout(rules, &shapes, protect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covered_clean_and_planted_filler_caught() {
        let t = TechRules::builtin("ihp-sg13g2").unwrap_or_else(|e| panic!("{e}"));
        let protect = [0, 0, 50_000, 50_000];
        let halo = [-5000, -5000, 55_000, 55_000];
        let mut shapes: Vec<(Gds, Rect)> = vec![(t.gds("nometfiller"), halo)];
        for m in &t.metals {
            if let Some(nf) = t.nofill(&m.name) {
                shapes.push((nf, halo));
            }
        }
        let clean = verify_fill_keepout(&t, &shapes, protect);
        assert_eq!(clean.issues(), 0, "{:?}", clean.overlay.markers);
        assert!(clean.layers >= 7);
        let mut planted = shapes.clone();
        planted.push((
            t.filler("m3").unwrap_or((30, 22)),
            [10_000, 10_000, 12_000, 12_000],
        ));
        let bad = verify_fill_keepout(&t, &planted, protect);
        assert_eq!(bad.issues(), 1);
        assert_eq!(bad.overlay.markers[0].category, "fill_in_keepout");
        // Missing exclusion on TopMetal2 (and no NoMetFiller) is reported.
        let partial: Vec<(Gds, Rect)> = shapes
            .iter()
            .filter(|(l, _)| Some(*l) != t.nofill("tm2") && *l != t.gds("nometfiller"))
            .copied()
            .collect();
        let miss = verify_fill_keepout(&t, &partial, protect);
        assert_eq!(miss.issues(), 1, "{:?}", miss.overlay.markers);
        assert_eq!(miss.overlay.markers[0].category, "fill_keepout_missing");
    }
}
