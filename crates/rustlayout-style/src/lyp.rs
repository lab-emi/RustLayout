//! KLayout `.lyp` XML layer properties parser and serializer.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use quick_xml::Reader;
use quick_xml::events::Event;
use rustlayout_core::{LayerKey, LayoutError, Result};
use serde::{Deserialize, Serialize};

use crate::color::{Rgba8, fallback_color_for_layer};
use crate::stipple::{StippleCatalog, StipplePattern};

/// Visual rendering style for a single `(layer, datatype)` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerStyle {
    /// GDSII/OASIS layer/datatype key.
    pub layer: LayerKey,
    /// Display name (e.g., `"met1.drawing"`).
    pub name: String,
    /// Fill color (with brightness already applied).
    pub fill_color: Rgba8,
    /// Frame/outline color (with brightness already applied).
    pub frame_color: Rgba8,
    /// Dense stipple ID inside [`LayerStyleTable::stipples`].
    pub stipple_id: u32,
    /// Original KLayout stipple code (e.g., `"I5"`, `"C21"`).
    pub stipple_code: String,
    /// Whether this layer is currently drawn.
    pub visible: bool,
    /// Whether this layer is marked valid/selectable.
    pub valid: bool,
    /// Whether KLayout transparent blending mode is requested.
    pub transparent: bool,
    /// Border stroke width in physical pixels (`0` disables frame).
    pub width: u8,
    /// Fill opacity multiplier (`0.0..=1.0`, default `0.78`).
    pub opacity: f32,
    /// Display Z-order (higher draws on top).
    pub z_order: i32,
}

impl LayerStyle {
    /// Constructs a clean default style for an unmapped layer.
    #[must_use]
    pub fn default_for(layer: LayerKey, z_order: i32) -> Self {
        let color = fallback_color_for_layer(layer);
        // Alternate stipple styles deterministically so overlapping auto-styled layers remain readable.
        let stipple_codes = ["I5", "I9", "I2", "I7", "I11", "I0"];
        let code =
            stipple_codes[(layer.layer as usize + layer.datatype as usize) % stipple_codes.len()];
        Self {
            layer,
            name: format!("L{layer}"),
            fill_color: color,
            frame_color: color,
            stipple_id: StippleCatalog::SOLID_ID,
            stipple_code: code.to_owned(),
            visible: true,
            valid: true,
            transparent: false,
            width: 1,
            opacity: 0.78,
            z_order,
        }
    }
}

/// Complete ordered layer style table + stipple catalog + viewport background color.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerStyleTable {
    /// Ordered styles (index order = draw order, back to front).
    pub layers: Vec<LayerStyle>,
    /// Fast lookup from [`LayerKey`] to index in `layers`.
    by_key: HashMap<LayerKey, usize>,
    /// Built-in + custom stipple catalog.
    pub stipples: StippleCatalog,
    /// Viewport clear background color.
    pub background: Rgba8,
}

impl Default for LayerStyleTable {
    fn default() -> Self {
        Self::new()
    }
}

impl LayerStyleTable {
    /// Creates an empty style table with KLayout built-in stipples and black background.
    #[must_use]
    pub fn new() -> Self {
        Self {
            layers: Vec::new(),
            by_key: HashMap::new(),
            stipples: StippleCatalog::with_builtins(),
            background: Rgba8::BLACK,
        }
    }

    /// Loads a KLayout `.lyp` XML file from disk.
    ///
    /// # Errors
    /// Returns [`LayoutError::Io`] or [`LayoutError::Style`] on parse errors.
    pub fn from_lyp_file(path: &Path) -> Result<Self> {
        let xml = fs::read_to_string(path).map_err(|e| LayoutError::io(path, e))?;
        Self::from_lyp_str(&xml)
    }

