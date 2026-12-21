// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! DC electromigration (EM) check for RF / power routing.
//!
//! Every conductor segment carries a DC current along its long axis; its current density is the
//! current over the drawn width (`mA / um`), compared against a per-metal limit. Every via
//! array carries a current shared by its cuts, compared against a per-cut limit. Violations
//! are emitted as `rustlayout.overlay.v1` markers of category `em_violation`.
//!
//! [`EmLimits::conservative`] holds deliberately conservative DC limits for the IHP SG13G2
//! stack (thin Metal1..Metal5, thick TopMetal1 / TopMetal2) and a generic thin / thick split
//! for other stacks. They are design-guard defaults, not foundry signoff values: projects
//! override them with [`EmLimits::with_metal`] / [`EmLimits::with_cut`].

use std::collections::BTreeMap;

use rustlayout_core::{
    LayoutOverlay, MarkerSeverity, OverlayKind, OverlayMarker, overlay::OverlaySchema,
};

use crate::geom::Rect;
use crate::rules::TechRules;

/// Per-layer DC current limits.
#[derive(Debug, Clone, PartialEq)]
pub struct EmLimits {
    /// Deck metal name -> maximum DC current density (mA per um of width).
    pub metal_ma_per_um: BTreeMap<String, f64>,
    /// Deck cut name -> maximum DC current per cut (mA).
    pub cut_ma: BTreeMap<String, f64>,
}

impl EmLimits {
    /// Conservative defaults for every metal and cut of `rules` (see the module docs).
    #[must_use]
    pub fn conservative(rules: &TechRules) -> Self {
        let mut metal_ma_per_um = BTreeMap::new();
        let n = rules.metals.len();
        for (i, m) in rules.metals.iter().enumerate() {
            let v = match m.name.as_str() {
                "m1" => 1.0,
                "tm1" => 4.76,
                "tm2" => 7.1,
                // Generic stacks: the topmost two metals are the thick ones.
                _ if i + 2 >= n && !m.name.starts_with('m') => 4.76,
                _ => 1.17,
            };
            metal_ma_per_um.insert(m.name.clone(), v);
        }
        let mut cut_ma = BTreeMap::new();
        for c in &rules.cuts {
            let v = match c.name.as_str() {
                "tv1" | "topvia1" => 1.4,
                "tv2" | "topvia2" => 4.0,
                _ => 0.4,
            };
            cut_ma.insert(c.name.clone(), v);
        }
        Self {
            metal_ma_per_um,
            cut_ma,
        }
    }

    /// Overrides one metal limit (mA / um).
    #[must_use]
    pub fn with_metal(mut self, name: &str, ma_per_um: f64) -> Self {
        self.metal_ma_per_um.insert(name.to_owned(), ma_per_um);
        self
    }

    /// Overrides one cut limit (mA per cut).
    #[must_use]
    pub fn with_cut(mut self, name: &str, ma: f64) -> Self {
        self.cut_ma.insert(name.to_owned(), ma);
        self
    }
}

/// A conductor segment carrying `current_ma` along its long axis.
#[derive(Debug, Clone, PartialEq)]
pub struct EmSegment {
    /// Deck metal name (`m1`, `tm2`, ...).
    pub metal: String,
    /// Segment rectangle (DBU = nm).
    pub rect: Rect,
    /// DC current (mA, magnitude).
    pub current_ma: f64,
    /// Explicit current-carrying width (nm); `None` = the rectangle's short side.
    pub width_nm: Option<i64>,
}

/// A via array of `cuts` cuts carrying `current_ma`.
#[derive(Debug, Clone, PartialEq)]
pub struct EmVia {
    /// Deck cut name (`v1`, `tv2`, ...).
    pub cut: String,
    /// Array bounding box (DBU = nm).
    pub rect: Rect,
    /// Number of cuts sharing the current.
    pub cuts: u32,
    /// DC current (mA, magnitude).
    pub current_ma: f64,
}

/// Result of [`check_dc_em`].
#[derive(Debug, Clone)]
pub struct DcEmReport {
    /// `rustlayout.overlay.v1` markers (kind `generic`, category `em_violation`).
    pub overlay: LayoutOverlay,
    /// Segments and vias checked.
    pub checked: usize,
    /// Worst utilisation (current / limit) seen; `> 1` means a violation.
    pub worst_ratio: f64,
}

impl DcEmReport {
    /// Violation count.
    #[must_use]
    pub fn violations(&self) -> usize {
        self.overlay.markers.len()
    }
}

