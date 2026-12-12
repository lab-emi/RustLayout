// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Transactional `.rlayout` subcommands: `new`, `edit --ops`, `export-gds`.
//!
//! Every failure exits with status `2` and leaves the target `.rlayout` byte-identical: edits are
//! applied in memory on a copy-on-write document and only a fully successful batch is persisted
//! (atomic temp file + fsync + rename).

use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

use rustlayout_edit::{
    ApplyContext, ApplyReport, EditBatch, EditError, EditSession, ErrorCode, LayoutDoc,
    sha256_tagged,
};
use serde::Serialize;
use serde_json::json;

/// Output mode shared with the main CLI.
#[derive(Debug, Clone, Copy)]
pub struct Output {
    /// Emit JSON receipts on stdout.
    pub json: bool,
    /// Suppress human summaries.
    pub quiet: bool,
}

fn emit(out: Output, value: &serde_json::Value, human: &str) {
    if out.json {
        let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
        #[expect(clippy::print_stdout, reason = "CLI stdout JSON receipt")]
        {
            println!("{text}");
        }
    } else if !out.quiet {
        #[expect(clippy::print_stdout, reason = "CLI human summary output")]
        {
            println!("{human}");
        }
    }
}

fn fail(
    out: Output,
    command: &str,
    file: &Path,
    err: &EditError,
    revision: Option<&str>,
) -> ExitCode {
    eprintln!("error: {err}");
    if out.json {
        let mut payload = json!({
            "schema": "rusteda.v1",
            "command": command,
            "status": "error",
            "file": file.display().to_string(),
            "error": err,
        });
        if let Some(rev) = revision {
            payload["revision"] = json!(rev);
        }
        emit(out, &payload, "");
    }
    ExitCode::from(2)
}

/// `rustlayout new <file.rlayout> --top <cell> [--pdk] [--dbu-per-um] [--force]`.
pub fn run_new(
    out: Output,
    file: &Path,
    top: &str,
    pdk: Option<String>,
    dbu_per_um: u32,
    force: bool,
) -> ExitCode {
    if file.exists() && !force {
        let err = EditError::new(
            ErrorCode::Io,
            format!(
                "{} already exists (pass --force to overwrite)",
                file.display()
            ),
        );
        return fail(out, "new", file, &err, None);
    }
    let result = LayoutDoc::new(top, pdk, dbu_per_um).and_then(|doc| {
        let rev = doc.save(file)?;
        Ok((doc, rev))
    });
    match result {
        Ok((doc, rev)) => {
            let payload = json!({
                "schema": "rusteda.v1",
                "command": "new",
                "status": "ok",
                "file": file.display().to_string(),
                "design_schema": doc.schema,
                "top_cell": doc.top_cell,
                "pdk": doc.pdk,
                "dbu_per_um": doc.dbu_per_um,
                "revision": rev,
            });
            emit(
                out,
                &payload,
                &format!(
                    "Created {} (top {}, rev {rev})",
                    file.display(),
                    doc.top_cell
                ),
            );
            ExitCode::SUCCESS
        }
        Err(err) => fail(out, "new", file, &err, None),
    }
}

#[derive(Serialize)]
struct EditReceipt<'a> {
    schema: &'static str,
    command: &'static str,
    status: &'static str,
    file: String,
    dry_run: bool,
    #[serde(flatten)]
    report: &'a ApplyReport,
}

fn read_ops(path: &Path) -> Result<Vec<u8>, EditError> {
    if path.as_os_str() == "-" {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .map_err(|e| EditError::io(path, &e))?;
        return Ok(buf);
    }
    std::fs::read(path).map_err(|e| EditError::io(path, &e))
}

/// `rustlayout edit <file.rlayout> --ops <ops.json|-> [--base-rev <sha>] [--dry-run]`.
pub fn run_edit(
    out: Output,
    file: &Path,
    ops: &Path,
    base_rev: Option<&str>,
    dry_run: bool,
) -> ExitCode {
    let mut session = match LayoutDoc::load(file).and_then(EditSession::new) {
        Ok(s) => s,
        Err(err) => return fail(out, "edit", file, &err, None),
    };
    // Relative `import_cell` paths resolve against the document's directory, exactly like the
    // GUI editor, so an op log replays identically through either front end. The PCell device
    // provider and the grid router are installed for `place_pcell` / `route_net` ops.
    session.set_context(ApplyContext {
        base_dir: file
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map(Path::to_path_buf),
        ..rustlayout_sdl::build::providers()
    });
    let current = session.revision().to_owned();
    let mut batch = match read_ops(ops).and_then(|b| EditBatch::from_json_slice(&b)) {
        Ok(b) => b,
        Err(err) => return fail(out, "edit", file, &err, Some(&current)),
    };
    if let Some(flag) = base_rev {
        if !batch.base_rev.is_empty() && batch.base_rev != flag {
            let err = EditError::new(
                ErrorCode::RevMismatch,
                format!(
                    "--base-rev {flag} conflicts with the batch base_rev {}",
                    batch.base_rev
                ),
            );
            return fail(out, "edit", file, &err, Some(&current));
        }
        flag.clone_into(&mut batch.base_rev);
    }
    let result = if dry_run {
        session.dry_run(&batch)
    } else {
        session.apply_batch(batch).and_then(|report| {
            session.doc().save(file)?;
            Ok(report)
        })
    };
    match result {
        Ok(report) => {
            let receipt = EditReceipt {
                schema: "rusteda.v1",
                command: "edit",
                status: "ok",
                file: file.display().to_string(),
                dry_run,
                report: &report,
            };
            let value = serde_json::to_value(&receipt).unwrap_or_default();
            emit(
                out,
                &value,
                &format!(
                    "{} {} op(s) on {}: {} -> {}",
                    if dry_run { "Validated" } else { "Applied" },
                    report.ops_applied,
                    file.display(),
                    report.base_rev,
                    report.revision
                ),
            );
            ExitCode::SUCCESS
        }
        Err(err) => fail(out, "edit", file, &err, Some(&current)),
    }
}

/// `rustlayout export-gds <file.rlayout> --out <file.gds>`.
pub fn run_export_gds(out: Output, file: &Path, gds: &Path) -> ExitCode {
    let result = LayoutDoc::load(file).and_then(|doc| {
        let bytes = doc.to_gds_bytes()?;
        rustlayout_edit::write_atomic(gds, &bytes)?;
        Ok((doc.revision_sha256()?, doc, bytes))
    });
    match result {
        Ok((rev, doc, bytes)) => {
            let sha = sha256_tagged(&bytes);
            let payload = json!({
                "schema": "rusteda.v1",
                "command": "export-gds",
                "status": "ok",
                "file": file.display().to_string(),
                "out": gds.display().to_string(),
                "revision": rev,
                "top_cell": doc.top_cell,
                "cells": doc.cells.len(),
                "gds_bytes": bytes.len(),
                "gds_sha256": sha,
            });
            emit(
                out,
                &payload,
                &format!(
                    "Exported {} -> {} ({} bytes, {sha})",
                    file.display(),
                    gds.display(),
                    bytes.len()
                ),
            );
            ExitCode::SUCCESS
        }
        Err(err) => fail(out, "export-gds", file, &err, None),
    }
}
