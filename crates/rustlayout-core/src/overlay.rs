// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RustLayout visual overlays on the layout's integer DBU grid.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::LazyLock;

use serde::de::{Error as _, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use crate::{LayoutError, LayoutUnits, ResourceLimits, Result};

/// Resource caps for overlay JSON input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayLimits {
    /// Maximum JSON bytes, including whitespace.
    pub max_bytes: usize,
    /// Maximum heatmap tiles.
    pub max_tiles: usize,
    /// Maximum violation markers.
    pub max_markers: usize,
}

impl Default for OverlayLimits {
    fn default() -> Self {
        Self {
            max_bytes: 32 * 1024 * 1024,
            max_tiles: 250_000,
            max_markers: 100_000,
        }
    }
}

/// Supported overlay schema identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum OverlaySchema {
    /// Version 1 of the RustLayout visual overlay schema.
    #[serde(rename = "rustlayout.overlay.v1")]
    V1,
}

/// Source of the analysis data in an overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayKind {
    /// IR-drop analysis.
    IrDrop,
    /// Design rule checking.
    Drc,
    /// Layout versus schematic checking.
    Lvs,
    /// Other analysis, such as a standalone electromigration report.
    Generic,
}

/// Severity of an overlay marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerSeverity {
    /// Error.
    Error,
    /// Warning.
    Warning,
    /// Informational marker.
    Info,
}

impl MarkerSeverity {
    /// Returns an opaque severity color in sRGB.
    #[must_use]
    pub const fn rgba(self) -> [u8; 4] {
        match self {
            Self::Error => [250, 58, 97, 255],
            Self::Warning => [255, 188, 56, 255],
            Self::Info => [50, 222, 241, 255],
        }
    }
}

/// A rectangular sample of a heatmap.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct HeatmapTile {
    /// Integer DBU bounds in `[min_x, min_y, max_x, max_y]` order.
    pub bbox_dbu: [i64; 4],
    /// Sample value in the heatmap's unit.
    pub value: f64,
}

/// A spatial violation or hotspot, including point and line markers.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct OverlayMarker {
    /// Integer DBU bounds in `[min_x, min_y, max_x, max_y]` order.
    pub bbox_dbu: [i64; 4],
    /// Severity used to select the outline color.
    pub severity: MarkerSeverity,
    /// Analysis category, such as `em_violation`.
    pub category: String,
    /// Human-readable description.
    pub label: String,
    /// Optional analysis value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
}

/// A scalar field represented as rectangular tiles.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Heatmap {
    /// Unit of the heatmap values (for example, `mV`).
    pub unit: String,
    /// Value at the low end of the color scale.
    pub min_value: f64,
    /// Value at the high end of the color scale.
    pub max_value: f64,
    /// Tiles in paint order.
    pub tiles: Vec<HeatmapTile>,
}

impl Heatmap {
    /// Maps a finite sample from a validated heatmap to `[0, 1]` for coloring.
    #[must_use]
    pub fn normalized_value(&self, value: f64) -> f64 {
        if self.min_value == self.max_value {
            return 0.5;
        }
        let value = value.clamp(self.min_value, self.max_value);
        let range = self.max_value - self.min_value;
        if range.is_finite() {
            (value - self.min_value) / range
        } else {
            (value * 0.5 - self.min_value * 0.5) / (self.max_value * 0.5 - self.min_value * 0.5)
        }
    }
}

/// Analysis results on the same integer DBU grid as the layout being annotated.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LayoutOverlay {
    /// Version tag in the JSON document.
    pub schema: OverlaySchema,
    /// Source of the analysis data.
    pub kind: OverlayKind,
    /// Human-readable title.
    pub title: String,
    /// Number of layout database units per micrometer.
    pub dbu_per_micron: f64,
    /// Optional scalar field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heatmap: Option<Heatmap>,
    /// Spatial markers in paint order.
    pub markers: Vec<OverlayMarker>,
    /// Optional per-frequency / per-layer frames (`RustEMS overlay --freqs-ghz --per-layer`).
    /// Absent in single-frame documents, which therefore round-trip unchanged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<OverlayFrame>,
}

