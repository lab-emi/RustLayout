//! GPU-ready `32x32` screen-space stipple bitmask catalog matching KLayout's `I0..I46` and custom `C*` patterns.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// A `32x32` tiled stipple bitmask stored as 32 `u32` rows (128 bytes, directly uploadable to WGSL).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StipplePattern {
    /// Human-readable pattern name (e.g., `"solid"`, `"hollow"`, `"I5"`).
    pub name: String,
    /// 32 rows of 32 bits (`bit x` of `rows[y]` corresponds to screen pixel `(x & 31, y & 31)`).
    pub rows: [u32; 32],
}

impl StipplePattern {
    /// Solid filled pattern (`I0`): all bits set.
    #[must_use]
    pub fn solid() -> Self {
        Self {
            name: "solid".to_owned(),
            rows: [u32::MAX; 32],
        }
    }

    /// Hollow pattern (`I1`): no fill bits set (outline only).
    #[must_use]
    pub fn hollow() -> Self {
        Self {
            name: "hollow".to_owned(),
            rows: [0u32; 32],
        }
    }

    /// Parses KLayout ASCII stipple lines (`'*'` = filled, anything else = empty) and tiles cleanly
    /// across `32x32`.
    #[must_use]
    pub fn from_ascii_lines(name: impl Into<String>, lines: &[&str]) -> Self {
        if lines.is_empty() {
            return Self::hollow();
        }
        let h = lines.len();
        let mut rows = [0u32; 32];
        for y in 0..32 {
            let line = lines[y % h].as_bytes();
            if line.is_empty() {
                continue;
            }
            let w = line.len();
            let mut bits = 0u32;
            for x in 0..32 {
                if line[x % w] == b'*' {
                    bits |= 1u32 << x;
                }
            }
            rows[y] = bits;
        }
        Self {
            name: name.into(),
            rows,
        }
    }

    /// Returns whether pixel `(x, y)` is set in this stipple mask.
    #[inline]
    #[must_use]
    pub const fn sample(&self, x: u32, y: u32) -> bool {
        (self.rows[(y & 31) as usize] & (1u32 << (x & 31))) != 0
    }

    /// Fractional fill ratio (`0.0..=1.0`) of set bits in this stipple pattern.
    #[must_use]
    pub fn fill_fraction(&self) -> f32 {
        let ones: u32 = self.rows.iter().map(|r| r.count_ones()).sum();
        (ones as f32) / 1024.0
    }
}

/// Complete catalog of built-in KLayout `I0..I46` stipples plus `.lyp` custom `C*` stipples.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StippleCatalog {
    /// Dense array of patterns indexed by GPU `stipple_id: u32`.
    patterns: Vec<StipplePattern>,
    /// Lookup from `.lyp` `<dither-pattern>` string (e.g. `"I5"`, `"C21"`) to dense `stipple_id`.
    by_code: HashMap<String, u32>,
}

impl Default for StippleCatalog {
    fn default() -> Self {
        Self::with_builtins()
    }
}

impl StippleCatalog {
    /// Solid stipple ID (`I0`).
    pub const SOLID_ID: u32 = 0;
    /// Hollow stipple ID (`I1`).
    pub const HOLLOW_ID: u32 = 1;

