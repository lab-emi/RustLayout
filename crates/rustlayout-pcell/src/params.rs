// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Parameter parsing: lengths in micrometres unless suffixed (`0.13`, `130n`, `2u`),
//! resistance in ohms (`36k`), capacitance in femtofarads unless suffixed (`10`, `10f`, `1p`).

use std::collections::BTreeMap;

use rustlayout_edit::EditResult;
use rustlayout_tech::spice_number;

use crate::builder::gen_err;

/// Parameter view.
#[derive(Debug, Clone, Copy)]
pub struct P<'a> {
    kind: &'a str,
    map: &'a BTreeMap<String, String>,
}

fn has_suffix(s: &str) -> bool {
    s.trim()
        .trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
        .chars()
        .last()
        .is_some_and(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E')
}

impl<'a> P<'a> {
    /// Wraps a parameter map.
    #[must_use]
    pub const fn new(kind: &'a str, map: &'a BTreeMap<String, String>) -> Self {
        Self { kind, map }
    }

    /// Raw string.
    #[must_use]
    pub fn raw(&self, key: &str) -> Option<&'a str> {
        self.map
            .get(key)
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
    }

    /// First present key among aliases.
    #[must_use]
    pub fn raw_any(&self, keys: &[&str]) -> Option<&'a str> {
        keys.iter().find_map(|k| self.raw(k))
    }

    /// Length in nm (`None` when absent).
    ///
    /// # Errors
    /// Unparsable value.
    pub fn len_nm(&self, keys: &[&str]) -> EditResult<Option<i64>> {
        let Some(s) = self.raw_any(keys) else {
            return Ok(None);
        };
        let v = spice_number(s).ok_or_else(|| gen_err(self.kind, format!("bad length '{s}'")))?;
        let nm = if has_suffix(s) { v * 1e9 } else { v * 1e3 };
        if !nm.is_finite() || nm <= 0.0 || nm > 1e8 {
            return Err(gen_err(self.kind, format!("length '{s}' out of range")));
        }
        Ok(Some(nm.round() as i64))
    }

    /// Positive integer with default.
    ///
    /// # Errors
    /// Unparsable or out of `lo..=hi`.
    pub fn int(&self, keys: &[&str], default: i64, lo: i64, hi: i64) -> EditResult<i64> {
        let Some(s) = self.raw_any(keys) else {
            return Ok(default);
        };
        let v = spice_number(s)
            .filter(|v| v.fract() == 0.0)
            .ok_or_else(|| gen_err(self.kind, format!("bad integer '{s}'")))?
            as i64;
        if v < lo || v > hi {
            return Err(gen_err(
                self.kind,
                format!("{} = {v} outside {lo}..={hi}", keys[0]),
            ));
        }
        Ok(v)
    }

    /// Boolean (`1/0/true/false/yes/no`) with default.
    #[must_use]
    pub fn flag(&self, key: &str, default: bool) -> bool {
        match self.raw(key).map(str::to_ascii_lowercase).as_deref() {
            Some("1" | "true" | "yes" | "on") => true,
            Some("0" | "false" | "no" | "off") => false,
            _ => default,
        }
    }

    /// Plain value in SI units (`36k` -> 36000).
    ///
    /// # Errors
    /// Unparsable value.
    pub fn si(&self, keys: &[&str]) -> EditResult<Option<f64>> {
        let Some(s) = self.raw_any(keys) else {
            return Ok(None);
        };
        spice_number(s)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(Some)
            .ok_or_else(|| gen_err(self.kind, format!("bad value '{s}'")))
    }

    /// Capacitance in fF (`10` = 10 fF, `10f`, `0.25p`).
    ///
    /// # Errors
    /// Unparsable value.
    pub fn cap_ff(&self, keys: &[&str]) -> EditResult<Option<f64>> {
        let Some(s) = self.raw_any(keys) else {
            return Ok(None);
        };
        let v = spice_number(s)
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or_else(|| gen_err(self.kind, format!("bad capacitance '{s}'")))?;
        Ok(Some(if has_suffix(s) { v * 1e15 } else { v }))
    }

    /// String with default.
    #[must_use]
    pub fn str_or(&self, key: &str, default: &'a str) -> &'a str {
        self.raw(key).unwrap_or(default)
    }
}

/// Formats nm as a canonical micrometre string (`130` -> `0.13`).
#[must_use]
pub fn um_str(nm: i64) -> String {
    let s = format!("{:.3}", nm as f64 / 1000.0);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths() {
        let mut m = BTreeMap::new();
        m.insert("w".to_owned(), "2".to_owned());
        m.insert("l".to_owned(), "130n".to_owned());
        m.insert("x".to_owned(), "0.5u".to_owned());
        let p = P::new("t", &m);
        assert_eq!(p.len_nm(&["w"]).ok().flatten(), Some(2000));
        assert_eq!(p.len_nm(&["l"]).ok().flatten(), Some(130));
        assert_eq!(p.len_nm(&["x"]).ok().flatten(), Some(500));
        assert_eq!(um_str(130), "0.13");
        assert_eq!(um_str(2000), "2");
    }
}
