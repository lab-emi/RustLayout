// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! IHP SG13G2 SiGe HBT `npn13G2` (clean-room abstraction targeting the RustRCX heterojunction
//! recognizer): `TRANS` body marker, `EmWind` emitter windows over the emitter-active mask,
//! the base (`nSD-block` class) region contacted on its left, and a contacted collector
//! diffusion strip on its right. Terminals `C`, `B`, `E` sit on Metal1.

use std::collections::BTreeMap;

use rustlayout_edit::{EditResult, GeneratedCell};

use crate::builder::{Builder, gen_err};
use crate::params::{P, um_str};
use crate::recipe::Recipe;

const TRANS: (u16, u16) = (26, 0);
const EMWIND: (u16, u16) = (33, 0);
const EM_ACTIVE: (u16, u16) = (1, 20);
const BASE: (u16, u16) = (7, 21);

/// `npn13G2`: `le` emitter length (um, default 0.9), `we` emitter width (um, fixed 0.07 by
/// the technology), `nx` parallel emitters (default 1).
///
/// # Errors
/// Bad parameters.
pub fn npn13g2(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "npn13G2";
    let p = P::new(kind, params);
    let le = rc.up2(p.len_nm(&["le"])?.unwrap_or(900));
    let we = rc.up2(p.len_nm(&["we"])?.unwrap_or(70));
    let nx = p.int(&["nx"], 1, 1, 8)?;
    if !(300..=10_000).contains(&le) {
        return Err(gen_err(kind, "le must be within 0.3..10 um"));
    }
    let m1 = rc.strap;
    let sw = rc.strap_width();
    let ss = rc.strap_s;
    let half_l = le / 2;
    let strip_h = rc.up2((le + 2 * rc.strap_enc_cont.1).max(rc.len_for_area(sw, rc.strap_area)));
    let mut b = Builder::new();
    // Emitters at x = k * pitch, each with its own Metal1 strip.
    let e_pitch = sw + ss + sw + ss; // E strip, gap, shared-B? keep B only on the left
    let ex: Vec<i64> = (0..nx).map(|k| k * e_pitch).collect();
    for &x in &ex {
        b.rect(EMWIND, [x - we / 2, -half_l, x - we / 2 + we, half_l]);
        b.rect(EM_ACTIVE, [x - we / 2, -half_l, x - we / 2 + we, half_l]);
    }
    let e_x0 = ex[0] - sw / 2;
    let e_x1 = ex[ex.len() - 1] - sw / 2 + sw;
    b.rect(m1, [e_x0, -strip_h / 2, e_x1, strip_h / 2]);
    b.terminal("E", m1, [e_x0, -strip_h / 2, e_x1, strip_h / 2]);
    // Base contacts left of the emitters.
    let bcx = e_x0 - ss - sw / 2;
    let nc = ((le + rc.cont_s) / (rc.cont_w + rc.cont_s)).max(1);
    let tot = nc * rc.cont_w + (nc - 1) * rc.cont_s;
    for k in 0..nc {
        let y = -tot / 2 + k * (rc.cont_w + rc.cont_s);
        b.rect(
            rc.cont,
            [bcx - rc.cont_w / 2, y, bcx + rc.cont_w / 2, y + rc.cont_w],
        );
    }
    let bstrip = [bcx - sw / 2, -strip_h / 2, bcx - sw / 2 + sw, strip_h / 2];
    b.rect(m1, bstrip);
    b.terminal("B", m1, bstrip);
    let base = [bstrip[0] - 100, -half_l - 300, e_x1 + 300, half_l + 300];
    b.rect(BASE, base);
    // Collector diffusion right of the base region.
    let cw = rc.up2(rc.cont_w + 2 * rc.act_enc);
    let cx0 = base[2] + 300;
    let ch = rc.up2((le + 2 * rc.act_enc).max(rc.len_for_area(cw, rc.act_area)));
    let coll = [cx0, -ch / 2, cx0 + cw, ch / 2];
    b.rect(rc.active, coll);
    let ccx = cx0 + cw / 2;
    let ncc = ((ch - 2 * rc.act_enc + rc.cont_s) / (rc.cont_w + rc.cont_s)).max(1);
    let ctot = ncc * rc.cont_w + (ncc - 1) * rc.cont_s;
    for k in 0..ncc {
        let y = -ctot / 2 + k * (rc.cont_w + rc.cont_s);
        b.rect(
            rc.cont,
            [ccx - rc.cont_w / 2, y, ccx + rc.cont_w / 2, y + rc.cont_w],
        );
    }
    let cstrip_h = strip_h.max(ctot + 2 * rc.strap_enc_cont.1);
    let cstrip = [ccx - sw / 2, -cstrip_h / 2, ccx - sw / 2 + sw, cstrip_h / 2];
    b.rect(m1, cstrip);
    b.terminal("C", m1, cstrip);
    let body = [
        base[0] - 300,
        base[1].min(coll[1]) - 300,
        coll[2] + 300,
        base[3].max(coll[3]) + 300,
    ];
    b.rect(TRANS, body);
    let mut norm = BTreeMap::new();
    norm.insert("le".into(), um_str(le));
    norm.insert("we".into(), um_str(we));
    norm.insert("nx".into(), nx.to_string());
    norm.insert("model".into(), "npn13G2".into());
    b.finish(rc.pdk, kind, norm)
}
