// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Passive devices: serpentine poly resistors, MIM capacitors, and MOM finger capacitors.

use std::collections::BTreeMap;

use rustlayout_edit::{EditResult, GeneratedCell};
use rustlayout_tech::Gds;

use crate::builder::{Builder, R, gen_err};
use crate::params::{P, um_str};
use crate::recipe::Recipe;
use crate::via::stack_at;

/// Poly-resistor model of a kind on a PDK (`res_poly` = the PDK's high-R poly).
#[must_use]
pub fn res_model(pdk: &str, kind: &str) -> Option<&'static str> {
    match (pdk, kind) {
        ("ihp-sg13g2", "rhigh" | "res_poly") => Some("rhigh"),
        ("ihp-sg13g2", "rppd") => Some("rppd"),
        ("ihp-sg13g2", "rsil") => Some("rsil"),
        ("sky130A", "sky130_fd_pr__res_high_po" | "res_high_po" | "res_poly") => {
            Some("sky130_fd_pr__res_high_po")
        }
        ("gf180mcuD", "ppolyf_u" | "res_poly") => Some("ppolyf_u"),
        _ => None,
    }
}

/// Design sheet resistance (ohm/sq) of a resistor model.
#[must_use]
pub fn sheet_ohm(rc: &Recipe, model: &str) -> f64 {
    match model {
        "rppd" => 260.0,
        "rsil" => 7.0,
        _ => rc.t.stack.devices.poly_res_ohm_per_sq,
    }
}

/// MIM model of a kind on a PDK.
#[must_use]
pub fn mim_model(pdk: &str, kind: &str) -> Option<&'static str> {
    match (pdk, kind) {
        ("ihp-sg13g2", "cap_cmim" | "cap_mim") => Some("cap_cmim"),
        ("sky130A", "sky130_fd_pr__cap_mim_m3_1" | "cap_mim") => Some("sky130_fd_pr__cap_mim_m3_1"),
        ("gf180mcuD", "cap_mim_2f0fF" | "cap_mim") => Some("cap_mim_2f0fF"),
        _ => None,
    }
}

fn pair(p: Gds) -> Gds {
    p
}