/// One frequency (and optionally one conductor layer) of a multi-frame EM overlay.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OverlayFrame {
    /// Analysis frequency in GHz.
    pub freq_ghz: f64,
    /// Conductor layer name (`TopMetal2`, ...); `None` for the all-layer frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// Frame scalar field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heatmap: Option<Heatmap>,
    /// Frame markers in paint order.
    pub markers: Vec<OverlayMarker>,
}

impl OverlayFrame {
    /// Whether this frame is at `freq_ghz` (relative tolerance `1e-6`, `None` matches any).
    #[must_use]
    pub fn at_freq(&self, freq_ghz: Option<f64>) -> bool {
        freq_ghz.is_none_or(|f| (self.freq_ghz - f).abs() <= 1.0e-6 * f.abs().max(1.0))
    }

    /// Whether this frame is the `layer` frame (case-insensitive; `None` selects the
    /// all-layer frame).
    #[must_use]
    pub fn on_layer(&self, layer: Option<&str>) -> bool {
        match (layer, self.layer.as_deref()) {
            (None, None) => true,
            (Some(want), Some(have)) => want.eq_ignore_ascii_case(have),
            _ => false,
        }
    }
}

impl LayoutOverlay {
    /// Total heatmap tiles of the document and all frames.
    #[must_use]
    pub fn tile_count(&self) -> usize {
        self.heatmap.as_ref().map_or(0, |h| h.tiles.len())
            + self
                .frames
                .iter()
                .map(|f| f.heatmap.as_ref().map_or(0, |h| h.tiles.len()))
                .sum::<usize>()
    }

    /// Total markers of the document and all frames.
    #[must_use]
    pub fn marker_count(&self) -> usize {
        self.markers.len() + self.frames.iter().map(|f| f.markers.len()).sum::<usize>()
    }

    /// Distinct frame frequencies in document order.
    #[must_use]
    pub fn frame_freqs(&self) -> Vec<f64> {
        let mut out: Vec<f64> = Vec::new();
        for f in &self.frames {
            if !out.iter().any(|g| (g - f.freq_ghz).abs() <= 1.0e-9) {
                out.push(f.freq_ghz);
            }
        }
        out
    }

    /// Distinct per-layer frame names in document order.
    #[must_use]
    pub fn frame_layers(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for f in &self.frames {
            if let Some(l) = &f.layer
                && !out.contains(l)
            {
                out.push(l.clone());
            }
        }
        out
    }

    /// Single-frame overlay of the frame at `freq_ghz` on `layer` (`None` layer = the
    /// all-layer frame; `None` frequency = the first frame on `layer`). With neither selector
    /// the document itself is returned. `None` when no frame matches (fail-closed).
    #[must_use]
    pub fn select_frame(&self, freq_ghz: Option<f64>, layer: Option<&str>) -> Option<Self> {
        if freq_ghz.is_none() && layer.is_none() {
            return Some(Self {
                frames: Vec::new(),
                ..self.clone()
            });
        }
        let frame = self
            .frames
            .iter()
            .find(|f| f.at_freq(freq_ghz) && f.on_layer(layer))?;
        let suffix = match &frame.layer {
            Some(l) => format!(" @ {} GHz [{l}]", frame.freq_ghz),
            None => format!(" @ {} GHz", frame.freq_ghz),
        };
        // `RustEMS` titles end in the primary frequency (`... @ 14.00 GHz`): replace it.
        let stem = self.title.split(" @ ").next().unwrap_or(&self.title);
        Some(Self {
            schema: self.schema,
            kind: self.kind,
            title: format!("{stem}{suffix}"),
            dbu_per_micron: self.dbu_per_micron,
            heatmap: frame.heatmap.clone(),
            markers: frame.markers.clone(),
            frames: Vec::new(),
        })
    }

    /// Loads and validates an overlay from a JSON file.
    ///
    /// # Errors
    /// Returns an error if the file is unreadable, invalid, or exceeds the resource caps.
    pub fn load(path: &Path, limits: &OverlayLimits) -> Result<Self> {
        Self::load_counted(path, limits).map(|(overlay, _)| overlay)
    }

