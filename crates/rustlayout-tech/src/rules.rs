// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! PDK technology rules: RustDRC deck values joined with the RustRCX process stack.

use std::path::Path;

use rustrcx_profile::presets::builtin_stack;
use rustrcx_profile::stack::{ConductorKind, Corner, GdsLayerPair, PdkKind, ProcessStack};

use crate::deck::{Check, Deck};

/// Embedded IHP SG13G2 deck (byte copy of `RustDRC/fixtures/pdk/ihp-sg13g2-drc-deck.json`).
pub const IHP_DECK: &str = include_str!("../decks/ihp-sg13g2-drc-deck.json");
/// Embedded SKY130A deck (byte copy of `RustDRC/fixtures/pdk/sky130A-drc-deck.json`).
pub const SKY130_DECK: &str = include_str!("../decks/sky130A-drc-deck.json");
/// Embedded GF180MCU D deck (byte copy of `RustDRC/fixtures/pdk/gf180mcuD-drc-deck.json`).
pub const GF180_DECK: &str = include_str!("../decks/gf180mcuD-drc-deck.json");

/// Canonical PDK id (`ihp-sg13g2`, `sky130A`, `gf180mcuD`) of an alias.
#[must_use]
pub fn canonical_pdk(s: &str) -> Option<&'static str> {
    PdkKind::parse(s).map(PdkKind::as_str)
}

/// GDSII `(layer, datatype)`.
pub type Gds = (u16, u16);

fn pair(p: GdsLayerPair) -> Gds {
    (p.layer.max(0) as u16, p.datatype.max(0) as u16)
}

/// One routing / interconnect metal (bottom-up order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetalRule {
    /// Deck layer name (`m1`, `li1`, ...).
    pub name: String,
    /// RustRCX conductor name (`Metal1`, `li1`, ...).
    pub stack_name: String,
    /// Drawing pair.
    pub gds: Gds,
    /// Pin purpose pair (conductor), when the PDK has one.
    pub pin: Option<Gds>,
    /// Label (text) pair promoted to ports by RustRCX.
    pub label: Option<Gds>,
    /// Minimum width (nm).
    pub width: i64,
    /// Minimum spacing (nm).
    pub space: i64,
    /// Minimum area (nm^2).
    pub area: i64,
    /// Wide-metal spacing tiers `(width_threshold, run, spacing)`.
    pub wide: Vec<(i64, i64, i64)>,
}

/// One cut layer between two conductors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutRule {
    /// Deck layer name (`cont`, `v1`, `licon`, ...).
    pub name: String,
    /// Drawing pair.
    pub gds: Gds,
    /// Cut size (nm, square).
    pub size: i64,
    /// Cut-to-cut spacing (nm).
    pub space: i64,
    /// Deck name of the upper conductor.
    pub above: String,
    /// Deck names of the lower conductors.
    pub below: Vec<String>,
    /// `(min, opposite)` enclosure by the upper conductor.
    pub enc_above: (i64, i64),
    /// `(min, opposite)` enclosure by each lower conductor (same order as `below`).
    pub enc_below: Vec<(i64, i64)>,
}

/// Technology rules of one PDK.
#[derive(Debug, Clone)]
pub struct TechRules {
    /// Canonical PDK id.
    pub pdk: String,
    /// RustRCX PDK kind.
    pub kind: PdkKind,
    /// Manufacturing grid (nm).
    pub grid: i64,
    /// Database units per micrometre (all three PDKs: 1000, 1 DBU = 1 nm).
    pub dbu_per_um: u32,
    /// The parsed deck.
    pub deck: Deck,
    /// RustRCX nominal process stack.
    pub stack: ProcessStack,
    /// Interconnect metals bottom-up (local interconnect first where present).
    pub metals: Vec<MetalRule>,
    /// Cut layers bottom-up.
    pub cuts: Vec<CutRule>,
    /// Routing track pitch (nm) shared by PCell buses and the router.
    pub track_pitch: i64,
    /// Default routing wire width (nm).
    pub route_width: i64,
    /// Largest main-suite spacing / enclosure distance (nm): the dirty-region halo of local DRC.
    pub max_rule_halo_nm: i64,
}