/// Serpentine poly resistor: `w` (um) with either `l` (total body length, um) or `r` (ohm),
/// split into an odd number of equal segments (`segments`, or automatic with `max_seg` um).
/// Each segment carries its own exact-size resistor marker, so extraction reports every
/// segment as one series device of width `w` and length `l / segments`. Terminals `PLUS`
/// (bottom-left head) and `MINUS` (top-right head) are bus-metal bars on routing tracks.
///
/// # Errors
/// Bad parameters.
pub fn resistor(
    rc: &Recipe,
    kind: &str,
    model: &str,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    let p = P::new(kind, params);
    let w = rc.up2(p.len_nm(&["w"])?.unwrap_or(1000).max(rc.poly_w));
    let sheet = sheet_ohm(rc, model);
    let total_l = match (p.len_nm(&["l"])?, p.si(&["r"])?) {
        (Some(l), _) => l,
        (None, Some(r)) => ((r / sheet) * w as f64).round() as i64,
        (None, None) => return Err(gen_err(kind, "need l or r")),
    };
    if total_l < w {
        return Err(gen_err(kind, "resistor body shorter than one square"));
    }
    let max_seg = p.len_nm(&["max_seg"])?.unwrap_or(20_000).max(2 * w);
    let mut n = p.int(&["segments", "nseg"], 0, 0, 999)?;
    if n == 0 {
        n = (total_l + max_seg - 1) / max_seg;
    }
    if n % 2 == 0 {
        n += 1;
    }
    let seg_l = rc.up((total_l + n - 1) / n);
    let marker: Gds = pair(
        rc.t.stack
            .devices
            .poly_res_marker
            .last()
            .map(|g| (g.layer.max(0) as u16, g.datatype.max(0) as u16))
            .ok_or_else(|| gen_err(kind, "PDK has no poly resistor marker"))?,
    );
    let head_w = rc.up2(w.max(rc.cont_w + 2 * rc.poly_enc));
    let head_h = rc.up2(rc.cont_w + 2 * rc.poly_enc);
    let pitch = head_w + rc.poly_s.max(rc.strap_s);
    let bridge_h = rc.up2(w.max(rc.poly_w));
    let mut b = Builder::new();
    // Segment k body x range and y range [y0, y0 + seg_l]; head centre of segment 0 bottom at 0.
    let y0 = head_h / 2;
    let y1 = y0 + seg_l;
    let xs: Vec<i64> = (0..n).map(|k| k * pitch + (head_w - w) / 2).collect();
    for (k, &x) in xs.iter().enumerate() {
        b.rect(rc.poly, [x, y0, x + w, y1]);
        b.rect(marker, [x, y0, x + w, y1]);
        if k + 1 < xs.len() {
            let top = k % 2 == 0;
            let xn = xs[k + 1];
            let r = if top {
                [x, y1, xn + w, y1 + bridge_h]
            } else {
                [x, y0 - bridge_h, xn + w, y0]
            };
            b.rect(rc.poly, r);
        }
    }
    // Heads: PLUS at segment 0 bottom, MINUS at segment n-1 top (n odd).
    let heads = [
        ("PLUS", xs[0] + w / 2, y0 - head_h / 2, -1i64),
        ("MINUS", xs[n as usize - 1] + w / 2, y1 + head_h / 2, 1i64),
    ];
    for (name, cx, cy, dir) in heads {
        b.centered(rc.poly, cx, cy, head_w, head_h);
        let nc = ((head_w - 2 * rc.poly_enc + rc.cont_s) / (rc.cont_w + rc.cont_s)).max(1);
        let tot = nc * rc.cont_w + (nc - 1) * rc.cont_s;
        let c0 = cx - tot / 2;
        for k in 0..nc {
            let x = c0 + k * (rc.cont_w + rc.cont_s);
            b.rect(
                rc.cont,
                [x, cy - rc.cont_w / 2, x + rc.cont_w, cy + rc.cont_w / 2],
            );
        }
        // Strap from the head to the nearest track outward, then strap cut + bus bar.
        let ty = if dir < 0 {
            rc.track_down(cy)
        } else {
            rc.track_up(cy)
        };
        let sw = rc.strap_width().max(rc.up2(tot + 2 * rc.strap_enc_cont.0));
        let cut_half = rc.scut_w / 2 + rc.strap_enc_scut.1;
        let ch = rc.cont_w / 2 + rc.strap_enc_cont.1;
        let (sy0, sy1) = ((ty - cut_half).min(cy - ch), (ty + cut_half).max(cy + ch));
        let mut sy = [sy0, sy1];
        let need = rc.len_for_area(sw, rc.strap_area);
        if sy[1] - sy[0] < need {
            if dir < 0 {
                sy[0] = sy[1] - need;
            } else {
                sy[1] = sy[0] + need;
            }
        }
        b.rect(rc.strap, [cx - sw / 2, sy[0], cx - sw / 2 + sw, sy[1]]);
        b.centered(rc.scut, cx, ty, rc.scut_w, rc.scut_w);
        let bx0 = rc.track_down(cx - sw / 2) - rc.bus_w / 2;
        let bx1 = rc.track_up(cx + sw / 2) + rc.bus_w / 2;
        let bar = [bx0, ty - rc.bus_w / 2, bx1, ty - rc.bus_w / 2 + rc.bus_w];
        b.rect(rc.bus, bar);
        b.terminal(name, rc.bus, bar);
    }
    let mut norm = BTreeMap::new();
    norm.insert("w".into(), um_str(w));
    norm.insert("l".into(), um_str(seg_l * n));
    norm.insert("segments".into(), n.to_string());
    norm.insert("seg_l".into(), um_str(seg_l));
    norm.insert("model".into(), model.into());
    norm.insert(
        "r".into(),
        format!("{:.3}", sheet * (seg_l * n) as f64 / w as f64),
    );
    b.finish(rc.pdk, kind, norm)
}

