// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Via stacks (single or arrayed cuts through any metal range, min-area pads on every level)
//! and tap guard rings.

use std::collections::BTreeMap;

use rustlayout_edit::{EditResult, GeneratedCell};

use crate::builder::{Builder, R, gen_err};
use crate::params::P;
use crate::recipe::Recipe;

/// Resolves a metal alias (`m2`, `Metal2`, `met2`, `li1`, `tm1`) to the deck name.
#[must_use]
pub fn metal_name(rc: &Recipe, s: &str) -> Option<String> {
    let l = s.to_ascii_lowercase();
    if rc.t.metal(&l).is_some() {
        return Some(l);
    }
    let digits: String = l.chars().filter(char::is_ascii_digit).collect();
    let cand = if l.starts_with("topmetal") || l.starts_with("tm") {
        format!("tm{digits}")
    } else if l.starts_with("metal") || l.starts_with("met") || l.starts_with('m') {
        format!("m{digits}")
    } else {
        l
    };
    rc.t.metal(&cand).map(|m| m.name.clone())
}

/// Square pad side for metal `name` carrying cuts of `extent` with the given enclosures.
fn pad_side(rc: &Recipe, name: &str, extent: i64, enc: i64) -> i64 {
    let m = rc.t.metal(name);
    let w = m.map_or(0, |m| m.width);
    let area = m.map_or(0, |m| m.area);
    let mut side = (extent + 2 * enc).max(w).max(rc.bus_w);
    while side * side < area {
        side += rc.grid;
    }
    rc.up2(side)
}

/// Draws a via stack centred at `(x, y)` from metal `bot` to metal `top` (deck names) with a
/// `rows x cols` cut array per level; returns the pad rectangle of every level, bottom-up.
///
/// # Errors
/// Unknown metals or no cut between two levels.
pub fn stack_at(
    rc: &Recipe,
    b: &mut Builder,
    x: i64,
    y: i64,
    bot: &str,
    top: &str,
    rows: i64,
    cols: i64,
) -> EditResult<Vec<(String, R)>> {
    let lo =
        rc.t.metal_index(bot)
            .ok_or_else(|| gen_err("via_stack", format!("unknown metal '{bot}'")))?;
    let hi =
        rc.t.metal_index(top)
            .ok_or_else(|| gen_err("via_stack", format!("unknown metal '{top}'")))?;
    if hi <= lo {
        return Err(gen_err("via_stack", "top metal must be above bottom metal"));
    }
    // Per-level cut and its enclosure needs.
    let mut cuts = Vec::new();
    for i in lo..hi {
        let (a, c) = (&rc.t.metals[i].name, &rc.t.metals[i + 1].name);
        let cut =
            rc.t.cut_between(a, c)
                .ok_or_else(|| gen_err("via_stack", format!("no cut between {a} and {c}")))?;
        cuts.push(cut.clone());
    }
    let mut pads = Vec::new();
    for i in lo..=hi {
        let name = rc.t.metals[i].name.clone();
        let mut side = 0;
        if i > lo {
            let c = &cuts[i - lo - 1];
            let ext = cols.max(rows) * c.size + (cols.max(rows) - 1) * c.space;
            side = side.max(pad_side(rc, &name, ext, c.enc_above.0.max(c.enc_above.1)));
        }
        if i < hi {
            let c = &cuts[i - lo];
            let ext = cols.max(rows) * c.size + (cols.max(rows) - 1) * c.space;
            let e = c.enc_below.first().map_or(0, |e| e.0.max(e.1));
            side = side.max(pad_side(rc, &name, ext, e));
        }
        let gds = rc.t.metals[i].gds;
        let r = [x - side / 2, y - side / 2, x + side / 2, y + side / 2];
        b.rect(gds, r);
        pads.push((name, r));
    }
    for c in &cuts {
        let pitch = c.size + c.space;
        let ox = x - (cols * c.size + (cols - 1) * c.space) / 2;
        let oy = y - (rows * c.size + (rows - 1) * c.space) / 2;
        for r in 0..rows {
            for k in 0..cols {
                let x0 = ox + k * pitch;
                let y0 = oy + r * pitch;
                b.rect(c.gds, [x0, y0, x0 + c.size, y0 + c.size]);
            }
        }
    }
    Ok(pads)
}

/// `via_stack` PCell: params `bottom`, `top` (metal names), `rows`, `cols`. Terminals are
/// named after each metal level (`m2`, `m3`, ...).
///
/// # Errors
/// Unknown metals.
pub fn via_stack(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "via_stack";
    let p = P::new(kind, params);
    let bot = metal_name(rc, p.str_or("bottom", &rc.bus_name))
        .ok_or_else(|| gen_err(kind, "unknown bottom metal"))?;
    let top_default =
        rc.t.metal_index(&bot)
            .and_then(|i| rc.t.metals.get(i + 1))
            .map_or_else(|| bot.clone(), |m| m.name.clone());
    let top = metal_name(rc, p.str_or("top", &top_default))
        .ok_or_else(|| gen_err(kind, "unknown top metal"))?;
    let rows = p.int(&["rows"], 1, 1, 16)?;
    let cols = p.int(&["cols"], 1, 1, 16)?;
    let mut b = Builder::new();
    let pads = stack_at(rc, &mut b, 0, 0, &bot, &top, rows, cols)?;
    for (name, r) in &pads {
        let gds = rc.gds(name);
        b.terminal(name, gds, *r);
    }
    let mut norm = BTreeMap::new();
    norm.insert("bottom".into(), bot);
    norm.insert("top".into(), top);
    norm.insert("rows".into(), rows.to_string());
    norm.insert("cols".into(), cols.to_string());
    b.finish(rc.pdk, kind, norm)
}

