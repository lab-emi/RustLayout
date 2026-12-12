// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Canonical sorted-key JSON and the deterministic `revision_sha256` of a [`LayoutDoc`].
//!
//! # Revision definition
//!
//! `cell_digest(c) = SHA-256(canonical_json(c))` for every cell, and
//!
//! ```text
//! revision_sha256 = "sha256:" + hex(SHA-256(canonical_json({
//!     "cells": { <name>: "sha256:" + hex(cell_digest), ... },
//!     "contract": ..., "dbu_per_um": ..., "pdk": ..., "schema": ..., "top_cell": ...
//! })))
//! ```
//!
//! Canonical JSON is compact UTF-8 with object keys sorted bytewise at every depth, `None` fields
//! omitted, and integer-only numbers. Because the revision is a Merkle digest over per-cell
//! digests, an edit touching one cell re-hashes only that cell when a [`RevisionCache`] is used.

use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{EditError, EditResult, ErrorCode};
use crate::model::{CellDoc, LayoutDoc};

/// Lowercase hex encoding.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

/// `sha256:<hex>` digest of arbitrary bytes.
#[must_use]
pub fn sha256_tagged(bytes: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(bytes)))
}

/// Rebuilds `v` with every object's keys inserted in sorted order (independent of whether
/// `serde_json` is built with `preserve_order`).
#[must_use]
pub fn sorted_value(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut out = serde_json::Map::new();
            for (k, val) in entries {
                out.insert(k, sorted_value(val));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted_value).collect()),
        other => other,
    }
}

fn to_sorted_value<T: Serialize>(v: &T) -> EditResult<Value> {
    serde_json::to_value(v)
        .map(sorted_value)
        .map_err(|e| EditError::new(ErrorCode::Parse, format!("serialization failed: {e}")))
}

/// Compact canonical JSON bytes.
///
/// # Errors
/// Fails only if `T`'s `Serialize` impl fails.
pub fn canonical_json<T: Serialize>(v: &T) -> EditResult<Vec<u8>> {
    let value = to_sorted_value(v)?;
    serde_json::to_vec(&value)
        .map_err(|e| EditError::new(ErrorCode::Parse, format!("serialization failed: {e}")))
}

/// Pretty-printed canonical JSON bytes with a trailing newline (the `.rlayout` on-disk form).
///
/// # Errors
/// Fails only if `T`'s `Serialize` impl fails.
pub fn canonical_json_pretty<T: Serialize>(v: &T) -> EditResult<Vec<u8>> {
    let value = to_sorted_value(v)?;
    let mut out = serde_json::to_vec_pretty(&value)
        .map_err(|e| EditError::new(ErrorCode::Parse, format!("serialization failed: {e}")))?;
    out.push(b'\n');
    Ok(out)
}

/// Raw 32-byte digest of one cell's canonical JSON.
///
/// # Errors
/// Fails only on serialization failure.
pub fn cell_digest(cell: &CellDoc) -> EditResult<[u8; 32]> {
    Ok(Sha256::digest(canonical_json(cell)?).into())
}

#[derive(Serialize)]
struct RevisionManifest<'a> {
    schema: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pdk: Option<&'a String>,
    dbu_per_um: u32,
    top_cell: &'a str,
    cells: std::collections::BTreeMap<&'a str, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    contract: Option<&'a crate::model::ContractMeta>,
}

/// Per-cell digest memo keyed by `Arc` identity. Holding the `Arc` guarantees the pointer cannot
/// be reused and forces copy-on-write on the next edit, so a pointer hit is always fresh.
#[derive(Debug, Default)]
pub struct RevisionCache {
    cells: HashMap<String, (Arc<CellDoc>, [u8; 32])>,
}

impl RevisionCache {
    /// Empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn digest(&mut self, name: &str, cell: &Arc<CellDoc>) -> EditResult<[u8; 32]> {
        if let Some((cached, d)) = self.cells.get(name) {
            if Arc::ptr_eq(cached, cell) {
                return Ok(*d);
            }
        }
        let d = cell_digest(cell)?;
        self.cells.insert(name.to_owned(), (Arc::clone(cell), d));
        Ok(d)
    }

    /// Drops entries for cells no longer present in `doc`.
    pub fn retain_doc(&mut self, doc: &LayoutDoc) {
        self.cells.retain(|name, _| doc.cells.contains_key(name));
    }
}

impl LayoutDoc {
    /// Deterministic `sha256:<hex>` document revision (see module docs).
    ///
    /// # Errors
    /// Fails only on serialization failure.
    pub fn revision_sha256(&self) -> EditResult<String> {
        self.revision_with_cache(&mut RevisionCache::new())
    }

    /// Like [`Self::revision_sha256`], re-hashing only cells whose `Arc` changed.
    ///
    /// # Errors
    /// Fails only on serialization failure.
    pub fn revision_with_cache(&self, cache: &mut RevisionCache) -> EditResult<String> {
        let mut cells = std::collections::BTreeMap::new();
        for (name, cell) in &self.cells {
            let d = cache.digest(name, cell)?;
            cells.insert(name.as_str(), format!("sha256:{}", hex(&d)));
        }
        let manifest = RevisionManifest {
            schema: &self.schema,
            pdk: self.pdk.as_ref(),
            dbu_per_um: self.dbu_per_um,
            top_cell: &self.top_cell,
            cells,
            contract: self.contract.as_ref(),
        };
        Ok(sha256_tagged(&canonical_json(&manifest)?))
    }

    /// Canonical on-disk `.rlayout` bytes (pretty, sorted keys, trailing newline).
    ///
    /// # Errors
    /// Fails only on serialization failure.
    pub fn to_canonical_bytes(&self) -> EditResult<Vec<u8>> {
        canonical_json_pretty(self)
    }
}

/// Deterministic record uid: the first 16 hex chars of
/// `SHA-256("<base_rev>|<op_idx>|<kind>")`.
#[must_use]
pub fn derive_uid(base_rev: &str, op_idx: usize, kind: &str) -> String {
    let d = Sha256::digest(format!("{base_rev}|{op_idx}|{kind}").as_bytes());
    let mut h = hex(&d);
    h.truncate(16);
    h
}
