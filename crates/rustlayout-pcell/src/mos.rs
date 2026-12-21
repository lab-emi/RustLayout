// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! MOS generators: single multi-finger devices and matched rows (common centroid /
//! interdigitated), built as one "strap + bus" row.
//!
//! Construction (y up): per-gate-net poly pad rows at the bottom tracks, source-side buses on
//! the next tracks, the diffusion row, drain-side buses above, and an optional body-tap row
//! (below for NMOS, above for PMOS). Every S/D column carries a contact column and a vertical
//! strap (Metal1 / li1) that rises or falls to its net's bus (Metal2 / met1) on a routing
//! track, so every terminal is a track-aligned bus. Shared diffusion between consecutive
//! fingers is chosen by a minimum-break dynamic program; unshared neighbours get a diffusion
//! break. Dummies are poly-only stripes outside the diffusion (LVS-transparent).

use std::collections::{BTreeMap, BTreeSet};

use rustlayout_edit::{EditResult, GeneratedCell};

use crate::builder::{Builder, R, gen_err};
use crate::params::{P, um_str};
use crate::recipe::Recipe;

/// One device of a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowDev {
    /// Label.
    pub label: String,
    /// Drain net.
    pub d: String,
    /// Gate net.
    pub g: String,
    /// Source net.
    pub s: String,
}

/// A row of fingers.
#[derive(Debug, Clone)]
pub struct RowSpec {
    /// PMOS polarity.
    pub pmos: bool,
    /// Finger width (nm).
    pub w: i64,
    /// Gate length (nm).
    pub l: i64,
    /// Device index of each finger, left to right; rows separated in `rows`.
    pub rows: Vec<Vec<usize>>,
    /// Devices.
    pub devs: Vec<RowDev>,
    /// Dummy poly stripes per side.
    pub dummies: usize,
    /// Body tap row.
    pub tap: bool,
    /// Body net name.
    pub bulk: String,
    /// Thick-gate-oxide (3.3 V) device: draws the PDK thick-gate-oxide marker over every
    /// diffusion of the row and applies the thick-oxide implant / well enclosures.
    pub hv: bool,
}

/// IHP SG13G2 thick-gate-oxide (`ThickGateOx`) construction values (nm), from the SG13G2 layout
/// rules: `TGO.a` 270 extension over Activ and `TGO.c` 340 over gates (one 340 enclosure of
/// every diffusion covers both), `TGO.f` 860 minimum width; `pSD.i1` 400 pSD enclosure of a
/// thick-oxide PFET gate; `NW.c1` / `NW.e1` 620 NWell enclosure of thick-oxide P+Activ and
/// NWell ties; `Gat.a3` / `Gat.a4` 450 / 400 minimum 3.3 V NFET / PFET gate length.
pub mod hv_rules {
    /// `TGO.c` (and `TGO.a`): ThickGateOx enclosure of every diffusion (gates included).
    pub const TGO_ENC: i64 = 340;
    /// `TGO.f`: ThickGateOx minimum width.
    pub const TGO_W: i64 = 860;
    /// `pSD.i1`: pSD enclosure of a PFET gate inside ThickGateOx.
    pub const PSD_ENC_GATE: i64 = 400;
    /// `NW.c1` / `NW.e1`: NWell enclosure of P+Activ / NWell ties inside ThickGateOx.
    pub const NWELL_ENC: i64 = 620;
    /// `Gat.a3`: minimum 3.3 V NFET gate length.
    pub const NMOS_MIN_L: i64 = 450;
    /// `Gat.a4`: minimum 3.3 V PFET gate length.
    pub const PMOS_MIN_L: i64 = 400;
}

/// Geometry facts the matched / abutment helpers report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MosDims {
    /// Outer S/D column width (gate edge to diffusion edge).
    pub outer: i64,
    /// Inner S/D column width (gate to gate).
    pub inner: i64,
    /// Poly gate pad (x, y) size.
    pub ppad: (i64, i64),
    /// Strap-conductor gate pad (x, y) size.
    pub mpad: (i64, i64),
}

