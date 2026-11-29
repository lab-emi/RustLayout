//! Built-in open-PDK layer style presets (SKY130A, IHP SG13G2, GF180MCU D, Canonical).

use rustlayout_core::LayerKey;
use serde::{Deserialize, Serialize};

use crate::color::Rgba8;
use crate::lyp::{LayerStyle, LayerStyleTable};
use crate::stipple::StippleCatalog;

/// Built-in PDK style preset selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdkPreset {
    /// Automatic palette generated from the loaded layout's layers.
    #[default]
    Auto,
    /// SkyWater SKY130A open PDK (nwell, diff, poly, li1, met1..met5, vias, pins).
    Sky130A,
    /// IHP SG13G2 130nm BiCMOS open PDK (Activ, GatPoly, Cont, Metal1..TopMetal2).
    IhpSg13g2,
    /// GlobalFoundries GF180MCU D open PDK (COMP, Poly2, Contact, Metal1..Metal5).
    Gf180McuD,
    /// Canonical fixture test palette (`1/0..5/0`, `68/20`, `68/16`).
    Canonical,
}

impl PdkPreset {
    /// All selectable presets for UI dropdowns and CLI help.
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::Sky130A,
        Self::IhpSg13g2,
        Self::Gf180McuD,
        Self::Canonical,
    ];

    /// Human-readable display label.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Auto => "Auto Palette",
            Self::Sky130A => "SKY130A",
            Self::IhpSg13g2 => "IHP SG13G2",
            Self::Gf180McuD => "GF180MCU D",
            Self::Canonical => "Canonical",
        }
    }

    /// Builds a [`LayerStyleTable`] for this preset.
    #[must_use]
    pub fn build_table(self) -> LayerStyleTable {
        let mut table = LayerStyleTable::new();
        let specs: &[(u16, u16, &str, Rgba8, &str)] = match self {
            Self::Auto => &[],
            Self::Sky130A => &[
                (64, 20, "nwell.drawing", Rgba8::rgb(0x28, 0x88, 0x60), "I3"),
                (65, 20, "diff.drawing", Rgba8::rgb(0x38, 0xC8, 0x58), "I5"),
                (65, 44, "tap.drawing", Rgba8::rgb(0x20, 0xA8, 0x80), "I5"),
                (66, 20, "poly.drawing", Rgba8::rgb(0xE8, 0x48, 0x48), "I7"),
                (66, 44, "licon1.drawing", Rgba8::rgb(0xD8, 0xD8, 0x50), "I0"),
                (67, 20, "li1.drawing", Rgba8::rgb(0x98, 0x70, 0xE8), "I5"),
                (67, 44, "mcon.drawing", Rgba8::rgb(0xF0, 0xC0, 0x38), "I0"),
                (68, 20, "met1.drawing", Rgba8::rgb(0x40, 0x88, 0xFF), "I5"),
                (68, 16, "met1.pin", Rgba8::rgb(0x70, 0xB8, 0xFF), "I1"),
                (68, 44, "via.drawing", Rgba8::rgb(0xF0, 0xB0, 0x30), "I0"),
                (69, 20, "met2.drawing", Rgba8::rgb(0xF0, 0x58, 0xA0), "I9"),
                (69, 44, "via2.drawing", Rgba8::rgb(0x38, 0xD8, 0xD8), "I0"),
                (70, 20, "met3.drawing", Rgba8::rgb(0x48, 0xD8, 0xA0), "I4"),
                (70, 44, "via3.drawing", Rgba8::rgb(0xF0, 0x8A, 0x4B), "I0"),
                (71, 20, "met4.drawing", Rgba8::rgb(0xD8, 0x80, 0xFF), "I8"),
                (71, 44, "via4.drawing", Rgba8::rgb(0xFF, 0xE0, 0x60), "I0"),
                (72, 20, "met5.drawing", Rgba8::rgb(0xF0, 0x98, 0x40), "I10"),
                (235, 4, "prBoundary", Rgba8::rgb(0xA8, 0xB8, 0xC8), "I1"),
            ],
            Self::IhpSg13g2 => &[
                (31, 0, "NWell.drawing", Rgba8::rgb(0x28, 0x90, 0x68), "I3"),
                (1, 0, "Activ.drawing", Rgba8::rgb(0x38, 0xD0, 0x58), "I5"),
                (5, 0, "GatPoly.drawing", Rgba8::rgb(0xF0, 0x48, 0x48), "I7"),
                (6, 0, "Cont.drawing", Rgba8::rgb(0xE8, 0xD8, 0x40), "I0"),
                (8, 0, "Metal1.drawing", Rgba8::rgb(0x40, 0x90, 0xFF), "I5"),
                (8, 2, "Metal1.pin", Rgba8::rgb(0x70, 0xC0, 0xFF), "I1"),
                (19, 0, "Via1.drawing", Rgba8::rgb(0xF0, 0xB0, 0x30), "I0"),
                (10, 0, "Metal2.drawing", Rgba8::rgb(0xF0, 0x60, 0xA8), "I9"),
                (29, 0, "Via2.drawing", Rgba8::rgb(0x38, 0xD8, 0xD8), "I0"),
                (30, 0, "Metal3.drawing", Rgba8::rgb(0x48, 0xD8, 0x98), "I4"),
                (49, 0, "Via3.drawing", Rgba8::rgb(0xF0, 0x8A, 0x4B), "I0"),
                (50, 0, "Metal4.drawing", Rgba8::rgb(0xC8, 0x78, 0xFF), "I8"),
                (66, 0, "Via4.drawing", Rgba8::rgb(0xFF, 0xE0, 0x60), "I0"),
                (67, 0, "Metal5.drawing", Rgba8::rgb(0xF0, 0x98, 0x40), "I10"),
                (
                    126,
                    0,
                    "TopMetal1.drawing",
                    Rgba8::rgb(0x50, 0xE0, 0xE8),
                    "I11",
                ),
                (
                    134,
                    0,
                    "TopMetal2.drawing",
                    Rgba8::rgb(0xFF, 0xB0, 0x60),
                    "I10",
                ),
                (189, 4, "prBoundary", Rgba8::rgb(0xA8, 0xB8, 0xC8), "I1"),
            ],
            Self::Gf180McuD => &[
                (21, 0, "Nwell", Rgba8::rgb(0x28, 0x90, 0x68), "I3"),
                (22, 0, "COMP", Rgba8::rgb(0x38, 0xD0, 0x58), "I5"),
                (30, 0, "Poly2", Rgba8::rgb(0xF0, 0x48, 0x48), "I7"),
                (33, 0, "Contact", Rgba8::rgb(0xE8, 0xD8, 0x40), "I0"),
                (34, 0, "Metal1", Rgba8::rgb(0x40, 0x90, 0xFF), "I5"),
                (35, 0, "Via1", Rgba8::rgb(0xF0, 0xB0, 0x30), "I0"),
                (36, 0, "Metal2", Rgba8::rgb(0xF0, 0x60, 0xA8), "I9"),
                (38, 0, "Via2", Rgba8::rgb(0x38, 0xD8, 0xD8), "I0"),
                (42, 0, "Metal3", Rgba8::rgb(0x48, 0xD8, 0x98), "I4"),
                (40, 0, "Via3", Rgba8::rgb(0xF0, 0x8A, 0x4B), "I0"),
                (46, 0, "Metal4", Rgba8::rgb(0xC8, 0x78, 0xFF), "I8"),
                (41, 0, "Via4", Rgba8::rgb(0xFF, 0xE0, 0x60), "I0"),
                (81, 0, "Metal5", Rgba8::rgb(0xF0, 0x98, 0x40), "I10"),
                (0, 0, "PR_bndry", Rgba8::rgb(0xA8, 0xB8, 0xC8), "I1"),
            ],
            Self::Canonical => &[
                (1, 0, "M1 (1/0)", Rgba8::rgb(0x40, 0x80, 0xFF), "I5"),
                (2, 0, "M2 (2/0)", Rgba8::rgb(0xFF, 0x50, 0x50), "I9"),
                (3, 0, "POLY (3/0)", Rgba8::rgb(0x40, 0xD0, 0x80), "I0"),
                (4, 0, "VIA (4/0)", Rgba8::rgb(0xF0, 0xB0, 0x30), "I2"),
                (5, 0, "M3 (5/0)", Rgba8::rgb(0xC0, 0x60, 0xFF), "I7"),
                (
                    68,
                    20,
                    "SPECIAL (68/20)",
                    Rgba8::rgb(0x30, 0xD8, 0xD8),
                    "I0",
                ),
                (68, 16, "PIN (68/16)", Rgba8::rgb(0xFF, 0x98, 0x40), "I1"),
            ],
        };

        for (idx, &(layer, dt, name, color, stipple)) in specs.iter().enumerate() {
            table.upsert(LayerStyle {
                layer: LayerKey::new(layer, dt),
                name: name.to_owned(),
                fill_color: color,
                frame_color: color,
                stipple_id: StippleCatalog::SOLID_ID,
                stipple_code: stipple.to_owned(),
                visible: true,
                valid: true,
                transparent: false,
                width: 1,
                opacity: 0.85,
                z_order: idx as i32,
            });
        }
        table
    }
}
