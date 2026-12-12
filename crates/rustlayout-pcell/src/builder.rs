// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Deterministic master-cell builder: flat rectangles + named terminals -> content-addressed
//! [`GeneratedCell`].

use std::collections::BTreeMap;

use rustlayout_edit::canonical::{canonical_json, hex};
use rustlayout_edit::{
    CellDoc, EditError, EditResult, ErrorCode, GeneratedCell, GeneratorMeta, Geometry, ShapeRec,
    TerminalRec,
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
    terminals: BTreeMap<String, TerminalRec>,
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

    /// Rectangles added so far.
    #[must_use]
    pub fn rects(&self) -> &[(Gds, R)] {
        &self.rects
    }

    /// Bounding box of everything drawn.
    #[must_use]
    pub fn bbox(&self) -> Option<R> {
        self.rects.iter().fold(None, |acc, (_, r)| {
            Some(match acc {
                None => *r,
                Some(a) => [
                    a[0].min(r[0]),
                    a[1].min(r[1]),
                    a[2].max(r[2]),
                    a[3].max(r[3]),
                ],
            })
        })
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
        if self.rects.is_empty() {
            return Err(EditError::new(
                ErrorCode::Generator,
                format!("{kind}: generator produced no geometry"),
            ));
        }
        self.rects.sort_unstable();
        self.rects.dedup();
        let shapes: Vec<ShapeRec> = self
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
        let mut cell = CellDoc {
            shapes,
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

/// Generator error helper.
pub fn gen_err(kind: &str, msg: impl std::fmt::Display) -> EditError {
    EditError::new(ErrorCode::Generator, format!("{kind}: {msg}"))
}