/// Computes the column / pad dimensions for gate length `l`.
#[must_use]
pub fn dims(rc: &Recipe, l: i64) -> MosDims {
    let ppad_side = rc.up2(rc.cont_w + 2 * rc.poly_enc);
    let ppad = (ppad_side.max(rc.up2(l)), ppad_side);
    let mw = rc.strap_width();
    let mh = rc.up2(
        (rc.cont_w + 2 * rc.strap_enc_cont.1)
            .max(rc.scut_w + 2 * rc.strap_enc_scut.1)
            .max(rc.len_for_area(mw, rc.strap_area)),
    );
    let outer = rc.up(rc.cont_gate + rc.cont_w + rc.act_enc);
    let mut inner = (rc.cont_w + 2 * rc.cont_gate)
        .max(mw + rc.strap_s - l)
        .max(rc.poly_s + ppad.0 / 2 + ppad.0 % 2 - l / 2)
        .max(rc.cont_s + rc.cont_w - l)
        .max(rc.poly_s);
    // Keep the contact centred on grid: (inner - cont_w) must be an even multiple of the grid.
    inner = rc.up(inner);
    if (inner - rc.cont_w).rem_euclid(2 * rc.grid) != 0 {
        inner += rc.grid;
    }
    MosDims {
        outer,
        inner,
        ppad,
        mpad: (mw, mh),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Upper,
    Lower,
}

/// One placed finger.
#[derive(Debug, Clone, Copy)]
struct Finger {
    dev: usize,
    /// `false`: S left / D right.
    flip: bool,
    x0: i64,
}

/// One S/D column.
#[derive(Debug, Clone)]
struct Column {
    net: String,
    /// Contact x0.
    cx: i64,
}

fn ends(dev: &RowDev, flip: bool) -> (&str, &str) {
    if flip {
        (&dev.d, &dev.s)
    } else {
        (&dev.s, &dev.d)
    }
}

/// Minimum-break orientation assignment.
fn orient(devs: &[RowDev], seq: &[usize]) -> Vec<bool> {
    let n = seq.len();
    if n == 0 {
        return Vec::new();
    }
    // cost[i][o], back[i][o]
    let mut cost = vec![[0usize; 2]; n];
    let mut back = vec![[0usize; 2]; n];
    for i in 1..n {
        for o in 0..2 {
            let (left, _) = ends(&devs[seq[i]], o == 1);
            let mut best = (usize::MAX, 0);
            for p in 0..2 {
                let (_, right) = ends(&devs[seq[i - 1]], p == 1);
                let c = cost[i - 1][p] + usize::from(left != right);
                // Prefer alternation on ties (natural S D S ... pattern).
                let tie_pref = usize::from(p == o);
                if (c, tie_pref) < (best.0, usize::from(best.1 == o)) || best.0 == usize::MAX {
                    best = (c, p);
                }
            }
            cost[i][o] = best.0;
            back[i][o] = best.1;
        }
    }
    let mut o = usize::from(cost[n - 1][1] < cost[n - 1][0]);
    let mut out = vec![false; n];
    for i in (0..n).rev() {
        out[i] = o == 1;
        if i > 0 {
            o = back[i][o];
        }
    }
    out
}

/// Builds a MOS row (or stack of rows) into `b`. Terminals are named after the nets.
///
/// # Errors
/// Unrealizable dimensions.
pub fn build_row(rc: &Recipe, spec: &RowSpec, b: &mut Builder, kind: &str) -> EditResult<()> {
    let (w, l) = (spec.w, spec.l);
    if l < rc.poly_w {
        return Err(gen_err(
            kind,
            format!("l = {} nm below the {} nm poly minimum", l, rc.poly_w),
        ));
    }
    let wmin = rc.up(rc.cont_w + 2 * rc.act_enc).max(rc.act_w);
    if w < wmin {
        return Err(gen_err(
            kind,
            format!(
                "finger width {} nm below the {} nm contacted minimum (use fewer fingers)",
                w, wmin
            ),
        ));
    }
    if w % rc.grid != 0 || l % rc.grid != 0 {
        return Err(gen_err(
            kind,
            format!("w/l must be on the {} nm grid (w={w}, l={l})", rc.grid),
        ));
    }
    let dm = dims(rc, l);
    let p = rc.pitch;
    // Gate nets (first appearance order) and S/D side assignment.
    let mut gate_nets: Vec<String> = Vec::new();
    let mut votes: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for row in &spec.rows {
        for &d in row {
            let dev = &spec.devs[d];
            if !gate_nets.contains(&dev.g) {
                gate_nets.push(dev.g.clone());
            }
            votes.entry(dev.d.clone()).or_default().0 += 1;
            votes.entry(dev.s.clone()).or_default().1 += 1;
        }
    }
    let side = |net: &str| -> Side {
        let (d, s) = votes.get(net).copied().unwrap_or((0, 1));
        if d > s { Side::Upper } else { Side::Lower }
    };
    let mut lower: Vec<String> = Vec::new();
    let mut upper: Vec<String> = Vec::new();
    for row in &spec.rows {
        for &d in row {
            let dev = &spec.devs[d];
            for net in [&dev.s, &dev.d] {
                let list = if side(net) == Side::Upper {
                    &mut upper
                } else {
                    &mut lower
                };
                if !list.contains(net) {
                    list.push(net.clone());
                }
            }
        }
    }
    if lower.is_empty() {
        // Reserve one empty lower track so drain straps clear the gate pads.
        lower.push(String::new());
    }
    let ng = gate_nets.len() as i64;
    let ns = lower.len() as i64;
    let nu = upper.len().max(1) as i64;

    // Horizontal placement per row (identical x for every row of a stacked array).
    struct RowGeo {
        fingers: Vec<Finger>,
        cols: Vec<Column>,
        actives: Vec<R>,
    }
    let mut rows_geo: Vec<RowGeo> = Vec::new();
    for seq in &spec.rows {
        let flips = orient(&spec.devs, seq);
        let mut fingers = Vec::new();
        let mut cols: Vec<Column> = Vec::new();
        let mut actives = Vec::new();
        let mut x = 0i64;
        let mut seg_x0 = 0i64;
        for (i, (&d, &flip)) in seq.iter().zip(&flips).enumerate() {
            let (left, right) = ends(&spec.devs[d], flip);
            let new_seg = i == 0 || cols.last().is_some_and(|c| c.net != left);
            if new_seg {
                if i > 0 {
                    // Close the previous segment with its outer column.
                    x += dm.outer;
                    actives.push([seg_x0, 0, x, w]);
                    x += rc.act_s.max(rc.poly_s);
                }
                seg_x0 = x;
                cols.push(Column {
                    net: left.to_owned(),
                    cx: x + rc.act_enc,
                });
                x += dm.outer;
            }
            fingers.push(Finger {
                dev: d,
                flip,
                x0: x,
            });
            x += l;
            let last_in_seg = i + 1 == seq.len() || {
                let (nl, _) = ends(&spec.devs[seq[i + 1]], flips[i + 1]);
                nl != right
            };
            if last_in_seg {
                cols.push(Column {
                    net: right.to_owned(),
                    cx: x + rc.cont_gate,
                });
            } else {
                cols.push(Column {
                    net: right.to_owned(),
                    cx: x + (dm.inner - rc.cont_w) / 2,
                });
                x += dm.inner;
            }
        }
        x += dm.outer;
        actives.push([seg_x0, 0, x, w]);
        rows_geo.push(RowGeo {
            fingers,
            cols,
            actives,
        });
    }
    let row_width = rows_geo
        .iter()
        .flat_map(|r| r.actives.iter().map(|a| a[2]))
        .max()
        .unwrap_or(0);
    // Dummy stripes.
    let gp = l + dm.inner;
    let mut dummy_x: Vec<i64> = Vec::new();
    for k in 0..spec.dummies as i64 {
        let left_x1 = -rc.poly_act - k * gp;
        dummy_x.push(left_x1 - l);
        dummy_x.push(row_width + rc.poly_act + k * gp);
    }
    let min_x = dummy_x.iter().copied().min().unwrap_or(0).min(0);
    let max_x = dummy_x
        .iter()
        .map(|x| x + l)
        .max()
        .unwrap_or(row_width)
        .max(row_width);
    let bus_x0 = rc.track_down(min_x) - rc.bus_w / 2;
    let bus_x1 = rc.track_up(max_x) + rc.bus_w / 2;

    // Vertical stacking of every row block.
    let tap_below = spec.tap && !spec.pmos;
    let tap_above = spec.tap && spec.pmos;
    let mut y_base = if tap_below { p } else { 0 };
    let mut all_actives: Vec<R> = Vec::new();
    let mut bus_tracks: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let mut top_upper = 0;
    for geo in &rows_geo {
        let y_gate = |gi: usize| y_base + (ng - 1 - gi as i64) * p;
        let y_lower = |li: usize| y_base + (ng + li as i64) * p;
        let ya0 = rc.up(y_base + (ng + ns - 1) * p + p / 2);
        let ya1 = ya0 + w;
        let y_up0 = rc.track_up(ya1 + p / 2);
        let y_upper = |ui: usize| y_up0 + ui as i64 * p;
        top_upper = y_upper(upper.len().max(1) - 1);
        // Diffusion.
        for a in &geo.actives {
            let r = [a[0], ya0, a[2], ya1];
            b.rect(rc.active, r);
            all_actives.push(r);
        }
        // Contacts per column.
        let n = (w - 2 * rc.act_enc + rc.cont_s) / (rc.cont_w + rc.cont_s);
        let total = n * rc.cont_w + (n - 1) * rc.cont_s;
        let cy0 = ya0 + rc.down((w - total) / 2);
        let cont_y: Vec<i64> = (0..n).map(|k| cy0 + k * (rc.cont_w + rc.cont_s)).collect();
        let sw = dm.mpad.0;
        for c in &geo.cols {
            for &y in &cont_y {
                b.rect(rc.cont, [c.cx, y, c.cx + rc.cont_w, y + rc.cont_w]);
            }
            let cc = c.cx + rc.cont_w / 2;
            let sx0 = cc - sw / 2;
            let ty = if side(&c.net) == Side::Upper {
                y_upper(upper.iter().position(|u| *u == c.net).unwrap_or(0))
            } else {
                y_lower(lower.iter().position(|u| *u == c.net).unwrap_or(0))
            };
            let cut_half = rc.scut_w / 2 + rc.strap_enc_scut.1;
            let strap = if ty > ya0 {
                [
                    sx0,
                    cont_y[0] - rc.strap_enc_cont.1,
                    sx0 + sw,
                    ty + cut_half,
                ]
            } else {
                [
                    sx0,
                    ty - cut_half,
                    sx0 + sw,
                    cont_y[cont_y.len() - 1] + rc.cont_w + rc.strap_enc_cont.1,
                ]
            };
            b.rect(rc.strap, strap);
            b.centered(rc.scut, cc, ty, rc.scut_w, rc.scut_w);
            bus_tracks.entry(c.net.clone()).or_default().push(ty);
        }
        // Gates: fingers, poly pads (merged where no other finger passes), contacts, pads.
        let mut row_pads: BTreeMap<usize, Vec<(i64, i64)>> = BTreeMap::new(); // gi -> [(x0,x1)]
        let mut passing: BTreeMap<usize, Vec<i64>> = BTreeMap::new(); // gi -> finger centers
        let gi_of = |f: &Finger| {
            gate_nets
                .iter()
                .position(|g| *g == spec.devs[f.dev].g)
                .unwrap_or(0)
        };
        for f in &geo.fingers {
            let gi = gi_of(f);
            let gc = f.x0 + l / 2;
            let yg = y_gate(gi);
            b.rect(rc.poly, [f.x0, yg, f.x0 + l, ya1 + rc.endcap]);
            let px0 = f.x0 + l / 2 - dm.ppad.0 / 2;
            row_pads.entry(gi).or_default().push((px0, px0 + dm.ppad.0));
            for lower_gi in 0..gi {
                // Rows nearer the diffusion than this finger's pad row are passed through.
                passing.entry(lower_gi).or_default().push(gc);
            }
            let _ = f.flip;
            b.centered(rc.cont, gc, yg, rc.cont_w, rc.cont_w);
            b.centered(rc.scut, gc, yg, rc.scut_w, rc.scut_w);
            bus_tracks
                .entry(spec.devs[f.dev].g.clone())
                .or_default()
                .push(yg);
        }
        for (gi, mut pads) in row_pads {
            pads.sort_unstable();
            let yg = y_gate(gi);
            let pass = passing.get(&gi).cloned().unwrap_or_default();
            let mut merged: Vec<(i64, i64)> = Vec::new();
            for (x0, x1) in pads {
                if let Some(last) = merged.last_mut() {
                    let blocked = pass.iter().any(|&c| c > last.1 && c < x0);
                    if !blocked {
                        last.1 = last.1.max(x1);
                        continue;
                    }
                }
                merged.push((x0, x1));
            }
            for (x0, x1) in &merged {
                b.rect(
                    rc.poly,
                    [*x0, yg - dm.ppad.1 / 2, *x1, yg - dm.ppad.1 / 2 + dm.ppad.1],
                );
            }
            // Strap-conductor gate bar across all pads of this gate row.
            let gx0 = merged.first().map_or(0, |m| m.0);
            let gx1 = merged.last().map_or(0, |m| m.1);
            let first_c = gx0 + dm.ppad.0 / 2;
            let last_c = gx1 - dm.ppad.0 / 2;
            let half = (rc.cont_w / 2 + rc.strap_enc_cont.1)
                .max(rc.scut_w / 2 + rc.strap_enc_scut.1)
                .max(dm.mpad.0 / 2);
            // Bar height: the cut / contact minimum, raised only as far as min area needs.
            let bar_len = last_c - first_c + 2 * half;
            let min_h = rc.up2(
                rc.strap_w
                    .max(rc.cont_w + 2 * rc.strap_enc_cont.0)
                    .max(rc.scut_w + 2 * rc.strap_enc_scut.0),
            );
            let bar_h = min_h.max(rc.len_for_area(bar_len, rc.strap_area));
            b.rect(
                rc.strap,
                [
                    first_c - half,
                    yg - bar_h / 2,
                    last_c + half,
                    yg - bar_h / 2 + bar_h,
                ],
            );
        }
        // Dummies (poly only, outside the diffusion).
        for &dx in &dummy_x {
            let len = (w + 2 * rc.endcap).max(rc.len_for_area(l, rc.poly_area));
            b.rect(
                rc.poly,
                [dx, ya0 - rc.endcap, dx + l, ya0 - rc.endcap + len],
            );
        }
        y_base = top_upper + p;
    }
    let _ = nu;
    // Buses (one per net per track) on the bus conductor; multi-row nets are tied on distinct
    // nodes of the next metal up.
    let mut tie_slot = 0i64;
    for (net, ys) in &bus_tracks {
        if net.is_empty() {
            continue;
        }
        let mut ys = ys.clone();
        ys.sort_unstable();
        ys.dedup();
        for &y in &ys {
            let r = [
                bus_x0,
                y - rc.bus_w / 2,
                bus_x1,
                y - rc.bus_w / 2 + rc.bus_w,
            ];
            b.rect(rc.bus, r);
        }
        if ys.len() > 1 {
            tie_tracks(rc, b, net, &ys, bus_x0, bus_x1, tie_slot)?;
            tie_slot += 1;
        }
        let top = ys[ys.len() - 1];
        b.terminal(
            net,
            rc.bus,
            [
                bus_x0,
                top - rc.bus_w / 2,
                bus_x1,
                top - rc.bus_w / 2 + rc.bus_w,
            ],
        );
    }
    // Implants and wells around the device diffusion.
    let dev_bb = all_actives
        .iter()
        .fold([i64::MAX, i64::MAX, i64::MIN, i64::MIN], |a, r| {
            [
                a[0].min(r[0]),
                a[1].min(r[1]),
                a[2].max(r[2]),
                a[3].max(r[3]),
            ]
        });
    let grow = |r: R, d: i64| [r[0] - d, r[1] - d, r[2] + d, r[3] + d];
    let tgo =
        if spec.hv {
            Some(rc.t.thick_gate_ox().ok_or_else(|| {
                gen_err(kind, format!("{} has no thick-gate-oxide layer", rc.pdk))
            })?)
        } else {
            None
        };
    if spec.pmos {
        let enc = if spec.hv {
            rc.imp_enc.max(hv_rules::PSD_ENC_GATE)
        } else {
            rc.imp_enc
        };
        b.rect(rc.pimp, grow(dev_bb, enc));
    } else if let Some(n) = rc.nimp {
        b.rect(n, grow(dev_bb, rc.imp_enc));
    }
    let mut well_bb = dev_bb;
    // Every diffusion of the cell (device and tap) lies inside the thick-oxide marker, so no
    // Activ sits outside it within the cell (`TGO.b` / `TGO.d` hold trivially).
    let mut oxide_bb = dev_bb;
    if spec.tap {
        let yt = if tap_below { 0 } else { top_upper + p };
        let tap_r = tap_row(rc, b, &spec.bulk, yt, bus_x0, bus_x1);
        oxide_bb = [
            oxide_bb[0].min(tap_r[0]),
            oxide_bb[1].min(tap_r[1]),
            oxide_bb[2].max(tap_r[2]),
            oxide_bb[3].max(tap_r[3]),
        ];
        let imp = if spec.pmos { rc.nimp } else { Some(rc.pimp) };
        if let Some(i) = imp {
            b.rect(i, grow(tap_r, rc.imp_enc));
        }
        if tap_above {
            well_bb = [
                well_bb[0].min(tap_r[0]),
                well_bb[1].min(tap_r[1]),
                well_bb[2].max(tap_r[2]),
                well_bb[3].max(tap_r[3]),
            ];
        }
    }
    if let Some(layer) = tgo {
        let mut ox = grow(oxide_bb, hv_rules::TGO_ENC);
        for (lo, hi) in [(0, 2), (1, 3)] {
            let short = hv_rules::TGO_W - (ox[hi] - ox[lo]);
            if short > 0 {
                let half = rc.up((short + 1) / 2);
                ox[lo] -= half;
                ox[hi] += half;
            }
        }
        b.rect(layer, ox);
    }
    if spec.pmos {
        let enc = if spec.hv {
            rc.nwell_enc.max(hv_rules::NWELL_ENC)
        } else {
            rc.nwell_enc
        };
        let mut nw = grow(well_bb, enc);
        if nw[2] - nw[0] < rc.nwell_w {
            nw[2] = nw[0] + rc.nwell_w;
        }
        if nw[3] - nw[1] < rc.nwell_w {
            nw[3] = nw[1] + rc.nwell_w;
        }
        b.rect(rc.nwell, nw);
    }
    Ok(())
}

/// Body-tap row on track `y` spanning `[x0, x1]`; returns the tap diffusion rectangle.
pub fn tap_row(rc: &Recipe, b: &mut Builder, net: &str, y: i64, x0: i64, x1: i64) -> R {
    let th = rc.up2((rc.cont_w + 2 * rc.act_enc).max(rc.act_w));
    let tap = [x0, y - th / 2, x1, y - th / 2 + th];
    b.rect(rc.tap, tap);
    let pitch = rc.cont_w + rc.cont_s;
    let n = ((x1 - x0) - 2 * rc.act_enc + rc.cont_s) / pitch;
    let total = n * rc.cont_w + (n - 1).max(0) * rc.cont_s;
    let cx0 = x0 + rc.down(((x1 - x0) - total) / 2);
    for k in 0..n {
        let cx = cx0 + k * pitch;
        b.rect(
            rc.cont,
            [cx, y - rc.cont_w / 2, cx + rc.cont_w, y + rc.cont_w / 2],
        );
    }
    let bh = rc.up2(
        (rc.cont_w + 2 * rc.strap_enc_cont.0)
            .max(rc.scut_w + 2 * rc.strap_enc_scut.0)
            .max(rc.strap_w),
    );
    let enc_x = rc.strap_enc_cont.1.max(rc.strap_enc_scut.1);
    let bar = [
        cx0 - enc_x,
        y - bh / 2,
        cx0 + total + enc_x,
        y - bh / 2 + bh,
    ];
    b.rect(rc.strap, bar);
    // Strap cuts on every track node inside the bar.
    let margin = rc.scut_w / 2 + rc.strap_enc_scut.1;
    let mut x = rc.track_up(bar[0] + margin);
    while x + margin <= bar[2] {
        b.centered(rc.scut, x, y, rc.scut_w, rc.scut_w);
        x += rc.pitch;
    }
    let bus = [x0, y - rc.bus_w / 2, x1, y - rc.bus_w / 2 + rc.bus_w];
    b.rect(rc.bus, bus);
    b.terminal(net, rc.bus, bus);
    tap
}

/// Ties several bus tracks of one net with a vertical strap on the next metal up.
fn tie_tracks(
    rc: &Recipe,
    b: &mut Builder,
    net: &str,
    ys: &[i64],
    bus_x0: i64,
    bus_x1: i64,
    slot: i64,
) -> EditResult<()> {
    let bi =
        rc.t.metal_index(&rc.bus_name)
            .ok_or_else(|| gen_err(net, "bus metal not in stack"))?;
    let up =
        rc.t.metals
            .get(bi + 1)
            .ok_or_else(|| gen_err(net, "no metal above the bus"))?;
    let cut =
        rc.t.cut_between(&rc.bus_name, &up.name)
            .ok_or_else(|| gen_err(net, "no cut above the bus"))?;
    // One distinct node per tied net (nets visited in sorted order).
    let first = rc.track_up(bus_x0 + rc.bus_w / 2);
    let last = rc.track_down(bus_x1 - rc.bus_w / 2);
    let x = first + slot * rc.pitch;
    if x > last {
        return Err(gen_err(net, "array too narrow to tie every multi-row net"));
    }
    let wv = rc.bus_w.max(up.width);
    let (y0, y1) = (ys[0], ys[ys.len() - 1]);
    b.rect(
        up.gds,
        [x - wv / 2, y0 - wv / 2, x - wv / 2 + wv, y1 - wv / 2 + wv],
    );
    for &y in ys {
        b.centered(cut.gds, x, y, cut.size, cut.size);
    }
    Ok(())
}

/// MOS kinds per PDK: `(kind, pmos)`.
#[must_use]
pub fn mos_kind(pdk: &str, kind: &str) -> Option<bool> {
    let k = kind.to_ascii_lowercase();
    match (pdk, k.as_str()) {
        (_, "nmos") => Some(false),
        (_, "pmos") => Some(true),
        ("ihp-sg13g2", "sg13_lv_nmos" | "sg13_hv_nmos") => Some(false),
        ("ihp-sg13g2", "sg13_lv_pmos" | "sg13_hv_pmos") => Some(true),
        ("sky130A", "sky130_fd_pr__nfet_01v8") => Some(false),
        ("sky130A", "sky130_fd_pr__pfet_01v8") => Some(true),
        ("gf180mcuD", "nfet_03v3") => Some(false),
        ("gf180mcuD", "pfet_03v3") => Some(true),
        _ => None,
    }
}

/// Thick-gate-oxide (3.3 V) MOS kind (`sg13_hv_nmos` / `sg13_hv_pmos` on IHP SG13G2).
#[must_use]
pub fn mos_is_hv(pdk: &str, kind: &str) -> bool {
    pdk == "ihp-sg13g2"
        && matches!(
            kind.to_ascii_lowercase().as_str(),
            "sg13_hv_nmos" | "sg13_hv_pmos"
        )
}

/// Canonical model name of a MOS polarity and oxide flavor on a PDK.
#[must_use]
pub fn mos_model_of(pdk: &str, pmos: bool, hv: bool) -> &'static str {
    match (pdk, pmos, hv) {
        ("ihp-sg13g2", false, true) => "sg13_hv_nmos",
        ("ihp-sg13g2", true, true) => "sg13_hv_pmos",
        _ => mos_model(pdk, pmos),
    }
}

