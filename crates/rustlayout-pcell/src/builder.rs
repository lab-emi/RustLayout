// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Deterministic master-cell builder: flat rectangles (plus, for RF cells, exact 0/45/90-degree
//! polygons and recognition texts) + named terminals -> content-addressed [`GeneratedCell`].
//!
//! Rectangles are streamed first (uids `g00000..`), then polygons, then texts, so a cell that
//! draws only rectangles is byte-identical to the rectangle-only builder it extends.

use std::collections::BTreeMap;

use rustlayout_edit::canonical::{canonical_json, hex};
use rustlayout_edit::{
    CellDoc, EditError, EditResult, ErrorCode, GeneratedCell, GeneratorMeta, Geometry, ShapeRec,
    TerminalRec, TextRec,
};
use rustlayout_tech::Gds;
use sha2::{Digest, Sha256};

/// Generator version folded into every content address (bump on any geometry change).
pub const GENERATOR_VERSION: &str = "rustlayout-pcell/1";

/// `[x0, y0, x1, y1]`.
pub type R = [i64; 4];

/// Accumulates flat master geometry.
#[derive(Debug, Default)]
pub struct Builder {
    rects: Vec<(Gds, R)>,
    polys: Vec<(Gds, Vec<[i64; 2]>)>,
    texts: Vec<(Gds, [i64; 2], String)>,
    terminals: BTreeMap<String, TerminalRec>,
}

/// Twice the signed area of a ring (positive = counter-clockwise).
#[must_use]
pub fn ring_area2(pts: &[[i64; 2]]) -> i128 {
    let n = pts.len();
    (0..n)
        .map(|i| {
            let a = pts[i];
            let b = pts[(i + 1) % n];
            i128::from(a[0]) * i128::from(b[1]) - i128::from(b[0]) * i128::from(a[1])
        })
        .sum()
}

/// Canonical form of a polygon ring: consecutive duplicates and collinear vertices removed,
/// counter-clockwise, starting at the lexicographically smallest vertex. `None` when the ring
/// degenerates (fewer than three vertices or zero area).
#[must_use]
pub fn canonical_ring(pts: &[[i64; 2]]) -> Option<Vec<[i64; 2]>> {
    let mut v: Vec<[i64; 2]> = Vec::with_capacity(pts.len());
    for &p in pts {
        if v.last() != Some(&p) {
            v.push(p);
        }
    }
    while v.len() > 1 && v.first() == v.last() {
        v.pop();
    }
    // Drop collinear vertices until stable.
    loop {
        let n = v.len();
        if n < 3 {
            return None;
        }
        let mut drop = None;
        for i in 0..n {
            let a = v[(i + n - 1) % n];
            let b = v[i];
            let c = v[(i + 1) % n];
            let cross = i128::from(b[0] - a[0]) * i128::from(c[1] - b[1])
                - i128::from(b[1] - a[1]) * i128::from(c[0] - b[0]);
            if cross == 0 {
                drop = Some(i);
                break;
            }
        }
        match drop {
            Some(i) => {
                v.remove(i);
            }
            None => break,
        }
    }
    let area = ring_area2(&v);
    if area == 0 {
        return None;
    }
    if area < 0 {
        v.reverse();
    }
    let start = v
        .iter()
        .enumerate()
        .min_by_key(|(_, p)| **p)
        .map_or(0, |(i, _)| i);
    v.rotate_left(start);
    Some(v)
}

impl Builder {
    /// Empty builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a rectangle (ignored when degenerate).
    pub fn rect(&mut self, layer: Gds, r: R) {
        let r = [
            r[0].min(r[2]),
            r[1].min(r[3]),
            r[0].max(r[2]),
            r[1].max(r[3]),
        ];
        if r[0] < r[2] && r[1] < r[3] {
            self.rects.push((layer, r));
        }
    }

