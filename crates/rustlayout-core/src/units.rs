//! Database unit (DBU) types and exact GDSII IBM excess-64 8-byte float codec.

use serde::{Deserialize, Serialize};

/// Cell-local database unit coordinate (`i32`).
pub type Dbu = i32;

/// Hierarchical world-space database unit coordinate (`i64`) avoiding `i32` overflow.
pub type Dbu64 = i64;

/// Physical unit scaling carried in a GDSII `UNITS` record or OASIS header.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayoutUnits {
    /// Size of one database unit in user units (typically `0.001` for 1 nm DBU / 1 um user unit).
    pub user_unit_per_dbu: f64,
    /// Size of one database unit in meters (typically `1e-9` for 1 nm DBU).
    pub meters_per_dbu: f64,
}

impl LayoutUnits {
    /// Default nanometer DBU scaling (`1 DBU = 1 nm`, `1 user unit = 1 um`).
    pub const NANOMETER: Self = Self {
        user_unit_per_dbu: 1.0e-3,
        meters_per_dbu: 1.0e-9,
    };

    /// Creates unit scaling from GDSII `UNITS` values, validating positivity and finiteness.
    #[must_use]
    pub fn try_new(user_unit_per_dbu: f64, meters_per_dbu: f64) -> Option<Self> {
        if user_unit_per_dbu.is_finite()
            && user_unit_per_dbu > 0.0
            && meters_per_dbu.is_finite()
            && meters_per_dbu > 0.0
        {
            Some(Self {
                user_unit_per_dbu,
                meters_per_dbu,
            })
        } else {
            None
        }
    }

    /// Size of one DBU in micrometers (`meters_per_dbu * 1e6`).
    #[must_use]
    pub fn micrometers_per_dbu(self) -> f64 {
        self.meters_per_dbu * 1.0e6
    }

    /// Size of one DBU in nanometers (`meters_per_dbu * 1e9`).
    #[must_use]
    pub fn nanometers_per_dbu(self) -> f64 {
        self.meters_per_dbu * 1.0e9
    }

    /// Converts a DBU distance to micrometers.
    #[must_use]
    pub fn dbu_to_um(self, dbu: f64) -> f64 {
        dbu * self.micrometers_per_dbu()
    }

    /// Converts a distance in micrometers to DBU.
    #[must_use]
    pub fn um_to_dbu(self, um: f64) -> f64 {
        um / self.micrometers_per_dbu()
    }
}

impl Default for LayoutUnits {
    fn default() -> Self {
        Self::NANOMETER
    }
}

/// Decodes a GDSII 8-byte IBM System/360 excess-64 floating-point value into IEEE-754 `f64`.
///
/// Format: bit 63 is sign, bits 62..56 are base-16 exponent biased by 64, and bits 55..0 are
/// the fractional mantissa scaled by `2^-56`.
#[must_use]
pub fn decode_ibm_real8(bytes: [u8; 8]) -> f64 {
    let mantissa: u64 = (u64::from(bytes[1]) << 48)
        | (u64::from(bytes[2]) << 40)
        | (u64::from(bytes[3]) << 32)
        | (u64::from(bytes[4]) << 24)
        | (u64::from(bytes[5]) << 16)
        | (u64::from(bytes[6]) << 8)
        | u64::from(bytes[7]);
    if mantissa == 0 {
        return 0.0;
    }

    let sign = if (bytes[0] & 0x80) != 0 { -1.0 } else { 1.0 };
    let exp16 = i32::from(bytes[0] & 0x7F) - 64;
    // Value = sign * mantissa * 2^(4 * exp16 - 56).
    // Since exp16 in [-64, 63], pow2_exp in [-312, 196], which is always a normal IEEE-754 f64.
    let pow2_exp = 4 * exp16 - 56;
    let biased = u64::try_from(1023 + pow2_exp).expect("IBM exponent always fits IEEE-754 normal");
    let scale = f64::from_bits(biased << 52);
    sign * (mantissa as f64) * scale
}

/// Encodes an IEEE-754 `f64` into GDSII 8-byte IBM System/360 excess-64 floating-point format.
///
/// Non-finite or zero inputs encode as all-zero bytes.
#[must_use]
pub fn encode_ibm_real8(value: f64) -> [u8; 8] {
    if value == 0.0 || !value.is_finite() {
        return [0u8; 8];
    }

    let sign_bit = if value.is_sign_negative() {
        0x80u8
    } else {
        0x00u8
    };
    let mut abs = value.abs();
    let mut exp16: i32 = 0;

    while abs >= 1.0 {
        abs /= 16.0;
        exp16 += 1;
    }
    while abs < 0.0625 {
        abs *= 16.0;
        exp16 -= 1;
    }

    const TWO_POW_56: f64 = (1u64 << 56) as f64;
    let mut mantissa = (abs * TWO_POW_56).round() as u64;
    if mantissa >= (1u64 << 56) {
        mantissa >>= 4;
        exp16 += 1;
    }

    let biased = exp16 + 64;
    if biased < 0 {
        return [0u8; 8];
    }
    let exp_byte = if biased > 127 { 127u8 } else { biased as u8 };

    [
        sign_bit | exp_byte,
        ((mantissa >> 48) & 0xFF) as u8,
        ((mantissa >> 40) & 0xFF) as u8,
        ((mantissa >> 32) & 0xFF) as u8,
        ((mantissa >> 24) & 0xFF) as u8,
        ((mantissa >> 16) & 0xFF) as u8,
        ((mantissa >> 8) & 0xFF) as u8,
        (mantissa & 0xFF) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ibm_real8_known_vectors() {
        assert_eq!(decode_ibm_real8([0; 8]), 0.0);
        assert_eq!(
            encode_ibm_real8(1.0),
            [0x41, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            decode_ibm_real8([0x41, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            1.0
        );
        assert_eq!(
            encode_ibm_real8(-2.0),
            [0xC1, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            decode_ibm_real8([0xC1, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            -2.0
        );
    }

    #[test]
    fn ibm_real8_roundtrip_common_gds_values() {
        let samples = [
            1.0e-9, 1.0e-6, 1.0e-3, 0.005, 0.5, 1.0, 2.0, 45.0, 90.0, 180.0, 270.0, -30.5,
            12345.6789, 1.0e-12,
        ];
        for sample in samples {
            let encoded = encode_ibm_real8(sample);
            let decoded = decode_ibm_real8(encoded);
            let rel_err = (decoded - sample).abs() / sample.abs();
            assert!(
                rel_err < 1.0e-15,
                "roundtrip error too large for {sample}: decoded={decoded}, rel_err={rel_err}"
            );
        }
    }
}