/// Rejects a thick-oxide gate length below the 3.3 V minimum (`Gat.a3` / `Gat.a4`).
fn check_hv_length(kind: &str, pmos: bool, hv: bool, l: i64) -> EditResult<()> {
    let min = if pmos {
        hv_rules::PMOS_MIN_L
    } else {
        hv_rules::NMOS_MIN_L
    };
    if hv && l < min {
        return Err(gen_err(
            kind,
            format!("l = {l} nm below the {min} nm thick-oxide minimum"),
        ));
    }
    Ok(())
}

/// Canonical (thin-oxide) model name of a MOS polarity on a PDK.
#[must_use]
pub fn mos_model(pdk: &str, pmos: bool) -> &'static str {
    match (pdk, pmos) {
        ("ihp-sg13g2", false) => "sg13_lv_nmos",
        ("ihp-sg13g2", true) => "sg13_lv_pmos",
        ("sky130A", false) => "sky130_fd_pr__nfet_01v8",
        ("sky130A", true) => "sky130_fd_pr__pfet_01v8",
        (_, false) => "nfet_03v3",
        (_, true) => "pfet_03v3",
    }
}

/// Single multi-finger MOS: terminals `D`, `G`, `S`, `B`.
///
/// Parameters: `w` (total width, um), `l` (um), `nf`/`ng` (fingers), `m` (multiplier, extra
/// fingers in the same row), `dummies` (poly stripes per side, 0..=2), `tap` (body tap row).
/// Any RF option (`dual_gate`, `top_metal`, `rows`, `cols`, `guard_ring`) selects the
/// opt-in [`crate::mos_rf`] generator instead.
///
/// # Errors
/// Out-of-range parameters.
pub fn generate_mos(
    rc: &Recipe,
    kind: &str,
    pmos: bool,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    if crate::mos_rf::wants_rf(params) {
        return crate::mos_rf::generate(rc, kind, pmos, params);
    }
    let p = P::new(kind, params);
    let w = p
        .len_nm(&["w"])?
        .ok_or_else(|| gen_err(kind, "missing w"))?;
    let l = p
        .len_nm(&["l"])?
        .ok_or_else(|| gen_err(kind, "missing l"))?;
    let nf = p.int(&["nf", "ng"], 1, 1, 256)?;
    let m = p.int(&["m"], 1, 1, 64)?;
    let dummies = p.int(&["dummies", "dummy"], 0, 0, 4)? as usize;
    let tap = p.flag("tap", true);
    if w % nf != 0 {
        return Err(gen_err(
            kind,
            format!("w = {w} nm not divisible by nf = {nf}"),
        ));
    }
    let hv = mos_is_hv(rc.pdk, kind);
    check_hv_length(kind, pmos, hv, l)?;
    let wf = w / nf;
    let spec = RowSpec {
        pmos,
        w: wf,
        l,
        rows: vec![vec![0; (nf * m) as usize]],
        devs: vec![RowDev {
            label: "M".into(),
            d: "D".into(),
            g: "G".into(),
            s: "S".into(),
        }],
        dummies,
        tap,
        bulk: "B".into(),
        hv,
    };
    let mut b = Builder::new();
    build_row(rc, &spec, &mut b, kind)?;
    let mut norm = BTreeMap::new();
    norm.insert("w".into(), um_str(w));
    norm.insert("l".into(), um_str(l));
    norm.insert("nf".into(), nf.to_string());
    norm.insert("m".into(), m.to_string());
    norm.insert("dummies".into(), dummies.to_string());
    norm.insert("tap".into(), u8::from(tap).to_string());
    norm.insert("model".into(), mos_model_of(rc.pdk, pmos, hv).into());
    b.finish(rc.pdk, kind, norm)
}