    /// Loads overlays in the supplied order, applying the resource caps to the whole set.
    ///
    /// # Errors
    /// Returns an error if any file is unreadable or invalid, or if the set exceeds the caps.
    pub fn load_files(paths: &[impl AsRef<Path>], limits: &OverlayLimits) -> Result<Vec<Self>> {
        let mut remaining = *limits;
        paths
            .iter()
            .map(|path| {
                let (overlay, bytes) = Self::load_counted(path.as_ref(), &remaining)?;
                remaining.max_bytes -= bytes;
                remaining.max_tiles -= overlay.tile_count();
                remaining.max_markers -= overlay.marker_count();
                Ok(overlay)
            })
            .collect()
    }

    fn load_counted(path: &Path, limits: &OverlayLimits) -> Result<(Self, usize)> {
        let file = File::open(path).map_err(|e| LayoutError::io(path, e))?;
        let bytes_on_disk = file.metadata().map_err(|e| LayoutError::io(path, e))?.len();
        let max_bytes = limits.max_bytes as u64;
        ResourceLimits::check_u64("overlay.max_bytes", bytes_on_disk, max_bytes)?;

        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| LayoutError::io(path, e))?;
        let overlay = Self::from_json(&bytes, limits).map_err(|error| match error {
            LayoutError::Overlay(message) => {
                LayoutError::Overlay(format!("{}: {message}", path.display()))
            }
            other => other,
        })?;
        Ok((overlay, bytes.len()))
    }

    /// Parses and validates a bounded `rustlayout.overlay.v1` document.
    ///
    /// # Errors
    /// Returns an error for invalid schema data or an exceeded resource cap.
    pub fn from_json(bytes: &[u8], limits: &OverlayLimits) -> Result<Self> {
        ResourceLimits::check_u64(
            "overlay.max_bytes",
            bytes.len() as u64,
            limits.max_bytes as u64,
        )?;
        let input: OverlayJson<'_> = object_from_json(bytes)?;
        let heatmap = input
            .heatmap
            .map(|raw| parse_heatmap(raw, limits))
            .transpose()?;
        let frames = match input.frames {
            Some(raw) => {
                let raws: Vec<FrameJson<'_>> =
                    bounded_array(raw, "overlay.max_frames", MAX_FRAMES)?;
                raws.into_iter()
                    .map(|f| -> Result<OverlayFrame> {
                        Ok(OverlayFrame {
                            freq_ghz: f.freq_ghz,
                            layer: f.layer,
                            heatmap: f.heatmap.map(|h| parse_heatmap(h, limits)).transpose()?,
                            markers: match f.markers {
                                Some(m) => {
                                    bounded_array(m, "overlay.max_markers", limits.max_markers)?
                                }
                                None => Vec::new(),
                            },
                        })
                    })
                    .collect::<Result<Vec<_>>>()?
            }
            None => Vec::new(),
        };
        let overlay = Self {
            schema: input.schema,
            kind: input.kind,
            title: input.title,
            dbu_per_micron: input.dbu_per_micron,
            heatmap,
            markers: match input.markers {
                Some(markers) => bounded_array(markers, "overlay.max_markers", limits.max_markers)?,
                None => Vec::new(),
            },
            frames,
        };
        overlay.validate(limits)?;
        Ok(overlay)
    }

    /// Checks the in-memory geometry, physical scale, numerical values, and entry counts.
    ///
    /// # Errors
    /// Returns an error for invalid data or an exceeded tile or marker cap. The byte cap is
    /// checked by the JSON loaders.
    pub fn validate(&self, limits: &OverlayLimits) -> Result<()> {
        if !self.dbu_per_micron.is_finite() || self.dbu_per_micron <= 0.0 {
            return Err(LayoutError::Overlay(
                "dbu_per_micron must be finite and positive".to_owned(),
            ));
        }
        ResourceLimits::check_u64(
            "overlay.max_tiles",
            self.tile_count() as u64,
            limits.max_tiles as u64,
        )?;
        ResourceLimits::check_u64(
            "overlay.max_markers",
            self.marker_count() as u64,
            limits.max_markers as u64,
        )?;
        ResourceLimits::check_u64(
            "overlay.max_frames",
            self.frames.len() as u64,
            MAX_FRAMES as u64,
        )?;
        validate_layer_data("", self.heatmap.as_ref(), &self.markers)?;
        for (i, frame) in self.frames.iter().enumerate() {
            if !frame.freq_ghz.is_finite() || frame.freq_ghz < 0.0 {
                return Err(LayoutError::Overlay(format!(
                    "frames[{i}].freq_ghz must be finite and non-negative"
                )));
            }
            validate_layer_data(
                &format!("frames[{i}]."),
                frame.heatmap.as_ref(),
                &frame.markers,
            )?;
        }
        Ok(())
    }

    /// Checks that the overlay and target layout have the same DBU grid.
    ///
    /// # Errors
    /// Returns an error if the physical DBU scales differ beyond floating-point encoding precision.
    pub fn validate_layout_units(&self, units: LayoutUnits) -> Result<()> {
        let micrometers_per_dbu = units.micrometers_per_dbu();
        if (self.dbu_per_micron * micrometers_per_dbu - 1.0).abs() <= 1.0e-12 {
            Ok(())
        } else {
            Err(LayoutError::Overlay(format!(
                "{:?} uses {} DBU/µm but the layout uses {} DBU/µm",
                self.title,
                self.dbu_per_micron,
                micrometers_per_dbu.recip(),
            )))
        }
    }
}

