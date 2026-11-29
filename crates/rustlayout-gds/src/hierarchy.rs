//! Iterative DAG cycle detection, depth enforcement, and bottom-up exact DBU bbox propagation.

use std::collections::BTreeSet;

use rustlayout_core::{LayoutError, RectI64, ResourceLimits, Result};

use crate::model::{CellId, ParsedCell};

/// Validates that the cell reference graph is acyclic within `limits.max_hierarchy_depth`,
/// computes exact hierarchical `RectI64` bounding boxes bottom-up, and returns top-level cells.
///
/// # Errors
/// Returns [`LayoutError::CyclicHierarchy`] on any cycle or [`LayoutError::ResourceLimitExceeded`]
/// if hierarchy depth exceeds `limits.max_hierarchy_depth`.
pub fn resolve_hierarchy_and_bboxes(
    cells: &mut [ParsedCell],
    limits: &ResourceLimits,
) -> Result<Vec<CellId>> {
    let n = cells.len();
    let mut in_degree = vec![0u32; n];

    // Precompute local bounding boxes and in-degrees.
    for cell in cells.iter_mut() {
        let mut local = RectI64::EMPTY;
        for shapes in cell.layers.values() {
            if !shapes.bbox.is_empty() {
                local = local.union(shapes.bbox.to_i64());
            }
        }
        cell.local_bbox = local;

        for sref in &cell.srefs {
            if let Some(deg) = in_degree.get_mut(sref.target.index()) {
                *deg = deg.saturating_add(1);
            }
        }
        for aref in &cell.arefs {
            if let Some(deg) = in_degree.get_mut(aref.target.index()) {
                *deg = deg.saturating_add(1);
            }
        }
    }

    // Iterative 3-color DFS producing reverse-topological order (children before parents).
    // state: 0 = unvisited, 1 = on active stack, 2 = finished
    let mut state = vec![0u8; n];
    let mut postorder = Vec::with_capacity(n);
    let mut depth_of = vec![0usize; n];
    let mut active_path: Vec<usize> = Vec::new();

    for root in 0..n {
        if state[root] != 0 {
            continue;
        }
        // Stack holds (cell_idx, next_child_cursor)
        let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
        state[root] = 1;
        active_path.push(root);

        while let Some((u, cursor)) = stack.last_mut() {
            let u_idx = *u;
            let sref_len = cells[u_idx].srefs.len();
            let total_children = sref_len + cells[u_idx].arefs.len();

            if *cursor < total_children {
                let child = if *cursor < sref_len {
                    cells[u_idx].srefs[*cursor].target.index()
                } else {
                    cells[u_idx].arefs[*cursor - sref_len].target.index()
                };
                *cursor += 1;

                if state[child] == 1 {
                    // Build readable cycle trace
                    let pos = active_path.iter().position(|&id| id == child).unwrap_or(0);
                    let mut names: Vec<&str> = active_path[pos..]
                        .iter()
                        .map(|&id| cells[id].name.as_str())
                        .collect();
                    names.push(cells[child].name.as_str());
                    return Err(LayoutError::CyclicHierarchy {
                        cycle: names.join(" -> "),
                    });
                }
                if state[child] == 0 {
                    if stack.len() > limits.max_hierarchy_depth {
                        return Err(LayoutError::ResourceLimitExceeded {
                            limit: "max_hierarchy_depth",
                            observed: stack.len() as u64,
                            maximum: limits.max_hierarchy_depth as u64,
                        });
                    }
                    state[child] = 1;
                    active_path.push(child);
                    stack.push((child, 0));
                }
            } else {
                state[u_idx] = 2;
                let mut max_child_depth = 0usize;
                for sref in &cells[u_idx].srefs {
                    max_child_depth = max_child_depth.max(depth_of[sref.target.index()] + 1);
                }
                for aref in &cells[u_idx].arefs {
                    max_child_depth = max_child_depth.max(depth_of[aref.target.index()] + 1);
                }
                if max_child_depth > limits.max_hierarchy_depth {
                    return Err(LayoutError::ResourceLimitExceeded {
                        limit: "max_hierarchy_depth",
                        observed: max_child_depth as u64,
                        maximum: limits.max_hierarchy_depth as u64,
                    });
                }
                depth_of[u_idx] = max_child_depth;
                postorder.push(u_idx);
                active_path.pop();
                stack.pop();
            }
        }
    }

    // Bottom-up hierarchical bounding box accumulation (children are guaranteed computed before parents).
    let mut bboxes = vec![RectI64::EMPTY; n];
    for &u in &postorder {
        let mut bbox = cells[u].local_bbox;
        for sref in &cells[u].srefs {
            let child_bbox = bboxes[sref.target.index()];
            if !child_bbox.is_empty() {
                bbox = bbox.union(sref.transform.transform_rect_i64(child_bbox));
            }
        }
        for aref in &cells[u].arefs {
            let child_bbox = bboxes[aref.target.index()];
            if !child_bbox.is_empty() {
                bbox = bbox.union(aref.exact_bbox(child_bbox));
            }
        }
        bboxes[u] = bbox;
        cells[u].bbox = bbox;
    }

    let top_cells: Vec<CellId> = (0..n)
        .filter(|&i| in_degree[i] == 0 && !cells[i].is_placeholder)
        .map(|i| CellId(i as u32))
        .collect();

    Ok(top_cells)
}

/// Collects all distinct layers present across all cells in sorted order.
#[must_use]
pub fn collect_library_layers(cells: &[ParsedCell]) -> Vec<rustlayout_core::LayerKey> {
    let mut set = BTreeSet::new();
    for cell in cells {
        for &k in cell.layers.keys() {
            set.insert(k);
        }
    }
    set.into_iter().collect()
}