    /// Adds a simple polygon ring (open; the closing vertex is implicit). Axis-aligned
    /// rectangles are stored as rectangles; degenerate rings are ignored.
    pub fn polygon(&mut self, layer: Gds, pts: &[[i64; 2]]) {
        let Some(ring) = canonical_ring(pts) else {
            return;
        };
        if ring.len() == 4 {
            let xs: Vec<i64> = ring.iter().map(|p| p[0]).collect();
            let ys: Vec<i64> = ring.iter().map(|p| p[1]).collect();
            let (x0, x1) = (xs.iter().min().copied(), xs.iter().max().copied());
            let (y0, y1) = (ys.iter().min().copied(), ys.iter().max().copied());
            if let (Some(x0), Some(x1), Some(y0), Some(y1)) = (x0, x1, y0, y1) {
                let rect_like = ring
                    .iter()
                    .all(|p| (p[0] == x0 || p[0] == x1) && (p[1] == y0 || p[1] == y1));
                if rect_like {
                    self.rect(layer, [x0, y0, x1, y1]);
                    return;
                }
            }
        }
        self.polys.push((layer, ring));
    }

    /// Adds a recognition text (e.g. IHP `TEXT` 63/0 `SVaricap`) streamed with the master.
    pub fn text(&mut self, layer: Gds, pos: [i64; 2], text: &str) {
        self.texts.push((layer, pos, text.to_owned()));
    }

    /// Polygons added so far (canonical rings).
    #[must_use]
    pub fn polygons(&self) -> &[(Gds, Vec<[i64; 2]>)] {
        &self.polys
    }

    /// Adds a rectangle centred at `(cx, cy)` of size `w x h`.
    pub fn centered(&mut self, layer: Gds, cx: i64, cy: i64, w: i64, h: i64) {
        self.rect(
            layer,
            [cx - w / 2, cy - h / 2, cx - w / 2 + w, cy - h / 2 + h],
        );
    }

    /// Declares (or widens to the union of) a named terminal.
    pub fn terminal(&mut self, name: &str, layer: Gds, r: R) {
        let e = self
            .terminals
            .entry(name.to_owned())
            .or_insert_with(|| TerminalRec {
                name: name.to_owned(),
                layer: layer.0,
                purpose: layer.1,
                rect: r,
            });
        if (e.layer, e.purpose) == layer {
            e.rect = [
                e.rect[0].min(r[0]),
                e.rect[1].min(r[1]),
                e.rect[2].max(r[2]),
                e.rect[3].max(r[3]),
            ];
        }
    }

    /// Declared terminals `(name, layer, rect)` in name order.
    #[must_use]
    pub fn terminal_list(&self) -> Vec<(String, Gds, R)> {
        self.terminals
            .values()
            .map(|t| (t.name.clone(), (t.layer, t.purpose), t.rect))
            .collect()
    }

    /// Removes a declared terminal, returning its layer and rectangle.
    pub fn remove_terminal(&mut self, name: &str) -> Option<(Gds, R)> {
        self.terminals
            .remove(name)
            .map(|t| ((t.layer, t.purpose), t.rect))
    }

    /// Rectangles added so far.
    #[must_use]
    pub fn rects(&self) -> &[(Gds, R)] {
        &self.rects
    }

    /// Bounding box of everything drawn (rectangles and polygons).
    #[must_use]
    pub fn bbox(&self) -> Option<R> {
        let poly_boxes = self.polys.iter().map(|(_, pts)| ring_bbox(pts));
        self.rects
            .iter()
            .map(|(_, r)| *r)
            .chain(poly_boxes)
            .fold(None, |acc, r| {
                Some(match acc {
                    None => r,
                    Some(a) => [
                        a[0].min(r[0]),
                        a[1].min(r[1]),
                        a[2].max(r[2]),
                        a[3].max(r[3]),
                    ],
                })
            })
    }

