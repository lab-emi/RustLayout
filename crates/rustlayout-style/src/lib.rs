//! KLayout `.lyp` XML layer styling, 32x32 screen-space stipple bitmasks, and open-PDK presets.

pub mod color;
pub mod lyp;
pub mod presets;
pub mod stipple;

pub use color::{Rgba8, fallback_color_for_layer};
pub use lyp::{LayerStyle, LayerStyleTable};
pub use presets::PdkPreset;
pub use stipple::{StippleCatalog, StipplePattern};