/// Matched MOS array (`matched_array` from `common_centroid` / `interdigitate` ops).
///
/// # Errors
/// Missing devices, mismatched finger geometry, or bad patterns.
pub fn generate_matched(
    rc: &Recipe,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    let kind = "matched_array";
    let p = P::new(kind, params);
    let device = p.str_or("device", "nmos");
    let pmos = mos_kind(rc.pdk, device)
        .ok_or_else(|| gen_err(kind, format!("'{device}' is not a MOS kind on {}", rc.pdk)))?;
    let labels: Vec<String> = p
        .str_or("labels", "")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if labels.is_empty() {
        return Err(gen_err(kind, "no devices"));
    }
    let mut devs = Vec::new();
    let mut wf: Option<i64> = None;
    let mut lf: Option<i64> = None;
    let mut nfs = Vec::new();
    let mut bulk: BTreeSet<String> = BTreeSet::new();
    for lab in &labels {
        let get = |k: &str| {
            params
                .get(&format!("dev.{lab}.{k}"))
                .or_else(|| params.get(k))
                .cloned()
        };
        let mut sub = BTreeMap::new();
        for k in ["w", "l", "nf", "ng"] {
            if let Some(v) = get(k) {
                sub.insert(k.to_owned(), v);
            }
        }
        let sp = P::new(kind, &sub);
        let w = sp
            .len_nm(&["w"])?
            .ok_or_else(|| gen_err(kind, format!("device {lab}: missing w")))?;
        let l = sp
            .len_nm(&["l"])?
            .ok_or_else(|| gen_err(kind, format!("device {lab}: missing l")))?;
        let nf = sp.int(&["nf", "ng"], 1, 1, 256)?;
        if w % nf != 0 {
            return Err(gen_err(
                kind,
                format!("device {lab}: w not divisible by nf"),
            ));
        }
        let this_wf = w / nf;
        if wf.is_some_and(|x| x != this_wf) || lf.is_some_and(|x| x != l) {
            return Err(gen_err(
                kind,
                "matched devices need identical finger width and length",
            ));
        }
        wf = Some(this_wf);
        lf = Some(l);
        nfs.push(nf as usize);
        let net = |t: &str| {
            params
                .get(&format!("net.{lab}.{t}"))
                .cloned()
                .unwrap_or_else(|| format!("{lab}_{t}"))
        };
        bulk.insert(net("B"));
        devs.push(RowDev {
            label: lab.clone(),
            d: net("D"),
            g: net("G"),
            s: net("S"),
        });
    }
    let style = p.str_or("style", "common_centroid");
    let pattern = p.str_or("pattern", "");
    let rows = expand_pattern(kind, pattern, style, &labels, &nfs)?;
    let bulk_net = if bulk.len() == 1 {
        bulk.into_iter().next().unwrap_or_default()
    } else {
        return Err(gen_err(kind, "matched devices must share one bulk net"));
    };
    let hv = mos_is_hv(rc.pdk, device);
    check_hv_length(kind, pmos, hv, lf.unwrap_or(0))?;
    let spec = RowSpec {
        pmos,
        w: wf.unwrap_or(0),
        l: lf.unwrap_or(0),
        rows,
        devs,
        dummies: p.int(&["dummies", "dummy"], 1, 0, 4)? as usize,
        tap: p.flag("tap", true),
        bulk: bulk_net,
        hv,
    };
    let mut b = Builder::new();
    build_row(rc, &spec, &mut b, kind)?;
    let mut norm = params.clone();
    norm.remove("pdk");
    norm.insert("model".into(), mos_model_of(rc.pdk, pmos, hv).into());
    b.finish(rc.pdk, kind, norm)
}