    /// Parses KLayout `.lyp` XML text into a [`LayerStyleTable`].
    ///
    /// Supports `<properties>`, nested `<group-members>`, `<custom-dither-pattern>`, `<source>`
    /// with optional label prefixes and `@cellview` suffixes, brightness offsets, and visibility.
    ///
    /// # Errors
    /// Returns [`LayoutError::Style`] on malformed XML.
    pub fn from_lyp_str(xml: &str) -> Result<Self> {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(true);

        let mut table = Self::new();
        let mut raw_entries: Vec<RawPropEntry> = Vec::new();
        let mut custom_patterns: Vec<RawCustomPattern> = Vec::new();

        // Stack tracks active `<properties>` (can nest via `<group-members>`) or `<custom-dither-pattern>`.
        let mut prop_stack: Vec<RawPropEntry> = Vec::new();
        let mut active_custom: Option<RawCustomPattern> = None;
        let mut active_tag: Option<String> = None;

        loop {
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let name = e.name().as_ref().to_owned();
                    match name.as_str() {
                        "properties" => {
                            prop_stack.push(RawPropEntry::default());
                            active_tag = None;
                        }
                        "custom-dither-pattern" => {
                            active_custom = Some(RawCustomPattern::default());
                            active_tag = None;
                        }
                        _ => {
                            active_tag = Some(name);
                        }
                    }
                }
                Ok(Event::End(e)) => {
                    let name = e.name().as_ref().to_owned();
                    match name.as_str() {
                        "properties" => {
                            if let Some(entry) = prop_stack.pop() {
                                if entry.source.is_some() {
                                    raw_entries.push(entry);
                                }
                            }
                        }
                        "custom-dither-pattern" => {
                            if let Some(pat) = active_custom.take() {
                                custom_patterns.push(pat);
                            }
                        }
                        _ => {}
                    }
                    active_tag = None;
                }
                Ok(Event::Text(t)) => {
                    let Some(ref tag) = active_tag else {
                        continue;
                    };
                    let val = quick_xml::escape::unescape(t.as_ref())
                        .map_err(|err| LayoutError::Style(format!("XML unescape error: {err}")))?
                        .into_owned();
                    if let Some(ref mut cp) = active_custom {
                        match tag.as_str() {
                            "line" => cp.lines.push(val),
                            "order" => cp.order = val.trim().parse().ok(),
                            "name" => cp.name = val,
                            _ => {}
                        }
                    } else if let Some(entry) = prop_stack.last_mut() {
                        match tag.as_str() {
                            "frame-color" => entry.frame_color = Some(val),
                            "fill-color" => entry.fill_color = Some(val),
                            "frame-brightness" => {
                                entry.frame_brightness = val.trim().parse().unwrap_or(0)
                            }
                            "fill-brightness" => {
                                entry.fill_brightness = val.trim().parse().unwrap_or(0)
                            }
                            "dither-pattern" => entry.dither_pattern = Some(val),
                            "valid" => entry.valid = parse_bool_default(&val, true),
                            "visible" => entry.visible = parse_bool_default(&val, true),
                            "transparent" => entry.transparent = parse_bool_default(&val, false),
                            "width" => entry.width = val.trim().parse().unwrap_or(1),
                            "name" => entry.name = Some(val),
                            "source" => entry.source = Some(val),
                            _ => {}
                        }
                    }
                }
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(LayoutError::Style(format!("XML parse error: {err}")));
                }
                _ => {}
            }
        }

        // Register custom dither patterns (`C0`, `C1`, ...) in KLayout order.
        // KLayout `.lyp` stores `<order>1..N</order>` or 0-based order; map both `C{idx}` and `C{order}` cleanly.
        custom_patterns.sort_by_key(|p| p.order.unwrap_or(usize::MAX));
        for (idx, cp) in custom_patterns.iter().enumerate() {
            let line_refs: Vec<&str> = cp.lines.iter().map(String::as_str).collect();
            let pat = StipplePattern::from_ascii_lines(
                if cp.name.is_empty() {
                    format!("C{idx}")
                } else {
                    cp.name.clone()
                },
                &line_refs,
            );
            let id = table.stipples.register(&format!("C{idx}"), pat.clone());
            if let Some(order) = cp.order {
                let code = format!("C{order}");
                if !table.stipples.resolve(&code).eq(&id) && order > 0 {
                    // Register order-1 alias if different
                    table.stipples.register(&format!("C{}", order - 1), pat);
                }
            }
        }

        for (idx, raw) in raw_entries.into_iter().enumerate() {
            let Some(ref src) = raw.source else {
                continue;
            };
            let Some(key) = parse_lyp_source_layer(src) else {
                continue;
            };
            let fill_base = raw
                .fill_color
                .as_deref()
                .and_then(Rgba8::from_hex)
                .unwrap_or_else(|| fallback_color_for_layer(key));
            let frame_base = raw
                .frame_color
                .as_deref()
                .and_then(Rgba8::from_hex)
                .unwrap_or(fill_base);
            let fill_color = fill_base.with_brightness(raw.fill_brightness);
            let frame_color = frame_base.with_brightness(raw.frame_brightness);
            let stipple_code = raw.dither_pattern.unwrap_or_else(|| "I0".to_owned());
            let stipple_id = table.stipples.resolve(&stipple_code);
            let name = raw
                .name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| format!("{key}"));

            table.upsert(LayerStyle {
                layer: key,
                name,
                fill_color,
                frame_color,
                stipple_id,
                stipple_code,
                visible: raw.visible,
                valid: raw.valid,
                transparent: raw.transparent,
                width: raw.width,
                opacity: if raw.transparent { 0.55 } else { 0.85 },
                z_order: idx as i32,
            });
        }

        Ok(table)
    }

    /// Inserts or updates a layer style while resolving its `stipple_id`.
    pub fn upsert(&mut self, mut style: LayerStyle) {
        style.stipple_id = self.stipples.resolve(&style.stipple_code);
        if let Some(&idx) = self.by_key.get(&style.layer) {
            self.layers[idx] = style;
        } else {
            let idx = self.layers.len();
            self.by_key.insert(style.layer, idx);
            self.layers.push(style);
        }
    }

    /// Ensures every layer in `keys` has an entry (auto-populating deterministic fallback colors
    /// for unmapped layers).
    pub fn ensure_layers(&mut self, keys: &[LayerKey]) {
        for &key in keys {
            if !self.by_key.contains_key(&key) {
                let z = self.layers.len() as i32;
                let style = LayerStyle::default_for(key, z);
                self.upsert(style);
            }
        }
    }

    /// Looks up the style for `key`.
    #[inline]
    #[must_use]
    pub fn get(&self, key: LayerKey) -> Option<&LayerStyle> {
        self.by_key.get(&key).map(|&i| &self.layers[i])
    }

    /// Looks up a mutable reference to the style for `key`.
    #[inline]
    pub fn get_mut(&mut self, key: LayerKey) -> Option<&mut LayerStyle> {
        self.by_key.get(&key).copied().map(|i| &mut self.layers[i])
    }

    /// Rebuilds the internal lookup map after reordering `self.layers` (e.g., drag-and-drop Z-order).
    pub fn rebuild_index(&mut self) {
        self.by_key.clear();
        for (i, l) in self.layers.iter_mut().enumerate() {
            l.z_order = i as i32;
            self.by_key.insert(l.layer, i);
        }
    }

    /// Sets visibility of every layer to `visible`.
    pub fn set_all_visible(&mut self, visible: bool) {
        for l in &mut self.layers {
            l.visible = visible;
        }
    }

    /// Solos a single layer (visible = true for `target`, false for all others).
    pub fn solo_layer(&mut self, target: LayerKey) {
        for l in &mut self.layers {
            l.visible = l.layer == target;
        }
    }

    /// Forces all layers to solid fill (`I0`) — useful for exact geometric coverage parity checks.
    pub fn set_all_solid(&mut self) {
        for l in &mut self.layers {
            l.stipple_code = "I0".to_owned();
            l.stipple_id = StippleCatalog::SOLID_ID;
            l.opacity = 1.0;
        }
    }

    /// Serializes this style table back into valid KLayout `.lyp` XML.
    #[must_use]
    pub fn to_lyp_xml(&self) -> String {
        let mut out =
            String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<layer-properties>\n");
        for l in &self.layers {
            out.push_str("  <properties>\n");
            out.push_str(&format!(
                "    <frame-color>{}</frame-color>\n",
                l.frame_color.to_hex_rgb()
            ));
            out.push_str(&format!(
                "    <fill-color>{}</fill-color>\n",
                l.fill_color.to_hex_rgb()
            ));
            out.push_str("    <frame-brightness>0</frame-brightness>\n");
            out.push_str("    <fill-brightness>0</fill-brightness>\n");
            out.push_str(&format!(
                "    <dither-pattern>{}</dither-pattern>\n",
                xml_escape(&l.stipple_code)
            ));
            out.push_str("    <line-style/>\n");
            out.push_str(&format!("    <valid>{}</valid>\n", l.valid));
            out.push_str(&format!("    <visible>{}</visible>\n", l.visible));
            out.push_str(&format!(
                "    <transparent>{}</transparent>\n",
                l.transparent
            ));
            out.push_str(&format!("    <width>{}</width>\n", l.width));
            out.push_str("    <marked>false</marked>\n");
            out.push_str("    <xfill>false</xfill>\n");
            out.push_str("    <animation>0</animation>\n");
            out.push_str(&format!("    <name>{}</name>\n", xml_escape(&l.name)));
            out.push_str(&format!("    <source>{}@1</source>\n", l.layer));
            out.push_str("  </properties>\n");
        }
        out.push_str("</layer-properties>\n");
        out
    }
}

