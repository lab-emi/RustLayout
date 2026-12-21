// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Tier 1 drag-time local DRC.
//!
//! Evaluates the main-suite width / spacing / area / enclosure / two-layer-spacing rules of the
//! RustDRC deck exactly on a coordinate-compressed raster of the flattened geometry around a
//! dirty box (expanded by [`TechRules::max_rule_halo_nm`]). Derived layers (`or`, `and`, `not`,
//! `interacting`) are evaluated on the same raster. Manhattan edge-pair semantics; corner-to-
//! corner (Euclidean) spacing, density, antenna, and latch-up are left to the Tier 2 signoff run.

use std::collections::BTreeMap;
use std::time::Instant;

use rustlayout_core::{
    LayoutOverlay, MarkerSeverity, OverlayKind, OverlayMarker, overlay::OverlaySchema,
};
use rustlayout_edit::LayoutDoc;

use crate::deck::{Check, Deck, LayerExpr};
use crate::geom::{FlatRect, Grid, Rect, Region, covered, flatten, grow, overlaps, touches};
use crate::rules::TechRules;

/// Result of a local DRC run.
#[derive(Debug, Clone)]
pub struct LocalDrcReport {
    /// `rustlayout.overlay.v1` markers (kind `drc`).
    pub overlay: LayoutOverlay,
    /// Checked window (dirty box grown by the rule halo).
    pub window: Rect,
    /// Number of flattened rectangles examined.
    pub shapes: usize,
    /// Number of rules evaluated.
    pub rules: usize,
    /// Wall-clock microseconds.
    pub elapsed_us: u128,
}

impl LocalDrcReport {
    /// Violation count.
    #[must_use]
    pub fn violations(&self) -> usize {
        self.overlay.markers.len()
    }
}

struct Ctx<'a> {
    deck: &'a Deck,
    grid: Grid,
    raw: BTreeMap<(u16, u16), Vec<Rect>>,
    cache: BTreeMap<String, Region>,
}

impl Ctx<'_> {
    fn eval(&mut self, name: &str, depth: usize) -> Option<Region> {
        if let Some(r) = self.cache.get(name) {
            return Some(r.clone());
        }
        if depth > 24 {
            return None;
        }
        let expr = self.deck.layers.get(name)?.clone();
        let reg = match expr {
            LayerExpr::Gds {
                gds_layer,
                gds_datatype,
            } => {
                let empty = Vec::new();
                let rects = self.raw.get(&(gds_layer, gds_datatype)).unwrap_or(&empty);
                self.grid.region(rects.iter())
            }
            LayerExpr::Or { a, b } => {
                let (x, y) = (self.eval(&a, depth + 1)?, self.eval(&b, depth + 1)?);
                x.zip(&y, |p, q| p || q)
            }
            LayerExpr::And { a, b } => {
                let (x, y) = (self.eval(&a, depth + 1)?, self.eval(&b, depth + 1)?);
                x.zip(&y, |p, q| p && q)
            }
            LayerExpr::Not { a, b } => {
                let (x, y) = (self.eval(&a, depth + 1)?, self.eval(&b, depth + 1)?);
                x.zip(&y, |p, q| p && !q)
            }
            LayerExpr::Interacting { a, b } => {
                let (x, y) = (self.eval(&a, depth + 1)?, self.eval(&b, depth + 1)?);
                x.interacting(&y)
            }
            LayerExpr::Other => return None,
        };
        self.cache.insert(name.to_owned(), reg.clone());
        Some(reg)
    }

    /// Raw rectangles of a layer expression restricted to its base raw layer (used for
    /// enclosure inner shapes).
    fn boxes(&mut self, name: &str) -> Vec<(Rect, bool)> {
        let Some(reg) = self.eval(name, 0) else {
            return Vec::new();
        };
        reg.component_boxes(&self.grid)
            .into_iter()
            .map(|(b, _, edge)| (b, edge))
            .collect()
    }
}

fn marker(rule: &str, what: String, bbox: Rect) -> OverlayMarker {
    OverlayMarker {
        bbox_dbu: [
            bbox[0],
            bbox[1],
            bbox[2].max(bbox[0] + 1),
            bbox[3].max(bbox[1] + 1),
        ],
        severity: MarkerSeverity::Error,
        category: rule.to_owned(),
        label: format!("{rule}: {what}"),
        value: None,
    }
}

