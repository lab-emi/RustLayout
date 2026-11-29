//! RGBA8 color primitives, `#RRGGBB` parsing, brightness adjustment, and deterministic layer palette.

use std::fmt;

use rustlayout_core::LayerKey;
use serde::{Deserialize, Serialize};

/// 8-bit sRGB color with alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Rgba8 {
    /// Red channel (`0..=255`).
    pub r: u8,
    /// Green channel (`0..=255`).
    pub g: u8,
    /// Blue channel (`0..=255`).
    pub b: u8,
    /// Alpha channel (`0..=255`).
    pub a: u8,
}

impl Rgba8 {
    /// Solid opaque black (`#000000`).
    pub const BLACK: Self = Self::rgb(0, 0, 0);
    /// Solid opaque white (`#FFFFFF`).
    pub const WHITE: Self = Self::rgb(255, 255, 255);
    /// Signal Forge v2 deep ink viewport background (`#0B121B`).
    pub const SIGNAL_FORGE_INK: Self = Self::rgb(0x0B, 0x12, 0x1B);
    /// Signal Forge v2 copper highlight (`#F08A4B`).
    pub const SIGNAL_FORGE_COPPER: Self = Self::rgb(0xF0, 0x8A, 0x4B);
    /// Signal Forge v2 mint highlight (`#4ADBC0`).
    pub const SIGNAL_FORGE_MINT: Self = Self::rgb(0x4A, 0xDB, 0xC0);

    /// Constructs an opaque RGB color (`a = 255`).
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Constructs an RGBA color.
    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parses `#RRGGBB`, `#RRGGBBAA`, or `#RGB` hex color strings.
    #[must_use]
    pub fn from_hex(s: &str) -> Option<Self> {
        let hex = s.trim().strip_prefix('#')?;
        match hex.len() {
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some(Self::rgb(r, g, b))
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
                Some(Self::rgba(r, g, b, a))
            }
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                Some(Self::rgb(r, g, b))
            }
            _ => None,
        }
    }

    /// Formats as `#rrggbb` for KLayout `.lyp` export.
    #[must_use]
    pub fn to_hex_rgb(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// Applies KLayout's brightness adjustment (`-255..=255`).
    #[must_use]
    pub fn with_brightness(self, delta: i32) -> Self {
        let adj = |c: u8| -> u8 { (i32::from(c) + delta).clamp(0, 255) as u8 };
        Self::rgba(adj(self.r), adj(self.g), adj(self.b), self.a)
    }

    /// Converts to normalized `[f32; 4]` in `[0.0, 1.0]` for GPU uniforms.
    #[must_use]
    pub fn to_f32_array(self) -> [f32; 4] {
        [
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            f32::from(self.a) / 255.0,
        ]
    }
}

impl fmt::Display for Rgba8 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

/// Curated 16-color perceptually distinct palette tuned for dark IC layout backgrounds.
const AUTO_PALETTE: [Rgba8; 16] = [
    Rgba8::rgb(0x4A, 0x90, 0xFF), // azure
    Rgba8::rgb(0xF0, 0x5A, 0x5A), // coral red
    Rgba8::rgb(0x4A, 0xDB, 0x90), // mint green
    Rgba8::rgb(0xF0, 0xB8, 0x38), // amber gold
    Rgba8::rgb(0xC2, 0x6A, 0xFF), // violet
    Rgba8::rgb(0x38, 0xD8, 0xE8), // cyan
    Rgba8::rgb(0xF0, 0x8A, 0x4B), // copper
    Rgba8::rgb(0xE8, 0x68, 0xB8), // magenta
    Rgba8::rgb(0x8E, 0xD8, 0x48), // lime
    Rgba8::rgb(0x6C, 0xA8, 0xE8), // sky steel
    Rgba8::rgb(0xFF, 0x98, 0x60), // peach
    Rgba8::rgb(0x70, 0xE8, 0xC8), // seafoam
    Rgba8::rgb(0xD8, 0xC8, 0x50), // ochre
    Rgba8::rgb(0xA0, 0x88, 0xFF), // periwinkle
    Rgba8::rgb(0xFF, 0x70, 0x90), // rose
    Rgba8::rgb(0xB8, 0xC8, 0xD8), // silver slate
];

/// Deterministically assigns a perceptually distinct fallback color to any unmapped `(layer, datatype)`.
#[must_use]
pub fn fallback_color_for_layer(key: LayerKey) -> Rgba8 {
    let mut h = u64::from(key.to_u32()).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= h >> 30;
    AUTO_PALETTE[(h as usize) % AUTO_PALETTE.len()]
}