/// `guard_ring` PCell: a contacted tap ring (`tap` = `ptap` / `ntap`) around the box
/// `[0, 0, inner_w, inner_h]` (nm) with its strap ring and a Metal2-class terminal `B`
/// below the ring tall enough to contain a routing track wherever the ring lands.
///
/// # Errors
/// Bad sizes or tap type.
pub fn guard_ring(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "guard_ring";
    let p = P::new(kind, params);
    let tap = p.str_or("tap", "ptap").to_ascii_lowercase();
    let ntap = match tap.as_str() {
        "ptap" | "p" | "psub" => false,
        "ntap" | "n" | "nwell" => true,
        other => {
            return Err(gen_err(
                kind,
                format!("tap must be ptap or ntap, not '{other}'"),
            ));
        }
    };
    let iw = rc.up(p.int(&["inner_w"], 0, 1, 100_000_000)?);
    let ih = rc.up(p.int(&["inner_h"], 0, 1, 100_000_000)?);
    if iw <= 0 || ih <= 0 {
        return Err(gen_err(kind, "inner_w / inner_h must be positive"));
    }
    let tw = rc.up2((rc.cont_w + 2 * rc.act_enc).max(rc.act_w));
    let mut b = Builder::new();
    // Outer ring box.
    let o = [-tw, -tw, iw + tw, ih + tw];
    let sides: [R; 4] = [
        [o[0], o[1], o[2], 0],  // bottom
        [o[0], ih, o[2], o[3]], // top
        [o[0], 0, 0, ih],       // left
        [iw, 0, o[2], ih],      // right
    ];
    for s in &sides {
        b.rect(rc.tap, *s);
    }
    // Contacts along every side (centre line of the ring), corners included on bottom/top.
    let pitch = rc.cont_w + rc.cont_s;
    let place = |b: &mut Builder, a0: i64, a1: i64, fixed: i64, horizontal: bool| {
        let span = a1 - a0 - 2 * rc.act_enc;
        let n = (span + rc.cont_s) / pitch;
        if n <= 0 {
            return;
        }
        let total = n * rc.cont_w + (n - 1) * rc.cont_s;
        let s0 = a0 + rc.act_enc + rc.down((span - total) / 2);
        for k in 0..n {
            let c0 = s0 + k * pitch;
            let r = if horizontal {
                [
                    c0,
                    fixed - rc.cont_w / 2,
                    c0 + rc.cont_w,
                    fixed + rc.cont_w / 2,
                ]
            } else {
                [
                    fixed - rc.cont_w / 2,
                    c0,
                    fixed + rc.cont_w / 2,
                    c0 + rc.cont_w,
                ]
            };
            b.rect(rc.cont, r);
        }
    };
    let mid = tw / 2;
    place(&mut b, o[0], o[2], -mid, true);
    place(&mut b, o[0], o[2], ih + mid, true);
    place(&mut b, rc.cont_s, ih - rc.cont_s, -mid, false);
    place(&mut b, rc.cont_s, ih - rc.cont_s, iw + mid, false);
    // Strap ring over the contacts.
    let sw = rc.up2(
        (rc.cont_w + 2 * rc.strap_enc_cont.0)
            .max(rc.strap_w)
            .max(rc.scut_w + 2 * rc.strap_enc_scut.0),
    );
    let so = [
        -mid - sw / 2,
        -mid - sw / 2,
        iw + mid + sw / 2,
        ih + mid + sw / 2,
    ];
    let si = [so[0] + sw, so[1] + sw, so[2] - sw, so[3] - sw];
    b.rect(rc.strap, [so[0], so[1], so[2], si[1]]);
    b.rect(rc.strap, [so[0], si[3], so[2], so[3]]);
    b.rect(rc.strap, [so[0], si[1], si[0], si[3]]);
    b.rect(rc.strap, [si[2], si[1], so[2], si[3]]);
    // Implant / well.
    let grow = |r: R, d: i64| [r[0] - d, r[1] - d, r[2] + d, r[3] + d];
    let imp = if ntap { rc.nimp } else { Some(rc.pimp) };
    if let Some(i) = imp {
        let og = grow(o, rc.imp_enc);
        let ig = [rc.imp_enc, rc.imp_enc, iw - rc.imp_enc, ih - rc.imp_enc];
        if ig[0] < ig[2] && ig[1] < ig[3] {
            b.rect(i, [og[0], og[1], og[2], ig[1]]);
            b.rect(i, [og[0], ig[3], og[2], og[3]]);
            b.rect(i, [og[0], ig[1], ig[0], ig[3]]);
            b.rect(i, [ig[2], ig[1], og[2], ig[3]]);
        } else {
            b.rect(i, og);
        }
    }
    if ntap {
        b.rect(rc.nwell, grow(o, rc.nwell_enc));
    }
    // Terminal bar on the bus metal below the ring, tied by strap cuts along the bottom side.
    let tb = [o[0], o[1] - rc.pitch - rc.bus_w, o[2], -mid + rc.bus_w / 2];
    let cut_margin = rc.scut_w / 2 + rc.strap_enc_scut.1;
    let mut x = so[0] + cut_margin + rc.scut_w;
    let cpitch = rc.scut_w + rc.scut_s.max(rc.cont_s);
    while x + cut_margin <= so[2] {
        b.centered(rc.scut, x, -mid, rc.scut_w, rc.scut_w);
        x += cpitch * 2;
    }
    b.rect(rc.bus, tb);
    b.terminal("B", rc.bus, tb);
    let mut norm = BTreeMap::new();
    norm.insert("tap".into(), if ntap { "ntap" } else { "ptap" }.into());
    norm.insert("inner_w".into(), iw.to_string());
    norm.insert("inner_h".into(), ih.to_string());
    b.finish(rc.pdk, kind, norm)
}
