// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room reader for `rustdrc.deck.v1` rule decks (the single source of truth for layout
//! rule values; RustLayout never links RustDRC in-process).

use std::collections::BTreeMap;

use serde::Deserialize;

/// Deck schema identifier.
pub const DECK_SCHEMA: &str = "rustdrc.deck.v1";

/// Derived-layer expression of a deck layer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LayerExpr {
    /// Raw GDSII `(layer, datatype)`.
    Gds {
        /// GDSII layer.
        gds_layer: u16,
        /// GDSII datatype.
        gds_datatype: u16,
    },
    /// Boolean OR.
    Or {
        /// Operand.
        a: String,
        /// Operand.
        b: String,
    },
    /// Boolean AND.
    And {
        /// Operand.
        a: String,
        /// Operand.
        b: String,
    },
    /// Boolean A NOT B.
    Not {
        /// Operand.
        a: String,
        /// Operand.
        b: String,
    },
    /// Shapes of `a` interacting with (touching / overlapping) `b`.
    Interacting {
        /// Operand.
        a: String,
        /// Operand.
        b: String,
    },
    /// Any other derived kind (ignored by RustLayout's local checks).
    #[serde(other)]
    Other,
}

/// One rule check.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Check {
    /// Minimum width.
    MinWidth {
        /// Layer.
        layer: String,
        /// Minimum (nm).
        min_nm: i64,
    },
    /// Minimum spacing between distinct polygons (and notches).
    MinSpacing {
        /// Layer.
        layer: String,
        /// Minimum (nm).
        min_nm: i64,
        /// Whether same-polygon notches are checked.
        #[serde(default)]
        include_notch: bool,
    },
    /// Minimum merged-polygon area.
    MinArea {
        /// Layer.
        layer: String,
        /// Minimum area (nm^2).
        min_nm2: i64,
    },
    /// `outer` encloses `inner` by `min_nm` on all sides (and optionally `opposite_nm` on one
    /// pair of opposite sides).
    Enclosure {
        /// Enclosing layer.
        outer: String,
        /// Enclosed layer.
        inner: String,
        /// Minimum enclosure (nm).
        min_nm: i64,
        /// Optional opposite-pair enclosure (nm).
        #[serde(default)]
        opposite_nm: Option<i64>,
    },
    /// Spacing between two layers.
    TwoLayerSpacing {
        /// Layer A.
        a: String,
        /// Layer B.
        b: String,
        /// Minimum (nm).
        min_nm: i64,
        /// Whether interacting pairs are exempt.
        #[serde(default)]
        allow_interaction: bool,
    },
    /// Wide-metal spacing.
    WideMetalSpacing {
        /// Layer.
        layer: String,
        /// Width threshold (nm).
        width_nm: i64,
        /// Parallel-run threshold (nm).
        run_nm: i64,
        /// Minimum (nm).
        min_nm: i64,
    },
    /// End-of-line enclosure.
    EolEnclosure {
        /// Enclosing layer.
        outer: String,
        /// Enclosed layer.
        inner: String,
        /// Line-end width threshold (nm).
        width_nm: i64,
        /// Run (nm).
        run_nm: i64,
        /// Minimum (nm).
        min_nm: i64,
    },
    /// Off-manufacturing-grid vertices.
    OffGrid {
        /// Layer.
        layer: String,
    },
    /// Any other check (density, antenna, latch-up, same-net spacing, holes, ...).
    #[serde(other)]
    Other,
}

/// Rule entry.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Rule {
    /// Rule id (e.g. `M1.b`).
    pub id: String,
    /// Suite (`main`, `antenna`, `density`, `latchup`).
    pub suite: String,
    /// Check payload.
    pub check: Check,
}

/// Parsed `rustdrc.deck.v1` deck.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Deck {
    /// Schema (always [`DECK_SCHEMA`]).
    pub schema: String,
    /// Deck title.
    pub name: String,
    /// PDK id.
    pub pdk: String,
    /// Manufacturing grid (nm).
    pub grid_nm: i64,
    /// Named layers.
    pub layers: BTreeMap<String, LayerExpr>,
    /// Rules.
    pub rules: Vec<Rule>,
}