/// Maximum frames of one overlay document.
const MAX_FRAMES: usize = 4096;

fn validate_layer_data(
    at: &str,
    heatmap: Option<&Heatmap>,
    markers: &[OverlayMarker],
) -> Result<()> {
    if let Some(heatmap) = heatmap {
        if !heatmap.min_value.is_finite()
            || !heatmap.max_value.is_finite()
            || heatmap.min_value > heatmap.max_value
        {
            return Err(LayoutError::Overlay(format!(
                "{at}heatmap min_value and max_value must be finite and ordered"
            )));
        }
        for (i, tile) in heatmap.tiles.iter().enumerate() {
            if !valid_bbox(tile.bbox_dbu) || !tile.value.is_finite() {
                return Err(LayoutError::Overlay(format!(
                    "{at}heatmap.tiles[{i}] must have ordered bounds and a finite value"
                )));
            }
        }
    }
    for (i, marker) in markers.iter().enumerate() {
        if !valid_bbox(marker.bbox_dbu) || marker.value.is_some_and(|v| !v.is_finite()) {
            return Err(LayoutError::Overlay(format!(
                "{at}markers[{i}] must have ordered bounds and a finite value when present"
            )));
        }
    }
    Ok(())
}

fn parse_heatmap(raw: &RawValue, limits: &OverlayLimits) -> Result<Heatmap> {
    let heatmap: HeatmapJson<'_> = object_from_json(raw.get().as_bytes())?;
    Ok(Heatmap {
        unit: heatmap.unit,
        min_value: heatmap.min_value,
        max_value: heatmap.max_value,
        tiles: bounded_array(heatmap.tiles, "overlay.max_tiles", limits.max_tiles)?,
    })
}

fn valid_bbox([x0, y0, x1, y1]: [i64; 4]) -> bool {
    x0 <= x1 && y0 <= y1
}

// Borrow the JSON arrays so entry limits can be enforced before allocating the typed entries.
#[derive(Deserialize)]
struct OverlayJson<'a> {
    schema: OverlaySchema,
    kind: OverlayKind,
    title: String,
    dbu_per_micron: f64,
    #[serde(borrow)]
    heatmap: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present_array")]
    markers: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present_array")]
    frames: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct FrameJson<'a> {
    freq_ghz: f64,
    #[serde(default)]
    layer: Option<String>,
    #[serde(borrow)]
    heatmap: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present_array")]
    markers: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct HeatmapJson<'a> {
    unit: String,
    min_value: f64,
    max_value: f64,
    #[serde(borrow)]
    tiles: &'a RawValue,
}