impl TechRules {
    /// Rules of a PDK from the embedded deck.
    ///
    /// # Errors
    /// Unknown PDK.
    pub fn builtin(pdk: &str) -> Result<Self, String> {
        let kind = PdkKind::parse(pdk).ok_or_else(|| format!("unknown PDK '{pdk}'"))?;
        let text = match kind {
            PdkKind::IhpSg13g2 => IHP_DECK,
            PdkKind::Sky130A => SKY130_DECK,
            PdkKind::Gf180McuD => GF180_DECK,
        };
        Self::from_deck(kind, Deck::from_json(text)?)
    }

    /// Rules from an on-disk deck (`deck`), falling back to the embedded deck when the file is
    /// absent.
    ///
    /// # Errors
    /// Unknown PDK, unreadable or invalid deck.
    pub fn load(pdk: &str, deck: Option<&Path>) -> Result<Self, String> {
        let Some(path) = deck.filter(|p| p.exists()) else {
            return Self::builtin(pdk);
        };
        let kind = PdkKind::parse(pdk).ok_or_else(|| format!("unknown PDK '{pdk}'"))?;
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read deck {}: {e}", path.display()))?;
        Self::from_deck(kind, Deck::from_json(&text)?)
    }

    fn from_deck(kind: PdkKind, deck: Deck) -> Result<Self, String> {
        let stack = builtin_stack(kind, Corner::Nom);
        let mut metals = Vec::new();
        let mut cond_name: Vec<Option<String>> = vec![None; stack.conductors.len()];
        for (ci, c) in stack.conductors.iter().enumerate() {
            let Some(&drawing) = c.gds_drawing.first() else {
                continue;
            };
            let Some(name) = deck.name_of(pair(drawing)).map(str::to_owned) else {
                continue;
            };
            cond_name[ci] = Some(name.clone());
            if c.kind != ConductorKind::Metal {
                continue;
            }
            let label = c
                .gds_label
                .iter()
                .copied()
                .map(pair)
                .max_by_key(|p| p.1)
                .or_else(|| c.gds_pin.first().copied().map(pair));
            metals.push(MetalRule {
                width: deck.min_width(&name).unwrap_or(0),
                space: deck.min_spacing(&name).unwrap_or(0),
                area: deck.min_area(&name).unwrap_or(0),
                wide: deck.wide_spacing(&name),
                stack_name: c.name.clone(),
                gds: pair(drawing),
                pin: c.gds_pin.first().copied().map(pair),
                label,
                name,
            });
        }
        let mut cuts = Vec::new();
        for v in &stack.vias {
            let Some(&g) = v.gds_cut.first() else {
                continue;
            };
            let Some(name) = deck.name_of(pair(g)).map(str::to_owned) else {
                continue;
            };
            let Some(above) = cond_name.get(v.upper_layer).cloned().flatten() else {
                continue;
            };
            let below: Vec<String> = v
                .lower_layers
                .iter()
                .filter_map(|&i| cond_name.get(i).cloned().flatten())
                .collect();
            let enc_above = deck.enclosure(&above, &name).unwrap_or((0, 0));
            let enc_below = below
                .iter()
                .map(|b| deck.enclosure(b, &name).unwrap_or((0, 0)))
                .collect();
            cuts.push(CutRule {
                size: deck.min_width(&name).unwrap_or(0),
                space: deck.min_spacing(&name).unwrap_or(0),
                gds: pair(g),
                name,
                above,
                below,
                enc_above,
                enc_below,
            });
        }
        let max_rule_halo_nm = deck
            .main_rules()
            .filter_map(|r| match &r.check {
                Check::MinSpacing { min_nm, .. }
                | Check::TwoLayerSpacing { min_nm, .. }
                | Check::WideMetalSpacing { min_nm, .. }
                | Check::MinWidth { min_nm, .. }
                | Check::Enclosure { min_nm, .. }
                | Check::EolEnclosure { min_nm, .. } => Some(*min_nm),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let (track_pitch, route_width) = match kind {
            PdkKind::IhpSg13g2 => (600, 300),
            PdkKind::Sky130A => (700, 300),
            PdkKind::Gf180McuD => (800, 400),
        };
        Ok(Self {
            pdk: kind.as_str().to_owned(),
            kind,
            grid: deck.grid_nm,
            dbu_per_um: 1000,
            deck,
            stack,
            metals,
            cuts,
            track_pitch,
            route_width,
            max_rule_halo_nm,
        })
    }

    /// GDSII pair of a raw deck layer.
    ///
    /// # Panics
    /// Never for layers present in all supported decks; returns `(0, 0)` otherwise.
    #[must_use]
    pub fn gds(&self, layer: &str) -> Gds {
        self.deck.gds(layer).unwrap_or((0, 0))
    }

    /// Minimum width of a raw deck layer (0 when unconstrained).
    #[must_use]
    pub fn width(&self, layer: &str) -> i64 {
        self.deck.min_width(layer).unwrap_or(0)
    }

    /// Minimum spacing of a raw deck layer (0 when unconstrained).
    #[must_use]
    pub fn space(&self, layer: &str) -> i64 {
        self.deck.min_spacing(layer).unwrap_or(0)
    }

    /// Minimum area of a raw deck layer (0 when unconstrained).
    #[must_use]
    pub fn area(&self, layer: &str) -> i64 {
        self.deck.min_area(layer).unwrap_or(0)
    }

    /// `(min, opposite)` enclosure of `inner` by `outer` (0 when unconstrained).
    #[must_use]
    pub fn enc(&self, outer: &str, inner: &str) -> (i64, i64) {
        self.deck.enclosure(outer, inner).unwrap_or((0, 0))
    }

    /// Two-layer spacing (0 when unconstrained).
    #[must_use]
    pub fn space2(&self, a: &str, b: &str) -> i64 {
        self.deck.two_layer_spacing(a, b).unwrap_or(0)
    }

    /// Metal by deck name.
    #[must_use]
    pub fn metal(&self, name: &str) -> Option<&MetalRule> {
        self.metals.iter().find(|m| m.name == name)
    }

    /// Index of a metal by deck name.
    #[must_use]
    pub fn metal_index(&self, name: &str) -> Option<usize> {
        self.metals.iter().position(|m| m.name == name)
    }

    /// Cut joining `below` to `above` (deck names).
    #[must_use]
    pub fn cut_between(&self, below: &str, above: &str) -> Option<&CutRule> {
        self.cuts
            .iter()
            .find(|c| c.above == above && c.below.iter().any(|b| b == below))
    }

    /// Snaps up to the manufacturing grid.
    #[must_use]
    pub fn snap_up(&self, v: i64) -> i64 {
        let g = self.grid.max(1);
        v.div_euclid(g) * g + if v.rem_euclid(g) == 0 { 0 } else { g }
    }

    /// Snaps to the nearest even multiple of the grid at or above `v` (for centred shapes).
    #[must_use]
    pub fn snap_up2(&self, v: i64) -> i64 {
        let g = 2 * self.grid.max(1);
        v.div_euclid(g) * g + if v.rem_euclid(g) == 0 { 0 } else { g }
    }

    /// Label pair of the conductor drawn on `gds`.
    #[must_use]
    pub fn label_of(&self, gds: Gds) -> Option<Gds> {
        self.metals
            .iter()
            .find(|m| m.gds == gds)
            .and_then(|m| m.label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ihp_tables() {
        let t = TechRules::builtin("ihp").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(t.pdk, "ihp-sg13g2");
        let m1 = t.metal("m1").unwrap_or_else(|| panic!("m1"));
        assert_eq!((m1.width, m1.space, m1.area), (160, 180, 90_000));
        assert_eq!(m1.label, Some((8, 25)));
        let v1 = t.cut_between("m1", "m2").unwrap_or_else(|| panic!("v1"));
        assert_eq!((v1.size, v1.space), (190, 220));
        assert_eq!(v1.enc_below, vec![(10, 50)]);
        assert_eq!(v1.enc_above, (5, 50));
        let cont = t
            .cut_between("active", "m1")
            .unwrap_or_else(|| panic!("cont"));
        assert_eq!(cont.enc_above, (0, 50));
        assert_eq!(t.enc("active", "cont"), (70, 70));
        assert_eq!(t.enc("poly", "cont"), (70, 70));
        assert!(t.max_rule_halo_nm >= 1640);
    }

    #[test]
    fn sky130_and_gf180_tables() {
        let s = TechRules::builtin("sky130").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(s.metals[0].name, "li1");
        assert_eq!(
            s.cut_between("li1", "m1").map(|c| c.enc_above),
            Some((30, 30))
        );
        let g = TechRules::builtin("gf180").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(g.width("m1"), 230);
        assert_eq!(g.enc("m1", "v1"), (10, 60));
        assert_eq!(g.metal("m1").and_then(|m| m.label), Some((34, 10)));
    }
}