/// Checks DC current density of `segments` and per-cut current of `vias` against `limits`.
/// A layer without a limit is reported as a warning marker (`em_unknown_layer`).
#[must_use]
pub fn check_dc_em(limits: &EmLimits, segments: &[EmSegment], vias: &[EmVia]) -> DcEmReport {
    let mut markers = Vec::new();
    let mut worst = 0.0f64;
    for s in segments {
        let short = (s.rect[2] - s.rect[0]).min(s.rect[3] - s.rect[1]);
        let w_nm = s.width_nm.unwrap_or(short).max(1);
        let w_um = w_nm as f64 / 1000.0;
        let j = s.current_ma.abs() / w_um;
        match limits.metal_ma_per_um.get(&s.metal) {
            Some(&lim) => {
                let ratio = j / lim;
                worst = worst.max(ratio);
                if ratio > 1.0 {
                    markers.push(OverlayMarker {
                        bbox_dbu: s.rect,
                        severity: MarkerSeverity::Error,
                        category: "em_violation".into(),
                        label: format!(
                            "{}: {:.3} mA over {:.3} um = {:.3} mA/um > {:.3} mA/um (needs >= {:.3} um)",
                            s.metal,
                            s.current_ma.abs(),
                            w_um,
                            j,
                            lim,
                            s.current_ma.abs() / lim
                        ),
                        value: Some(j),
                    });
                }
            }
            None => markers.push(OverlayMarker {
                bbox_dbu: s.rect,
                severity: MarkerSeverity::Warning,
                category: "em_unknown_layer".into(),
                label: format!("{}: no DC EM limit", s.metal),
                value: Some(j),
            }),
        }
    }
    for v in vias {
        let per = v.current_ma.abs() / f64::from(v.cuts.max(1));
        match limits.cut_ma.get(&v.cut) {
            Some(&lim) => {
                let ratio = per / lim;
                worst = worst.max(ratio);
                if ratio > 1.0 {
                    let need = (v.current_ma.abs() / lim).ceil();
                    markers.push(OverlayMarker {
                        bbox_dbu: v.rect,
                        severity: MarkerSeverity::Error,
                        category: "em_violation".into(),
                        label: format!(
                            "{}: {:.3} mA over {} cuts = {:.3} mA/cut > {:.3} mA/cut (needs >= {need} cuts)",
                            v.cut,
                            v.current_ma.abs(),
                            v.cuts,
                            per,
                            lim
                        ),
                        value: Some(per),
                    });
                }
            }
            None => markers.push(OverlayMarker {
                bbox_dbu: v.rect,
                severity: MarkerSeverity::Warning,
                category: "em_unknown_layer".into(),
                label: format!("{}: no DC EM limit", v.cut),
                value: Some(per),
            }),
        }
    }
    DcEmReport {
        overlay: LayoutOverlay {
            schema: OverlaySchema::V1,
            kind: OverlayKind::Generic,
            title: "DC electromigration".into(),
            dbu_per_micron: 1000.0,
            heatmap: None,
            markers,
            frames: Vec::new(),
        },
        checked: segments.len() + vias.len(),
        worst_ratio: worst,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_m1_fails_wide_tm2_passes() {
        let t = TechRules::builtin("ihp-sg13g2").unwrap_or_else(|e| panic!("{e}"));
        let lim = EmLimits::conservative(&t);
        let seg = |metal: &str, w: i64| EmSegment {
            metal: metal.into(),
            rect: [0, 0, 100_000, w],
            current_ma: 500.0,
            width_nm: None,
        };
        let bad = check_dc_em(&lim, &[seg("m1", 1000)], &[]);
        assert_eq!(bad.violations(), 1);
        assert_eq!(bad.overlay.markers[0].category, "em_violation");
        assert!(bad.worst_ratio > 100.0);
        let good = check_dc_em(&lim, &[seg("tm2", 80_000)], &[]);
        assert_eq!(good.violations(), 0, "{:?}", good.overlay.markers);
        assert!(good.worst_ratio < 1.0);
        // Vias: 500 mA through 10 TopVia2 cuts fails; through 200 passes.
        let via = |cuts| EmVia {
            cut: "tv2".into(),
            rect: [0, 0, 10_000, 10_000],
            cuts,
            current_ma: 500.0,
        };
        assert_eq!(check_dc_em(&lim, &[], &[via(10)]).violations(), 1);
        assert_eq!(check_dc_em(&lim, &[], &[via(200)]).violations(), 0);
        let json = serde_json::to_string(&bad.overlay).unwrap_or_default();
        assert!(json.contains("rustlayout.overlay.v1") && json.contains("em_violation"));
    }
}