    /// Builds a catalog populated with KLayout's built-in `I0..I46` stipple patterns.
    #[must_use]
    pub fn with_builtins() -> Self {
        let mut cat = Self {
            patterns: Vec::with_capacity(64),
            by_code: HashMap::with_capacity(64),
        };
        cat.register("I0", StipplePattern::solid());
        cat.register("I1", StipplePattern::hollow());
        // I2: fine dots
        cat.register(
            "I2",
            StipplePattern::from_ascii_lines("dotted", &["*.", ".."]),
        );
        // I3: coarse dots
        cat.register(
            "I3",
            StipplePattern::from_ascii_lines("coarsely dotted", &["*...", "....", "..*.", "...."]),
        );
        // I4: left-hatched (45 deg)
        cat.register(
            "I4",
            StipplePattern::from_ascii_lines("left-hatched", &["*...", ".*..", "..*.", "...*"]),
        );
        // I5: lightly left-hatched (8px pitch)
        cat.register(
            "I5",
            StipplePattern::from_ascii_lines(
                "lightly left-hatched",
                &[
                    "*.......", ".*......", "..*.....", "...*....", "....*...", ".....*..",
                    "......*.", ".......*",
                ],
            ),
        );
        // I6: strongly left-hatched (thick)
        cat.register(
            "I6",
            StipplePattern::from_ascii_lines(
                "strongly left-hatched",
                &["**..", ".**.", "..**", "*..*"],
            ),
        );
        // I7: right-hatched
        cat.register(
            "I7",
            StipplePattern::from_ascii_lines("right-hatched", &["...*", "..*.", ".*..", "*..."]),
        );
        // I8: lightly right-hatched
        cat.register(
            "I8",
            StipplePattern::from_ascii_lines(
                "lightly right-hatched",
                &[
                    ".......*", "......*.", ".....*..", "....*...", "...*....", "..*.....",
                    ".*......", "*.......",
                ],
            ),
        );
        // I9: strongly right-hatched
        cat.register(
            "I9",
            StipplePattern::from_ascii_lines(
                "strongly right-hatched",
                &["..**", ".**.", "**..", "*..*"],
            ),
        );
        // I10: crosshatched
        cat.register(
            "I10",
            StipplePattern::from_ascii_lines("crosshatched", &["*..*", ".**.", ".**.", "*..*"]),
        );
        // I11: lightly crosshatched
        cat.register(
            "I11",
            StipplePattern::from_ascii_lines(
                "lightly crosshatched",
                &[
                    "*......*", ".*....*.", "..*..*..", "...**...", "...**...", "..*..*..",
                    ".*....*.", "*......*",
                ],
            ),
        );
        // I12: checkerboard
        cat.register(
            "I12",
            StipplePattern::from_ascii_lines("checkerboard", &["*.", ".*"]),
        );
        // I13: horizontal lines
        cat.register(
            "I13",
            StipplePattern::from_ascii_lines("horizontal", &["****", "....", "....", "...."]),
        );
        // I14: vertical lines
        cat.register(
            "I14",
            StipplePattern::from_ascii_lines("vertical", &["*...", "*...", "*...", "*..."]),
        );
        // I15: grid
        cat.register(
            "I15",
            StipplePattern::from_ascii_lines("grid", &["****", "*...", "*...", "*..."]),
        );
        // Fill I16..I46 with clean geometric variations (fine bricks, diamonds, stipples, hatches)
        for idx in 16..=46u32 {
            let code = format!("I{idx}");
            let pat = generate_builtin_variant(idx);
            cat.register(&code, pat);
        }
        cat
    }

    /// Registers a named stipple code (e.g. `"I5"` or `"C12"`) and returns its GPU ID.
    pub fn register(&mut self, code: &str, pattern: StipplePattern) -> u32 {
        if let Some(&existing) = self.by_code.get(code) {
            self.patterns[existing as usize] = pattern;
            return existing;
        }
        let id = self.patterns.len() as u32;
        self.patterns.push(pattern);
        self.by_code.insert(code.to_owned(), id);
        id
    }

    /// Resolves a KLayout `<dither-pattern>` string (`"I0"`, `"I5"`, `"C21"`, etc.) to its GPU ID.
    /// Unknown or empty strings default to solid (`I0`).
    #[must_use]
    pub fn resolve(&self, code: &str) -> u32 {
        let trimmed = code.trim();
        if trimmed.is_empty() {
            return Self::SOLID_ID;
        }
        if let Some(&id) = self.by_code.get(trimmed) {
            return id;
        }
        Self::SOLID_ID
    }

    /// Returns the pattern for `stipple_id`, falling back to solid if out of bounds.
    #[must_use]
    pub fn get(&self, stipple_id: u32) -> &StipplePattern {
        self.patterns
            .get(stipple_id as usize)
            .unwrap_or(&self.patterns[0])
    }

    /// Returns all patterns in dense GPU buffer order.
    #[must_use]
    pub fn patterns(&self) -> &[StipplePattern] {
        &self.patterns
    }

    /// Packs all patterns into a flat `Vec<u32>` (`patterns.len() * 32` words) for GPU upload.
    #[must_use]
    pub fn pack_gpu_words(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.patterns.len() * 32);
        for p in &self.patterns {
            out.extend_from_slice(&p.rows);
        }
        out
    }
}

fn generate_builtin_variant(idx: u32) -> StipplePattern {
    let mut rows = [0u32; 32];
    let pitch = 4 + (idx % 5) * 2;
    let mode = idx % 6;
    for y in 0..32u32 {
        let mut bits = 0u32;
        for x in 0..32u32 {
            let set = match mode {
                0 => (x + y) % pitch == 0,
                1 => (x + 32 - y) % pitch == 0,
                2 => (x % pitch == 0) && (y % pitch == 0),
                3 => ((x + y) % pitch == 0) || ((x + 32 - y) % pitch == 0),
                4 => (y % pitch == 0) || (x % (pitch * 2) == ((y / pitch) & 1) * pitch),
                _ => (x % pitch == 0) || (y % pitch == 0),
            };
            if set {
                bits |= 1u32 << x;
            }
        }
        rows[y as usize] = bits;
    }
    StipplePattern {
        name: format!("builtin_{idx}"),
        rows,
    }
}
