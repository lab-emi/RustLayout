// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RF power-MOSFET options for the multi-finger MOS PCells (`sg13_lv_*` / `sg13_hv_*` and the
//! generic `nmos` / `pmos`), all opt-in; without them [`crate::mos::generate_mos`] output is
//! unchanged.
//!
//! - `dual_gate`: cascode (dual-gate) stack: every finger position holds two gates in series,
//!   `G1` next to the source and `G2` next to the drain, sharing a contacted internal node
//!   (not a terminal). Terminals `D`, `G1`, `G2`, `S`, `B`.
//! - `rows` x `cols`: the unit device (`nf`, `m`) is tiled; units of a row share their bus
//!   tracks through Metal2 bridges, rows are tied by Metal3 trunks west of the array.
//! - `top_metal` (Metal3 or above): drain and source are lifted by interleaved Metal3 straps
//!   onto stepped-tapered top-metal bars, the drain bar north (fed east) and the source bar
//!   south (fed west); `D` / `S` terminals move to the bar feed ends.
//! - `guard_ring`: `none` (default), `single` (the body tie becomes a contacted ring of the
//!   body type, terminal `B`) or `double` (plus an outer ring of the opposite type, terminal
//!   `GR`).

use std::collections::BTreeMap;

use rustlayout_edit::{EditResult, GeneratedCell};
use rustlayout_tech::Gds;

use crate::builder::{Builder, R, gen_err};
use crate::mos::{RowDev, RowSpec, build_row, mos_is_hv, mos_model_of};
use crate::params::{P, um_str};
use crate::recipe::Recipe;
use crate::rf::{Norm, ceil_to, metal_space, stack_land, tap_ring};

/// Parameter keys selecting the RF MOS generator.
pub const RF_KEYS: &[&str] = &[
    "dual_gate",
    "top_metal",
    "rows",
    "cols",
    "guard_ring",
    "strap_pitch",
    "bar_w",
    "taper",
];