fn present_array<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(deserializer).map(Some)
}

struct BoundedArray<T> {
    max_entries: usize,
    exceeded: bool,
    entry: PhantomData<T>,
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for &mut BoundedArray<T> {
    type Value = Vec<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an overlay array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Vec<T>, A::Error> {
        let mut entries = Vec::new();
        while entries.len() < self.max_entries {
            let Some(raw) = seq.next_element::<&RawValue>()? else {
                return Ok(entries);
            };
            entries.push(object_from_json(raw.get().as_bytes()).map_err(A::Error::custom)?);
        }
        if seq.next_element::<IgnoredAny>()?.is_some() {
            self.exceeded = true;
            return Err(A::Error::custom("overlay array exceeds entry limit"));
        }
        Ok(entries)
    }
}

fn bounded_array<'de, T: Deserialize<'de>>(
    raw: &'de RawValue,
    limit: &'static str,
    max_entries: usize,
) -> Result<Vec<T>> {
    let mut visitor = BoundedArray {
        max_entries,
        exceeded: false,
        entry: PhantomData,
    };
    let result = serde_json::Deserializer::from_str(raw.get()).deserialize_seq(&mut visitor);
    if visitor.exceeded {
        let maximum = max_entries as u64;
        return Err(LayoutError::ResourceLimitExceeded {
            limit,
            observed: maximum.saturating_add(1),
            maximum,
        });
    }
    result.map_err(|error| LayoutError::Overlay(format!("{limit}: {error}")))
}

fn object_from_json<'de, T: Deserialize<'de>>(bytes: &'de [u8]) -> Result<T> {
    if bytes.iter().copied().find(|b| !b.is_ascii_whitespace()) != Some(b'{') {
        return Err(LayoutError::Overlay("expected a JSON object".to_owned()));
    }
    serde_json::from_slice(bytes).map_err(|error| LayoutError::Overlay(error.to_string()))
}

/// Maps a normalized heatmap value to sRGB using a rising-lightness thermal palette.
///
/// The color scale runs from deep blue through cyan, green and amber to bright crimson.
/// Values outside `[0, 1]` are clamped and NaN maps to the low end.
#[must_use]
pub fn thermal_rgba(t: f64, alpha: u8) -> [u8; 4] {
    static PALETTE: LazyLock<[[u8; 3]; 256]> =
        LazyLock::new(|| std::array::from_fn(|i| thermal_rgb(i as f64 / 255.0)));
    let index = (t.clamp(0.0, 1.0) * 255.0).round() as usize;
    let [r, g, b] = PALETTE[index];
    [r, g, b, alpha]
}

fn thermal_rgb(t: f64) -> [u8; 3] {
    // Interpolate in Oklab with increasing lightness and stops spaced by perceptual distance.
    const STOPS: [(f64, [f64; 3]); 5] = [
        (0.0, [0.255, 0.008, -0.125]),
        (0.293, [0.465, -0.054, -0.070]),
        (0.556, [0.574, -0.114, 0.090]),
        (0.799, [0.670, 0.043, 0.125]),
        (1.0, [0.726, 0.163, 0.043]),
    ];
    let i = STOPS.partition_point(|(stop, _)| *stop < t).max(1);
    let (lo, from) = STOPS[i - 1];
    let (hi, to) = STOPS[i];
    let fraction = (t - lo) / (hi - lo);
    let [lightness, a, b] = std::array::from_fn(|j| from[j] + fraction * (to[j] - from[j]));

    let l = (lightness + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (lightness - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (lightness - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ]
    .map(|linear| {
        let srgb = if linear <= 0.0031308 {
            12.92 * linear
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        };
        (srgb.clamp(0.0, 1.0) * 255.0).round() as u8
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "schema": "rustlayout.overlay.v1",
        "kind": "ir_drop",
        "title": "Power integrity",
        "dbu_per_micron": 1000,
        "heatmap": {
            "unit": "mV",
            "min_value": 0.0,
            "max_value": 45.2,
            "tiles": [{"bbox_dbu": [-10, 20, 90, 110], "value": 12.3}]
        },
        "markers": [{
            "bbox_dbu": [9007199254740993, -120, 9007199254740993, -120],
            "severity": "error",
            "category": "em_violation",
            "label": "Via current density",
            "value": 1.5
        }]
    }"#;

    #[test]
    fn parses_full_overlay_and_preserves_exact_dbu() {
        let limits = OverlayLimits::default();
        let overlay = LayoutOverlay::from_json(SAMPLE.as_bytes(), &limits).unwrap();
        assert_eq!(overlay.schema, OverlaySchema::V1);
        assert_eq!(overlay.kind, OverlayKind::IrDrop);
        let heatmap = overlay.heatmap.as_ref().unwrap();
        assert_eq!(heatmap.unit, "mV");
        assert_eq!(
            heatmap.tiles,
            [HeatmapTile {
                bbox_dbu: [-10, 20, 90, 110],
                value: 12.3
            }]
        );
        assert_eq!(overlay.markers[0].bbox_dbu[0], (1_i64 << 53) + 1);
        assert_eq!(overlay.markers[0].severity, MarkerSeverity::Error);
        assert_eq!(overlay.markers[0].category, "em_violation");
        assert_eq!(overlay.markers[0].value, Some(1.5));

        let json = serde_json::to_vec(&overlay).unwrap();
        assert_eq!(LayoutOverlay::from_json(&json, &limits).unwrap(), overlay);
        assert!(
            overlay
                .validate_layout_units(LayoutUnits::NANOMETER)
                .is_ok()
        );
        let other_grid = LayoutUnits::try_new(0.002, 2e-9).unwrap();
        assert!(overlay.validate_layout_units(other_grid).is_err());
    }

    #[test]
    fn handles_optional_heatmap_markers_and_marker_values() {
        let limits = OverlayLimits::default();
        let prefix = r#"{"schema":"rustlayout.overlay.v1","kind":"lvs","title":"LVS",
                         "dbu_per_micron":1000"#;
        let overlay = LayoutOverlay::from_json(format!("{prefix}}}").as_bytes(), &limits).unwrap();
        assert!(overlay.heatmap.is_none());
        assert!(overlay.markers.is_empty());

        let with_marker = format!(
            r#"{prefix},"markers":[{{"bbox_dbu":[0,0,0,1],"severity":"warning",
                "category":"short","label":"A to B"}}]}}"#
        );
        let overlay = LayoutOverlay::from_json(with_marker.as_bytes(), &limits).unwrap();
        assert!(overlay.heatmap.is_none());
        assert_eq!(overlay.kind, OverlayKind::Lvs);
        assert_eq!(overlay.markers[0].severity, MarkerSeverity::Warning);
        assert_eq!(overlay.markers[0].value, None);
    }

    #[test]
    fn rejects_invalid_schema_coordinates_and_values() {
        let limits = OverlayLimits::default();
        for (from, to) in [
            ("rustlayout.overlay.v1", "rustlayout.overlay.v2"),
            ("\"ir_drop\"", "\"em\""),
            ("\"error\"", "\"critical\""),
            ("1000", "0"),
            ("1000", "1e309"),
            ("12.3", "NaN"),
            ("12.3", "\"NaN\""),
            ("12.3", "1e309"),
            ("1.5", "-1e309"),
            ("45.2", "-1"),
            ("[-10, 20, 90, 110]", "[91, 20, 90, 110]"),
            ("[-10, 20, 90, 110]", "[-10, 111, 90, 110]"),
            ("[-10, 20, 90, 110]", "[-10.5, 20, 90, 110]"),
            ("[-10, 20, 90, 110]", "[-10, 20, 110]"),
            ("[-10, 20, 90, 110]", "[-10, 20, 90, 9223372036854775808]"),
            ("9007199254740993, -120]", "9007199254740993, -121]"),
            (
                "{\"bbox_dbu\": [-10, 20, 90, 110], \"value\": 12.3}",
                "[[-10, 20, 90, 110], 12.3]",
            ),
        ] {
            let bad = SAMPLE.replace(from, to);
            assert_ne!(bad, SAMPLE);
            assert!(
                LayoutOverlay::from_json(bad.as_bytes(), &limits).is_err(),
                "{bad}"
            );
        }
        for bad in [
            "",
            "{",
            r#"["rustlayout.overlay.v1","generic","Example",1000,null,[]]"#,
            r#"{"schema":"rustlayout.overlay.v1","kind":"generic","title":"Example",
                "dbu_per_micron":1000,"markers":null}"#,
        ] {
            assert!(LayoutOverlay::from_json(bad.as_bytes(), &limits).is_err());
        }
        assert!(LayoutOverlay::from_json(format!("{SAMPLE}{{}}").as_bytes(), &limits).is_err());
    }

    #[test]
    fn rejects_each_resource_limit_independently() {
        let limits = OverlayLimits {
            max_bytes: SAMPLE.len(),
            max_tiles: 1,
            max_markers: 1,
        };
        assert!(LayoutOverlay::from_json(SAMPLE.as_bytes(), &limits).is_ok());
        for (caps, expected) in [
            (
                OverlayLimits {
                    max_bytes: SAMPLE.len() - 1,
                    ..limits
                },
                "overlay.max_bytes",
            ),
            (
                OverlayLimits {
                    max_tiles: 0,
                    ..limits
                },
                "overlay.max_tiles",
            ),
            (
                OverlayLimits {
                    max_markers: 0,
                    ..limits
                },
                "overlay.max_markers",
            ),
        ] {
            assert!(matches!(
                LayoutOverlay::from_json(SAMPLE.as_bytes(), &caps),
                Err(LayoutError::ResourceLimitExceeded { limit, .. }) if limit == expected
            ));
        }
    }

    #[test]
    fn rejects_in_memory_non_finite_values() {
        let limits = OverlayLimits::default();
        for corrupt in [
            |o: &mut LayoutOverlay| o.dbu_per_micron = f64::INFINITY,
            |o: &mut LayoutOverlay| o.heatmap.as_mut().unwrap().min_value = f64::NAN,
            |o: &mut LayoutOverlay| o.heatmap.as_mut().unwrap().tiles[0].value = f64::INFINITY,
            |o: &mut LayoutOverlay| o.markers[0].value = Some(f64::NAN),
        ] {
            let mut overlay = LayoutOverlay::from_json(SAMPLE.as_bytes(), &limits).unwrap();
            corrupt(&mut overlay);
            assert!(overlay.validate(&limits).is_err());
        }
    }

    #[test]
    fn heatmap_normalizes_extreme_and_constant_ranges() {
        let mut heatmap = Heatmap {
            unit: String::new(),
            min_value: -f64::MAX,
            max_value: f64::MAX,
            tiles: Vec::new(),
        };
        assert_eq!(heatmap.normalized_value(-f64::MAX), 0.0);
        assert_eq!(heatmap.normalized_value(0.0), 0.5);
        assert_eq!(heatmap.normalized_value(f64::MAX), 1.0);
        heatmap.min_value = 1.0;
        heatmap.max_value = 1.0;
        assert_eq!(heatmap.normalized_value(1.0), 0.5);
    }

    #[test]
    fn thermal_palette_gains_luminance_and_preserves_alpha() {
        let luminance = |[r, g, b, _]: [u8; 4]| {
            let linear = |component: u8| {
                let c = f64::from(component) / 255.0;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
        };
        let mut previous = 0.0;
        for i in 0..=32 {
            let color = thermal_rgba(f64::from(i) / 32.0, 173);
            let light = luminance(color);
            assert_eq!(color[3], 173);
            assert!(
                light > previous,
                "step {i} has luminance {light} after {previous}"
            );
            previous = light;
        }
        let low = thermal_rgba(0.0, 255);
        let high = thermal_rgba(1.0, 255);
        assert!(low[2] > low[0] && low[2] > low[1]);
        assert!(high[0] > high[2] && high[2] > high[1]);
        assert_eq!(thermal_rgba(-1.0, 255), low);
        assert_eq!(thermal_rgba(f64::NAN, 255), low);
        assert_eq!(thermal_rgba(2.0, 255), high);
    }
}