/// MIM capacitor: `c` (fF) for a square plate, or `w` / `l` (um). The top plate contacts its
/// top metal through cuts; on PDKs whose top-plate cut also lands on the bottom metal
/// (SKY130 via3, GF180 Via4) the cut sits on a plate tab over an isolated bottom-metal island
/// so the plates stay separate nets. Terminals: `PLUS` (top plate) and `MINUS` (bottom plate);
/// on IHP both escape through via stacks to bus-metal pads on routing tracks.
///
/// # Errors
/// Bad parameters.
pub fn mim(
    rc: &Recipe,
    kind: &str,
    model: &str,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    let p = P::new(kind, params);
    let st = &rc.t.stack;
    let (ti, bi, _, density) = st
        .devices
        .mim_cap
        .clone()
        .ok_or_else(|| gen_err(kind, "PDK has no MIM"))?;
    let g = |i: usize| {
        st.conductors[i]
            .gds_drawing
            .first()
            .map(|p| (p.layer.max(0) as u16, p.datatype.max(0) as u16))
            .unwrap_or((0, 0))
    };
    let (plate, botm) = (g(ti), g(bi));
    let via = st
        .vias
        .iter()
        .find(|v| v.lower_layers.contains(&ti))
        .ok_or_else(|| gen_err(kind, "no top-plate cut"))?;
    let cut: Gds = via
        .gds_cut
        .first()
        .map(|p| (p.layer.max(0) as u16, p.datatype.max(0) as u16))
        .unwrap_or((0, 0));
    let topm = g(via.upper_layer);
    let shares_bottom = via.lower_layers.contains(&bi);
    let bot_name =
        rc.t.deck
            .name_of(botm)
            .map(str::to_owned)
            .unwrap_or_default();
    let top_name =
        rc.t.deck
            .name_of(topm)
            .map(str::to_owned)
            .unwrap_or_default();
    let cut_name = rc.t.deck.name_of(cut).map(str::to_owned);
    let (w, l) = match (p.len_nm(&["w"])?, p.len_nm(&["l"])?, p.cap_ff(&["c"])?) {
        (Some(w), Some(l), _) => (w, l),
        (Some(w), None, _) | (None, Some(w), _) => (w, w),
        (None, None, Some(c)) => {
            // density aF/um^2 -> area um^2 = c fF * 1000 / density
            let area_um2 = c * 1000.0 / density;
            let side = (area_um2.sqrt() * 1000.0).round() as i64;
            (side, side)
        }
        _ => return Err(gen_err(kind, "need c or w/l")),
    };
    let (w, l) = (rc.up2(w.max(1000)), rc.up2(l.max(1000)));
    let topw = rc.t.metal(&top_name).map_or(0, |m| m.width);
    let bot_space =
        rc.t.metal(&bot_name)
            .map_or(0, |m| {
                m.wide.iter().map(|w| w.2).max().unwrap_or(0).max(m.space)
            })
            .max(300);
    // Cut geometry: deck values when the cut is a deck layer, else IHP Vmim-like defaults.
    let (cs, csp) = match &cut_name {
        Some(n) => (rc.t.width(n).max(1), rc.t.space(n).max(1)),
        None => (420, 420),
    };
    let enc_bot = cut_name.as_ref().map_or(0, |n| {
        rc.t.enc(&bot_name, n).0.max(rc.t.enc(&bot_name, n).1)
    });
    let enc_top = cut_name.as_ref().map_or(0, |n| {
        rc.t.enc(&top_name, n).0.max(rc.t.enc(&top_name, n).1)
    });
    let mut b = Builder::new();
    let body = [0, 0, w, l];
    b.rect(plate, body);
    let benc = 600;
    let mut bottom = [-benc, -benc, w + benc, l + benc];
    let cy = rc.track_down(l / 2);
    let mut plus_pad: R;
    if shares_bottom {
        // The bottom plate stops at the plate's right edge so the tab never overlaps it.
        bottom[2] = w;
        // Plate tab to the right over an isolated bottom-metal island.
        let isl = rc.up2(
            (cs + 2 * enc_bot)
                .max(cs + 2 * enc_top)
                .max(rc.t.metal(&bot_name).map_or(0, |m| m.width))
                .max({
                    let a = rc.t.metal(&bot_name).map_or(0, |m| m.area);
                    let mut s = 0;
                    while s * s < a {
                        s += rc.grid;
                    }
                    s
                }),
        );
        let ix0 = bottom[2] + bot_space;
        let icx = ix0 + isl / 2;
        let island = [ix0, cy - isl / 2, ix0 + isl, cy - isl / 2 + isl];
        b.rect(botm, island);
        let tab_h = rc.up2(cs + 2 * 200);
        b.rect(
            plate,
            [w, cy - tab_h / 2, island[2], cy - tab_h / 2 + tab_h],
        );
        b.centered(cut, icx, cy, cs, cs);
        let tp = rc.up2((cs + 2 * enc_top).max(topw).max({
            let a = rc.t.metal(&top_name).map_or(0, |m| m.area);
            let mut s = 0;
            while s * s < a {
                s += rc.grid;
            }
            s
        }));
        plus_pad = [
            icx - tp / 2,
            cy - tp / 2,
            icx - tp / 2 + tp,
            cy - tp / 2 + tp,
        ];
        b.rect(topm, plus_pad);
    } else {
        // Cut array directly on the plate (IHP Vmim to TopMetal1).
        let enc = 360.min((w - cs) / 2).min((l - cs) / 2).max(0);
        let nx = ((w - 2 * enc + csp) / (cs + csp)).max(1);
        let ny = ((l - 2 * enc + csp) / (cs + csp)).max(1);
        let tx = nx * cs + (nx - 1) * csp;
        let ty = ny * cs + (ny - 1) * csp;
        let (ox, oy) = (rc.down((w - tx) / 2), rc.down((l - ty) / 2));
        for i in 0..nx {
            for j in 0..ny {
                let x = ox + i * (cs + csp);
                let y = oy + j * (cs + csp);
                b.rect(cut, [x, y, x + cs, y + cs]);
            }
        }
        let tw = topw.max(w);
        let th = topw.max(l);
        plus_pad = [
            (w - tw) / 2,
            (l - th) / 2,
            (w - tw) / 2 + tw,
            (l - th) / 2 + th,
        ];
        b.rect(topm, plus_pad);
    }
    // IHP: escape both plates to bus-metal pads on routing tracks.
    if !shares_bottom {
        let tv =
            rc.t.cut_between(&bot_name, &top_name)
                .ok_or_else(|| gen_err(kind, "no top via"))?
                .clone();
        let (tv_enc_bot, tv_enc_top) = (
            tv.enc_below.first().map_or(0, |e| e.0.max(e.1)),
            tv.enc_above.0.max(tv.enc_above.1),
        );
        let isl = rc.up2(tv.size + 2 * tv_enc_bot).max(rc.up2(620));
        let wide_space =
            rc.t.metal(&bot_name)
                .map_or(0, |m| m.wide.iter().map(|w| w.2).min().unwrap_or(m.space))
                .max(bot_space)
                .max(600);
        let xr = rc.track_up(bottom[2] + wide_space + isl / 2);
        let island = [xr - isl / 2, cy - isl / 2, xr + isl / 2, cy + isl / 2];
        b.rect(botm, island);
        b.centered(tv.gds, xr, cy, tv.size, tv.size);
        let land = rc.up2(tv.size + 2 * tv_enc_top).max(topw);
        let tm = [
            plus_pad[0],
            cy - land / 2,
            xr + land / 2,
            cy - land / 2 + land,
        ];
        b.rect(topm, tm);
        plus_pad = [xr - land / 2, cy - land / 2, xr + land / 2, cy + land / 2];
        let _ = plus_pad;
        let bus = rc.bus_name.clone();
        let pads = stack_at(rc, &mut b, xr, cy, &bus, &bot_name, 1, 1)?;
        let plus_bus = pads.first().map(|p| p.1).unwrap_or([0; 4]);
        // Bottom plate escape on the left margin.
        let xl = rc.track_down(-benc + 1) - rc.pitch;
        bottom[0] = bottom[0].min(xl - isl / 2);
        let pads = stack_at(rc, &mut b, xl, cy, &bus, &bot_name, 1, 1)?;
        let minus_bus = pads.first().map(|p| p.1).unwrap_or([0; 4]);
        b.rect(botm, bottom);
        b.terminal("PLUS", rc.bus, plus_bus);
        b.terminal("MINUS", rc.bus, minus_bus);
    } else {
        b.rect(botm, bottom);
        b.terminal("PLUS", topm, plus_pad);
        b.terminal("MINUS", botm, bottom);
    }
    let mut norm = BTreeMap::new();
    norm.insert("w".into(), um_str(w));
    norm.insert("l".into(), um_str(l));
    norm.insert(
        "c".into(),
        format!(
            "{:.4}",
            density * (w as f64 / 1000.0) * (l as f64 / 1000.0) / 1000.0
        ),
    );
    norm.insert("model".into(), model.into());
    b.finish(rc.pdk, kind, norm)
}

