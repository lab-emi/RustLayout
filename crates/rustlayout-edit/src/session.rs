// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Transactional edit session: optimistic `base_rev` locking, all-or-nothing batches, a bounded
//! 512-step copy-on-write undo/redo history, and the effective op journal.
//!
//! Every snapshot is a [`LayoutDoc`] clone, i.e. `O(cells)` `Arc` pointer copies; unchanged cells
//! are physically shared between all snapshots, so undo/redo restore the exact `Arc<CellDoc>`
//! state in `O(cells)`.

use std::collections::VecDeque;

use crate::apply::apply_batch;
use crate::canonical::RevisionCache;
use crate::compile::IncrementalCompiler;
use crate::error::{EditError, EditResult, ErrorCode};
use crate::model::LayoutDoc;
use crate::ops::{ApplyContext, ApplyReport, EDIT_SCHEMA, EditBatch, LayoutOp};

/// Undo / redo depth (matches `RustSchem`'s transaction log invariant).
pub const UNDO_CAPACITY: usize = 512;

#[derive(Debug, Clone)]
struct HistoryEntry {
    /// Document state on the other side of `batch`.
    doc: LayoutDoc,
    /// Revision of `doc`.
    rev: String,
    /// The resolved batch (with `base_rev` filled in).
    batch: EditBatch,
}

/// Editable document plus transactional history. Shared by the GUI and `rustlayout edit`.
#[derive(Debug)]
pub struct EditSession {
    doc: LayoutDoc,
    rev: String,
    undo: VecDeque<HistoryEntry>,
    redo: Vec<HistoryEntry>,
    journal: Vec<EditBatch>,
    capacity: usize,
    ctx: ApplyContext,
    rev_cache: RevisionCache,
    compiler: IncrementalCompiler,
}

impl EditSession {
    /// Wraps a (validated) document with the default 512-step history.
    ///
    /// # Errors
    /// Any [`LayoutDoc::validate`] error.
    pub fn new(doc: LayoutDoc) -> EditResult<Self> {
        Self::with_capacity(doc, UNDO_CAPACITY)
    }

    /// Wraps a document with a custom history depth (`>= 1`).
    ///
    /// # Errors
    /// Any [`LayoutDoc::validate`] error.
    pub fn with_capacity(mut doc: LayoutDoc, capacity: usize) -> EditResult<Self> {
        doc.canonicalize();
        doc.validate()?;
        let mut rev_cache = RevisionCache::new();
        let rev = doc.revision_with_cache(&mut rev_cache)?;
        Ok(Self {
            doc,
            rev,
            undo: VecDeque::new(),
            redo: Vec::new(),
            journal: Vec::new(),
            capacity: capacity.max(1),
            ctx: ApplyContext::default(),
            rev_cache,
            compiler: IncrementalCompiler::new(),
        })
    }

    /// Sets the context (e.g. the base directory for relative `import_cell` paths).
    pub fn set_context(&mut self, ctx: ApplyContext) {
        self.ctx = ctx;
    }

    /// Current apply context.
    #[must_use]
    pub const fn context(&self) -> &ApplyContext {
        &self.ctx
    }

    /// Current document.
    #[must_use]
    pub const fn doc(&self) -> &LayoutDoc {
        &self.doc
    }

    /// Current `sha256:<hex>` revision.
    #[must_use]
    pub fn revision(&self) -> &str {
        &self.rev
    }

    /// Effective op journal: every batch currently applied, oldest first (undone batches are
    /// removed, redone ones re-appended). Replaying it from the original document through
    /// `rustlayout edit --ops` reproduces the current document exactly.
    #[must_use]
    pub fn journal(&self) -> &[EditBatch] {
        &self.journal
    }

    /// Number of undoable steps.
    #[must_use]
    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    /// Number of redoable steps.
    #[must_use]
    pub fn redo_depth(&self) -> usize {
        self.redo.len()
    }

    /// History capacity.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Validates a batch against the current state without committing it (`--dry-run`).
    ///
    /// # Errors
    /// Same as [`Self::apply_batch`].
    pub fn dry_run(&mut self, batch: &EditBatch) -> EditResult<ApplyReport> {
        self.check_header(batch)?;
        let outcome = apply_batch(&self.doc, batch, &self.rev.clone(), &self.ctx)?;
        let revision = outcome.doc.revision_with_cache(&mut self.rev_cache)?;
        Ok(ApplyReport {
            base_rev: self.rev.clone(),
            revision,
            ops_applied: batch.ops.len(),
            created: outcome.created,
            touched_cells: outcome.touched.into_iter().collect(),
            flylines: outcome.flylines,
        })
    }