/// Expands a pattern (`ABBA`, `ABBA-BAAB`, `n1,n2,n2,n1`) into rows of device indices.
fn expand_pattern(
    kind: &str,
    pattern: &str,
    style: &str,
    labels: &[String],
    nfs: &[usize],
) -> EditResult<Vec<Vec<usize>>> {
    let n = labels.len();
    let rows_src: Vec<Vec<usize>> = if pattern.trim().is_empty() {
        let total: usize = nfs.iter().sum();
        let mut left = nfs.to_vec();
        let mut seq = Vec::with_capacity(total);
        if style == "interdigitate" || n != 2 {
            while seq.len() < total {
                for (d, c) in left.iter_mut().enumerate() {
                    if *c > 0 {
                        seq.push(d);
                        *c -= 1;
                    }
                }
            }
        } else {
            // 1-D common centroid for two devices: ABBA ABBA ...
            let half = nfs[0].min(nfs[1]);
            for k in 0..half {
                if k % 2 == 0 {
                    seq.extend([0, 1]);
                } else {
                    seq.extend([1, 0]);
                }
            }
            seq.extend(std::iter::repeat_n(0, nfs[0] - half));
            seq.extend(std::iter::repeat_n(1, nfs[1] - half));
        }
        vec![seq]
    } else {
        pattern
            .split('-')
            .map(|row| {
                let toks: Vec<String> = if row.contains(',') {
                    row.split(',').map(|s| s.trim().to_owned()).collect()
                } else {
                    row.chars().map(|c| c.to_string()).collect()
                };
                toks.iter()
                    .map(|t| {
                        if let Some(i) = labels.iter().position(|l| l == t) {
                            return Ok(i);
                        }
                        let c = t.chars().next().unwrap_or(' ');
                        let i = (c.to_ascii_uppercase() as usize).wrapping_sub('A' as usize);
                        if t.len() == 1 && i < n {
                            Ok(i)
                        } else {
                            Err(gen_err(
                                kind,
                                format!("pattern token '{t}' names no device"),
                            ))
                        }
                    })
                    .collect::<EditResult<Vec<usize>>>()
            })
            .collect::<EditResult<Vec<_>>>()?
    };
    // Repeat the pattern until each device has its finger count.
    let mut counts = vec![0usize; n];
    for r in &rows_src {
        for &d in r {
            counts[d] += 1;
        }
    }
    let k = if counts.iter().all(|&c| c > 0) && nfs.iter().zip(&counts).all(|(f, c)| f % c == 0) {
        let ks: BTreeSet<usize> = nfs.iter().zip(&counts).map(|(f, c)| f / c).collect();
        if ks.len() == 1 {
            ks.into_iter().next().unwrap_or(1)
        } else {
            0
        }
    } else {
        0
    };
    if k == 0 {
        return Err(gen_err(
            kind,
            format!("pattern '{pattern}' does not tile finger counts {nfs:?}"),
        ));
    }
    Ok(rows_src
        .into_iter()
        .map(|r| {
            let mut out = Vec::with_capacity(r.len() * k);
            for _ in 0..k {
                out.extend(r.iter().copied());
            }
            out
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devs2() -> Vec<RowDev> {
        vec![
            RowDev {
                label: "a".into(),
                d: "x1".into(),
                g: "inp".into(),
                s: "tail".into(),
            },
            RowDev {
                label: "b".into(),
                d: "x2".into(),
                g: "inn".into(),
                s: "tail".into(),
            },
        ]
    }

    #[test]
    fn abba_shares_all_diffusion() {
        let devs = devs2();
        let seq = [0, 1, 1, 0];
        let flips = orient(&devs, &seq);
        let mut breaks = 0;
        for i in 1..seq.len() {
            let (_, r) = ends(&devs[seq[i - 1]], flips[i - 1]);
            let (l, _) = ends(&devs[seq[i]], flips[i]);
            breaks += usize::from(l != r);
        }
        assert_eq!(breaks, 0, "{flips:?}");
    }

    #[test]
    fn patterns_tile() {
        let labels = vec!["a".to_owned(), "b".to_owned()];
        let r = expand_pattern("t", "ABBA", "common_centroid", &labels, &[4, 4])
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(r, vec![vec![0, 1, 1, 0, 0, 1, 1, 0]]);
        let r = expand_pattern("t", "ABBA-BAAB", "common_centroid", &labels, &[4, 4])
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(r.len(), 2);
        assert!(expand_pattern("t", "ABA", "x", &labels, &[2, 2]).is_err());
    }
}
