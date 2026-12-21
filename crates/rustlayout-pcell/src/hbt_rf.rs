// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RF power SiGe HBT arrays on IHP SG13G2 (clean-room; multi-finger / multi-cell power-HBT
//! construction after Razavi, *RF Microelectronics*, and the public IHP SG13G2 layer rules).
//!
//! Kinds: `npn13G2` (when any RF option is given; otherwise the legacy [`crate::hbt`] cell is
//! produced unchanged), `npn13G2l` and `npn13G2v`.
//!
//! - **Fingers** follow `topology`: `cbe` (`C B E B E ...`) or the interdigitated `cbebc`
//!   (`C B E B C B E B C ...`, base contacts on both sides of every emitter).
//! - **Thermal tiling**: `m` unit cells (each its own `TRANS` body, emitters `nx`) on a
//!   `rows x (m / rows)` grid at `pitch_x` / `pitch_y`.
//! - **Fishbone feed**: emitter fingers drop south onto an emitter spine, collector fingers
//!   rise north onto a collector spine; spines are via-stacked from Metal1 to `top_metal`
//!   and stepped-tapered (`taper`) toward their feed ends (emitter west, collector east).
//!   The base bus (Metal2, or Metal3 when `top_metal` is Metal2) runs through every row and
//!   is reachable from both ends (dual-ended; joined by west and east trunks when `rows > 1`).
//! - **Ballast** (`ballast_r` ohm or `ballast_l`, width `ballast_w`): one `rsil` resistor per
//!   unit cell between the cell's emitter bar and the emitter spine.
//! - **`bn_ring`** (default `rf`): contacted substrate ring adding terminal `BN`.
//!
//! Recognition: the model text (`npn13G2` / `npn13G2L` / `npn13G2V`) sits on `TEXT` inside
//! every `TRANS` body; emitter windows are `EmWind` over the emitter-active mask with the
//! `nSD:block` base (`npn13G2`), or `EmWind` / `EmWiHV` over Activ with the `Activ:mask` base
//! (`npn13G2l` / `npn13G2v`), matching the RustRCX bipolar rules. Terminals `C`, `B`, `E`
//! (+ `BN`).

use std::collections::BTreeMap;

use rustlayout_edit::{EditResult, GeneratedCell, Geometry};
use rustlayout_tech::Gds;

use crate::builder::{Builder, R, gen_err};
use crate::params::{P, um_str};
use crate::recipe::Recipe;
use crate::rf::{
    Norm, ceil_to, floor_to, metal_space, ptap_ring, stack_land, via_land, via_stack_fill,
};
use crate::rf_passive::{ihp_only, len_or, metal_or, mgds};

const TRANS: Gds = (26, 0);
const EMWIND: Gds = (33, 0);
const EMWIHV: Gds = (156, 0);
const ACTIV_MASK: Gds = (1, 20);
const NSD_BLOCK: Gds = (7, 21);
const TEXT: Gds = (63, 0);

/// Base-region overhang past a base strip / an emitter strip, and base-to-collector gap
/// (as in the legacy cell).
const BASE_OVER_B: i64 = 100;
const BASE_OVER_E: i64 = 300;
const BASE_TO_C: i64 = 300;
const BODY_MARGIN: i64 = 300;

/// Parameter keys that select the RF generator for `npn13G2` (`m` counts only when `!= 1`).
pub const RF_KEYS: &[&str] = &[
    "interdigitated",
    "topology",
    "rows",
    "pitch_x",
    "pitch_y",
    "top_metal",
    "spine_w",
    "taper",
    "ballast_r",
    "ballast_l",
    "ballast_w",
    "bn_ring",
    "rf",
];