    fn check_header(&self, batch: &EditBatch) -> EditResult<()> {
        if batch.schema != EDIT_SCHEMA {
            return Err(EditError::new(
                ErrorCode::Schema,
                format!(
                    "unsupported edit schema '{}' (expected '{EDIT_SCHEMA}')",
                    batch.schema
                ),
            ));
        }
        if !batch.base_rev.is_empty() && batch.base_rev != self.rev {
            return Err(EditError::new(
                ErrorCode::RevMismatch,
                format!(
                    "stale base_rev {} (document is at {})",
                    batch.base_rev, self.rev
                ),
            ));
        }
        Ok(())
    }

    /// Applies a batch atomically. On error nothing changes.
    ///
    /// # Errors
    /// `RLAYOUT_REV_MISMATCH` for a stale non-empty `base_rev`, otherwise the first failing op's
    /// error (with `op_index`).
    pub fn apply_batch(&mut self, batch: EditBatch) -> EditResult<ApplyReport> {
        self.check_header(&batch)?;
        let base_rev = self.rev.clone();
        let outcome = apply_batch(&self.doc, &batch, &base_rev, &self.ctx)?;
        let revision = outcome.doc.revision_with_cache(&mut self.rev_cache)?;
        let resolved = EditBatch {
            schema: EDIT_SCHEMA.to_owned(),
            base_rev: base_rev.clone(),
            ops: batch.ops,
        };
        let before = std::mem::replace(&mut self.doc, outcome.doc);
        self.undo.push_back(HistoryEntry {
            doc: before,
            rev: base_rev.clone(),
            batch: resolved.clone(),
        });
        while self.undo.len() > self.capacity {
            self.undo.pop_front();
        }
        self.redo.clear();
        self.journal.push(resolved.clone());
        self.rev.clone_from(&revision);
        self.rev_cache.retain_doc(&self.doc);
        Ok(ApplyReport {
            base_rev,
            revision,
            ops_applied: resolved.ops.len(),
            created: outcome.created,
            touched_cells: outcome.touched.into_iter().collect(),
            flylines: outcome.flylines,
        })
    }

    /// Applies a single op locked to the current revision.
    ///
    /// # Errors
    /// See [`Self::apply_batch`].
    pub fn apply_op(&mut self, op: LayoutOp) -> EditResult<ApplyReport> {
        let batch = EditBatch::new(self.rev.clone(), vec![op]);
        self.apply_batch(batch)
    }

    /// Reverts the most recent batch. Returns `false` when there is nothing to undo.
    pub fn undo(&mut self) -> bool {
        let Some(entry) = self.undo.pop_back() else {
            return false;
        };
        let after = std::mem::replace(&mut self.doc, entry.doc);
        let after_rev = std::mem::replace(&mut self.rev, entry.rev);
        self.journal.pop();
        self.redo.push(HistoryEntry {
            doc: after,
            rev: after_rev,
            batch: entry.batch,
        });
        true
    }

    /// Re-applies the most recently undone batch. Returns `false` when there is nothing to redo.
    pub fn redo(&mut self) -> bool {
        let Some(entry) = self.redo.pop() else {
            return false;
        };
        let before = std::mem::replace(&mut self.doc, entry.doc);
        let before_rev = std::mem::replace(&mut self.rev, entry.rev);
        self.journal.push(entry.batch.clone());
        self.undo.push_back(HistoryEntry {
            doc: before,
            rev: before_rev,
            batch: entry.batch,
        });
        while self.undo.len() > self.capacity {
            self.undo.pop_front();
        }
        true
    }

    /// Incrementally compiles the current document into an immutable [`LayoutDb`].
    ///
    /// # Errors
    /// `RLAYOUT_COMPILE` on an inconsistent document.
    ///
    /// [`LayoutDb`]: rustlayout_db::LayoutDb
    pub fn compile_db(&mut self) -> EditResult<rustlayout_db::LayoutDb> {
        self.compiler.compile_db(&self.doc)
    }

    /// Statistics of the latest incremental compilation.
    #[must_use]
    pub const fn last_compile_stats(&self) -> crate::compile::CompileStats {
        self.compiler.last_stats()
    }

    /// Consumes the session, returning the current document.
    #[must_use]
    pub fn into_doc(self) -> LayoutDoc {
        self.doc
    }
}