/// Calibrated lateral coupling density of a minimum-pitch finger pair (fF per um of overlap
/// per metal layer), measured with `rustrcx extract-gds --mode rcc` on reference combs.
#[must_use]
pub fn mom_ff_per_um(pdk: &str) -> f64 {
    match pdk {
        "ihp-sg13g2" => 0.24,
        "sky130A" => 0.12,
        _ => 0.124,
    }
}

/// MOM comb capacitor on stacked metals: `layers` (comma list, default bus metal + next),
/// `l` finger length (um, default 5), `nf` finger count or `c` (fF) target. Terminals `PLUS`
/// (top bus bar) and `MINUS` (bottom bus bar) on the bus metal, on routing tracks.
///
/// # Errors
/// Bad parameters.
pub fn mom(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "cap_mom";
    let p = P::new(kind, params);
    let bi =
        rc.t.metal_index(&rc.bus_name)
            .ok_or_else(|| gen_err(kind, "bus metal"))?;
    let default_layers = format!(
        "{},{}",
        rc.bus_name,
        rc.t.metals.get(bi + 1).map_or("", |m| m.name.as_str())
    );
    let layers: Vec<String> = p
        .str_or("layers", &default_layers)
        .split(',')
        .filter_map(|s| crate::via::metal_name(rc, s.trim()))
        .collect();
    if layers.is_empty() {
        return Err(gen_err(kind, "no valid layers"));
    }
    let fl = rc.up2(p.len_nm(&["l"])?.unwrap_or(5000).max(1000));
    let fw = layers
        .iter()
        .filter_map(|n| rc.t.metal(n).map(|m| m.width))
        .max()
        .unwrap_or(200);
    let fs = layers
        .iter()
        .filter_map(|n| rc.t.metal(n).map(|m| m.space))
        .max()
        .unwrap_or(210);
    let fw = rc.up2(fw);
    let nf = match (p.raw("nf"), p.cap_ff(&["c"])?) {
        (Some(_), _) => p.int(&["nf"], 2, 2, 2000)?,
        (None, Some(c)) => {
            let per_pair = mom_ff_per_um(rc.pdk) * fl as f64 / 1000.0 * layers.len() as f64;
            ((c / per_pair).ceil() as i64 + 1).max(2)
        }
        (None, None) => 8,
    };
    let fpitch = fw + fs;
    let bar_h = rc.bus_w;
    // Bus bars on tracks: MINUS at y=0, PLUS at y = track above the finger tops.
    let gap = fs.max(rc.bus_s);
    let f_y0 = bar_h / 2;
    let f_top = rc.track_up(f_y0 + fl + gap + bar_h / 2);
    let width = nf * fpitch - fs;
    let bx1 = rc.track_up(width) + rc.bus_w / 2;
    let bx0 = -rc.bus_w / 2;
    let mut b = Builder::new();
    for (li, name) in layers.iter().enumerate() {
        let gds = rc.gds(name);
        b.rect(gds, [bx0, -bar_h / 2, bx1, bar_h / 2]);
        b.rect(gds, [bx0, f_top - bar_h / 2, bx1, f_top + bar_h / 2]);
        for k in 0..nf {
            let x = k * fpitch;
            if k % 2 == 0 {
                // MINUS finger rising from the bottom bar.
                b.rect(gds, [x, bar_h / 2, x + fw, f_top - bar_h / 2 - gap]);
            } else {
                b.rect(gds, [x, bar_h / 2 + gap, x + fw, f_top - bar_h / 2]);
            }
        }
        // Tie layers on the bars.
        if li + 1 < layers.len() {
            let above = &layers[li + 1];
            if let Some(cut) = rc.t.cut_between(name, above) {
                let cpitch = 2 * (cut.size + cut.space);
                let enc = cut
                    .enc_below
                    .first()
                    .map_or(0, |e| e.1)
                    .max(cut.enc_above.1);
                let mut x = bx0 + enc + cut.size / 2 + rc.grid * 10;
                while x + cut.size / 2 + enc <= bx1 {
                    b.centered(cut.gds, x, 0, cut.size, cut.size);
                    b.centered(cut.gds, x, f_top, cut.size, cut.size);
                    x += cpitch;
                }
            } else {
                return Err(gen_err(
                    kind,
                    format!("{name} and {above} are not adjacent"),
                ));
            }
        }
    }
    b.terminal("MINUS", rc.bus, [bx0, -bar_h / 2, bx1, bar_h / 2]);
    b.terminal(
        "PLUS",
        rc.bus,
        [bx0, f_top - bar_h / 2, bx1, f_top + bar_h / 2],
    );
    let mut norm = BTreeMap::new();
    norm.insert("layers".into(), layers.join(","));
    norm.insert("l".into(), um_str(fl));
    norm.insert("nf".into(), nf.to_string());
    norm.insert(
        "c_est".into(),
        format!(
            "{:.3}",
            mom_ff_per_um(rc.pdk) * fl as f64 / 1000.0 * layers.len() as f64 * (nf - 1) as f64
        ),
    );
    b.finish(rc.pdk, kind, norm)
}
