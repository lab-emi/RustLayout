//! Virtualized cell hierarchy tree model capable of browsing 100,000+ cells at 120 FPS.

use std::collections::{HashMap, HashSet};

use rustlayout_db::LayoutDb;
use rustlayout_gds::CellId;

/// One flattened visible row in the virtualized cell hierarchy tree.
#[derive(Debug, Clone)]
pub struct VisibleCellRow {
    /// Unique tree-path key for expand/collapse state.
    pub node_key: u64,
    /// Cell ID referenced by this row.
    pub cell_id: CellId,
    /// Display name.
    pub name: String,
    /// Indentation depth (`0` = top cell or filtered flat match).
    pub depth: u16,
    /// Whether this cell has child references (`srefs` or `arefs`).
    pub has_children: bool,
    /// Whether this node is currently expanded.
    pub expanded: bool,
    /// Number of instances of this cell within its parent (or total occurrences in search mode).
    pub instance_count: u64,
    /// Local shape count inside this cell.
    pub local_shapes: u64,
}

/// Cached flat-row index for instant virtualized scrolling & fuzzy search across 100k+ cells.
#[derive(Debug, Default)]
pub struct HierarchyModel {
    expanded: HashSet<u64>,
    filter: String,
    rows: Vec<VisibleCellRow>,
    dirty: bool,
}

impl HierarchyModel {
    /// Creates an empty hierarchy model.
    #[must_use]
    pub fn new() -> Self {
        Self {
            expanded: HashSet::new(),
            filter: String::new(),
            rows: Vec::new(),
            dirty: true,
        }
    }

    /// Resets expand state for a newly loaded layout, expanding the primary top cell by default.
    pub fn reset_for_db(&mut self, db: &LayoutDb) {
        self.expanded.clear();
        if let Some(top) = db.primary_top_cell() {
            self.expanded.insert(u64::from(top.id.0));
        }
        self.dirty = true;
    }

    /// Returns the active search filter string.
    #[must_use]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Updates the case-insensitive substring/fuzzy search filter.
    pub fn set_filter(&mut self, query: String) {
        if self.filter != query {
            self.filter = query;
            self.dirty = true;
        }
    }

    /// Toggles expansion state of `node_key`.
    pub fn toggle_expand(&mut self, node_key: u64) {
        if !self.expanded.remove(&node_key) {
            self.expanded.insert(node_key);
        }
        self.dirty = true;
    }

    /// Ensures the visible-row cache is up to date and returns the flattened rows slice.
    pub fn visible_rows(&mut self, db: &LayoutDb) -> &[VisibleCellRow] {
        if self.dirty {
            self.rebuild(db);
            self.dirty = false;
        }
        &self.rows
    }

    /// Forces a rebuild on the next query.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn rebuild(&mut self, db: &LayoutDb) {
        self.rows.clear();
        let needle = self.filter.trim().to_ascii_lowercase();

        if !needle.is_empty() {
            // Fast exact case-insensitive substring pass first (clean results on 100k+ cells!),
            // falling back to fuzzy subsequence matching only if no substring hits exist.
            for cell in &db.cells {
                if cell.name.to_ascii_lowercase().contains(&needle) {
                    let has_children = !cell.srefs.is_empty() || !cell.arefs.is_empty();
                    let local_shapes: u64 = cell.layers.iter().map(|b| b.total_shapes()).sum();
                    self.rows.push(VisibleCellRow {
                        node_key: u64::from(cell.id.0),
                        cell_id: cell.id,
                        name: cell.name.clone(),
                        depth: 0,
                        has_children,
                        expanded: false,
                        instance_count: 1,
                        local_shapes,
                    });
                }
            }
            if self.rows.is_empty() {
                for cell in &db.cells {
                    if fuzzy_contains_lower(&cell.name, &needle) {
                        let has_children = !cell.srefs.is_empty() || !cell.arefs.is_empty();
                        let local_shapes: u64 = cell.layers.iter().map(|b| b.total_shapes()).sum();
                        self.rows.push(VisibleCellRow {
                            node_key: u64::from(cell.id.0),
                            cell_id: cell.id,
                            name: cell.name.clone(),
                            depth: 0,
                            has_children,
                            expanded: false,
                            instance_count: 1,
                            local_shapes,
                        });
                    }
                }
            }
            return;
        }

        // Hierarchical tree walk starting from top cells (iterative to prevent stack overflow)
        let mut roots: Vec<CellId> = db.top_cells.clone();
        if roots.is_empty() && !db.cells.is_empty() {
            roots.push(CellId(0));
        }

        // Stack entry: (parent_key, cell_id, depth, instance_count)
        let mut stack: Vec<(u64, CellId, u16, u64)> = Vec::with_capacity(roots.len() * 4);
        for &root in roots.iter().rev() {
            stack.push((u64::from(root.0), root, 0, 1));
        }

        // Hard safety cap on expanded rows to keep tree interactive even if user expands everything
        const MAX_ROWS: usize = 200_000;

        while let Some((node_key, cell_id, depth, inst_count)) = stack.pop() {
            if self.rows.len() >= MAX_ROWS {
                break;
            }
            let Some(cell) = db.cells.get(cell_id.index()) else {
                continue;
            };
            let has_children = !cell.srefs.is_empty() || !cell.arefs.is_empty();
            let is_expanded = has_children && self.expanded.contains(&node_key);
            self.rows.push(VisibleCellRow {
                node_key,
                cell_id,
                name: cell.name.clone(),
                depth,
                has_children,
                expanded: is_expanded,
                instance_count: inst_count,
                local_shapes: cell.layers.iter().map(|b| b.total_shapes()).sum(),
            });

            if is_expanded && depth < 64 {
                // Aggregate child counts per unique child cell so 200k SREFs of INV_X1 appear as
                // ONE clean tree row `INV_X1 (x200000)` instead of 200k duplicate lines!
                let mut child_counts: HashMap<CellId, u64> = HashMap::new();
                for s in &cell.srefs {
                    *child_counts.entry(s.target).or_insert(0) += 1;
                }
                for a in &cell.arefs {
                    let count = u64::from(a.cols) * u64::from(a.rows);
                    *child_counts.entry(a.target).or_insert(0) += count;
                }
                let mut children: Vec<(CellId, u64)> = child_counts.into_iter().collect();
                children
                    .sort_by(|a, b| db.cells[a.0.index()].name.cmp(&db.cells[b.0.index()].name));
                for (cid, cnt) in children.into_iter().rev() {
                    let child_key = mix_key(node_key, cid.0);
                    stack.push((child_key, cid, depth + 1, cnt));
                }
            }
        }
    }
}

#[inline]
const fn mix_key(parent: u64, child_id: u32) -> u64 {
    let mut x = parent.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (child_id as u64);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^ (x >> 27)
}

#[inline]
fn fuzzy_contains_lower(haystack: &str, needle_lower: &str) -> bool {
    if haystack.to_ascii_lowercase().contains(needle_lower) {
        return true;
    }
    // Subsequence fuzzy fallback (e.g., "sram0" matches "SRAM_BANK_0")
    let mut n_bytes = needle_lower.bytes();
    let Some(mut cur) = n_bytes.next() else {
        return true;
    };
    for b in haystack.bytes() {
        if b.to_ascii_lowercase() == cur {
            match n_bytes.next() {
                Some(next) => cur = next,
                None => return true,
            }
        }
    }
    false
}
