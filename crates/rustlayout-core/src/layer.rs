//! GDSII / OASIS `(layer, datatype)` identifier.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::LayoutError;

/// Canonical `(layer, datatype)` key identifying a mask layer in GDSII and OASIS files.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct LayerKey {
    /// GDSII/OASIS layer number.
    pub layer: u16,
    /// GDSII/OASIS datatype (or texttype for `TEXT` records).
    pub datatype: u16,
}

impl LayerKey {
    /// Creates a new `(layer, datatype)` key.
    #[must_use]
    pub const fn new(layer: u16, datatype: u16) -> Self {
        Self { layer, datatype }
    }

    /// Packs the key into a single `u32` (`(layer << 16) | datatype`) for compact hashing/keys.
    #[must_use]
    pub const fn to_u32(self) -> u32 {
        ((self.layer as u32) << 16) | (self.datatype as u32)
    }

    /// Unpacks a `u32` created by [`Self::to_u32`].
    #[must_use]
    pub const fn from_u32(packed: u32) -> Self {
        Self {
            layer: (packed >> 16) as u16,
            datatype: (packed & 0xFFFF) as u16,
        }
    }
}

impl fmt::Display for LayerKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.layer, self.datatype)
    }
}

impl FromStr for LayerKey {
    type Err = LayoutError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let (layer_str, dt_str) = trimmed.split_once('/').unwrap_or((trimmed, "0"));
        let layer =
            layer_str
                .trim()
                .parse::<u16>()
                .map_err(|err| LayoutError::InvalidLayerSpec {
                    spec: s.to_owned(),
                    reason: format!("invalid layer number: {err}"),
                })?;
        let datatype =
            dt_str
                .trim()
                .parse::<u16>()
                .map_err(|err| LayoutError::InvalidLayerSpec {
                    spec: s.to_owned(),
                    reason: format!("invalid datatype number: {err}"),
                })?;
        Ok(Self { layer, datatype })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_key_parse_and_display() {
        let key: LayerKey = "68/20".parse().expect("valid layer spec");
        assert_eq!(key, LayerKey::new(68, 20));
        assert_eq!(key.to_string(), "68/20");
        assert_eq!(LayerKey::from_u32(key.to_u32()), key);

        let default_dt: LayerKey = "68".parse().expect("layer without datatype defaults to 0");
        assert_eq!(default_dt, LayerKey::new(68, 0));

        assert!("abc/20".parse::<LayerKey>().is_err());
        assert!("68/99999".parse::<LayerKey>().is_err());
    }
}
