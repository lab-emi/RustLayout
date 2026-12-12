// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Generate All From Source: deterministic track-aligned shelf placement of bound devices,
//! the ECO staging gutter, and matching-group proposals.

use std::collections::{BTreeMap, BTreeSet};

use rustlayout_edit::LayoutOp;
use rustlayout_tech::geom::Rect;
use serde::{Deserialize, Serialize};

use crate::bind::Binding;
use crate::netlist::DevKind;

/// Instance uid of a schematic reference designator.
#[must_use]
pub fn inst_uid(refdes: &str) -> String {
    let s: String = refdes
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("sdl.{s}")
}

/// Instance name of a reference designator.
#[must_use]
pub fn inst_name(refdes: &str) -> String {
    refdes.replace('/', "_")
}

/// A placed binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Placed {
    /// Instance uid.
    pub uid: String,
    /// Instance name.
    pub name: String,
    /// Binding.
    pub binding: Binding,
    /// Origin.
    pub origin: [i64; 2],
    /// Placed bounding box.
    pub bbox: Rect,
}

/// Bounding box of a generated master.
///
/// # Errors
/// Generator failure.
pub fn master_bbox(pdk: &str, b: &Binding) -> Result<Rect, String> {
    let g = rustlayout_pcell::generate(pdk, &b.kind, &b.params)
        .map_err(|e| format!("{}: {e}", b.refdes))?;
    let mut rects = Vec::new();
    for s in &g.cell.shapes {
        rects.extend(rustlayout_tech::geom::geometry_rects(&s.geom));
    }
    rustlayout_tech::geom::bbox_of(rects).ok_or_else(|| format!("{}: empty master", b.refdes))
}

fn class_rank(b: &Binding) -> u8 {
    match b.class {
        DevKind::Mos => {
            if b.kind.contains("pmos") || b.kind.contains("pfet") {
                1
            } else {
                0
            }
        }
        DevKind::Res => 2,
        DevKind::Cap => 3,
        _ => 4,
    }
}

/// Shelf packing inside `region` (all origins on the `pitch` grid; `gap` between bounding
/// boxes and between rows).
///
/// # Errors
/// A device does not fit the region.
pub fn pack(
    pdk: &str,
    bindings: &[Binding],
    region: Rect,
    pitch: i64,
    gap: i64,
) -> Result<Vec<Placed>, String> {
    pack_with(pdk, bindings, region, pitch, [gap, gap])
}

/// Row class: NMOS rows, PMOS rows (own wells), and passive / other rows.
fn row_class(b: &Binding) -> u8 {
    class_rank(b).min(2)
}

/// One open shelf row.
struct Row {
    class: u8,
    base: i64,
    top: i64,
    end: i64,
}