impl Deck {
    /// Parses deck JSON.
    ///
    /// # Errors
    /// Malformed JSON or a wrong schema.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let deck: Self = serde_json::from_str(text).map_err(|e| format!("invalid deck: {e}"))?;
        if deck.schema != DECK_SCHEMA {
            return Err(format!(
                "unsupported deck schema '{}' (expected '{DECK_SCHEMA}')",
                deck.schema
            ));
        }
        if deck.grid_nm <= 0 {
            return Err("deck grid_nm must be positive".to_owned());
        }
        Ok(deck)
    }

    /// GDSII pair of a raw deck layer.
    #[must_use]
    pub fn gds(&self, name: &str) -> Option<(u16, u16)> {
        match self.layers.get(name)? {
            LayerExpr::Gds {
                gds_layer,
                gds_datatype,
            } => Some((*gds_layer, *gds_datatype)),
            _ => None,
        }
    }

    /// Deck layer name of a raw GDSII pair.
    #[must_use]
    pub fn name_of(&self, pair: (u16, u16)) -> Option<&str> {
        self.layers.iter().find_map(|(name, e)| match e {
            LayerExpr::Gds {
                gds_layer,
                gds_datatype,
            } if (*gds_layer, *gds_datatype) == pair => Some(name.as_str()),
            _ => None,
        })
    }

    /// The raw layer a derived layer is primarily drawn on (`a` operand chain, except `or`
    /// of a drawing layer with its filler, which resolves to the drawing layer).
    #[must_use]
    pub fn base_of<'a>(&'a self, name: &'a str) -> &'a str {
        let mut cur = name;
        for _ in 0..32 {
            match self.layers.get(cur) {
                Some(
                    LayerExpr::Or { a, .. }
                    | LayerExpr::And { a, .. }
                    | LayerExpr::Not { a, .. }
                    | LayerExpr::Interacting { a, .. },
                ) => cur = a,
                _ => return cur,
            }
        }
        cur
    }

    /// Main-suite rules.
    pub fn main_rules(&self) -> impl Iterator<Item = &Rule> {
        self.rules.iter().filter(|r| r.suite == "main")
    }

    /// Largest `min_width` over rules whose layer resolves to raw layer `base`.
    #[must_use]
    pub fn min_width(&self, base: &str) -> Option<i64> {
        self.main_rules()
            .filter_map(|r| match &r.check {
                Check::MinWidth { layer, min_nm } if self.base_of(layer) == base => Some(*min_nm),
                _ => None,
            })
            .max()
    }

    /// Largest `min_spacing` over rules whose layer resolves to raw layer `base`.
    #[must_use]
    pub fn min_spacing(&self, base: &str) -> Option<i64> {
        self.main_rules()
            .filter_map(|r| match &r.check {
                Check::MinSpacing { layer, min_nm, .. } if self.base_of(layer) == base => {
                    Some(*min_nm)
                }
                _ => None,
            })
            .max()
    }

    /// Largest `min_area` (nm^2) for raw layer `base`.
    #[must_use]
    pub fn min_area(&self, base: &str) -> Option<i64> {
        self.main_rules()
            .filter_map(|r| match &r.check {
                Check::MinArea { layer, min_nm2 } if self.base_of(layer) == base => Some(*min_nm2),
                _ => None,
            })
            .max()
    }

    /// `(min, opposite)` enclosure of raw `inner` by raw `outer` (maximum over matching rules,
    /// including end-of-line enclosure values as an opposite-pair requirement).
    #[must_use]
    pub fn enclosure(&self, outer: &str, inner: &str) -> Option<(i64, i64)> {
        let mut out: Option<(i64, i64)> = None;
        for r in self.main_rules() {
            let (o, i, min, opp) = match &r.check {
                Check::Enclosure {
                    outer: o,
                    inner: i,
                    min_nm,
                    opposite_nm,
                } => (o, i, *min_nm, opposite_nm.unwrap_or(*min_nm)),
                Check::EolEnclosure {
                    outer: o,
                    inner: i,
                    min_nm,
                    ..
                } => (o, i, 0, *min_nm),
                _ => continue,
            };
            if self.base_of(o) == outer && self.base_of(i) == inner {
                let cur = out.get_or_insert((0, 0));
                cur.0 = cur.0.max(min);
                cur.1 = cur.1.max(opp).max(cur.0);
            }
        }
        out
    }

    /// Largest two-layer spacing between raw layers `a` and `b` (either order).
    #[must_use]
    pub fn two_layer_spacing(&self, a: &str, b: &str) -> Option<i64> {
        self.main_rules()
            .filter_map(|r| match &r.check {
                Check::TwoLayerSpacing {
                    a: ra,
                    b: rb,
                    min_nm,
                    ..
                } => {
                    let (x, y) = (self.base_of(ra), self.base_of(rb));
                    ((x == a && y == b) || (x == b && y == a)).then_some(*min_nm)
                }
                _ => None,
            })
            .max()
    }

    /// Wide-metal spacing tiers `(width_threshold, run, spacing)` for raw layer `base`.
    #[must_use]
    pub fn wide_spacing(&self, base: &str) -> Vec<(i64, i64, i64)> {
        self.main_rules()
            .filter_map(|r| match &r.check {
                Check::WideMetalSpacing {
                    layer,
                    width_nm,
                    run_nm,
                    min_nm,
                } if self.base_of(layer) == base => Some((*width_nm, *run_nm, *min_nm)),
                _ => None,
            })
            .collect()
    }
}