#[derive(Debug, Default)]
struct RawPropEntry {
    frame_color: Option<String>,
    fill_color: Option<String>,
    frame_brightness: i32,
    fill_brightness: i32,
    dither_pattern: Option<String>,
    valid: bool,
    visible: bool,
    transparent: bool,
    width: u8,
    name: Option<String>,
    source: Option<String>,
}

#[derive(Debug, Default)]
struct RawCustomPattern {
    lines: Vec<String>,
    order: Option<usize>,
    name: String,
}

fn parse_bool_default(s: &str, default: bool) -> bool {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => true,
        "false" | "0" => false,
        _ => default,
    }
}

/// Parses KLayout `<source>` values such as `"68/20@1"`, `"40/0"`, `"pass_mk 2/222@1"`, `"68/*"`.
#[must_use]
pub fn parse_lyp_source_layer(src: &str) -> Option<LayerKey> {
    for token in src.split_whitespace() {
        let before_at = token.split('@').next().unwrap_or(token);
        if let Some((l_str, dt_str)) = before_at.split_once('/') {
            let Ok(layer) = l_str.parse::<u16>() else {
                continue;
            };
            let datatype = if dt_str == "*" || dt_str.is_empty() {
                0
            } else {
                match dt_str.parse::<u16>() {
                    Ok(v) => v,
                    Err(_) => continue,
                }
            };
            return Some(LayerKey::new(layer, datatype));
        }
    }
    None
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_klayout_sources_and_roundtrips_xml() {
        assert_eq!(
            parse_lyp_source_layer("68/20@1"),
            Some(LayerKey::new(68, 20))
        );
        assert_eq!(parse_lyp_source_layer("40/0"), Some(LayerKey::new(40, 0)));
        assert_eq!(
            parse_lyp_source_layer("pass_mk 2/222@1"),
            Some(LayerKey::new(2, 222))
        );

        let xml = r##"<?xml version="1.0" encoding="utf-8"?>
<layer-properties>
  <properties>
    <frame-color>#4080ff</frame-color>
    <fill-color>#4080ff</fill-color>
    <dither-pattern>I5</dither-pattern>
    <valid>true</valid>
    <visible>true</visible>
    <width>1</width>
    <name>M1</name>
    <source>68/20@1</source>
  </properties>
</layer-properties>"##;
        let table = LayerStyleTable::from_lyp_str(xml).expect("parse lyp");
        let m1 = table.get(LayerKey::new(68, 20)).expect("M1 present");
        assert_eq!(m1.name, "M1");
        assert_eq!(m1.fill_color, Rgba8::rgb(0x40, 0x80, 0xFF));
        assert_eq!(m1.stipple_code, "I5");

        let exported = table.to_lyp_xml();
        let reparsed = LayerStyleTable::from_lyp_str(&exported).expect("reparse");
        assert_eq!(
            reparsed.get(LayerKey::new(68, 20)).expect("M1").fill_color,
            m1.fill_color
        );
    }
}