/// `true` when `params` request any RF MOS option.
#[must_use]
pub fn wants_rf(params: &BTreeMap<String, String>) -> bool {
    params.keys().any(|k| RF_KEYS.contains(&k.as_str()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ring {
    None,
    Single,
    Double,
}

fn grow(r: R, d: i64) -> R {
    [r[0] - d, r[1] - d, r[2] + d, r[3] + d]
}

fn union(a: R, b: R) -> R {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn metal_gds(rc: &Recipe, name: &str) -> Gds {
    rc.t.metal(name).map_or((0, 0), |m| m.gds)
}

/// Side of the largest pad a single-cut Metal2 -> Metal3 [`crate::via::stack_at`] draws.
fn v23_pad(rc: &Recipe) -> EditResult<i64> {
    let mut t = Builder::new();
    let pads = crate::via::stack_at(rc, &mut t, 0, 0, "m2", "m3", 1, 1)?;
    Ok(pads.iter().map(|(_, r)| r[2] - r[0]).max().unwrap_or(0))
}

/// RF MOS generator (see the module docs).
///
/// # Errors
/// Bad parameters.
#[allow(clippy::too_many_lines)]
pub fn generate(
    rc: &Recipe,
    kind: &str,
    pmos: bool,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    let p = P::new(kind, params);
    let g = rc.grid;
    let w = p
        .len_nm(&["w"])?
        .ok_or_else(|| gen_err(kind, "missing w"))?;
    let l = p
        .len_nm(&["l"])?
        .ok_or_else(|| gen_err(kind, "missing l"))?;
    let nf = p.int(&["nf", "ng"], 1, 1, 256)?;
    let m = p.int(&["m"], 1, 1, 64)?;
    let dummies = p.int(&["dummies", "dummy"], 0, 0, 4)? as usize;
    if w % nf != 0 {
        return Err(gen_err(
            kind,
            format!("w = {w} nm not divisible by nf = {nf}"),
        ));
    }
    let hv = mos_is_hv(rc.pdk, kind);
    let min_l = match (hv, pmos) {
        (true, false) => crate::mos::hv_rules::NMOS_MIN_L,
        (true, true) => crate::mos::hv_rules::PMOS_MIN_L,
        _ => 0,
    };
    if l < min_l {
        return Err(gen_err(
            kind,
            format!("l = {l} nm below the {min_l} nm thick-oxide minimum"),
        ));
    }
    let dual = p.flag("dual_gate", false);
    let rows = p.int(&["rows"], 1, 1, 16)?;
    let cols = p.int(&["cols"], 1, 1, 16)?;
    let ring = match p.str_or("guard_ring", "none").to_ascii_lowercase().as_str() {
        "none" | "0" | "false" | "no" => Ring::None,
        "single" | "1" | "true" | "yes" => Ring::Single,
        "double" | "2" => Ring::Double,
        other => {
            return Err(gen_err(
                kind,
                format!("guard_ring must be none|single|double, not '{other}'"),
            ));
        }
    };
    // The single / double ring is the body tie; the tap row stays unless asked otherwise.
    let tap = p.flag("tap", ring == Ring::None);
    let top = match p.raw("top_metal") {
        Some(s) => {
            let n = crate::via::metal_name(rc, s)
                .ok_or_else(|| gen_err(kind, format!("unknown top_metal '{s}'")))?;
            let (i3, it) = (rc.t.metal_index("m3"), rc.t.metal_index(&n));
            if it < i3 || i3.is_none() {
                return Err(gen_err(kind, "top_metal must be Metal3 or above"));
            }
            Some(n)
        }
        None => None,
    };

    // Unit device.
    let wf = w / nf;
    let n = (nf * m) as usize;
    let (devs, seq, gates): (Vec<RowDev>, Vec<usize>, Vec<&str>) = if dual {
        let a = RowDev {
            label: "MA".into(),
            d: "X".into(),
            g: "G1".into(),
            s: "S".into(),
        };
        let bdev = RowDev {
            label: "MB".into(),
            d: "D".into(),
            g: "G2".into(),
            s: "X".into(),
        };
        let mut seq = Vec::with_capacity(2 * n);
        for k in 0..n {
            if k % 2 == 0 {
                seq.extend([0, 1]);
            } else {
                seq.extend([1, 0]);
            }
        }
        (vec![a, bdev], seq, vec!["G1", "G2"])
    } else {
        (
            vec![RowDev {
                label: "M".into(),
                d: "D".into(),
                g: "G".into(),
                s: "S".into(),
            }],
            vec![0; n],
            vec!["G"],
        )
    };
    let spec = RowSpec {
        pmos,
        w: wf,
        l,
        rows: vec![seq],
        devs,
        dummies,
        tap,
        bulk: "B".into(),
        hv,
    };
    let mut u = Builder::new();
    build_row(rc, &spec, &mut u, kind)?;
    let ub = u.bbox().ok_or_else(|| gen_err(kind, "empty unit"))?;
    let tracks = u.terminal_list();
    let gap_x = ceil_to((2 * rc.pitch).max(2000), 2 * g);
    let gap_y = ceil_to((4 * rc.pitch).max(2000), 2 * g);
    let px = ceil_to(ub[2] - ub[0] + gap_x, rc.pitch.max(2 * g));
    let py = ceil_to(ub[3] - ub[1] + gap_y, rc.pitch.max(2 * g));

    let mut b = Builder::new();
    for r in 0..rows {
        for c in 0..cols {
            let (dx, dy) = (c * px, r * py);
            for (l, s) in u.rects() {
                b.rect(*l, [s[0] + dx, s[1] + dy, s[2] + dx, s[3] + dy]);
            }
        }
        // Bridges between neighbouring units on every bus track.
        for c in 0..cols - 1 {
            for (_, l, t) in &tracks {
                b.rect(
                    *l,
                    [
                        t[2] + c * px,
                        t[1] + r * py,
                        t[0] + (c + 1) * px,
                        t[3] + r * py,
                    ],
                );
            }
        }
    }
    let arr = [
        ub[0],
        ub[1],
        ub[0] + (cols - 1) * px + (ub[2] - ub[0]),
        ub[1] + (rows - 1) * py + (ub[3] - ub[1]),
    ];
    let mut norm = Norm::default();
    // Row ties: one Metal3 trunk per net west of the array.
    if rows > 1 {
        let land = ceil_to(v23_pad(rc)?.max(stack_land(rc, "m2", "m3")), 2 * g);
        let slot = ceil_to(land + metal_space(rc, "m3", land) + 2 * g, 2 * g);
        let x_arr0 = tracks.iter().map(|t| t.2[0]).min().unwrap_or(ub[0]);
        for (k, (_, l, t)) in tracks.iter().enumerate() {
            let x = x_arr0 - (k as i64 + 1) * slot - land;
            let yc = (t[1] + t[3]) / 2;
            for r in 0..rows {
                let y = yc + r * py;
                b.rect(*l, [x - land / 2, t[1] + r * py, x_arr0, t[3] + r * py]);
                crate::via::stack_at(rc, &mut b, x, y, "m2", "m3", 1, 1)?;
            }
            let m3 = metal_gds(rc, "m3");
            b.rect(
                m3,
                [
                    x - land / 2,
                    yc - land / 2,
                    x + land / 2,
                    yc + (rows - 1) * py + land / 2,
                ],
            );
        }
    }
    let mut bb = b.bbox().unwrap_or(arr);
    for (name, l, t) in &tracks {
        if name != "X" {
            b.terminal(name, *l, *t);
        }
    }
    // Top-metal drain / source bars.
    if let Some(top) = &top {
        let i3 = rc.t.metal_index("m3").unwrap_or(0);
        let it = rc.t.metal_index(top).unwrap_or(i3);
        let metals: Vec<(String, Gds)> = (i3..=it)
            .map(|i| (rc.t.metals[i].name.clone(), rc.t.metals[i].gds))
            .collect();
        let land = stack_land(rc, "m3", top);
        let wmin = ceil_to(
            p.len_nm(&["bar_w"])?.unwrap_or(land.max(2000)).max(land),
            2 * g,
        );
        let taper: f64 = p.si(&["taper"])?.unwrap_or(2.0);
        if !(1.0..=8.0).contains(&taper) {
            return Err(gen_err(kind, "taper must be within 1..8"));
        }
        let wmax = ceil_to((wmin as f64 * taper).round() as i64, 2 * g);
        let sgap = metals
            .iter()
            .map(|(n, _)| metal_space(rc, n, wmax))
            .max()
            .unwrap_or(0);
        let sl = ceil_to(v23_pad(rc)?.max(stack_land(rc, "m2", "m3")), 2 * g);
        let sp = ceil_to(
            p.len_nm(&["strap_pitch"])?
                .unwrap_or(4 * rc.pitch)
                .max(2 * (sl + metal_space(rc, "m3", sl))),
            2 * g,
        );
        let (dt, st) = (
            tracks.iter().find(|t| t.0 == "D").map(|t| t.2),
            tracks.iter().find(|t| t.0 == "S").map(|t| t.2),
        );
        let (Some(dt), Some(st)) = (dt, st) else {
            return Err(gen_err(kind, "unit has no D / S track"));
        };
        let x0 = dt[0].max(st[0]);
        let x1 = arr[2]
            .min(dt[2] + (cols - 1) * px)
            .min(st[2] + (cols - 1) * px);
        // Bars at least one bar width long.
        let x1 = x1.max(x0 + wmax);
        let y_d = bb[3] + sgap;
        let y_s = bb[1] - sgap;
        // Taper steps no shorter than the widest metal minimum width of the bar stack.
        let minw = metals
            .iter()
            .map(|(n, _)| rc.t.metal(n).map_or(0, |m| m.width))
            .max()
            .unwrap_or(0);
        let nseg = 4.max(cols).min(((x1 - x0) / (2 * minw).max(1)).max(1));
        let seg_w = (x1 - x0) / nseg;
        let segs: Vec<(i64, i64)> = (0..nseg)
            .map(|k| {
                let a = if k == 0 {
                    x0
                } else {
                    ceil_to(x0 + k * seg_w, g)
                };
                let z = if k == nseg - 1 {
                    x1
                } else {
                    ceil_to(x0 + (k + 1) * seg_w, g)
                };
                (a, z)
            })
            .collect();
        let wid = |k: i64, east: bool| {
            let f = if east { k } else { nseg - 1 - k };
            ceil_to(wmin + (wmax - wmin) * f / (nseg - 1).max(1), 2 * g)
        };
        let dw: Vec<i64> = (0..nseg).map(|k| wid(k, true)).collect();
        let sw: Vec<i64> = (0..nseg).map(|k| wid(k, false)).collect();
        crate::hbt_rf::spine(rc, &mut b, &metals, &segs, &dw, y_d, false, wmin)?;
        crate::hbt_rf::spine(rc, &mut b, &metals, &segs, &sw, y_s, true, wmin)?;
        // Interleaved straps: drain at even slots, source at odd slots.
        let m3 = metal_gds(rc, "m3");
        let mut x = x0 + sl;
        let mut k = 0;
        while x + sl <= x1 {
            let (net_t, up) = if k % 2 == 0 { (dt, true) } else { (st, false) };
            for r in 0..rows {
                let yc = (net_t[1] + net_t[3]) / 2 + r * py;
                crate::via::stack_at(rc, &mut b, x, yc, "m2", "m3", 1, 1)?;
                let rr = if up {
                    [x - sl / 2, yc - sl / 2, x + sl / 2, y_d + wmin]
                } else {
                    [x - sl / 2, y_s - wmin, x + sl / 2, yc + sl / 2]
                };
                b.rect(m3, rr);
            }
            x += sp / 2;
            k += 1;
        }
        if k < 2 {
            return Err(gen_err(
                kind,
                "array too narrow for drain and source straps",
            ));
        }
        let tg = metal_gds(rc, top);
        b.remove_terminal("D");
        b.remove_terminal("S");
        let dwm = dw[dw.len() - 1];
        b.terminal("D", tg, [x1 - dwm, y_d, x1, y_d + dwm]);
        let swm = sw[0];
        b.terminal("S", tg, [x0, y_s - swm, x0 + swm, y_s]);
        norm.set("top_metal", top)
            .um("bar_w", wmin)
            .um("bar_w_max", wmax)
            .um("strap_pitch", sp);
        bb = b.bbox().unwrap_or(bb);
    }
    // Guard rings.
    if ring != Ring::None {
        let gap = ceil_to(p.len_nm(&["ring_gap"])?.unwrap_or(1000), 2 * g);
        let inner = grow(bb, gap);
        b.remove_terminal("B");
        let o1 = tap_ring(rc, &mut b, inner, pmos, "B");
        if pmos {
            // The body ring biases one N-well spanning the device and the ring.
            b.rect(rc.nwell, grow(o1, rc.nwell_enc));
        }
        if ring == Ring::Double {
            let gap2 = ceil_to(p.len_nm(&["ring_gap2"])?.unwrap_or(2000), 2 * g)
                + if pmos { rc.nwell_enc } else { 0 };
            let inner2 = grow(o1, gap2 + if pmos { 0 } else { rc.nwell_enc });
            let o2 = tap_ring(rc, &mut b, inner2, !pmos, "GR");
            let _ = union(o1, o2);
        }
        norm.um("ring_gap", gap);
    }
    norm.set("w", um_str(w))
        .set("l", um_str(l))
        .set("nf", nf)
        .set("m", m)
        .set("dummies", dummies)
        .flag("tap", tap)
        .flag("dual_gate", dual)
        .set("rows", rows)
        .set("cols", cols)
        .set(
            "guard_ring",
            match ring {
                Ring::None => "none",
                Ring::Single => "single",
                Ring::Double => "double",
            },
        )
        .set("gates", gates.join(","))
        .set("devices", rows * cols * if dual { 2 } else { 1 })
        .set("model", mos_model_of(rc.pdk, pmos, hv));
    b.finish(rc.pdk, kind, norm.0)
}