/// `true` when `params` request any RF option of the `npn13G2` family.
#[must_use]
pub fn wants_rf(params: &BTreeMap<String, String>) -> bool {
    params.iter().any(|(k, v)| match k.as_str() {
        "m" => v.trim() != "1",
        k => RF_KEYS.contains(&k),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flavor {
    G2,
    G2l,
    G2v,
}

impl Flavor {
    fn of(kind: &str) -> Option<Self> {
        match kind.to_ascii_lowercase().as_str() {
            "npn13g2" => Some(Self::G2),
            "npn13g2l" => Some(Self::G2l),
            "npn13g2v" => Some(Self::G2v),
            _ => None,
        }
    }

    const fn model(self) -> &'static str {
        match self {
            Self::G2 => "npn13G2",
            Self::G2l => "npn13G2l",
            Self::G2v => "npn13G2v",
        }
    }

    const fn text(self) -> &'static str {
        match self {
            Self::G2 => "npn13G2",
            Self::G2l => "npn13G2L",
            Self::G2v => "npn13G2V",
        }
    }

    /// `(min le, max le, default le, default we)` in nm.
    const fn dims(self) -> (i64, i64, i64, i64) {
        match self {
            Self::G2 => (300, 10_000, 900, 70),
            Self::G2l => (1000, 2500, 1000, 70),
            Self::G2v => (1000, 5000, 1000, 120),
        }
    }

    const fn window(self) -> Gds {
        match self {
            Self::G2v => EMWIHV,
            _ => EMWIND,
        }
    }

    const fn base(self) -> Gds {
        match self {
            Self::G2 => NSD_BLOCK,
            _ => ACTIV_MASK,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
    C,
    B,
    E,
}

fn columns(topology: &str, nx: i64) -> Option<Vec<Col>> {
    let t: String = topology
        .chars()
        .filter(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase();
    let mut v = vec![Col::C];
    match t.as_str() {
        "cbe" => {
            for _ in 0..nx {
                v.extend([Col::B, Col::E]);
            }
        }
        "cbebc" => {
            for _ in 0..nx {
                v.extend([Col::B, Col::E, Col::B, Col::C]);
            }
        }
        _ => return None,
    }
    Some(v)
}

/// Fixed per-tile geometry.
struct Tile {
    cols: Vec<Col>,
    /// Column centres relative to the tile's body left edge.
    xs: Vec<i64>,
    /// Body (TRANS) width / half height.
    body_w: i64,
    body_hh: i64,
    /// Half height of the tallest Metal1 strip.
    hy: i64,
}

struct Ctx<'a> {
    rc: &'a Recipe,
    fl: Flavor,
    le: i64,
    we: i64,
    sw: i64,
    ss: i64,
    cw: i64,
    ch: i64,
    strip_h: i64,
    cstrip_h: i64,
}

impl Ctx<'_> {
    /// Half-extent of a column's own features past its centre (base edge or collector Activ).
    fn ext(&self, c: Col) -> i64 {
        match c {
            Col::C => self.cw / 2,
            Col::B => self.sw / 2 + BASE_OVER_B,
            Col::E => self.sw / 2 + BASE_OVER_E,
        }
    }

    fn gap(&self, a: Col, b: Col) -> i64 {
        match (a, b) {
            (Col::C, x) | (x, Col::C) => self.rc.up2(self.ext(x) + BASE_TO_C + self.cw / 2),
            _ => self.sw + self.ss,
        }
    }

    fn tile(&self, cols: Vec<Col>) -> Tile {
        let mut xs = Vec::with_capacity(cols.len());
        let mut x = BODY_MARGIN + self.ext(cols[0]);
        for (i, &c) in cols.iter().enumerate() {
            if i > 0 {
                x += self.gap(cols[i - 1], c);
            }
            xs.push(x);
        }
        let last = cols.len() - 1;
        let body_w = xs[last] + self.ext(cols[last]) + BODY_MARGIN;
        let base_h = self.le + 2 * BASE_OVER_E;
        let body_hh = base_h.max(self.ch) / 2 + BODY_MARGIN;
        let hy = self.strip_h.max(self.cstrip_h) / 2;
        Tile {
            cols,
            xs,
            body_w,
            body_hh,
            hy,
        }
    }

    /// Contacts centred on `(x, 0)` along y within `span`.
    fn cont_column(&self, b: &mut Builder, x: i64, span: i64) -> i64 {
        let rc = self.rc;
        let n = ((span + rc.cont_s) / (rc.cont_w + rc.cont_s)).max(1);
        let tot = n * rc.cont_w + (n - 1) * rc.cont_s;
        for k in 0..n {
            let y = -tot / 2 + k * (rc.cont_w + rc.cont_s);
            b.rect(
                rc.cont,
                [x - rc.cont_w / 2, y, x + rc.cont_w / 2, y + rc.cont_w],
            );
        }
        tot
    }

    /// Draws one unit cell with its body's left edge at `ox` (row centre line at `oy`).
    /// Returns the emitter / base / collector column x positions (absolute).
    fn draw(
        &self,
        b: &mut Builder,
        t: &Tile,
        ox: i64,
        oy: i64,
        e_lo: i64,
        c_hi: i64,
    ) -> [Vec<i64>; 3] {
        let rc = self.rc;
        let (sw, le, we) = (self.sw, self.le, self.we);
        let m1 = rc.strap;
        let mut out = [Vec::new(), Vec::new(), Vec::new()];
        // Base regions: maximal runs of non-collector columns.
        let mut i = 0;
        while i < t.cols.len() {
            if t.cols[i] == Col::C {
                i += 1;
                continue;
            }
            let mut j = i;
            while j + 1 < t.cols.len() && t.cols[j + 1] != Col::C {
                j += 1;
            }
            let x0 = ox + t.xs[i] - self.ext(t.cols[i]);
            let x1 = ox + t.xs[j] + self.ext(t.cols[j]);
            let hb = le / 2 + BASE_OVER_E;
            b.rect(self.fl.base(), [x0, oy - hb, x1, oy + hb]);
            i = j + 1;
        }
        for (k, &c) in t.cols.iter().enumerate() {
            let x = ox + t.xs[k];
            match c {
                Col::E => {
                    let win = [x - we / 2, oy - le / 2, x - we / 2 + we, oy + le / 2];
                    b.rect(self.fl.window(), win);
                    if self.fl == Flavor::G2 {
                        b.rect(ACTIV_MASK, win);
                    } else {
                        let ea = ceil_to(rc.act_w.max(we), 2 * rc.grid);
                        let ah = rc.up2(le.max(rc.len_for_area(ea, rc.act_area)));
                        b.rect(
                            rc.active,
                            [x - ea / 2, oy - ah / 2, x + ea / 2, oy + ah / 2],
                        );
                    }
                    b.rect(m1, [x - sw / 2, e_lo, x + sw / 2, oy + self.strip_h / 2]);
                    out[0].push(x);
                }
                Col::B => {
                    let _ = self.cont_column_at(b, x, oy, le);
                    b.rect(
                        m1,
                        [
                            x - sw / 2,
                            oy - self.strip_h / 2,
                            x + sw / 2,
                            oy + self.strip_h / 2,
                        ],
                    );
                    out[1].push(x);
                }
                Col::C => {
                    let cw = self.cw;
                    b.rect(
                        rc.active,
                        [x - cw / 2, oy - self.ch / 2, x + cw / 2, oy + self.ch / 2],
                    );
                    let _ = self.cont_column_at(b, x, oy, self.ch - 2 * rc.act_enc);
                    b.rect(m1, [x - sw / 2, oy - self.cstrip_h / 2, x + sw / 2, c_hi]);
                    out[2].push(x);
                }
            }
        }
        let body = [ox, oy - t.body_hh, ox + t.body_w, oy + t.body_hh];
        b.rect(TRANS, body);
        b.text(
            TEXT,
            [ox + t.body_w / 2 / rc.grid * rc.grid, oy],
            self.fl.text(),
        );
        out
    }

    fn cont_column_at(&self, b: &mut Builder, x: i64, oy: i64, span: i64) -> i64 {
        if oy == 0 {
            return self.cont_column(b, x, span);
        }
        let mut tmp = Builder::new();
        let tot = self.cont_column(&mut tmp, x, span);
        for (l, r) in tmp.rects() {
            b.rect(*l, [r[0], r[1] + oy, r[2], r[3] + oy]);
        }
        tot
    }
}

/// Embedded ballast resistor: shapes (relative), bbox, and the MINUS / PLUS Metal1 straps.
struct Ballast {
    shapes: Vec<(Gds, R)>,
    bbox: R,
    minus: R,
    plus: R,
    meta: BTreeMap<String, String>,
}

fn ballast(rc: &Recipe, kind: &str, p: &P<'_>) -> EditResult<Option<Ballast>> {
    let (r, l) = (p.si(&["ballast_r"])?, p.raw("ballast_l"));
    if r.is_none() && l.is_none() {
        return Ok(None);
    }
    let mut rp = BTreeMap::new();
    rp.insert("w".to_owned(), p.str_or("ballast_w", "1").to_owned());
    match (l, r) {
        (Some(l), _) => {
            rp.insert("l".to_owned(), l.to_owned());
        }
        (None, Some(r)) => {
            if r <= 0.0 {
                return Err(gen_err(kind, "ballast_r must be > 0"));
            }
            rp.insert("r".to_owned(), format!("{r}"));
        }
        (None, None) => {}
    }
    let res = crate::passive::resistor(rc, "rsil", "rsil", &rp)
        .map_err(|e| gen_err(kind, format!("ballast: {e}")))?;
    let mut shapes = Vec::new();
    let mut bbox = [i64::MAX, i64::MAX, i64::MIN, i64::MIN];
    for s in &res.cell.shapes {
        if let Geometry::Rect { x0, y0, x1, y1 } = s.geom {
            let r = [x0, y0, x1, y1];
            bbox = [
                bbox[0].min(x0),
                bbox[1].min(y0),
                bbox[2].max(x1),
                bbox[3].max(y1),
            ];
            shapes.push(((s.layer, s.purpose), r));
        }
    }
    let straps: Vec<R> = shapes
        .iter()
        .filter(|(l, _)| *l == rc.strap)
        .map(|(_, r)| *r)
        .collect();
    let minus = straps
        .iter()
        .copied()
        .max_by_key(|r| (r[3], r[0]))
        .ok_or_else(|| gen_err(kind, "ballast resistor has no Metal1 strap"))?;
    let plus = straps
        .iter()
        .copied()
        .min_by_key(|r| (r[1], r[0]))
        .ok_or_else(|| gen_err(kind, "ballast resistor has no Metal1 strap"))?;
    let meta = res.cell.generator.map(|m| m.params).unwrap_or_default();
    Ok(Some(Ballast {
        shapes,
        bbox,
        minus,
        plus,
        meta,
    }))
}

/// Horizontal contacted P+ substrate stripe (Activ + pSD + Cont + Metal1) over `r`.
fn ptap_stripe(rc: &Recipe, b: &mut Builder, r: R) {
    b.rect(rc.tap, r);
    b.rect(rc.strap, r);
    let e = rc.imp_enc;
    b.rect(rc.pimp, [r[0] - e, r[1] - e, r[2] + e, r[3] + e]);
    let pitch = rc.cont_w + rc.cont_s;
    // Inset by one contact pitch so the end contacts clear the ring's own contacts.
    let inset = rc.act_enc + pitch;
    let span = r[2] - r[0] - 2 * inset;
    let n = (span + rc.cont_s) / pitch;
    if n <= 0 {
        return;
    }
    let total = n * rc.cont_w + (n - 1) * rc.cont_s;
    let x0 = r[0] + inset + floor_to((span - total) / 2, rc.grid);
    let yc = (r[1] + r[3]) / 2;
    for k in 0..n {
        let x = x0 + k * pitch;
        b.rect(
            rc.cont,
            [x, yc - rc.cont_w / 2, x + rc.cont_w, yc + rc.cont_w / 2],
        );
    }
}

/// Stepped (tapered) spine on every metal from Metal1 to `top`, with stacked cut arrays in the
/// constant-width band along `face` (the device-facing edge). `widths[k]` applies to
/// `segs[k]`; `south` spines grow downward from `face`, others upward.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spine(
    rc: &Recipe,
    b: &mut Builder,
    metals: &[(String, Gds)],
    segs: &[(i64, i64)],
    widths: &[i64],
    face: i64,
    south: bool,
    wmin: i64,
) -> EditResult<()> {
    // Steps shorter than a metal's minimum width would leave sub-minimum protrusions: fall
    // back to a uniform spine at the widest width then.
    let minw = metals
        .iter()
        .map(|(n, _)| rc.t.metal(n).map_or(0, |m| m.width))
        .max()
        .unwrap_or(0);
    let uniform = segs.iter().any(|&(a, z)| z - a < 2 * minw);
    let wtop = widths.iter().copied().max().unwrap_or(wmin);
    for (k, &(x0, x1)) in segs.iter().enumerate() {
        let w = if uniform { wtop } else { widths[k] };
        let r = if south {
            [x0, face - w, x1, face]
        } else {
            [x0, face, x1, face + w]
        };
        for (_, g) in metals {
            b.rect(*g, r);
        }
    }
    if metals.len() > 1 {
        let (x0, x1) = (segs[0].0, segs[segs.len() - 1].1);
        let band = if south {
            [x0, face - wmin, x1, face]
        } else {
            [x0, face, x1, face + wmin]
        };
        via_stack_fill(rc, b, &metals[0].0, &metals[metals.len() - 1].0, band)?;
    }
    Ok(())
}

/// RF HBT generator for `npn13G2` (RF options), `npn13G2l` and `npn13G2v`.
///
/// # Errors
/// Bad parameters or a non-IHP PDK.
#[allow(clippy::too_many_lines)]
pub fn npn_rf(
    rc: &Recipe,
    kind: &str,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    let fl = Flavor::of(kind).ok_or_else(|| gen_err(kind, "not an npn13G2-family kind"))?;
    let kind = fl.model();
    ihp_only(rc, kind)?;
    let p = P::new(kind, params);
    let g = rc.grid;
    let (le_lo, le_hi, le_def, we_def) = fl.dims();
    let le = rc.up2(len_or(&p, &["le"], le_def)?);
    if !(le_lo..=le_hi).contains(&le) {
        return Err(gen_err(
            kind,
            format!("le must be within {}..{} um", um_str(le_lo), um_str(le_hi)),
        ));
    }
    let we = rc.up2(len_or(&p, &["we"], we_def)?);
    if !(50..=500).contains(&we) {
        return Err(gen_err(kind, "we must be within 0.05..0.5 um"));
    }
    let nx = p.int(&["nx", "fingers"], 1, 1, 8)?;
    let m = p.int(&["m"], 1, 1, 16)?;
    let rows = p.int(&["rows"], 1, 1, 16)?;
    if m % rows != 0 {
        return Err(gen_err(
            kind,
            format!("m = {m} is not a multiple of rows = {rows}"),
        ));
    }
    let ncols = m / rows;
    let rf = p.flag("rf", false);
    let interdig = p.flag("interdigitated", rf);
    let topology = p.raw("topology").map_or_else(
        || {
            if interdig {
                "cbebc".to_owned()
            } else {
                "cbe".to_owned()
            }
        },
        |s| {
            s.chars()
                .filter(char::is_ascii_alphabetic)
                .collect::<String>()
                .to_ascii_lowercase()
        },
    );
    let cols = columns(&topology, nx)
        .ok_or_else(|| gen_err(kind, format!("topology '{topology}' must be cbe or cbebc")))?;
    let top = metal_or(rc, &p, kind, "top_metal", "m1")?;
    let lo = rc.t.metal_index(&rc.strap_name).unwrap_or(0);
    let hi =
        rc.t.metal_index(&top)
            .ok_or_else(|| gen_err(kind, format!("unknown top_metal '{top}'")))?;
    if hi < lo {
        return Err(gen_err(kind, "top_metal must be Metal1 or above"));
    }
    let metals: Vec<(String, Gds)> = (lo..=hi)
        .map(|i| (rc.t.metals[i].name.clone(), rc.t.metals[i].gds))
        .collect();
    let bn_ring = p.flag("bn_ring", rf);
    let bal = ballast(rc, kind, &p)?;

    let sw = rc.strap_width();
    let ss = rc.strap_s;
    let cw = rc.up2(rc.cont_w + 2 * rc.act_enc);
    let ch = rc.up2((le + 2 * rc.act_enc).max(rc.len_for_area(cw, rc.act_area)));
    let strip_h = rc.up2((le + 2 * rc.strap_enc_cont.1).max(rc.len_for_area(sw, rc.strap_area)));
    let ncc = ((ch - 2 * rc.act_enc + rc.cont_s) / (rc.cont_w + rc.cont_s)).max(1);
    let ctot = ncc * rc.cont_w + (ncc - 1) * rc.cont_s;
    let cstrip_h = strip_h.max(ctot + 2 * rc.strap_enc_cont.1);
    let cx = Ctx {
        rc,
        fl,
        le,
        we,
        sw,
        ss,
        cw,
        ch,
        strip_h,
        cstrip_h,
    };
    let tile = cx.tile(cols);

    // Spines.
    let land = stack_land(rc, &metals[0].0, &top);
    let wmin = ceil_to(len_or(&p, &["spine_w"], land.max(1000))?.max(land), 2 * g);
    let taper: f64 = p
        .si(&["taper"])?
        .unwrap_or(if ncols > 1 { 2.0 } else { 1.0 });
    if !(1.0..=8.0).contains(&taper) {
        return Err(gen_err(kind, "taper must be within 1..8"));
    }
    let wmax = if ncols > 1 {
        ceil_to((wmin as f64 * taper).round() as i64, 2 * g)
    } else {
        wmin
    };
    let sgap = metals
        .iter()
        .map(|(n, _)| metal_space(rc, n, wmax))
        .max()
        .unwrap_or(ss)
        .max(ss);
    let bl = if top == "m2" {
        "m3".to_owned()
    } else {
        "m2".to_owned()
    };
    let blg = mgds(rc, &bl);
    let bbw = ceil_to(
        rc.bus_w
            .max(via_land(rc, "m1", "m2"))
            .max(via_land(rc, "m2", &bl)),
        2 * g,
    );

    // Row structure (relative to the row centre line).
    let hy = tile.hy;
    let e_bar = ceil_to(2 * sw, 2 * g);
    let e_bar_top = -(hy + metal_space(rc, "m1", e_bar).max(ss));
    let (e_face, res_dy) = match &bal {
        Some(bl_) => {
            let gap_r = ceil_to(2 * ss + rc.bus_w, 2 * g);
            let res_top = e_bar_top - e_bar - gap_r;
            let dy = res_top - bl_.bbox[3];
            (dy + bl_.bbox[1] - sgap, dy)
        }
        // Spine via bands stay outside the TRANS body (KLayout clips Via1 against the
        // npn13G2L device region).
        None => (-(hy + sgap).max(tile.body_hh), 0),
    };
    let c_face = (hy + sgap).max(tile.body_hh);
    let row_lo = e_face - wmax;
    let row_hi = c_face + wmax;
    let row_h = row_hi - row_lo;
    let pitch_x_min = tile.body_w + ss.max(rc.act_s);
    let pitch_x = ceil_to(len_or(&p, &["pitch_x"], tile.body_w + 2000)?, 2 * g);
    if pitch_x < pitch_x_min {
        return Err(gen_err(
            kind,
            format!("pitch_x must be >= {} um", um_str(pitch_x_min)),
        ));
    }
    if rows > 1 && hi == lo {
        return Err(gen_err(
            kind,
            "rows > 1 needs top_metal >= Metal2 (top-metal trunks)",
        ));
    }
    // With a substrate ring, contacted ptap stripes between rows keep every collector within
    // the latch-up tie distance.
    let tw = ceil_to(
        (rc.cont_w + 2 * rc.act_enc)
            .max(rc.act_w)
            .max(rc.strap_w + 40),
        2 * g,
    );
    let stripes = bn_ring && rows > 1;
    let pitch_y_min = if stripes {
        row_h + 2 * sgap + tw
    } else {
        row_h + sgap
    };
    let pitch_y = ceil_to(len_or(&p, &["pitch_y"], pitch_y_min)?, 2 * g);
    if rows > 1 && pitch_y < pitch_y_min {
        return Err(gen_err(
            kind,
            format!("pitch_y must be >= {} um", um_str(pitch_y_min)),
        ));
    }

    let mut b = Builder::new();
    let x_lo = 0;
    let x_hi = (ncols - 1) * pitch_x + tile.body_w;
    // Spine segments: one per tile column, boundaries at the inter-tile midpoints.
    let segs: Vec<(i64, i64)> = (0..ncols)
        .map(|k| {
            let a = if k == 0 {
                x_lo
            } else {
                k * pitch_x - (pitch_x - tile.body_w) / 2
            };
            let z = if k == ncols - 1 {
                x_hi
            } else {
                (k + 1) * pitch_x - (pitch_x - tile.body_w) / 2
            };
            (ceil_to(a, g), ceil_to(z, g))
        })
        .collect();
    let width_at = |k: i64, toward_east: bool| -> i64 {
        if ncols == 1 {
            return wmin;
        }
        let f = if toward_east { k } else { ncols - 1 - k };
        ceil_to(wmin + (wmax - wmin) * f / (ncols - 1), 2 * g)
    };
    let e_w: Vec<i64> = (0..ncols).map(|k| width_at(k, false)).collect();
    let c_w: Vec<i64> = (0..ncols).map(|k| width_at(k, true)).collect();
    let topg = mgds(rc, &top);
    let bext = ceil_to(metal_space(rc, &bl, wmax) + 2 * bbw + 1000, 2 * g);
    let fext = ceil_to(2 * wmax, 2 * g);
    let mut tiles_drawn = 0;
    for r in 0..rows {
        let oy = r * pitch_y;
        let e_lo = oy
            + if bal.is_some() {
                e_bar_top - e_bar
            } else {
                e_face - wmin
            };
        let c_hi = oy + c_face + wmin;
        for k in 0..ncols {
            let ox = k * pitch_x;
            let [exs, bxs, _cxs] = cx.draw(&mut b, &tile, ox, oy, e_lo, c_hi);
            tiles_drawn += 1;
            // Base bus vias.
            for &x in &bxs {
                b.rect(
                    rc.scut,
                    [
                        x - rc.scut_w / 2,
                        oy - rc.scut_w / 2,
                        x + rc.scut_w / 2,
                        oy + rc.scut_w / 2,
                    ],
                );
                if bl != "m2" {
                    crate::via::stack_at(rc, &mut b, x, oy, "m2", &bl, 1, 1)?;
                }
            }
            if let Some(bal) = &bal {
                let (ex0, ex1) = (exs[0] - sw / 2, exs[exs.len() - 1] + sw / 2);
                b.rect(rc.strap, [ex0, oy + e_bar_top - e_bar, ex1, oy + e_bar_top]);
                // Head x: the emitter column nearest the tile centre.
                let mid = ox + tile.body_w / 2;
                let hx = exs
                    .iter()
                    .copied()
                    .min_by_key(|x| ((x - mid).abs(), *x))
                    .unwrap_or(mid);
                let mcx = (bal.minus[0] + bal.minus[2]) / 2;
                let tx = ceil_to(hx - mcx, g);
                let ty = oy + res_dy;
                for (l, s) in &bal.shapes {
                    b.rect(*l, [s[0] + tx, s[1] + ty, s[2] + tx, s[3] + ty]);
                }
                let (mx0, mx1) = (bal.minus[0] + tx, bal.minus[2] + tx);
                let cxm = (mx0 + mx1) / 2;
                b.rect(
                    rc.strap,
                    [
                        cxm - sw / 2,
                        bal.minus[3] + ty - sw,
                        cxm + sw / 2,
                        oy + e_bar_top - e_bar,
                    ],
                );
                let (px0, px1) = (bal.plus[0] + tx, bal.plus[2] + tx);
                let cxp = (px0 + px1) / 2;
                b.rect(
                    rc.strap,
                    [
                        cxp - sw / 2,
                        oy + e_face - wmin,
                        cxp + sw / 2,
                        bal.plus[1] + ty + sw,
                    ],
                );
            }
        }
        // Spines and the base bus of this row.
        let segs_r: Vec<(i64, i64)> = segs.clone();
        spine(rc, &mut b, &metals, &segs_r, &e_w, oy + e_face, true, wmin)?;
        spine(rc, &mut b, &metals, &segs_r, &c_w, oy + c_face, false, wmin)?;
        b.rect(blg, [x_lo - bext, oy - bbw / 2, x_hi + bext, oy + bbw / 2]);
        // Feed extensions on the top metal.
        b.rect(topg, [x_lo - fext, oy + e_face - wmax, x_lo, oy + e_face]);
        b.rect(topg, [x_hi, oy + c_face, x_hi + fext, oy + c_face + wmax]);
    }
    let _ = tiles_drawn;
    let y_top = (rows - 1) * pitch_y;
    if rows > 1 {
        // Trunks: emitter west / collector east on the top metal; base on both ends.
        b.rect(
            topg,
            [
                x_lo - fext,
                e_face - wmax,
                x_lo - fext + wmax,
                y_top + e_face,
            ],
        );
        b.rect(
            topg,
            [
                x_hi + fext - wmax,
                c_face,
                x_hi + fext,
                y_top + c_face + wmax,
            ],
        );
        let btw = ceil_to(bbw.max(1000), 2 * g);
        b.rect(
            blg,
            [x_lo - bext, -bbw / 2, x_lo - bext + btw, y_top + bbw / 2],
        );
        b.rect(
            blg,
            [x_hi + bext - btw, -bbw / 2, x_hi + bext, y_top + bbw / 2],
        );
    }
    let c_term_y = if rows > 1 { y_top } else { 0 };
    b.terminal(
        "C",
        topg,
        [
            x_hi + fext - wmax,
            c_term_y + c_face,
            x_hi + fext,
            c_term_y + c_face + wmax,
        ],
    );
    b.terminal(
        "B",
        blg,
        [x_lo - bext, -bbw / 2, x_lo - bext + bbw, bbw / 2],
    );
    b.terminal(
        "E",
        topg,
        [x_lo - fext, e_face - wmax, x_lo - fext + wmax, e_face],
    );
    let mut norm = Norm::default();
    if bn_ring {
        let bb = b.bbox().unwrap_or([0; 4]);
        let gap = ceil_to(
            len_or(&p, &["bn_gap"], 1000)?.max(metal_space(rc, "m1", wmax)),
            2 * g,
        );
        let inner = [bb[0] - gap, bb[1] - gap, bb[2] + gap, bb[3] + gap];
        if stripes {
            for r in 0..rows - 1 {
                let yc = floor_to((r * pitch_y + row_hi + (r + 1) * pitch_y + row_lo) / 2, g);
                ptap_stripe(rc, &mut b, [inner[0], yc - tw / 2, inner[2], yc + tw / 2]);
            }
        }
        ptap_ring(rc, &mut b, inner, "BN");
        norm.um("bn_gap", gap);
    }
    norm.set("model", fl.model())
        .um("le", le)
        .um("we", we)
        .set("nx", nx)
        .set("m", m)
        .set("rows", rows)
        .set("cols", ncols)
        .set("topology", &topology)
        .set("top_metal", &top)
        .set("base_bus", &bl)
        .um("pitch_x", pitch_x)
        .um("pitch_y", pitch_y)
        .um("spine_w", wmin)
        .um("spine_w_max", wmax)
        .flag("bn_ring", bn_ring)
        .flag("rf", rf)
        .set("emitters", nx * m)
        .set(
            "emitter_area_um2",
            format!(
                "{:.6}",
                (nx * m) as f64 * (le as f64 / 1000.0) * (we as f64 / 1000.0)
            ),
        );
    if let Some(bal) = &bal {
        for (k, v) in &bal.meta {
            norm.set(&format!("ballast_{k}"), v);
        }
    }
    b.finish(rc.pdk, kind, norm.0)
}