/// First-fit decreasing shelf packing with `gaps = [gap, well_gap]`.
///
/// Devices are sorted by row class (NMOS, PMOS, passive) and height; each one goes into the
/// first open row it fits (NMOS rows take NMOS devices and passives, PMOS rows only PMOS
/// devices, passive rows only passives) or opens a new row above the last one. `well_gap`
/// separates neighbouring PMOS devices (distinct N-wells), devices of different classes in
/// one row, and rows of different classes; `gap` everything else. A device never raises a
/// row other than the last one, so rows never overlap.
///
/// # Errors
/// A device does not fit the region.
pub fn pack_with(
    pdk: &str,
    bindings: &[Binding],
    region: Rect,
    pitch: i64,
    gaps: [i64; 2],
) -> Result<Vec<Placed>, String> {
    let [gap, well_gap] = gaps;
    let mut items: Vec<(Binding, Rect)> = Vec::new();
    for b in bindings {
        items.push((b.clone(), master_bbox(pdk, b)?));
    }
    items.sort_by(|a, b| {
        (row_class(&a.0), -(a.1[3] - a.1[1]), &a.0.refdes).cmp(&(
            row_class(&b.0),
            -(b.1[3] - b.1[1]),
            &b.0.refdes,
        ))
    });
    let up =
        |v: i64| v.div_euclid(pitch) * pitch + if v.rem_euclid(pitch) == 0 { 0 } else { pitch };
    let joins = |row: u8, item: u8| row == item || (row == 0 && item == 2);
    let mut rows: Vec<Row> = Vec::new();
    let mut out = Vec::new();
    for (b, bb) in items {
        let class = row_class(&b);
        if bb[2] - bb[0] > region[2] - region[0] {
            return Err(format!(
                "{} ({} nm wide) does not fit the region",
                b.refdes,
                bb[2] - bb[0]
            ));
        }
        let last = rows.len().checked_sub(1);
        let mut spot = None;
        for (ri, r) in rows.iter().enumerate() {
            if !joins(r.class, class) {
                continue;
            }
            let hgap = if r.class != class || class == 1 {
                well_gap
            } else {
                gap
            };
            let ox = up(r.end + hgap - bb[0]);
            let oy = up(r.base - bb[1]);
            let fits_x = ox + bb[2] <= region[2];
            let fits_y = if Some(ri) == last {
                oy + bb[3] <= region[3]
            } else {
                oy + bb[3] <= r.top
            };
            if fits_x && fits_y {
                spot = Some((ri, ox, oy));
                break;
            }
        }
        let (ri, ox, oy) = if let Some(s) = spot {
            s
        } else {
            let base = match rows.last() {
                Some(r) => r.top + if r.class == class { gap } else { well_gap },
                None => region[1],
            };
            let ox = up(region[0] - bb[0]);
            let oy = up(base - bb[1]);
            if oy + bb[3] > region[3] {
                return Err(format!(
                    "{} does not fit the region (needs y up to {} nm, region ends at {})",
                    b.refdes,
                    oy + bb[3],
                    region[3]
                ));
            }
            rows.push(Row {
                class,
                base,
                top: base,
                end: region[0],
            });
            (rows.len() - 1, ox, oy)
        };
        let placed = [ox + bb[0], oy + bb[1], ox + bb[2], oy + bb[3]];
        let r = &mut rows[ri];
        r.top = r.top.max(placed[3]);
        r.end = placed[2];
        out.push(Placed {
            uid: inst_uid(&b.refdes),
            name: inst_name(&b.refdes),
            binding: b,
            origin: [ox, oy],
            bbox: placed,
        });
    }
    Ok(out)
}

/// `place_pcell` ops of placed bindings.
#[must_use]
pub fn place_ops(cell: &str, placed: &[Placed]) -> Vec<LayoutOp> {
    placed
        .iter()
        .map(|p| LayoutOp::PlacePcell {
            cell: cell.to_owned(),
            uid: Some(p.uid.clone()),
            name: Some(p.name.clone()),
            kind: p.binding.kind.clone(),
            params: p.binding.params.clone(),
            origin: p.origin,
            mirror_x: false,
            angle_deg: 0,
            schem_uid: Some(p.binding.uid.clone()),
            conns: p.binding.conns.clone(),
        })
        .collect()
}

/// A proposed (or specified) matching group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchGroup {
    /// Group name.
    pub name: String,
    /// `common_centroid` or `interdigitate`.
    pub kind: String,
    /// Pattern (`ABBA`, `ABAB`, `ABBA-BAAB`).
    pub pattern: String,
    /// Member reference designators.
    pub instances: Vec<String>,
    /// Add dummies.
    #[serde(default)]
    pub dummies: bool,
    /// Guard ring tap (`ptap` / `ntap`), informational.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_ring: Option<String>,
}

/// `rustlayout.matching-spec.v1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchingSpec {
    /// Schema.
    pub schema: String,
    /// Cell.
    #[serde(default)]
    pub cell: String,
    /// PDK.
    #[serde(default)]
    pub pdk: String,
    /// Groups.
    pub groups: Vec<MatchGroup>,
}