    /// Bounding box of everything drawn on `layer`.
    #[must_use]
    pub fn bbox_on(&self, layer: Gds) -> Option<R> {
        let rects = self
            .rects
            .iter()
            .filter(|(l, _)| *l == layer)
            .map(|(_, r)| *r);
        let polys = self
            .polys
            .iter()
            .filter(|(l, _)| *l == layer)
            .map(|(_, p)| ring_bbox(p));
        rects.chain(polys).fold(None, |acc, r| {
            Some(match acc {
                None => r,
                Some(a) => [
                    a[0].min(r[0]),
                    a[1].min(r[1]),
                    a[2].max(r[2]),
                    a[3].max(r[3]),
                ],
            })
        })
    }

    /// Layers drawn so far (sorted, unique).
    #[must_use]
    pub fn layers(&self) -> Vec<Gds> {
        let mut v: Vec<Gds> = self
            .rects
            .iter()
            .map(|(l, _)| *l)
            .chain(self.polys.iter().map(|(l, _)| *l))
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Finishes into a content-addressed master.
    ///
    /// # Errors
    /// Empty geometry or serialization failure.
    pub fn finish(
        mut self,
        pdk: &str,
        kind: &str,
        params: BTreeMap<String, String>,
    ) -> EditResult<GeneratedCell> {
        if self.rects.is_empty() && self.polys.is_empty() {
            return Err(EditError::new(
                ErrorCode::Generator,
                format!("{kind}: generator produced no geometry"),
            ));
        }
        self.rects.sort_unstable();
        self.rects.dedup();
        self.polys.sort_unstable();
        self.polys.dedup();
        self.texts.sort_unstable();
        self.texts.dedup();
        let mut shapes: Vec<ShapeRec> = self
            .rects
            .iter()
            .enumerate()
            .map(|(i, ((l, p), r))| ShapeRec {
                uid: format!("g{i:05}"),
                layer: *l,
                purpose: *p,
                net: None,
                locked: false,
                geom: Geometry::Rect {
                    x0: r[0],
                    y0: r[1],
                    x1: r[2],
                    y1: r[3],
                },
                attach: Vec::new(),
            })
            .collect();
        let base = shapes.len();
        shapes.extend(
            self.polys
                .iter()
                .enumerate()
                .map(|(i, ((l, p), pts))| ShapeRec {
                    uid: format!("g{:05}", base + i),
                    layer: *l,
                    purpose: *p,
                    net: None,
                    locked: false,
                    geom: Geometry::Polygon { pts: pts.clone() },
                    attach: Vec::new(),
                }),
        );
        let texts: Vec<TextRec> = self
            .texts
            .iter()
            .enumerate()
            .map(|(i, ((l, p), pos, text))| TextRec {
                uid: format!("x{i:03}"),
                text: text.clone(),
                layer: *l,
                purpose: *p,
                pos: *pos,
            })
            .collect();
        let mut cell = CellDoc {
            shapes,
            texts,
            terminals: self.terminals.into_values().collect(),
            ..CellDoc::default()
        };
        let digest = {
            let bytes = canonical_json(&cell)?;
            let mut h = Sha256::new();
            h.update(GENERATOR_VERSION.as_bytes());
            h.update([0]);
            h.update(pdk.as_bytes());
            h.update([0]);
            h.update(&bytes);
            hex(&h.finalize())
        };
        let prefix: String = kind
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let name = format!("{prefix}__{}", &digest[..12]);
        cell.generator = Some(GeneratorMeta {
            pdk: pdk.to_owned(),
            kind: kind.to_owned(),
            params,
            content_sha256: format!("sha256:{digest}"),
        });
        Ok(GeneratedCell { name, cell })
    }
}

/// Bounding box of a ring.
#[must_use]
pub fn ring_bbox(pts: &[[i64; 2]]) -> R {
    pts.iter()
        .fold([i64::MAX, i64::MAX, i64::MIN, i64::MIN], |a, p| {
            [
                a[0].min(p[0]),
                a[1].min(p[1]),
                a[2].max(p[0]),
                a[3].max(p[1]),
            ]
        })
}

/// Generator error helper.
pub fn gen_err(kind: &str, msg: impl std::fmt::Display) -> EditError {
    EditError::new(ErrorCode::Generator, format!("{kind}: {msg}"))
}
