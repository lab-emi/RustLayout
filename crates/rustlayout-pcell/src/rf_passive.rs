// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! IHP SG13G2 RF passive PCells (clean-room, textbook constructions; Mohan/Yue/Razavi):
//!
//! - `inductor2`: octagonal / square Archimedean spiral on a thick top metal with an underpass
//!   on the metal below (P1 / P2, optional patterned ground shield and substrate guard ring).
//! - `inductor3`: symmetric centre-tapped octagonal / square inductor (P1, P2, CT) whose
//!   crossovers alternate a straight top-metal diagonal with an underpass bridge.
//! - `xfmr_planar`: two interleaved spirals on TopMetal2 with TopMetal1 underpasses.
//! - `xfmr_stacked`: primary spiral on TopMetal2 directly over the secondary on TopMetal1, both
//!   leaving through Metal5 underpasses.
//! - `cap_rfcmim`: RF MIM capacitor with TopMetal1 feeds, a substrate ring and an optional
//!   Metal1 bottom shield.
//! - `bondpad`, `pad_gsg`: passivation-open TopMetal2 pads (`dfpad` / `Passiv` per the IHP pad
//!   rules) with optional feeds, Metal1 shield and substrate ring.
//! - `pgs`: patterned ground shield (four-quadrant slotted Metal1 or GatPoly with an open frame).
//!
//! Every vertex lies on the 5 nm manufacturing grid; every polygon edge is at 0, 45 or 90
//! degrees with exact `|dx| == |dy|` diagonals (see [`crate::rf`]). RF passives carry a
//! fill-exclusion halo (`<metal>:nofill` datatype 23 + `NoMetFiller`) and, for inductors and
//! transformers, the `IND` recognition marker. EM port hints are recorded under `em_ports`.

use std::collections::BTreeMap;

use rustlayout_edit::{EditResult, GeneratedCell};
use rustlayout_tech::Gds;

use crate::builder::{Builder, R, gen_err};
use crate::params::{P, um_str};
use crate::recipe::Recipe;
use crate::rf::{
    Norm, Side, ceil_to, diag_shift, encode_ports, fill_exclusion, floor_to, ind_marker,
    metal_space, octagon, ptap_ring, rot, round_to, trace_half_diag, trace45, via_fill,
    via_stack_fill, wide_tiers_ambiguous,
};
use crate::via::metal_name;

/// IHP MIM plate (`MIM` 36/0; a RustRCX stack conductor, so not a deck name).
pub const MIM: Gds = (36, 0);
/// IHP MIM top-plate cut (`Vmim` 129/0).
pub const VMIM: Gds = (129, 0);

pub(crate) fn ihp_only(rc: &Recipe, kind: &str) -> EditResult<()> {
    if rc.pdk == "ihp-sg13g2" {
        Ok(())
    } else {
        Err(gen_err(
            kind,
            format!("RF PCell is defined for ihp-sg13g2 only, not {}", rc.pdk),
        ))
    }
}

pub(crate) fn len_or(p: &P<'_>, keys: &[&str], default: i64) -> EditResult<i64> {
    Ok(p.len_nm(keys)?.unwrap_or(default))
}

/// Parses a count given in steps of 0.5 (`2.5` -> 5 half steps) within `lo2..=hi2` halves.
pub(crate) fn half_steps(
    p: &P<'_>,
    kind: &str,
    keys: &[&str],
    default2: i64,
    lo2: i64,
    hi2: i64,
) -> EditResult<i64> {
    let Some(s) = p.raw_any(keys) else {
        return Ok(default2);
    };
    let v: f64 = s
        .trim()
        .parse()
        .map_err(|_| gen_err(kind, format!("bad turn count '{s}'")))?;
    let h = v * 2.0;
    if !h.is_finite() || (h - h.round()).abs() > 1e-9 {
        return Err(gen_err(
            kind,
            format!("{} = {s} must be a multiple of 0.5", keys[0]),
        ));
    }
    let h = h.round() as i64;
    if h < lo2 || h > hi2 {
        return Err(gen_err(
            kind,
            format!(
                "{} = {s} outside {}..={}",
                keys[0],
                lo2 as f64 / 2.0,
                hi2 as f64 / 2.0
            ),
        ));
    }
    Ok(h)
}

pub(crate) fn metal_or(
    rc: &Recipe,
    p: &P<'_>,
    kind: &str,
    key: &str,
    default: &str,
) -> EditResult<String> {
    let s = p.str_or(key, default);
    metal_name(rc, s).ok_or_else(|| gen_err(kind, format!("unknown metal '{s}' for {key}")))
}

pub(crate) fn mgds(rc: &Recipe, name: &str) -> Gds {
    rc.t.metal(name).map_or((0, 0), |m| m.gds)
}

fn sq(c: [i64; 2], w: i64) -> R {
    [c[0] - w / 2, c[1] - w / 2, c[0] + w / 2, c[1] + w / 2]
}

fn hull(a: R, b: R) -> R {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn grow(r: R, d: i64) -> R {
    [r[0] - d, r[1] - d, r[2] + d, r[3] + d]
}

fn turns_str(h: i64) -> String {
    if h % 2 == 0 {
        (h / 2).to_string()
    } else {
        format!("{}.5", h / 2)
    }
}

/// Spiral / ring geometry (shared by inductors and transformers).
#[derive(Debug, Clone, Copy)]
pub(crate) struct SpiralGeom {
    /// Octagonal (else square).
    pub oct: bool,
    /// Outer centreline apothem.
    pub r0: i64,
    /// Outer centreline diagonal support constant.
    pub d0: i64,
    /// Axis pitch per turn.
    pub p: i64,
    /// Diagonal pitch per turn.
    pub pd: i64,
    /// Grid.
    pub g: i64,
}

impl SpiralGeom {
    const fn per_turn(&self) -> i64 {
        if self.oct { 8 } else { 4 }
    }

    fn r(&self, j: i64) -> i64 {
        self.r0 - floor_to(j * self.p / self.per_turn(), self.g)
    }

    fn corner(&self, j: i64) -> [i64; 2] {
        if self.oct {
            crate::rf::spiral_corner(j, self.r0, self.d0, self.p, self.pd, self.g)
        } else {
            let (rj, rn) = (self.r(j), self.r(j + 1));
            match j.rem_euclid(4) {
                0 => [-rj, rn],
                1 => [rn, rj],
                2 => [rj, -rn],
                _ => [-rn, -rj],
            }
        }
    }

    /// Side index range of the winding and whether it ends on the left side.
    fn last(&self, turns2: i64) -> (i64, bool) {
        let last = self.per_turn() * turns2 / 2;
        (last, last % self.per_turn() == 0)
    }
}

/// One spiral winding centreline (unrotated frame: starts on the left side at `(−r0, ys)`
/// heading north after a lead from `x_lead`, runs clockwise, ends on side `last` with its end
/// square centred at `end`).
#[derive(Debug, Clone)]
pub(crate) struct SpiralPath {
    pub pts: Vec<[i64; 2]>,
    pub end: [i64; 2],
    pub end_left: bool,
    pub r_last: i64,
    /// Index range of the spiral part inside `pts` (`pts[1..=spiral_end]`).
    pub spiral_end: usize,
}

pub(crate) fn spiral_path(
    sg: &SpiralGeom,
    turns2: i64,
    w: i64,
    ys: i64,
    ye: i64,
    x_lead: i64,
) -> Result<SpiralPath, String> {
    let (last, end_left) = sg.last(turns2);
    let r_last = sg.r(last);
    if r_last - w / 2 < w.max(2000) {
        return Err(format!(
            "inner radius {} nm too small (turns / pitch too large for the outer size)",
            r_last - w / 2
        ));
    }
    let c0 = sg.corner(0);
    if c0[1] < ys + w + w / 2 {
        return Err(format!(
            "start lead at y={ys} does not fit below the first corner (y={})",
            c0[1]
        ));
    }
    let cl = sg.corner(last - 1);
    if end_left {
        if cl[1] > ye - w - w / 2 {
            return Err(format!(
                "inner end at y={ye} does not fit on the last side (corner y={})",
                cl[1]
            ));
        }
    } else if cl[1] < ye + w + w / 2 {
        return Err(format!(
            "inner end at y={ye} does not fit on the last side (corner y={})",
            cl[1]
        ));
    }
    let mut pts = vec![[x_lead, ys], [-sg.r0, ys]];
    for j in 0..last {
        pts.push(sg.corner(j));
    }
    let end_pt = if end_left {
        [-r_last, ye + w / 2]
    } else {
        [r_last, ye - w / 2]
    };
    pts.push(end_pt);
    // Every straight piece of the spiral must be at least one width long so the mitred band
    // stays simple.
    for wdw in pts[1..].windows(2) {
        let len = (wdw[1][0] - wdw[0][0])
            .abs()
            .max((wdw[1][1] - wdw[0][1]).abs());
        if len < w {
            return Err(format!(
                "spiral segment {:?} -> {:?} shorter than the width; enlarge the outer size",
                wdw[0], wdw[1]
            ));
        }
    }
    let spiral_end = pts.len() - 1;
    Ok(SpiralPath {
        pts,
        end: [end_pt[0], ye],
        end_left,
        r_last,
        spiral_end,
    })
}

/// Common spiral parameters.
struct SpiralParams {
    metal: String,
    under: String,
    w: i64,
    s: i64,
    oct: bool,
    lead: i64,
    no_fill: bool,
    halo: i64,
    pgs: bool,
    guard: bool,
}

fn spiral_params(
    rc: &Recipe,
    p: &P<'_>,
    kind: &str,
    default_w: i64,
    default_s: i64,
) -> EditResult<SpiralParams> {
    let g = rc.grid;
    let metal = metal_or(rc, p, kind, "metal", "tm2")?;
    let mi = rc.t.metal_index(&metal).unwrap_or(0);
    if mi == 0 {
        return Err(gen_err(
            kind,
            "the spiral metal needs a metal below for its underpass",
        ));
    }
    let under_default = rc.t.metals[mi - 1].name.clone();
    let under = metal_or(rc, p, kind, "underpass", &under_default)?;
    if rc.t.metal_index(&under).unwrap_or(usize::MAX) >= mi {
        return Err(gen_err(kind, "underpass must be below the spiral metal"));
    }
    let mr = rc.t.metal(&metal).ok_or_else(|| gen_err(kind, "metal"))?;
    let ur =
        rc.t.metal(&under)
            .ok_or_else(|| gen_err(kind, "underpass"))?;
    let w = ceil_to(
        len_or(p, &["w"], default_w)?.max(mr.width).max(ur.width),
        2 * g,
    );
    let s = ceil_to(
        len_or(p, &["s"], default_s)?
            .max(mr.space)
            .max(ur.space)
            .max(metal_space(rc, &metal, w)),
        2 * g,
    );
    let shape = p.str_or("shape", "oct").to_ascii_lowercase();
    let oct = match shape.as_str() {
        "oct" | "octagon" | "octagonal" => true,
        "square" | "sq" | "rect" => false,
        other => {
            return Err(gen_err(
                kind,
                format!("shape must be oct or square, not '{other}'"),
            ));
        }
    };
    let lead = ceil_to(len_or(p, &["lead_len", "lead"], 10_000)?, g);
    let halo = ceil_to(len_or(p, &["halo"], 10_000)?, g);
    Ok(SpiralParams {
        metal,
        under,
        w,
        s,
        oct,
        lead,
        no_fill: p.flag("no_fill", true),
        halo,
        pgs: p.flag("pgs", false),
        guard: p.flag("guard_ring", false),
    })
}

/// Patterned ground shield layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PgsLayer {
    Metal1,
    Poly,
}

