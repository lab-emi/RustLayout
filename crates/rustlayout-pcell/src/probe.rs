// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Standalone verification wrapper: a generated master placed in a `TOP` cell with one port
//! label per terminal (on the conductor's label purpose), exported to GDSII for the real
//! `rustdrc` / `rustrcx` signoff tools.

use std::sync::Arc;

use rustlayout_edit::{EditResult, GeneratedCell, InstanceRec, LayoutDoc, TextRec};

use crate::recipe::Recipe;

/// A probe document and its port names.
#[derive(Debug, Clone)]
pub struct ProbeDoc {
    /// Document (top cell `TOP`).
    pub doc: LayoutDoc,
    /// Port label names in terminal order.
    pub ports: Vec<String>,
}

/// Wraps `generated` in a labelled `TOP` cell.
///
/// # Errors
/// Invalid generated content.
pub fn probe_doc(rc: &Recipe, generated: &GeneratedCell) -> EditResult<ProbeDoc> {
    let mut doc = LayoutDoc::new("TOP", Some(rc.pdk.to_owned()), rc.t.dbu_per_um)?;
    let mut cell = generated.cell.clone();
    cell.sort_records();
    let mut top = rustlayout_edit::CellDoc::default();
    top.instances.push(InstanceRec {
        uid: "i0".into(),
        name: "X0".into(),
        cell: generated.name.clone(),
        origin: [0, 0],
        mirror_x: false,
        angle_deg: 0,
        locked: false,
        schem_uid: None,
        pcell: None,
        array: None,
        conns: Default::default(),
        attach: None,
    });
    let mut ports = Vec::new();
    for (i, t) in cell.terminals.iter().enumerate() {
        let Some(label) = rc.t.label_of((t.layer, t.purpose)) else {
            continue;
        };
        top.texts.push(TextRec {
            uid: format!("t{i:03}"),
            text: t.name.clone(),
            layer: label.0,
            purpose: label.1,
            pos: [(t.rect[0] + t.rect[2]) / 2, (t.rect[1] + t.rect[3]) / 2],
        });
        ports.push(t.name.clone());
    }
    top.sort_records();
    doc.cells.insert(generated.name.clone(), Arc::new(cell));
    doc.cells.insert("TOP".into(), Arc::new(top));
    doc.validate()?;
    Ok(ProbeDoc { doc, ports })
}

/// GDSII bytes of a document.
///
/// # Errors
/// Compilation failure.
pub fn gds_bytes(doc: &LayoutDoc) -> EditResult<Vec<u8>> {
    doc.to_gds_bytes()
}