/// Runs Tier 1 local DRC of `cell` around `dirty` (top-cell DBU).
#[must_use]
pub fn check_local_drc(
    doc: &LayoutDoc,
    cell: &str,
    dirty: Rect,
    rules: &TechRules,
) -> LocalDrcReport {
    let t0 = Instant::now();
    let halo = rules.max_rule_halo_nm.min(5_000);
    let window = grow(dirty, halo);
    let context = grow(window, halo);
    let flat: Vec<FlatRect> = flatten(doc, cell, Some(context));
    let mut raw: BTreeMap<(u16, u16), Vec<Rect>> = BTreeMap::new();
    for f in &flat {
        raw.entry((f.layer, f.purpose)).or_default().push(f.rect);
    }
    let mut ctx = Ctx {
        deck: &rules.deck,
        grid: Grid::new(context, flat.iter().map(|f| &f.rect)),
        raw,
        cache: BTreeMap::new(),
    };
    let mut markers = Vec::new();
    let mut evaluated = 0;
    let in_window = |r: Rect| touches(window, r);
    for rule in rules.deck.main_rules() {
        let id = rule.id.as_str();
        match &rule.check {
            Check::MinWidth { layer, min_nm } => {
                let Some(reg) = ctx.eval(layer, 0) else {
                    continue;
                };
                evaluated += 1;
                width_runs(&ctx.grid, &reg, *min_nm, id, &mut markers, in_window);
            }
            Check::MinSpacing {
                layer,
                min_nm,
                include_notch,
            } => {
                let Some(reg) = ctx.eval(layer, 0) else {
                    continue;
                };
                evaluated += 1;
                spacing_runs(
                    &ctx.grid,
                    &reg,
                    *min_nm,
                    *include_notch,
                    id,
                    &mut markers,
                    in_window,
                );
            }
            Check::MinArea { layer, min_nm2 } => {
                let Some(reg) = ctx.eval(layer, 0) else {
                    continue;
                };
                evaluated += 1;
                for (b, area, at_edge) in reg.component_boxes(&ctx.grid) {
                    if !at_edge && area < i128::from(*min_nm2) && in_window(b) {
                        markers.push(marker(id, format!("area {area} nm^2 < {min_nm2} nm^2"), b));
                    }
                }
            }
            Check::Enclosure {
                outer,
                inner,
                min_nm,
                opposite_nm,
            } => {
                let Some(out_reg) = ctx.eval(outer, 0) else {
                    continue;
                };
                evaluated += 1;
                let outer_rects = region_rects(&ctx.grid, &out_reg);
                let opp = opposite_nm.unwrap_or(*min_nm);
                for (b, at_edge) in ctx.boxes(inner) {
                    if at_edge || !in_window(b) {
                        continue;
                    }
                    let base = grow(b, *min_nm);
                    let ok = if *min_nm == 0 && opp == 0 {
                        covered(b, &outer_rects)
                    } else if opp > *min_nm {
                        let hx = [b[0] - opp, b[1] - min_nm, b[2] + opp, b[3] + min_nm];
                        let vy = [b[0] - min_nm, b[1] - opp, b[2] + min_nm, b[3] + opp];
                        covered(hx, &outer_rects) || covered(vy, &outer_rects)
                    } else {
                        covered(base, &outer_rects)
                    };
                    if !ok {
                        markers.push(marker(
                            id,
                            format!("{outer} must enclose {inner} by {min_nm}/{opp} nm"),
                            b,
                        ));
                    }
                }
            }
            Check::TwoLayerSpacing {
                a,
                b,
                min_nm,
                allow_interaction,
            } => {
                let (Some(ra), Some(rb)) = (ctx.eval(a, 0), ctx.eval(b, 0)) else {
                    continue;
                };
                evaluated += 1;
                let ia = region_rects(&ctx.grid, &ra);
                let ib = region_rects(&ctx.grid, &rb);
                let touching_a = if *allow_interaction {
                    Some(ra.interacting(&rb))
                } else {
                    None
                };
                let touching_rects = touching_a
                    .map(|t| region_rects(&ctx.grid, &t))
                    .unwrap_or_default();
                for x in &ia {
                    if touching_rects.iter().any(|t| overlaps(*t, *x)) {
                        continue;
                    }
                    for y in &ib {
                        if overlaps(*x, *y) {
                            continue;
                        }
                        let gx = (y[0] - x[2]).max(x[0] - y[2]);
                        let gy = (y[1] - x[3]).max(x[1] - y[3]);
                        let facing = (gx >= 0 && gy < 0) || (gy >= 0 && gx < 0);
                        let d = gx.max(gy);
                        if facing && d < *min_nm {
                            let bb = [
                                x[0].min(y[0]).max(x[0].max(y[0]) - d),
                                x[1].min(y[1]).max(x[1].max(y[1]) - d),
                                x[2].max(y[2]).min(x[2].min(y[2]) + d),
                                x[3].max(y[3]).min(x[3].min(y[3]) + d),
                            ];
                            if in_window(bb) {
                                markers.push(marker(
                                    id,
                                    format!("{a} to {b} spacing {d} nm < {min_nm} nm"),
                                    bb,
                                ));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    markers
        .sort_by(|p, q| (p.category.as_str(), p.bbox_dbu).cmp(&(q.category.as_str(), q.bbox_dbu)));
    markers.dedup_by(|p, q| p.category == q.category && p.bbox_dbu == q.bbox_dbu);
    LocalDrcReport {
        overlay: LayoutOverlay {
            schema: OverlaySchema::V1,
            kind: OverlayKind::Drc,
            title: format!("Local DRC ({})", rules.pdk),
            dbu_per_micron: f64::from(rules.dbu_per_um),
            heatmap: None,
            markers,
            frames: Vec::new(),
        },
        window,
        shapes: flat.len(),
        rules: evaluated,
        elapsed_us: t0.elapsed().as_micros(),
    }
}

/// Maximal horizontal strips of a region as rectangles.
fn region_rects(grid: &Grid, reg: &Region) -> Vec<Rect> {
    reg.h_runs()
        .into_iter()
        .map(|r| {
            [
                grid.xs[r.lo],
                grid.ys[r.band],
                grid.xs[r.hi],
                grid.ys[r.band + 1],
            ]
        })
        .collect()
}

fn width_runs(
    grid: &Grid,
    reg: &Region,
    min: i64,
    id: &str,
    out: &mut Vec<OverlayMarker>,
    in_window: impl Fn(Rect) -> bool,
) {
    let (nx, ny) = (grid.nx(), grid.ny());
    for r in reg.h_runs() {
        if r.lo == 0 || r.hi == nx {
            continue;
        }
        let (x0, x1) = (grid.xs[r.lo], grid.xs[r.hi]);
        let b = [x0, grid.ys[r.band], x1, grid.ys[r.band + 1]];
        if x1 - x0 < min && in_window(b) {
            out.push(marker(id, format!("width {} nm < {min} nm", x1 - x0), b));
        }
    }
    for r in reg.v_runs() {
        if r.lo == 0 || r.hi == ny {
            continue;
        }
        let (y0, y1) = (grid.ys[r.lo], grid.ys[r.hi]);
        let b = [grid.xs[r.band], y0, grid.xs[r.band + 1], y1];
        if y1 - y0 < min && in_window(b) {
            out.push(marker(id, format!("width {} nm < {min} nm", y1 - y0), b));
        }
    }
}

fn spacing_runs(
    grid: &Grid,
    reg: &Region,
    min: i64,
    include_notch: bool,
    id: &str,
    out: &mut Vec<OverlayMarker>,
    in_window: impl Fn(Rect) -> bool,
) {
    let (label, _) = reg.components();
    let nx = grid.nx();
    let comp = |i: usize, j: usize| label[j * nx + i];
    let h = reg.h_runs();
    for w in h.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a.band != b.band {
            continue;
        }
        let (x0, x1) = (grid.xs[a.hi], grid.xs[b.lo]);
        if x1 - x0 >= min {
            continue;
        }
        if !include_notch && comp(a.hi - 1, a.band) == comp(b.lo, b.band) {
            continue;
        }
        let bb = [x0, grid.ys[a.band], x1, grid.ys[a.band + 1]];
        if in_window(bb) {
            out.push(marker(id, format!("spacing {} nm < {min} nm", x1 - x0), bb));
        }
    }
    let v = reg.v_runs();
    for w in v.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a.band != b.band {
            continue;
        }
        let (y0, y1) = (grid.ys[a.hi], grid.ys[b.lo]);
        if y1 - y0 >= min {
            continue;
        }
        if !include_notch && comp(a.band, a.hi - 1) == comp(b.band, b.lo) {
            continue;
        }
        let bb = [grid.xs[a.band], y0, grid.xs[a.band + 1], y1];
        if in_window(bb) {
            out.push(marker(id, format!("spacing {} nm < {min} nm", y1 - y0), bb));
        }
    }
}

#[cfg(test)]
mod tests {
    use rustlayout_edit::{EditBatch, EditSession, LayoutOp};

    use super::*;

    fn rect_op(layer: u16, r: Rect) -> LayoutOp {
        LayoutOp::AddRect {
            cell: "top".into(),
            uid: None,
            layer,
            purpose: 0,
            rect: r,
            net: None,
        }
    }

    #[test]
    fn flags_metal1_width_spacing_and_via_enclosure() {
        let doc = LayoutDoc::new("top", Some("ihp-sg13g2".into()), 1000)
            .unwrap_or_else(|e| panic!("{e}"));
        let mut s = EditSession::new(doc).unwrap_or_else(|e| panic!("{e}"));
        let ops = vec![
            rect_op(8, [0, 0, 120, 1000]),     // M1.a width 120 < 160
            rect_op(8, [220, 0, 1220, 1000]),  // M1.b spacing 100 < 180
            rect_op(19, [500, 400, 690, 590]), // via1 inside m1, no m2 => M2.c fails
            rect_op(10, [3000, 0, 3300, 400]), // M2.d area 120000 < 144000
        ];
        let batch = EditBatch::new(s.revision().to_owned(), ops);
        s.apply_batch(batch).unwrap_or_else(|e| panic!("{e}"));
        let rules = TechRules::builtin("ihp").unwrap_or_else(|e| panic!("{e}"));
        let rep = check_local_drc(s.doc(), "top", [0, 0, 3300, 1000], &rules);
        let cats: Vec<&str> = rep
            .overlay
            .markers
            .iter()
            .map(|m| m.category.as_str())
            .collect();
        for want in ["M1.a", "M1.b", "M2.c", "M2.d"] {
            assert!(cats.contains(&want), "missing {want} in {cats:?}");
        }
        assert!(!cats.contains(&"V1.c"), "{cats:?}");
    }
}