pub(crate) struct PgsSpec {
    pub layer: PgsLayer,
    pub slot_w: i64,
    pub slot_p: i64,
}

fn pgs_spec(rc: &Recipe, p: &P<'_>, kind: &str) -> EditResult<PgsSpec> {
    let g = rc.grid;
    let layer = match p
        .str_or("pgs_layer", p.str_or("layer", "metal1"))
        .to_ascii_lowercase()
        .as_str()
    {
        "metal1" | "m1" => PgsLayer::Metal1,
        "gatpoly" | "poly" => PgsLayer::Poly,
        other => {
            return Err(gen_err(
                kind,
                format!("pgs layer must be Metal1 or GatPoly, not '{other}'"),
            ));
        }
    };
    let slot_w = ceil_to(len_or(p, &["slot_w"], 1000)?, g);
    let slot_p = ceil_to(len_or(p, &["slot_p"], 3000)?, 2 * g);
    let ws = slot_p - slot_w;
    let (wmin, smin) = match layer {
        PgsLayer::Metal1 => (rc.strap_w, metal_space(rc, &rc.strap_name, ws)),
        PgsLayer::Poly => (rc.poly_w, rc.poly_s),
    };
    if ws < wmin || ws % (2 * g) != 0 {
        return Err(gen_err(
            kind,
            format!(
                "pgs strip width slot_p - slot_w = {ws} nm must be >= {wmin} nm and even on the grid"
            ),
        ));
    }
    if slot_w < smin {
        return Err(gen_err(
            kind,
            format!("slot_w {slot_w} nm below the {smin} nm spacing"),
        ));
    }
    Ok(PgsSpec {
        layer,
        slot_w,
        slot_p,
    })
}

