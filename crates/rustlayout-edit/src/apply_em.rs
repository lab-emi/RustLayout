// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! EM region / port ops of `rustlayout.edit.v1` (`add_em_region`, `update_em_region`,
//! `delete_em_region`, `add_em_port`, `update_em_port`, `delete_em_port`).
//!
//! Each op edits one cell's copy-on-write [`crate::CellDoc`] metadata, validating the record in
//! isolation (fail-closed); cross-record references (`region_id`, `pair_port`) are validated
//! once per batch in [`crate::apply`], so a batch stays all-or-nothing and undo/redo restores
//! the exact `Arc` snapshot (and revision) of every touched cell.

use crate::apply::{BatchOutcome, cell_mut, cell_ref};
use crate::em::{validate_port, validate_region};
use crate::error::{EditError, EditResult, ErrorCode};
use crate::ops::LayoutOp;

fn missing(what: &str, id: &str, cell: &str) -> EditError {
    EditError::new(
        ErrorCode::UidNotFound,
        format!("{what} '{id}' not found in cell '{cell}'"),
    )
}

fn conflict(what: &str, id: &str, cell: &str) -> EditError {
    EditError::new(
        ErrorCode::NameConflict,
        format!("{what} '{id}' already exists in cell '{cell}'"),
    )
}

pub(crate) fn apply_em_op(out: &mut BatchOutcome, op: &LayoutOp) -> EditResult<()> {
    match op {
        LayoutOp::AddEmRegion { cell, region } => {
            validate_region(region)?;
            if cell_ref(&out.doc, cell)?.em_region(&region.id).is_some() {
                return Err(conflict("em region", &region.id, cell));
            }
            cell_mut(out, cell)?.em_regions.push(region.clone());
        }
        LayoutOp::UpdateEmRegion { cell, id, region } => {
            validate_region(region)?;
            let c = cell_ref(&out.doc, cell)?;
            let i = c
                .em_regions
                .iter()
                .position(|r| r.id == *id)
                .ok_or_else(|| missing("em region", id, cell))?;
            if region.id != *id && c.em_region(&region.id).is_some() {
                return Err(conflict("em region", &region.id, cell));
            }
            let c = cell_mut(out, cell)?;
            c.em_regions[i] = region.clone();
            if region.id != *id {
                for p in &mut c.em_ports {
                    if p.region_id == *id {
                        p.region_id.clone_from(&region.id);
                    }
                }
            }
        }
        LayoutOp::DeleteEmRegion { cell, id, cascade } => {
            let c = cell_ref(&out.doc, cell)?;
            let i = c
                .em_regions
                .iter()
                .position(|r| r.id == *id)
                .ok_or_else(|| missing("em region", id, cell))?;
            let users: Vec<&str> = c
                .em_ports
                .iter()
                .filter(|p| p.region_id == *id)
                .map(|p| p.name.as_str())
                .collect();
            if !users.is_empty() && !cascade {
                return Err(EditError::new(
                    ErrorCode::InvalidTarget,
                    format!(
                        "em region '{id}' in cell '{cell}' is used by port(s) {} (pass cascade: true)",
                        users.join(", ")
                    ),
                ));
            }
            let c = cell_mut(out, cell)?;
            c.em_regions.remove(i);
            c.em_ports.retain(|p| p.region_id != *id);
        }
        LayoutOp::AddEmPort { cell, port } => {
            validate_port(port)?;
            let c = cell_ref(&out.doc, cell)?;
            if c.em_port(&port.name).is_some() {
                return Err(conflict("em port", &port.name, cell));
            }
            if c.em_region(&port.region_id).is_none() {
                return Err(missing("em region", &port.region_id, cell));
            }
            cell_mut(out, cell)?.em_ports.push(port.clone());
        }
        LayoutOp::UpdateEmPort { cell, name, port } => {
            validate_port(port)?;
            let c = cell_ref(&out.doc, cell)?;
            let i = c
                .em_ports
                .iter()
                .position(|p| p.name == *name)
                .ok_or_else(|| missing("em port", name, cell))?;
            if port.name != *name && c.em_port(&port.name).is_some() {
                return Err(conflict("em port", &port.name, cell));
            }
            if c.em_region(&port.region_id).is_none() {
                return Err(missing("em region", &port.region_id, cell));
            }
            let c = cell_mut(out, cell)?;
            c.em_ports[i] = port.clone();
            if port.name != *name {
                for p in &mut c.em_ports {
                    if p.pair_port.as_deref() == Some(name.as_str()) {
                        p.pair_port = Some(port.name.clone());
                    }
                }
            }
        }
        LayoutOp::DeleteEmPort { cell, name } => {
            let c = cell_ref(&out.doc, cell)?;
            let i = c
                .em_ports
                .iter()
                .position(|p| p.name == *name)
                .ok_or_else(|| missing("em port", name, cell))?;
            let c = cell_mut(out, cell)?;
            c.em_ports.remove(i);
            // A differential partner keeps no dangling `pair_port`.
            for p in &mut c.em_ports {
                if p.pair_port.as_deref() == Some(name.as_str()) {
                    p.pair_port = None;
                }
            }
        }
        other => {
            return Err(EditError::new(
                ErrorCode::InvalidOp,
                format!("op '{}' is not an EM op", other.name()),
            ));
        }
    }
    Ok(())
}
