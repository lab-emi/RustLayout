//! Configurable resource caps protecting against hostile or unbounded inputs.

use serde::{Deserialize, Serialize};

use crate::error::{LayoutError, Result};

/// Safety and memory-budget limits enforced during parsing, indexing, and GPU streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceLimits {
    /// Maximum input file size in bytes (default: 32 GiB).
    pub max_file_bytes: u64,
    /// Maximum number of cells/structures in a single library (default: 4,000,000).
    pub max_cells: usize,
    /// Maximum number of vertices in a single polygon or path (default: 1,000,000).
    pub max_vertices_per_shape: usize,
    /// Maximum number of elements allowed in a single cell (default: 500,000,000).
    pub max_shapes_per_cell: usize,
    /// Maximum hierarchy nesting depth before aborting traversal (default: 256).
    pub max_hierarchy_depth: usize,
    /// Maximum columns or rows in a single `AREF` record (GDSII max is 32,767).
    pub max_aref_dim: u16,
    /// Target CPU RAM cap in MiB for paged/streaming policy (0 = auto-detect).
    pub max_ram_mib: u64,
    /// Target GPU VRAM cap in MiB for the chunk LRU pool (default: 1024 MiB).
    pub max_vram_mib: u64,
}

impl ResourceLimits {
    /// Default limits suited for multi-gigabyte full-chip layouts (1 GB – 10+ GB).
    #[must_use]
    pub const fn standard() -> Self {
        Self {
            max_file_bytes: 32 * 1024 * 1024 * 1024,
            max_cells: 4_000_000,
            max_vertices_per_shape: 1_000_000,
            max_shapes_per_cell: 500_000_000,
            max_hierarchy_depth: 256,
            max_aref_dim: 32_767,
            max_ram_mib: 0,
            max_vram_mib: 1024,
        }
    }

    /// Strict limits for untrusted / fuzz testing inputs (caps memory well below 256 MiB).
    #[must_use]
    pub const fn strict_hostile() -> Self {
        Self {
            max_file_bytes: 256 * 1024 * 1024,
            max_cells: 100_000,
            max_vertices_per_shape: 65_536,
            max_shapes_per_cell: 2_000_000,
            max_hierarchy_depth: 64,
            max_aref_dim: 32_767,
            max_ram_mib: 256,
            max_vram_mib: 256,
        }
    }

    /// Validates that `observed <= maximum`, returning [`LayoutError::ResourceLimitExceeded`] otherwise.
    ///
    /// # Errors
    /// Returns [`LayoutError::ResourceLimitExceeded`] when `observed > maximum`.
    pub const fn check_u64(limit: &'static str, observed: u64, maximum: u64) -> Result<()> {
        if observed > maximum {
            Err(LayoutError::ResourceLimitExceeded {
                limit,
                observed,
                maximum,
            })
        } else {
            Ok(())
        }
    }
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self::standard()
    }
}