/// Matching proposals from topology: equal-size MOS pairs sharing source and bulk with
/// distinct gates and drains (differential pairs -> common centroid `ABBA`), and equal-size
/// MOS pairs sharing gate and source (mirrors -> interdigitated `ABAB`).
#[must_use]
pub fn propose_matching(bindings: &[Binding]) -> Vec<MatchGroup> {
    let mos: Vec<&Binding> = bindings
        .iter()
        .filter(|b| b.class == DevKind::Mos)
        .collect();
    let size = |b: &Binding| {
        (
            b.kind.clone(),
            b.params.get("w").cloned(),
            b.params.get("l").cloned(),
            b.params.get("nf").cloned(),
        )
    };
    let mut used = BTreeSet::new();
    let mut out = Vec::new();
    for (i, a) in mos.iter().enumerate() {
        for b in &mos[i + 1..] {
            if used.contains(&a.refdes) || used.contains(&b.refdes) || size(a) != size(b) {
                continue;
            }
            let c = |x: &Binding, t: &str| x.conns.get(t).cloned().unwrap_or_default();
            let same_s = c(a, "S") == c(b, "S") && c(a, "B") == c(b, "B");
            let diff_pair = same_s && c(a, "G") != c(b, "G") && c(a, "D") != c(b, "D");
            let mirror = same_s && c(a, "G") == c(b, "G") && c(a, "D") != c(b, "D");
            if !(diff_pair || mirror) {
                continue;
            }
            used.insert(a.refdes.clone());
            used.insert(b.refdes.clone());
            let pmos = a.kind.contains("pmos") || a.kind.contains("pfet");
            out.push(MatchGroup {
                name: format!(
                    "{}_{}_{}",
                    if diff_pair { "pair" } else { "mirror" },
                    a.refdes,
                    b.refdes
                ),
                kind: if diff_pair {
                    "common_centroid"
                } else {
                    "interdigitate"
                }
                .into(),
                pattern: if diff_pair { "ABBA" } else { "ABAB" }.into(),
                instances: vec![a.refdes.clone(), b.refdes.clone()],
                dummies: true,
                guard_ring: Some(if pmos { "ntap" } else { "ptap" }.into()),
            });
        }
    }
    out
}

/// Merges two-device matching groups into `matched_array` bindings (the members are removed
/// from the returned list). Groups whose members differ in finger geometry are skipped.
#[must_use]
pub fn apply_matching(bindings: &[Binding], groups: &[MatchGroup]) -> Vec<Binding> {
    let by_ref: BTreeMap<&str, &Binding> =
        bindings.iter().map(|b| (b.refdes.as_str(), b)).collect();
    let mut consumed = BTreeSet::new();
    let mut merged = Vec::new();
    for g in groups {
        if g.instances.len() != 2 {
            continue;
        }
        let Some(members) = g
            .instances
            .iter()
            .map(|r| by_ref.get(r.as_str()).copied())
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let (a, b) = (members[0], members[1]);
        if a.kind != b.kind
            || a.params.get("w") != b.params.get("w")
            || a.params.get("l") != b.params.get("l")
            || a.params.get("nf") != b.params.get("nf")
            || a.conns.get("B") != b.conns.get("B")
            || consumed.contains(&a.refdes)
            || consumed.contains(&b.refdes)
        {
            continue;
        }
        let mut params = BTreeMap::new();
        params.insert("device".into(), a.kind.clone());
        params.insert("labels".into(), "a,b".into());
        params.insert("style".into(), g.kind.clone());
        params.insert("pattern".into(), g.pattern.clone());
        params.insert("dummies".into(), if g.dummies { "1" } else { "0" }.into());
        let mut conns = BTreeMap::new();
        for (label, m) in [("a", a), ("b", b)] {
            for k in ["w", "l", "nf"] {
                if let Some(v) = m.params.get(k) {
                    params.insert(format!("dev.{label}.{k}"), v.clone());
                }
            }
            for t in ["D", "G", "S", "B"] {
                if let Some(n) = m.conns.get(t) {
                    params.insert(format!("net.{label}.{t}"), n.clone());
                    conns.insert(n.clone(), n.clone());
                }
            }
        }
        consumed.insert(a.refdes.clone());
        consumed.insert(b.refdes.clone());
        merged.push(Binding {
            uid: format!("{},{}", a.uid, b.uid),
            refdes: format!("{}+{}", a.refdes, b.refdes),
            class: DevKind::Mos,
            kind: "matched_array".into(),
            params,
            conns,
        });
    }
    let mut out: Vec<Binding> = bindings
        .iter()
        .filter(|b| !consumed.contains(&b.refdes))
        .cloned()
        .collect();
    out.extend(merged);
    out
}