/// Draws a four-quadrant patterned ground shield of half-size `half` centred at the origin
/// (strips perpendicular to the spiral sides, staircase slots along the diagonals, frame
/// opened at the south-west corner so it never forms a closed loop). Returns the frame box.
pub(crate) fn draw_pgs(rc: &Recipe, b: &mut Builder, half: i64, sp: &PgsSpec) -> R {
    let g = rc.grid;
    let half = ceil_to(half, g);
    let lay = match sp.layer {
        PgsLayer::Metal1 => rc.strap,
        PgsLayer::Poly => rc.poly,
    };
    let fw = 2000;
    let c = sp.slot_w;
    let ws = sp.slot_p - sp.slot_w;
    let inner = half - fw;
    let lim = inner - c;
    // Frame with the SW corner open.
    let frame: [R; 4] = [
        [-half, inner, half, half],
        [inner, -half, half, half],
        [-half, -half + fw + c, -inner, half],
        [-half + fw + c, -half, half, -inner],
    ];
    for f in frame {
        b.rect(lay, f);
    }
    let kmax = (lim + sp.slot_p) / sp.slot_p + 1;
    for k in -kmax..=kmax {
        let a0 = k * sp.slot_p - ws / 2;
        let a1 = a0 + ws;
        if a0 < -lim || a1 > lim {
            continue;
        }
        let start = a0.abs().max(a1.abs()) + c;
        if inner - start < ws.max(2 * g) {
            continue;
        }
        // North / south (vertical strips), east / west (horizontal strips).
        b.rect(lay, [a0, start, a1, inner]);
        b.rect(lay, [a0, -inner, a1, -start]);
        b.rect(lay, [start, a0, inner, a1]);
        b.rect(lay, [-inner, a0, -start, a1]);
    }
    if sp.layer == PgsLayer::Poly {
        // Contact the poly frame to a Metal1 frame of the same outline.
        for f in frame {
            b.rect(rc.strap, f);
        }
        let pitch = rc.cont_w + rc.cont_s;
        let mid = fw / 2;
        let row = |b: &mut Builder, a0: i64, a1: i64, fixed: i64, horiz: bool| {
            let span = a1 - a0 - 2 * rc.poly_enc;
            let n = (span + rc.cont_s) / pitch;
            for k in 0..n.max(0) {
                let c0 = a0 + rc.poly_enc + k * pitch;
                let r = if horiz {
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
        row(b, -half, half, half - mid, true);
        row(b, -half + fw + c, half, -half + mid, true);
        row(b, -half + fw + c, inner - rc.cont_s, -half + mid, false);
        row(
            b,
            -half + fw + rc.cont_s,
            inner - rc.cont_s,
            half - mid,
            false,
        );
    }
    [-half, -half, half, half]
}

fn pgs_strap(rc: &Recipe, b: &mut Builder, frame: R, ring_inner: R) {
    // Metal1 strap from the PGS frame top to the ring's inner edge.
    let sw = 2000;
    b.rect(
        rc.strap,
        [-sw / 2, frame[3] - sw, sw / 2, ring_inner[3] + 10],
    );
}

/// Places the shield / ring / markers / halo common to spiral devices and returns the
/// ground terminal name (if any).
#[allow(clippy::too_many_arguments)]
fn spiral_extras(
    rc: &Recipe,
    p: &P<'_>,
    kind: &str,
    b: &mut Builder,
    sp: &SpiralParams,
    body: R,
    pgs_half: i64,
    norm: &mut Norm,
) -> EditResult<Option<&'static str>> {
    let mut ground: Option<&'static str> = None;
    let mut keep = body;
    let mut frame = None;
    if sp.pgs {
        let spec = pgs_spec(rc, p, kind)?;
        let f = draw_pgs(rc, b, pgs_half, &spec);
        keep = hull(keep, f);
        frame = Some(f);
        norm.set(
            "pgs_layer",
            if spec.layer == PgsLayer::Metal1 {
                "Metal1"
            } else {
                "GatPoly"
            },
        )
        .um("slot_w", spec.slot_w)
        .um("slot_p", spec.slot_p);
        ground = Some("GND");
    }
    if sp.guard {
        let gap = ceil_to(len_or(p, &["gr_gap"], 5000)?, rc.grid);
        let inner = grow(keep, gap);
        let o = ptap_ring(rc, b, inner, "GND");
        if let Some(f) = frame {
            pgs_strap(rc, b, f, inner);
        }
        norm.um("gr_gap", gap);
        keep = hull(keep, o);
        ground = Some("GND");
    } else if let Some(f) = frame {
        b.terminal("GND", rc.strap, [f[0], f[3] - 2000, f[2], f[3]]);
    }
    ind_marker(rc, b, body);
    if sp.no_fill {
        let all = b.bbox().unwrap_or(keep);
        fill_exclusion(rc, b, all, sp.halo);
    }
    norm.flag("pgs", sp.pgs)
        .flag("guard_ring", sp.guard)
        .flag("no_fill", sp.no_fill)
        .um("halo", sp.halo);
    Ok(ground)
}

/// Draws a horizontal underpass from the end square at `end` to the exit square at
/// `(x_exit, end.y)` on `under`, the via stacks at both squares, and the spiral-metal exit
/// square plus lead to `x_tip`. Returns the terminal rectangle at the tip.
#[allow(clippy::too_many_arguments)]
fn underpass_exit(
    rc: &Recipe,
    b: &mut Builder,
    metal: &str,
    lead_metal: &str,
    under: &str,
    end: [i64; 2],
    x_exit: i64,
    x_tip: i64,
    w: i64,
) -> EditResult<R> {
    let y = end[1];
    let (ug, lg) = (mgds(rc, under), mgds(rc, lead_metal));
    b.rect(
        ug,
        [
            end[0].min(x_exit) - w / 2,
            y - w / 2,
            end[0].max(x_exit) + w / 2,
            y + w / 2,
        ],
    );
    via_stack_fill(rc, b, under, metal, sq(end, w))?;
    via_stack_fill(rc, b, under, lead_metal, sq([x_exit, y], w))?;
    let lead = if x_tip > x_exit {
        [x_exit - w / 2, y - w / 2, x_tip, y + w / 2]
    } else {
        [x_tip, y - w / 2, x_exit + w / 2, y + w / 2]
    };
    b.rect(lg, lead);
    Ok(if x_tip > x_exit {
        [x_tip - w, y - w / 2, x_tip, y + w / 2]
    } else {
        [x_tip, y - w / 2, x_tip + w, y + w / 2]
    })
}

/// Retries a generator with its octagon diagonal support constant nudged outward by whole
/// 10 nm steps until no trace polygon is ambiguous for the deck's wide-metal body test (see
/// [`crate::rf::wide_body_ambiguous`]); the applied nudge is recorded as `oct_d_adjust`.
fn with_wide_guard(
    kind: &str,
    f: impl Fn(i64) -> EditResult<(GeneratedCell, bool)>,
) -> EditResult<GeneratedCell> {
    for k in 0..=600 {
        let (cell, ambiguous) = f(10 * k)?;
        if !ambiguous {
            return Ok(cell);
        }
    }
    Err(gen_err(
        kind,
        "no octagon nudge clears the wide-metal body ambiguity",
    ))
}

fn modified_wheeler_nh(oct: bool, turns: f64, d_out: i64, d_in: i64) -> f64 {
    // Mohan, del Mar Hershenson, Boyd, Lee (1999): L = K1 mu0 n^2 d_avg / (1 + K2 rho).
    let (k1, k2) = if oct { (2.25, 3.55) } else { (2.34, 2.75) };
    let mu0 = 4.0e-7 * std::f64::consts::PI;
    let (dout, din) = (d_out as f64 * 1e-9, d_in as f64 * 1e-9);
    let davg = 0.5 * (dout + din);
    let rho = (dout - din) / (dout + din);
    k1 * mu0 * turns * turns * davg / (1.0 + k2 * rho) * 1e9
}

fn spiral_geom(rc: &Recipe, oct: bool, d_out: i64, w: i64, p: i64, pd: i64) -> SpiralGeom {
    let r0 = d_out / 2 - w / 2;
    SpiralGeom {
        oct,
        r0,
        d0: crate::rf::oct_d(r0, rc.grid),
        p,
        pd,
        g: rc.grid,
    }
}

fn d_out_param(
    rc: &Recipe,
    p: &P<'_>,
    turns2: i64,
    w: i64,
    pitch: i64,
    default: i64,
) -> EditResult<i64> {
    let d = match (
        p.len_nm(&["d_out", "dout", "d"])?,
        p.len_nm(&["d_in", "din"])?,
    ) {
        (Some(d), _) => d,
        (None, Some(di)) => di + 2 * w + turns2 * pitch,
        (None, None) => default,
    };
    Ok(ceil_to(d, 4 * rc.grid))
}

/// `inductor2`: Archimedean spiral. Params `w` (5 um), `s` (2 um), `d_out` or `d_in`,
/// `turns` (1..6 in steps of 0.5, default 2), `shape` (`oct` | `square`), `metal` (TopMetal2),
/// `underpass` (metal below), `lead_len` (10 um), `pgs`, `guard_ring`, `no_fill` (1),
/// `halo` (10 um). Terminals `P1` (west tip) and `P2` (tip on the underpass side).
///
/// # Errors
/// Bad parameters or a spiral that does not fit its outer size.
pub fn inductor2(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    with_wide_guard("inductor2", |adj| inductor2_at(rc, params, adj))
}

fn inductor2_at(
    rc: &Recipe,
    params: &BTreeMap<String, String>,
    adj: i64,
) -> EditResult<(GeneratedCell, bool)> {
    let kind = "inductor2";
    ihp_only(rc, kind)?;
    let p = P::new(kind, params);
    let g = rc.grid;
    let sp = spiral_params(rc, &p, kind, 5000, 2000)?;
    let (w, s) = (sp.w, sp.s);
    let turns2 = half_steps(&p, kind, &["turns", "nr"], 4, 2, 12)?;
    let pitch = w + s;
    let min_w = rc.t.metal(&sp.metal).map_or(0, |m| m.width);
    let pd = 2 * trace_half_diag(w, min_w, g) + diag_shift(s, g);
    let d_out = d_out_param(rc, &p, turns2, w, pitch, 100_000)?;
    let mut sg = spiral_geom(rc, sp.oct, d_out, w, pitch, pd);
    sg.d0 += adj;
    let yo = (w + s) / 2;
    let (ys, ye) = if turns2 % 2 == 1 { (0, 0) } else { (yo, -yo) };
    let r_out = sg.r0 + w / 2;
    let x_exit = r_out + s + w / 2;
    let x_tip = x_exit + w / 2 + sp.lead;
    let path = spiral_path(&sg, turns2, w, ys, ye, -x_tip).map_err(|e| gen_err(kind, e))?;
    let mg = mgds(rc, &sp.metal);
    let mut b = Builder::new();
    let poly = trace45(&path.pts, w, min_w, g).map_err(|e| gen_err(kind, e))?;
    let ambiguous = sp.oct && wide_tiers_ambiguous(rc, &sp.metal, std::slice::from_ref(&poly));
    b.polygon(mg, &poly);
    let dir = if path.end_left { -1 } else { 1 };
    let p2 = underpass_exit(
        rc,
        &mut b,
        &sp.metal,
        &sp.metal,
        &sp.under,
        path.end,
        dir * x_exit,
        dir * x_tip,
        w,
    )?;
    let p1 = [-x_tip, ys - w / 2, -x_tip + w, ys + w / 2];
    b.terminal("P1", mg, p1);
    b.terminal("P2", mg, p2);
    let body = [-(x_exit + w / 2), -r_out, x_exit + w / 2, r_out];
    let d_in = 2 * (path.r_last - w / 2);
    let mut norm = Norm::default();
    let ground = spiral_extras(rc, &p, kind, &mut b, &sp, body, r_out + 5000, &mut norm)?;
    let refs: Vec<&str> = ground.into_iter().collect();
    let p2_side = if dir > 0 { Side::E } else { Side::W };
    norm.um("w", w)
        .um("s", s)
        .um("d_out", d_out)
        .um("d_in", d_in)
        .set("turns", turns_str(turns2))
        .set("shape", if sp.oct { "oct" } else { "square" })
        .set("metal", &sp.metal)
        .set("underpass", &sp.under)
        .um("lead_len", sp.lead)
        .set(
            "l_nh",
            format!(
                "{:.4}",
                modified_wheeler_nh(sp.oct, turns2 as f64 / 2.0, d_out, d_in)
            ),
        )
        .set(
            "em_ports",
            encode_ports(&[("P1", Side::W, &refs[..]), ("P2", p2_side, &refs[..])]),
        );
    if adj > 0 {
        norm.set("oct_d_adjust", um_str(adj));
    }
    Ok((b.finish(rc.pdk, kind, norm.0)?, ambiguous))
}

/// Half ring corner lists of a symmetric ring (`left` up, `right` down).
fn half_ring(sg: &SpiralGeom, r: i64, d: i64, left: bool) -> Vec<[i64; 2]> {
    let v = if sg.oct {
        vec![[r - d, -r], [-r, r - d], [-r, d - r], [r - d, r]]
    } else {
        vec![[-r, -r], [-r, r]]
    };
    if left {
        v
    } else {
        // Mirror about x = 0 and reverse (right half traversed top -> bottom).
        let mut m: Vec<[i64; 2]> = v.iter().map(|q| [-q[0], q[1]]).collect();
        m.reverse();
        m
    }
}

/// `inductor3`: symmetric centre-tapped inductor. Params `w` (5 um), `s` (2 um), `d_out`
/// (default 150 um), `turns` (integer 1..6, default 2), `shape`, `metal` (TopMetal2),
/// `underpass` (crossover bridges, TopMetal1), `ct_metal` (centre-tap underpass for 3+ turns,
/// Metal5), `lead_len`, `pgs`, `guard_ring`, `no_fill`, `halo`. Terminals `P1`, `P2` (south
/// tips) and `CT`.
///
/// # Errors
/// Bad parameters or a geometry that does not fit.
pub fn inductor3(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    with_wide_guard("inductor3", |adj| inductor3_at(rc, params, adj))
}

fn inductor3_at(
    rc: &Recipe,
    params: &BTreeMap<String, String>,
    adj: i64,
) -> EditResult<(GeneratedCell, bool)> {
    let kind = "inductor3";
    ihp_only(rc, kind)?;
    let p = P::new(kind, params);
    let g = rc.grid;
    let sp = spiral_params(rc, &p, kind, 5000, 2000)?;
    let (w, s) = (sp.w, sp.s);
    let n = p.int(&["turns", "nr"], 2, 1, 6)?;
    let pitch = w + s;
    let min_w = rc.t.metal(&sp.metal).map_or(0, |m| m.width);
    let min_u = rc.t.metal(&sp.under).map_or(0, |m| m.width);
    let wd2 = trace_half_diag(w, min_w, g);
    let sd = diag_shift(s, g);
    let pd = 2 * wd2 + sd;
    let d_out = d_out_param(rc, &p, 2 * n, w, pitch, 150_000)?;
    let r0 = d_out / 2 - w / 2;
    let d0 = crate::rf::oct_d(r0, g) + adj;
    let sg = SpiralGeom {
        oct: sp.oct,
        r0,
        d0,
        p: pitch,
        pd,
        g,
    };
    let rk = |k: i64| r0 - k * pitch;
    let dk = |k: i64| d0 - k * pd;
    let half_len = |k: i64| if sp.oct { dk(k) - rk(k) } else { rk(k) };
    let e = ceil_to((sd + wd2 - s).max(w / 2 + g), g);
    let xg = w + s;
    let hp = pitch / 2;
    let cross_need = hp + e + w / 2 + w;
    if half_len(0) < xg + w + w / 2 {
        return Err(gen_err(kind, "outer ring too small for the port opening"));
    }
    for k in 1..n {
        if half_len(k) < cross_need {
            return Err(gen_err(
                kind,
                format!("ring {k} too small for its crossover; enlarge d_out or reduce turns"),
            ));
        }
    }
    if rk(n - 1) - w / 2 < 2 * w {
        return Err(gen_err(
            kind,
            "inner ring too small; enlarge d_out or reduce turns",
        ));
    }
    let metal = sp.metal.clone();
    let under = sp.under.clone();
    let mg = mgds(rc, &metal);
    let ug = mgds(rc, &under);
    let r_out = r0 + w / 2;
    let y_tip = -(r_out + sp.lead);
    let mut b = Builder::new();
    // Winding order: (ring, left?) with L traversed bottom -> top, R top -> bottom.
    let mut seq: Vec<(i64, bool)> = (0..n).map(|i| (i, i % 2 == 0)).collect();
    seq.extend((0..n).rev().map(|i| (i, i % 2 == 1)));
    let mut polys: Vec<Vec<[i64; 2]>> = Vec::new();
    let mut cur: Vec<[i64; 2]> = vec![[-xg, y_tip], [-xg, -r0]];
    let mut ct: Option<[i64; 2]> = None;
    for t in 0..seq.len() {
        let (k, left) = seq[t];
        cur.extend(half_ring(&sg, rk(k), dk(k), left));
        if t + 1 == seq.len() {
            break;
        }
        let (k2, _) = seq[t + 1];
        let sgn = if left { 1 } else { -1 };
        if k2 == k {
            ct = Some([0, sgn * rk(k)]);
            continue;
        }
        let (outer, inner) = (k.min(k2), k.max(k2));
        let (ro, ri) = (sgn * rk(outer), sgn * rk(inner));
        // Top: L(k) -> R(k2); bottom: R(k) -> L(k2).
        let straight = if left { k < k2 } else { k > k2 };
        if straight {
            if left {
                cur.push([-hp, ro]);
                cur.push([hp, ri]);
            } else {
                cur.push([hp, ri]);
                cur.push([-hp, ro]);
            }
        } else {
            // Bridge: inner-left <-> outer-right through the underpass.
            let (a, bpad) = ([-hp - e, ri], [hp + e, ro]);
            let (from, to) = if left { (a, bpad) } else { (bpad, a) };
            let dirx = if left { 1 } else { -1 };
            cur.push([from[0] + dirx * (w / 2), from[1]]);
            polys.push(std::mem::take(&mut cur));
            let bridge = if left {
                vec![
                    [a[0] - w / 2, ri],
                    [-hp, ri],
                    [hp, ro],
                    [bpad[0] + w / 2, ro],
                ]
            } else {
                vec![
                    [bpad[0] + w / 2, ro],
                    [hp, ro],
                    [-hp, ri],
                    [a[0] - w / 2, ri],
                ]
            };
            let bp = trace45(&bridge, w, min_u, g).map_err(|er| gen_err(kind, er))?;
            b.polygon(ug, &bp);
            via_stack_fill(rc, &mut b, &under, &metal, sq(a, w))?;
            via_stack_fill(rc, &mut b, &under, &metal, sq(bpad, w))?;
            cur = vec![[to[0] - dirx * (w / 2), to[1]]];
        }
    }
    cur.push([xg, -r0]);
    cur.push([xg, y_tip]);
    polys.push(cur);
    let mut tm_polys = Vec::new();
    for pl in &polys {
        let poly =
            trace45(pl, w, min_w, g).map_err(|er| gen_err(kind, format!("{er} in {pl:?}")))?;
        b.polygon(mg, &poly);
        tm_polys.push(poly);
    }
    let ambiguous = sp.oct && wide_tiers_ambiguous(rc, &metal, &tm_polys);
    // Centre tap.
    let ct = ct.ok_or_else(|| gen_err(kind, "no centre tap"))?;
    let up = ct[1] > 0;
    let sgn = if up { 1 } else { -1 };
    let ct_metal = metal_or(rc, &p, kind, "ct_metal", "m5")?;
    let ct_tip = sgn * (r_out + sp.lead);
    let ct_term = if up {
        [-w / 2, ct_tip - w, w / 2, ct_tip]
    } else {
        [-w / 2, ct_tip, w / 2, ct_tip + w]
    };
    if n <= 2 {
        let r = [-w / 2, ct[1].min(ct_tip), w / 2, ct[1].max(ct_tip)];
        b.rect(mg, r);
    } else {
        let y_exit = sgn * (r0 + w + s);
        let cg = mgds(rc, &ct_metal);
        b.rect(
            cg,
            [
                -w / 2,
                ct[1].min(y_exit) - w / 2,
                w / 2,
                ct[1].max(y_exit) + w / 2,
            ],
        );
        via_stack_fill(rc, &mut b, &ct_metal, &metal, sq(ct, w))?;
        via_stack_fill(rc, &mut b, &ct_metal, &metal, sq([0, y_exit], w))?;
        b.rect(
            mg,
            [
                -w / 2,
                (y_exit - sgn * w / 2).min(ct_tip),
                w / 2,
                (y_exit - sgn * w / 2).max(ct_tip),
            ],
        );
    }
    b.terminal("P1", mg, [-xg - w / 2, y_tip, -xg + w / 2, y_tip + w]);
    b.terminal("P2", mg, [xg - w / 2, y_tip, xg + w / 2, y_tip + w]);
    b.terminal("CT", mg, ct_term);
    let body = [-r_out, -r_out, r_out, r_out];
    let mut norm = Norm::default();
    let ground = spiral_extras(rc, &p, kind, &mut b, &sp, body, r_out + 5000, &mut norm)?;
    let refs: Vec<&str> = ground.into_iter().collect();
    let ct_side = if up { Side::N } else { Side::S };
    let d_in = 2 * (rk(n - 1) - w / 2);
    norm.um("w", w)
        .um("s", s)
        .um("d_out", d_out)
        .um("d_in", d_in)
        .set("turns", n)
        .set("shape", if sp.oct { "oct" } else { "square" })
        .set("metal", &metal)
        .set("underpass", &under)
        .set("ct_metal", if n <= 2 { metal.clone() } else { ct_metal })
        .um("lead_len", sp.lead)
        .set(
            "l_nh",
            format!("{:.4}", modified_wheeler_nh(sp.oct, n as f64, d_out, d_in)),
        )
        .set(
            "em_ports",
            encode_ports(&[
                ("P1", Side::S, &refs[..]),
                ("P2", Side::S, &refs[..]),
                ("CT", ct_side, &refs[..]),
            ]),
        );
    if adj > 0 {
        norm.set("oct_d_adjust", um_str(adj));
    }
    Ok((b.finish(rc.pdk, kind, norm.0)?, ambiguous))
}

/// Lead slots on one side: `c` positions `(c - 1 - 2 i) * yo`, top first.
fn slots(c: i64, yo: i64) -> Vec<i64> {
    (0..c).map(|i| (c - 1 - 2 * i) * yo).collect()
}

/// Arc-length midpoint tap of a winding: returns the tap point on the nearest straight
/// top side (unrotated frame) and the fraction of the winding length at that point.
fn tap_point(sg: &SpiralGeom, path: &SpiralPath, w: i64) -> Option<([i64; 2], f64, i64)> {
    let pts = &path.pts[1..=path.spiral_end];
    let total: f64 = crate::rf::arc_len_nm(pts);
    let half = total / 2.0;
    let per = sg.per_turn();
    let top = if sg.oct { 2 } else { 1 };
    // Candidate top sides: pts index i -> side index i - 1 (pts[1] is the start on side 0).
    let mut best: Option<([i64; 2], f64, i64, f64)> = None;
    let mut acc = 0.0;
    for (i, wdw) in pts.windows(2).enumerate() {
        let side = i as i64; // segment i lies on side i (segment 0 = start .. corner 0)
        let seg = crate::rf::arc_len_nm(wdw);
        if side.rem_euclid(per) == top && wdw[0][1] == wdw[1][1] {
            let (x0, x1) = (wdw[0][0].min(wdw[1][0]), wdw[0][0].max(wdw[1][0]));
            let (a0, a1) = (x0 + 2 * w, x1 - 2 * w);
            if a0 <= a1 {
                // Point on this side closest (in arc length) to the half length.
                let want = half - acc;
                let along =
                    want.clamp((a0 - wdw[0][0]).abs() as f64, (a1 - wdw[0][0]).abs() as f64);
                let x = wdw[0][0] + (along.round() as i64) * (wdw[1][0] - wdw[0][0]).signum();
                let x = round_to(x, 2 * sg.g).clamp(a0, a1);
                let at = acc + (x - wdw[0][0]).abs() as f64;
                let err = (at - half).abs();
                if best.is_none_or(|b| err < b.3) {
                    best = Some(([x, wdw[0][1]], at / total, side, err));
                }
            }
        }
        acc += seg;
    }
    best.map(|b| (b.0, b.1, b.2))
}

struct Winding {
    path: SpiralPath,
    rot: u8,
    metal: String,
    w: i64,
}

impl Winding {
    fn actual(&self, q: [i64; 2]) -> [i64; 2] {
        rot(q, self.rot)
    }
}

/// Transformers. `xfmr_planar`: interleaved primary / secondary on `metal` (TopMetal2) with
/// `underpass` (TopMetal1) exits; `xfmr_stacked`: primary on TopMetal2 over the secondary on
/// TopMetal1, exits through Metal5 underpasses. Params `turns_p` (default 2), `turns_s` (or
/// `ratio` = turns_p / turns_s, default 1), `w` / `w_p` / `w_s` (5 um), `s` (2 um), `d_out`
/// (default 200 um), `shape`, `ct_p`, `ct_s`, `lead_len`, `pgs`, `guard_ring`, `no_fill`,
/// `halo`. Terminals `P1`, `P2` (primary), `P3`, `P4` (secondary), `CT_P`, `CT_S`.
///
/// # Errors
/// Bad parameters, a geometry that does not fit, or a centre tap the stacked construction
/// cannot reach without crossing its own winding.
pub fn xfmr(
    rc: &Recipe,
    kind: &str,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    with_wide_guard(kind, |adj| xfmr_at(rc, kind, params, adj))
}

fn xfmr_at(
    rc: &Recipe,
    kind: &str,
    params: &BTreeMap<String, String>,
    adj: i64,
) -> EditResult<(GeneratedCell, bool)> {
    ihp_only(rc, kind)?;
    let stacked = kind == "xfmr_stacked";
    let p = P::new(kind, params);
    let g = rc.grid;
    let shape = p.str_or("shape", "oct").to_ascii_lowercase();
    let oct = match shape.as_str() {
        "oct" | "octagon" | "octagonal" => true,
        "square" | "sq" => false,
        other => {
            return Err(gen_err(
                kind,
                format!("shape must be oct or square, not '{other}'"),
            ));
        }
    };
    let (m_p, m_s, u_p, u_s) = if stacked {
        ("tm2", "tm1", "m5", "m5")
    } else {
        ("tm2", "tm2", "tm1", "tm1")
    };
    let wdef = len_or(&p, &["w"], 5000)?;
    let w_p = ceil_to(len_or(&p, &["w_p"], wdef)?.max(2000), 2 * g);
    let w_s = ceil_to(len_or(&p, &["w_s"], wdef)?.max(2000), 2 * g);
    let wmax = w_p.max(w_s);
    let s = ceil_to(
        len_or(&p, &["s"], 2000)?
            .max(2000)
            .max(metal_space(rc, "tm2", wmax)),
        2 * g,
    );
    let tp2 = half_steps(&p, kind, &["turns_p", "np", "turns"], 4, 2, 12)?;
    let ts2 = match p.raw_any(&["turns_s", "ns"]) {
        Some(_) => half_steps(&p, kind, &["turns_s", "ns"], 4, 2, 12)?,
        None => {
            let ratio = p.si(&["ratio"])?.unwrap_or(1.0);
            let t = (tp2 as f64 / ratio).round() as i64;
            if !(2..=12).contains(&t) {
                return Err(gen_err(
                    kind,
                    format!("ratio {ratio} gives turns_s outside 1..6"),
                ));
            }
            t
        }
    };
    if stacked && ts2 > tp2 {
        return Err(gen_err(
            kind,
            "xfmr_stacked needs turns_p >= turns_s (the TopMetal2 primary must reach past the secondary's end)",
        ));
    }
    let lead = ceil_to(len_or(&p, &["lead_len", "lead"], 10_000)?, g);
    let halo = ceil_to(len_or(&p, &["halo"], 10_000)?, g);
    let hd = |w: i64| trace_half_diag(w, 2000, g);
    let (pitch, pd) = if stacked {
        let pitch = wmax + s;
        (pitch, 2 * hd(w_p).max(hd(w_s)) + diag_shift(s, g))
    } else {
        let lane = (w_p + w_s) / 2 + s;
        let lane_d = hd(w_p) + hd(w_s) + diag_shift(s, g);
        (2 * lane, 2 * lane_d)
    };
    let d_out = d_out_param(rc, &p, tp2.max(ts2), wmax, pitch, 200_000)?;
    let mut sg = spiral_geom(rc, oct, d_out, wmax, pitch, pd);
    sg.d0 += adj;
    let r_out = sg.r0 + wmax / 2;
    let x_exit = r_out + s + wmax / 2;
    let x_tip = x_exit + wmax / 2 + lead;
    let yo = (wmax + s) / 2;
    let end_left_p = tp2 % 2 == 0;
    let end_left_s_unrot = ts2 % 2 == 0;
    let rot_s: u8 = if stacked { 0 } else { 2 };
    // Actual sides of the exits.
    let end_left_s = if rot_s == 2 {
        !end_left_s_unrot
    } else {
        end_left_s_unrot
    };
    // Lead slot assignment (actual frame).
    let (ys_p, ys_s_act, ye_p, ye_s_act) = if stacked {
        let left_c = 2 + i64::from(end_left_p) + i64::from(end_left_s);
        let right_c = i64::from(!end_left_p) + i64::from(!end_left_s);
        let l = slots(left_c, yo);
        let r = slots(right_c, yo);
        let (mut li, mut ri) = (2usize, 0usize);
        let mut take = |left: bool| {
            if left {
                li += 1;
                l[li - 1]
            } else {
                ri += 1;
                r[ri - 1]
            }
        };
        // On a shared end side the primary must run further along (north on the left, south
        // on the right) than the secondary, whose trace has stopped there.
        let (ye_p, ye_s) = if end_left_p == end_left_s {
            if end_left_p {
                let a = take(true);
                let bb = take(true);
                (a, bb)
            } else {
                let a = take(false);
                let bb = take(false);
                (bb, a)
            }
        } else {
            (take(end_left_p), take(end_left_s))
        };
        (l[0], l[1], ye_p, ye_s)
    } else {
        let left_c = 1 + i64::from(end_left_p) + i64::from(end_left_s);
        let right_c = 1 + i64::from(!end_left_p) + i64::from(!end_left_s);
        let l = slots(left_c, yo);
        let r = slots(right_c, yo);
        let (mut li, mut ri) = (1usize, 1usize);
        let mut take = |left: bool| {
            if left {
                li += 1;
                l[li - 1]
            } else {
                ri += 1;
                r[ri - 1]
            }
        };
        let ye_p = take(end_left_p);
        let ye_s = take(end_left_s);
        (l[0], r[0], ye_p, ye_s)
    };
    // Convert the secondary's actual slots to its unrotated frame.
    let to_unrot = |y: i64| if rot_s == 2 { -y } else { y };
    let path_p = spiral_path(&sg, tp2, w_p, ys_p, ye_p, -x_tip)
        .map_err(|e| gen_err(kind, format!("primary: {e}")))?;
    let path_s = spiral_path(
        &sg,
        ts2,
        w_s,
        to_unrot(ys_s_act),
        to_unrot(ye_s_act),
        -x_tip,
    )
    .map_err(|e| gen_err(kind, format!("secondary: {e}")))?;
    let wp = Winding {
        path: path_p,
        rot: 0,
        metal: m_p.to_owned(),
        w: w_p,
    };
    let ws = Winding {
        path: path_s,
        rot: rot_s,
        metal: m_s.to_owned(),
        w: w_s,
    };
    let mut b = Builder::new();
    let mut terms: Vec<(&str, Side)> = Vec::new();
    let mut ambiguous = false;
    for (wd, under, names) in [(&wp, u_p, ("P1", "P2")), (&ws, u_s, ("P3", "P4"))] {
        let mg = mgds(rc, &wd.metal);
        let pts: Vec<[i64; 2]> = wd.path.pts.iter().map(|q| wd.actual(*q)).collect();
        let min_w = rc.t.metal(&wd.metal).map_or(0, |m| m.width);
        let poly = trace45(&pts, wd.w, min_w, g).map_err(|e| gen_err(kind, e))?;
        ambiguous |= oct && wide_tiers_ambiguous(rc, &wd.metal, std::slice::from_ref(&poly));
        b.polygon(mg, &poly);
        let start = pts[0];
        let start_t = if start[0] < 0 {
            [
                start[0],
                start[1] - wd.w / 2,
                start[0] + wd.w,
                start[1] + wd.w / 2,
            ]
        } else {
            [
                start[0] - wd.w,
                start[1] - wd.w / 2,
                start[0],
                start[1] + wd.w / 2,
            ]
        };
        b.terminal(names.0, mg, start_t);
        terms.push((names.0, if start[0] < 0 { Side::W } else { Side::E }));
        let end = wd.actual(wd.path.end);
        let dir = if end[0] < 0 { -1 } else { 1 };
        let t = underpass_exit(
            rc,
            &mut b,
            &wd.metal,
            &wd.metal,
            under,
            end,
            dir * x_exit,
            dir * x_tip,
            wd.w,
        )?;
        b.terminal(names.1, mg, t);
        terms.push((names.1, if dir < 0 { Side::W } else { Side::E }));
    }
    // Centre taps.
    let mut norm = Norm::default();
    for (wd, key, name, want_top) in [(&wp, "ct_p", "CT_P", true), (&ws, "ct_s", "CT_S", !stacked)]
    {
        if !p.flag(key, false) {
            continue;
        }
        let (tap, frac, side_idx) = if want_top {
            tap_point(&sg, &wd.path, wd.w)
        } else {
            tap_point_bottom(&sg, &wd.path, wd.w)
        }
        .ok_or_else(|| gen_err(kind, format!("{name}: no straight side to tap")))?;
        let tap_act = wd.actual(tap);
        let up = tap_act[1] > 0;
        let sgn = if up { 1 } else { -1 };
        let y_exit = sgn * (r_out + s + wmax / 2);
        let y_tip = sgn * (r_out + s + wmax + lead);
        let mg = mgds(rc, &wd.metal);
        let x = tap_act[0];
        if stacked {
            if side_idx >= sg.per_turn() {
                return Err(gen_err(
                    kind,
                    format!(
                        "{name}: the winding midpoint is not on its outermost turn; xfmr_stacked taps need turns <= 1.5 (use xfmr_planar)"
                    ),
                ));
            }
            b.rect(
                mg,
                [
                    x - wd.w / 2,
                    tap_act[1].min(y_tip),
                    x + wd.w / 2,
                    tap_act[1].max(y_tip),
                ],
            );
        } else {
            let m5 = mgds(rc, "m5");
            b.rect(
                m5,
                [
                    x - wd.w / 2,
                    tap_act[1].min(y_exit) - wd.w / 2,
                    x + wd.w / 2,
                    tap_act[1].max(y_exit) + wd.w / 2,
                ],
            );
            via_stack_fill(rc, &mut b, "m5", &wd.metal, sq(tap_act, wd.w))?;
            via_stack_fill(rc, &mut b, "m5", &wd.metal, sq([x, y_exit], wd.w))?;
            b.rect(
                mg,
                [
                    x - wd.w / 2,
                    (y_exit - sgn * wd.w / 2).min(y_tip),
                    x + wd.w / 2,
                    (y_exit - sgn * wd.w / 2).max(y_tip),
                ],
            );
        }
        let t = if up {
            [x - wd.w / 2, y_tip - wd.w, x + wd.w / 2, y_tip]
        } else {
            [x - wd.w / 2, y_tip, x + wd.w / 2, y_tip + wd.w]
        };
        b.terminal(name, mg, t);
        terms.push((name, if up { Side::N } else { Side::S }));
        norm.set(&format!("{key}_frac"), format!("{frac:.4}"));
    }
    let body = [-(x_exit + wmax / 2), -r_out, x_exit + wmax / 2, r_out];
    let sp = SpiralParams {
        metal: m_p.to_owned(),
        under: u_p.to_owned(),
        w: wmax,
        s,
        oct,
        lead,
        no_fill: p.flag("no_fill", true),
        halo,
        pgs: p.flag("pgs", false),
        guard: p.flag("guard_ring", false),
    };
    let ground = spiral_extras(rc, &p, kind, &mut b, &sp, body, r_out + 5000, &mut norm)?;
    let refs: Vec<&str> = ground.into_iter().collect();
    let ports: Vec<(&str, Side, &[&str])> = terms
        .iter()
        .map(|(n, sd)| (*n, *sd, refs.as_slice()))
        .collect();
    norm.um("w_p", w_p)
        .um("w_s", w_s)
        .um("s", s)
        .um("d_out", d_out)
        .set("turns_p", turns_str(tp2))
        .set("turns_s", turns_str(ts2))
        .set("ratio", format!("{:.4}", tp2 as f64 / ts2 as f64))
        .set("shape", if oct { "oct" } else { "square" })
        .set("metal_p", m_p)
        .set("metal_s", m_s)
        .set("underpass", u_p)
        .flag("ct_p", p.flag("ct_p", false))
        .flag("ct_s", p.flag("ct_s", false))
        .um("lead_len", lead)
        .set("em_ports", encode_ports(&ports));
    if adj > 0 {
        norm.set("oct_d_adjust", um_str(adj));
    }
    Ok((b.finish(rc.pdk, kind, norm.0)?, ambiguous))
}

fn tap_point_bottom(sg: &SpiralGeom, path: &SpiralPath, w: i64) -> Option<([i64; 2], f64, i64)> {
    // Same as `tap_point` on bottom sides.
    let pts = &path.pts[1..=path.spiral_end];
    let total: f64 = crate::rf::arc_len_nm(pts);
    let half = total / 2.0;
    let per = sg.per_turn();
    let bottom = if sg.oct { 6 } else { 3 };
    let mut best: Option<([i64; 2], f64, i64, f64)> = None;
    let mut acc = 0.0;
    for (i, wdw) in pts.windows(2).enumerate() {
        let side = i as i64;
        let seg = crate::rf::arc_len_nm(wdw);
        if side.rem_euclid(per) == bottom && wdw[0][1] == wdw[1][1] {
            let (x0, x1) = (wdw[0][0].min(wdw[1][0]), wdw[0][0].max(wdw[1][0]));
            let (a0, a1) = (x0 + 2 * w, x1 - 2 * w);
            if a0 <= a1 {
                let want = half - acc;
                let sx = (wdw[1][0] - wdw[0][0]).signum();
                let lo = (a1 - wdw[0][0]).abs().min((a0 - wdw[0][0]).abs()) as f64;
                let hi = (a1 - wdw[0][0]).abs().max((a0 - wdw[0][0]).abs()) as f64;
                let along = want.clamp(lo, hi);
                let x = wdw[0][0] + sx * along.round() as i64;
                let x = round_to(x, 2 * sg.g).clamp(a0, a1);
                let at = acc + (x - wdw[0][0]).abs() as f64;
                let err = (at - half).abs();
                if best.is_none_or(|b| err < b.3) {
                    best = Some(([x, wdw[0][1]], at / total, side, err));
                }
            }
        }
        acc += seg;
    }
    best.map(|b| (b.0, b.1, b.2))
}

/// `cap_rfcmim`: RF MIM capacitor. Params `w`, `l` (10 um), `w_feed` (5 um), `lead_len`
/// (10 um), `ground_ring` (1), `bottom_shield` (0), `no_fill` (1), `halo` (5 um). Terminals
/// `PLUS` (TopMetal1, west), `MINUS` (TopMetal1 via Metal5, east), `BN` (substrate ring /
/// shield).
///
/// # Errors
/// Bad parameters.
pub fn cap_rfcmim(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "cap_rfcmim";
    ihp_only(rc, kind)?;
    let p = P::new(kind, params);
    let g = rc.grid;
    let w = ceil_to(len_or(&p, &["w"], 10_000)?.max(1640), 2 * g);
    let l = ceil_to(len_or(&p, &["l"], w)?.max(1640), 2 * g);
    let area_um2 = (w as f64 / 1000.0) * (l as f64 / 1000.0);
    if area_um2 > 5625.0 {
        return Err(gen_err(kind, "MIM area above 5625 um^2 (75 x 75 um)"));
    }
    let wf = ceil_to(len_or(&p, &["w_feed"], 5000)?.max(2000), 2 * g);
    // The TopMetal1 MINUS tip must clear the TopMetal1 top plate by TM1.b (1.64 um).
    let lead = ceil_to(len_or(&p, &["lead_len", "lead"], 10_000)?.max(wf + 2000), g);
    let ring = p.flag("ground_ring", true);
    let shield = p.flag("bottom_shield", false);
    let no_fill = p.flag("no_fill", true);
    let halo = ceil_to(len_or(&p, &["halo"], 5000)?, g);
    let (tm1, m5) = (mgds(rc, "tm1"), mgds(rc, "m5"));
    let mut b = Builder::new();
    let body = [-w / 2, -l / 2, w / 2, l / 2];
    b.rect(MIM, body);
    b.rect(tm1, body);
    // Vmim array: 420 nm cuts at 420 nm spacing, 360 nm MIM enclosure.
    let (cs, csp, enc) = (420, 420, 360);
    let nx = (w - 2 * enc + csp) / (cs + csp);
    let ny = (l - 2 * enc + csp) / (cs + csp);
    let tx = nx * cs + (nx - 1) * csp;
    let ty = ny * cs + (ny - 1) * csp;
    let (ox, oy) = (
        -w / 2 + floor_to((w - tx) / 2, g),
        -l / 2 + floor_to((l - ty) / 2, g),
    );
    for i in 0..nx {
        for j in 0..ny {
            let x = ox + i * (cs + csp);
            let y = oy + j * (cs + csp);
            b.rect(VMIM, [x, y, x + cs, y + cs]);
        }
    }
    let bot = grow(body, 600);
    b.rect(m5, bot);
    // PLUS feed (TopMetal1, west) and MINUS feed (Metal5 east, up to TopMetal1 at the tip).
    let xw = bot[0] - lead;
    b.rect(tm1, [xw, -wf / 2, body[0], wf / 2]);
    let xe = bot[2] + lead;
    b.rect(m5, [bot[2] - 10, -wf / 2, xe, wf / 2]);
    let tip = [xe - wf, -wf / 2, xe, wf / 2];
    via_stack_fill(rc, &mut b, "m5", "tm1", tip)?;
    b.rect(tm1, tip);
    b.terminal("PLUS", tm1, [xw, -wf / 2, xw + wf, wf / 2]);
    b.terminal("MINUS", tm1, tip);
    let mut has_bn = false;
    if ring || shield {
        let gap = ceil_to(len_or(&p, &["gr_gap"], 3000)?, g);
        let inner = grow(bot, gap);
        if ring {
            ptap_ring(rc, &mut b, inner, "BN");
        }
        if shield {
            b.rect(rc.strap, inner);
            if !ring {
                b.terminal("BN", rc.strap, inner);
            }
        }
        has_bn = true;
    }
    if no_fill {
        let all = b.bbox().unwrap_or(bot);
        fill_exclusion(rc, &mut b, all, halo);
    }
    let refs: Vec<&str> = if has_bn { vec!["BN"] } else { Vec::new() };
    let mut norm = Norm::default();
    norm.um("w", w)
        .um("l", l)
        .um("w_feed", wf)
        .um("lead_len", lead)
        .flag("ground_ring", ring)
        .flag("bottom_shield", shield)
        .flag("no_fill", no_fill)
        .um("halo", halo)
        .set(
            "c",
            format!(
                "{:.4}",
                rc.t.stack.devices.mim_cap.as_ref().map_or(1.5, |m| m.3) * area_um2 / 1000.0
            ),
        )
        .set("model", "cap_rfcmim")
        // RustRCX extracts the RF MIM plate as `cap_cmim` (exact `w` / `l`); the layout-bound
        // LVS netlist names that class.
        .set("lvs_model", "cap_cmim")
        .set(
            "em_ports",
            encode_ports(&[("PLUS", Side::W, &refs[..]), ("MINUS", Side::E, &refs[..])]),
        );
    b.finish(rc.pdk, kind, norm.0)
}

/// Pad options shared by `bondpad` and `pad_gsg`.
struct PadSpec {
    size: i64,
    oct: bool,
    passiv: bool,
    m1_shield: bool,
    dc: bool,
}

fn pad_spec(rc: &Recipe, p: &P<'_>, kind: &str) -> EditResult<PadSpec> {
    let g = rc.grid;
    let size = ceil_to(len_or(p, &["pad_size", "size"], 60_000)?, 4 * g);
    if !(10_000..=150_000).contains(&size) {
        return Err(gen_err(kind, "pad_size must be within 10..150 um"));
    }
    let oct = match p.str_or("shape", "square").to_ascii_lowercase().as_str() {
        "square" | "sq" => false,
        "oct" | "octagon" | "octagonal" => true,
        other => {
            return Err(gen_err(
                kind,
                format!("shape must be square or oct, not '{other}'"),
            ));
        }
    };
    let dc = match p.str_or("padtype", "rf").to_ascii_lowercase().as_str() {
        "rf" => false,
        "dc" => true,
        other => {
            return Err(gen_err(
                kind,
                format!("padtype must be rf or dc, not '{other}'"),
            ));
        }
    };
    Ok(PadSpec {
        size,
        oct,
        passiv: p.flag("passiv_open", true),
        m1_shield: p.flag("m1_shield", false),
        dc,
    })
}

/// Draws one pad centred at `c`; returns its inscribed square (terminal landing).
fn draw_pad(rc: &Recipe, b: &mut Builder, c: [i64; 2], ps: &PadSpec) -> EditResult<R> {
    let g = rc.grid;
    let (tm2, tm1) = (mgds(rc, "tm2"), mgds(rc, "tm1"));
    let passiv = rc.t.gds("passiv");
    let dfpad = rc.t.gds("dfpad");
    let r = ps.size / 2;
    let shift = |v: &[[i64; 2]]| -> Vec<[i64; 2]> {
        v.iter().map(|q| [q[0] + c[0], q[1] + c[1]]).collect()
    };
    let shape = |rr: i64, dd: i64| -> Vec<[i64; 2]> {
        if ps.oct {
            shift(&octagon(rr, dd))
        } else {
            shift(&[[-rr, -rr], [rr, -rr], [rr, rr], [-rr, rr]])
        }
    };
    let d = round_to((r as f64 * crate::rf::SQRT2).round() as i64, g);
    b.polygon(tm2, &shape(r, d));
    b.polygon(dfpad, &shape(r, d));
    if ps.passiv {
        let e = 2100;
        b.polygon(passiv, &shape(r - e, d - diag_shift(e, g)));
    }
    let h = if ps.oct {
        floor_to(r.min((d - diag_shift(500, g)) / 2 + 500), g)
    } else {
        r
    };
    let inscribed = [c[0] - h, c[1] - h, c[0] + h, c[1] + h];
    if ps.dc {
        b.polygon(tm1, &shape(r, d));
        via_fill(rc, b, "tm1", "tm2", inscribed)?;
    }
    if ps.m1_shield {
        let e = 1000;
        b.polygon(rc.strap, &shape(r - e, d - diag_shift(e, g)));
    }
    Ok(inscribed)
}

/// `bondpad`: `pad_size` (60 um), `shape` (`square` | `oct`), `padtype` (`rf`: TopMetal2 only,
/// `dc`: TopMetal2 + TopMetal1 with a TopVia2 array), `passiv_open` (1), `m1_shield` (0),
/// `sub` (0: substrate ring + `SUB` terminal), `lead_len` (optional TopMetal2 feed north,
/// >= 7 um for Pad.fR), `w_feed` (10 um), `no_fill` (1), `halo` (5 um). Terminal `PAD`.
///
/// # Errors
/// Bad parameters.
pub fn bondpad(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "bondpad";
    ihp_only(rc, kind)?;
    let p = P::new(kind, params);
    let g = rc.grid;
    let ps = pad_spec(rc, &p, kind)?;
    let tm2 = mgds(rc, "tm2");
    let mut b = Builder::new();
    let ins = draw_pad(rc, &mut b, [0, 0], &ps)?;
    let mut norm = Norm::default();
    let lead = p
        .len_nm(&["lead_len", "lead"])?
        .map(|v| ceil_to(v.max(7000), g));
    let wf = ceil_to(len_or(&p, &["w_feed"], 10_000)?.max(2000), 2 * g);
    let r = ps.size / 2;
    let term = if let Some(lead) = lead {
        let top = r + lead;
        b.rect(tm2, [-wf / 2, r - wf.min(r), wf / 2, top]);
        norm.um("lead_len", lead).um("w_feed", wf);
        [-wf / 2, top - wf, wf / 2, top]
    } else {
        ins
    };
    b.terminal("PAD", tm2, term);
    let sub = p.flag("sub", false);
    let mut refs: Vec<&str> = Vec::new();
    if sub {
        let gap = ceil_to(len_or(&p, &["gr_gap"], 10_000)?, g);
        let inner = grow([-r, -r, r, r], gap);
        ptap_ring(rc, &mut b, inner, "SUB");
        refs.push("SUB");
    }
    let no_fill = p.flag("no_fill", true);
    let halo = ceil_to(len_or(&p, &["halo"], 5000)?, g);
    if no_fill {
        let all = b.bbox().unwrap_or([-r, -r, r, r]);
        fill_exclusion(rc, &mut b, all, halo);
    }
    norm.um("pad_size", ps.size)
        .set("shape", if ps.oct { "oct" } else { "square" })
        .set("padtype", if ps.dc { "dc" } else { "rf" })
        .flag("passiv_open", ps.passiv)
        .flag("m1_shield", ps.m1_shield)
        .flag("sub", sub)
        .flag("no_fill", no_fill)
        .um("halo", halo)
        .set(
            "em_ports",
            encode_ports(&[(
                "PAD",
                if lead.is_some() { Side::N } else { Side::S },
                &refs[..],
            )]),
        );
    b.finish(rc.pdk, kind, norm.0)
}

/// `pad_gsg`: ground-signal-ground probe pads at `pitch` (100 um) with TopMetal2 feeds north
/// (`lead_len` 10 um, `w_feed` 10 um signal, `w_gfeed` 20 um ground). Shares the `bondpad`
/// options. Terminals `G1`, `S`, `G2` at the feed tips.
///
/// # Errors
/// Bad parameters.
pub fn pad_gsg(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "pad_gsg";
    ihp_only(rc, kind)?;
    let p = P::new(kind, params);
    let g = rc.grid;
    let ps = pad_spec(rc, &p, kind)?;
    let pitch = ceil_to(len_or(&p, &["pitch"], 100_000)?, 2 * g);
    if pitch < ps.size + 3500 {
        return Err(gen_err(kind, "pitch must leave >= 3.5 um between pads"));
    }
    let lead = ceil_to(len_or(&p, &["lead_len", "lead"], 10_000)?.max(7000), g);
    let wf = ceil_to(len_or(&p, &["w_feed"], 10_000)?.max(2000), 2 * g);
    let wg = ceil_to(len_or(&p, &["w_gfeed"], 20_000)?.max(2000), 2 * g);
    let tm2 = mgds(rc, "tm2");
    let r = ps.size / 2;
    let mut b = Builder::new();
    let top = r + lead;
    for (name, x, fw) in [("G1", -pitch, wg), ("S", 0, wf), ("G2", pitch, wg)] {
        draw_pad(rc, &mut b, [x, 0], &ps)?;
        let fw = fw.min(if ps.oct { 2 * r * 2 / 5 } else { ps.size });
        let fw = floor_to(fw, 2 * g);
        b.rect(tm2, [x - fw / 2, r - fw.min(r), x + fw / 2, top]);
        b.terminal(name, tm2, [x - fw / 2, top - fw.min(lead), x + fw / 2, top]);
    }
    let sub = p.flag("sub", false);
    if sub {
        let gap = ceil_to(len_or(&p, &["gr_gap"], 10_000)?, g);
        let inner = grow([-pitch - r, -r, pitch + r, r], gap);
        ptap_ring(rc, &mut b, inner, "SUB");
    }
    let no_fill = p.flag("no_fill", true);
    let halo = ceil_to(len_or(&p, &["halo"], 5000)?, g);
    if no_fill {
        let all = b.bbox().unwrap_or([-pitch - r, -r, pitch + r, top]);
        fill_exclusion(rc, &mut b, all, halo);
    }
    let mut norm = Norm::default();
    norm.um("pad_size", ps.size)
        .um("pitch", pitch)
        .um("lead_len", lead)
        .um("w_feed", wf)
        .um("w_gfeed", wg)
        .set("shape", if ps.oct { "oct" } else { "square" })
        .set("padtype", if ps.dc { "dc" } else { "rf" })
        .flag("passiv_open", ps.passiv)
        .flag("m1_shield", ps.m1_shield)
        .flag("sub", sub)
        .flag("no_fill", no_fill)
        .um("halo", halo)
        .set("em_ports", encode_ports(&[("S", Side::N, &["G1", "G2"])]));
    b.finish(rc.pdk, kind, norm.0)
}

/// `pgs`: standalone patterned ground shield. Params `outer_d` (100 um), `slot_w` (1 um),
/// `slot_p` (3 um), `layer` (`Metal1` | `GatPoly`), `no_fill` (1), `halo` (5 um).
/// Terminal `GND` on the Metal1 frame.
///
/// # Errors
/// Bad parameters.
pub fn pgs(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "pgs";
    ihp_only(rc, kind)?;
    let p = P::new(kind, params);
    let g = rc.grid;
    let d = ceil_to(len_or(&p, &["outer_d", "d_out", "d"], 100_000)?, 4 * g);
    if d < 20_000 {
        return Err(gen_err(kind, "outer_d must be >= 20 um"));
    }
    let spec = pgs_spec(rc, &p, kind)?;
    let mut b = Builder::new();
    let f = draw_pgs(rc, &mut b, d / 2, &spec);
    b.terminal("GND", rc.strap, [f[0], f[3] - 2000, f[2], f[3]]);
    let no_fill = p.flag("no_fill", true);
    let halo = ceil_to(len_or(&p, &["halo"], 5000)?, g);
    if no_fill {
        fill_exclusion(rc, &mut b, f, halo);
    }
    let mut norm = Norm::default();
    norm.um("outer_d", d)
        .um("slot_w", spec.slot_w)
        .um("slot_p", spec.slot_p)
        .set(
            "layer",
            if spec.layer == PgsLayer::Metal1 {
                "Metal1"
            } else {
                "GatPoly"
            },
        )
        .flag("no_fill", no_fill)
        .um("halo", halo);
    b.finish(rc.pdk, kind, norm.0)
}
