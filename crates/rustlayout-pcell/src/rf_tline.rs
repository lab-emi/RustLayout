// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! IHP SG13G2 transmission-line PCells (clean-room, Pozar / Simons constructions):
//!
//! - `cpw` (coplanar waveguide), `gcpw` (grounded CPW: CPW + reference plane + via fences) and
//!   `msline` (microstrip over a reference plane), each with the variants `straight`,
//!   `bend_45` (90-degree turn as two 45-degree bends), `bend_miter_90` (single mitred bend),
//!   `tee`, `cross`, `open_stub`, `short_stub` and `meander`.
//! - `coupler_90`: quarter-wave coupled-line hybrid, `style` `edge` (edge-coupled TopMetal2
//!   lines), `broadside` (TopMetal2 over TopMetal1) or `lange` (four interdigitated fingers with
//!   TopMetal1 bridges).
//! - `wilkinson`: equal-split divider with two arms of exact centreline length `len` and a
//!   silicided (`rsil`) or p+ (`rppd`) poly isolation resistor between the outputs.
//!
//! CPW grounds are the CPW outline minus the gap-dilated signal, built from axis-aligned
//! rectangles (45-degree pieces use exact support-line bands); every vertex is on the 5 nm grid.

use std::collections::BTreeMap;

use rustlayout_edit::{EditResult, GeneratedCell};

use crate::builder::{Builder, R, gen_err};
use crate::params::{P, um_str};
use crate::recipe::Recipe;
use crate::rf::{
    Norm, Off, Side, band_path, ceil_to, diag_shift, encode_ports, fill_exclusion, floor_to,
    metal_space, rect_minus, trace_half_diag, trace45, via_stack_fill, wide_tiers_ambiguous,
};
use crate::rf_passive::{ihp_only, len_or, metal_or, mgds};

/// End treatment of a centreline branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Port(&'static str, Side),
    Open,
    Short,
    Joint,
}

#[derive(Debug, Clone)]
struct Branch {
    pts: Vec<[i64; 2]>,
    start: End,
    end: End,
}

/// Rectangle of the axis-aligned segment `a -> b` with half-width `half`, extended by `ea`
/// beyond `a` and `eb` beyond `b`.
fn seg_rect(a: [i64; 2], b: [i64; 2], half: i64, ea: i64, eb: i64) -> R {
    if a[1] == b[1] {
        let (lo, hi, elo, ehi) = if a[0] <= b[0] {
            (a[0], b[0], ea, eb)
        } else {
            (b[0], a[0], eb, ea)
        };
        [lo - elo, a[1] - half, hi + ehi, a[1] + half]
    } else {
        let (lo, hi, elo, ehi) = if a[1] <= b[1] {
            (a[1], b[1], ea, eb)
        } else {
            (b[1], a[1], eb, ea)
        };
        [a[0] - half, lo - elo, a[0] + half, hi + ehi]
    }
}

/// Rectangles covering every branch at half-width `half` with per-end extensions.
fn branch_rects(branches: &[Branch], half: i64, ext: impl Fn(End) -> i64, joint: i64) -> Vec<R> {
    let mut out = Vec::new();
    for br in branches {
        let n = br.pts.len();
        for i in 0..n - 1 {
            let ea = if i == 0 { ext(br.start) } else { joint };
            let eb = if i + 2 == n { ext(br.end) } else { joint };
            out.push(seg_rect(br.pts[i], br.pts[i + 1], half, ea, eb));
        }
    }
    out
}

/// Connected components of a rectangle set (touching or overlapping), each sorted.
fn components(rects: &[R]) -> Vec<Vec<R>> {
    let n = rects.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], i: usize) -> usize {
        let mut r = i;
        while p[r] != r {
            r = p[r];
        }
        let mut c = i;
        while p[c] != r {
            let nx = p[c];
            p[c] = r;
            c = nx;
        }
        r
    }
    for i in 0..n {
        for j in i + 1..n {
            let (a, b) = (rects[i], rects[j]);
            let touch_x = a[0] <= b[2] && b[0] <= a[2];
            let touch_y = a[1] <= b[3] && b[1] <= a[3];
            // Edge contact with positive overlap (corner-only contact does not connect).
            let ov_x = a[0].max(b[0]) < a[2].min(b[2]);
            let ov_y = a[1].max(b[1]) < a[3].min(b[3]);
            if touch_x && touch_y && (ov_x || ov_y) {
                let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                if ri != rj {
                    parent[ri.max(rj)] = ri.min(rj);
                }
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<R>> = BTreeMap::new();
    for (i, r) in rects.iter().enumerate() {
        let root = find(&mut parent, i);
        groups.entry(root).or_default().push(*r);
    }
    let mut v: Vec<Vec<R>> = groups.into_values().collect();
    for g in &mut v {
        g.sort_unstable();
    }
    // Deterministic order: top-most first, then left-most.
    v.sort_by_key(|g| {
        let top = g.iter().map(|r| r[3]).max().unwrap_or(0);
        let left = g.iter().map(|r| r[0]).min().unwrap_or(0);
        (-top, left)
    });
    v
}

fn largest(g: &[R]) -> R {
    g.iter()
        .copied()
        .max_by_key(|r| ((r[2] - r[0]) * (r[3] - r[1]), std::cmp::Reverse(*r)))
        .unwrap_or([0; 4])
}

/// Chamfers the vertex `o` of `ring` by `m` along both adjacent edges.
fn chamfer(ring: &mut Vec<[i64; 2]>, o: [i64; 2], m: i64) {
    let n = ring.len();
    let Some(i) = ring.iter().position(|q| *q == o) else {
        return;
    };
    let a = ring[(i + n - 1) % n];
    let b = ring[(i + 1) % n];
    let toward = |t: [i64; 2]| {
        [
            o[0] + m * (t[0] - o[0]).signum(),
            o[1] + m * (t[1] - o[1]).signum(),
        ]
    };
    let (pa, pb) = (toward(a), toward(b));
    ring.splice(i..=i, [pa, pb]);
}

/// Signal polygon of a Manhattan branch with its bend outer corners mitred by `miter`
/// (fraction of the corner diagonal, 0 = square).
fn signal_poly(
    br: &Branch,
    w: i64,
    min_w: i64,
    g: i64,
    miter: f64,
) -> Result<Vec<[i64; 2]>, String> {
    let mut ring = trace45(&br.pts, w, min_w, g)?;
    if miter > 0.0 {
        let m = floor_to((2.0 * miter * w as f64).round() as i64, g).min(w);
        for i in 1..br.pts.len() - 1 {
            let (p0, c, p1) = (br.pts[i - 1], br.pts[i], br.pts[i + 1]);
            let u1 = [(c[0] - p0[0]).signum(), (c[1] - p0[1]).signum()];
            let u2 = [(p1[0] - c[0]).signum(), (p1[1] - c[1]).signum()];
            if u1[0] * u2[0] + u1[1] * u2[1] != 0 {
                continue;
            }
            let o = [
                c[0] + (w / 2) * (u1[0] - u2[0]),
                c[1] + (w / 2) * (u1[1] - u2[1]),
            ];
            chamfer(&mut ring, o, m);
        }
    }
    Ok(ring)
}

/// Line family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Line {
    Cpw,
    Gcpw,
    Ms,
}

/// `cpw`, `gcpw`, `msline`. Params `w` (10 um), `gap` (CPW slot, default 5 um, raised to the
/// wide-metal spacing), `gnd_w` (20 um), `len` (100 um), `metal` (TopMetal2), `ref_metal`
/// (Metal1), `variant`, `stub_len` (len / 2), `miter` (0.5 for mitred bends), `turns` (meander
/// sections, 2), `mh` (meander height, 40 um), `via_fence_pitch` (gcpw, 20 um, clamped to the
/// stack pitch and to lambda/20 at `f_ghz` = 100 GHz in SiO2), `no_fill` (1), `halo` (5 um).
/// Terminals `P1`, `P2` (+ `P3` tee / cross, `P4` cross) and `GND`, `GND2`, ...
///
/// # Errors
/// Bad parameters.
pub fn tline(
    rc: &Recipe,
    kind: &str,
    params: &BTreeMap<String, String>,
) -> EditResult<GeneratedCell> {
    ihp_only(rc, kind)?;
    let line = match kind {
        "cpw" => Line::Cpw,
        "gcpw" => Line::Gcpw,
        _ => Line::Ms,
    };
    let p = P::new(kind, params);
    let g = rc.grid;
    let metal = metal_or(rc, &p, kind, "metal", "tm2")?;
    let refm = metal_or(rc, &p, kind, "ref_metal", "m1")?;
    if rc.t.metal_index(&refm) >= rc.t.metal_index(&metal) {
        return Err(gen_err(kind, "ref_metal must be below the signal metal"));
    }
    let mr = rc.t.metal(&metal).ok_or_else(|| gen_err(kind, "metal"))?;
    let w = ceil_to(len_or(&p, &["w"], 10_000)?.max(mr.width), 2 * g);
    let gnd_w = ceil_to(len_or(&p, &["gnd_w"], 20_000)?.max(mr.width), 2 * g);
    let widest = if line == Line::Ms { w } else { w.max(gnd_w) };
    let gap = ceil_to(
        len_or(&p, &["gap", "s"], 5000)?
            .max(mr.space)
            .max(metal_space(rc, &metal, widest)),
        g,
    );
    let len = ceil_to(len_or(&p, &["len", "l"], 100_000)?, 2 * g);
    let variant = p.str_or("variant", "straight").to_ascii_lowercase();
    let stub = ceil_to(len_or(&p, &["stub_len"], len / 2)?, 2 * g);
    let miter: f64 = p.si(&["miter"])?.unwrap_or(0.5).clamp(0.0, 1.0);
    let no_fill = p.flag("no_fill", true);
    let halo = ceil_to(len_or(&p, &["halo"], 5000)?, g);
    let hl = len / 2;
    let span = w / 2 + gap + gnd_w;
    let mut branches: Vec<Branch> = Vec::new();
    let mut diag_variant = false;
    let mut mitred = false;
    match variant.as_str() {
        "straight" => branches.push(Branch {
            pts: vec![[-hl, 0], [hl, 0]],
            start: End::Port("P1", Side::W),
            end: End::Port("P2", Side::E),
        }),
        "bend_miter_90" | "miter_90" | "bend_90" => {
            mitred = variant != "bend_90";
            branches.push(Branch {
                pts: vec![[-hl, 0], [0, 0], [0, hl]],
                start: End::Port("P1", Side::W),
                end: End::Port("P2", Side::N),
            });
        }
        "bend_45" => {
            diag_variant = true;
            let c = ceil_to(len_or(&p, &["chamfer"], 2 * span)?, 2 * g);
            branches.push(Branch {
                pts: vec![[-hl - c, 0], [-c, 0], [0, c], [0, c + hl]],
                start: End::Port("P1", Side::W),
                end: End::Port("P2", Side::N),
            });
        }
        "tee" | "open_stub" | "short_stub" => {
            branches.push(Branch {
                pts: vec![[-hl, 0], [hl, 0]],
                start: End::Port("P1", Side::W),
                end: End::Port("P2", Side::E),
            });
            let end = match variant.as_str() {
                "tee" => End::Port("P3", Side::N),
                "open_stub" => End::Open,
                _ => End::Short,
            };
            branches.push(Branch {
                pts: vec![[0, 0], [0, stub]],
                start: End::Joint,
                end,
            });
        }
        "cross" => {
            branches.push(Branch {
                pts: vec![[-hl, 0], [hl, 0]],
                start: End::Port("P1", Side::W),
                end: End::Port("P2", Side::E),
            });
            branches.push(Branch {
                pts: vec![[0, -stub], [0, stub]],
                start: End::Port("P4", Side::S),
                end: End::Port("P3", Side::N),
            });
        }
        "meander" => {
            mitred = true;
            let n = p.int(&["turns", "sections"], 2, 1, 32)?;
            let mh = ceil_to(len_or(&p, &["mh"], 40_000)?, 2 * g);
            let pitch = ceil_to(2 * span.max(w + gap), 2 * g);
            let lead = ceil_to(len_or(&p, &["lead_len"], 2 * span)?, 2 * g);
            let mut pts = vec![[0, 0], [lead, 0]];
            let mut x = lead;
            for k in 0..n {
                let up = k % 2 == 0;
                let y = if up { mh } else { 0 };
                pts.push([x, y]);
                x += pitch;
                pts.push([x, y]);
                pts.push([x, 0]);
                if k + 1 < n {
                    x += pitch;
                    pts.push([x, 0]);
                }
            }
            pts.push([x + lead, 0]);
            // Centre the meander on x = 0.
            let mid = (x + lead) / 2;
            let mid = floor_to(mid, g);
            let pts: Vec<[i64; 2]> = pts.into_iter().map(|q| [q[0] - mid, q[1]]).collect();
            let mut dedup: Vec<[i64; 2]> = Vec::new();
            for q in pts {
                if dedup.last() != Some(&q) {
                    dedup.push(q);
                }
            }
            branches.push(Branch {
                pts: dedup,
                start: End::Port("P1", Side::W),
                end: End::Port("P2", Side::E),
            });
        }
        other => {
            return Err(gen_err(
                kind,
                format!(
                    "variant must be straight, bend_45, bend_miter_90, tee, cross, open_stub, short_stub or meander, not '{other}'"
                ),
            ));
        }
    }
    let mg = mgds(rc, &metal);
    let rg = mgds(rc, &refm);
    let mut b = Builder::new();
    let mut ports: Vec<(&'static str, Side)> = Vec::new();
    let mut sig_polys = Vec::new();
    let miter_f = if mitred { miter } else { 0.0 };
    for br in &branches {
        let poly = signal_poly(br, w, mr.width, g, miter_f).map_err(|e| gen_err(kind, e))?;
        b.polygon(mg, &poly);
        sig_polys.push(poly);
        for (end, at, nb) in [
            (br.start, br.pts[0], br.pts[1]),
            (br.end, br.pts[br.pts.len() - 1], br.pts[br.pts.len() - 2]),
        ] {
            if let End::Port(name, side) = end {
                let d = [(at[0] - nb[0]).signum(), (at[1] - nb[1]).signum()];
                let inner = [at[0] - d[0] * w, at[1] - d[1] * w];
                let r = [
                    at[0].min(inner[0]) - if d[0] == 0 { w / 2 } else { 0 },
                    at[1].min(inner[1]) - if d[1] == 0 { w / 2 } else { 0 },
                    at[0].max(inner[0]) + if d[0] == 0 { w / 2 } else { 0 },
                    at[1].max(inner[1]) + if d[1] == 0 { w / 2 } else { 0 },
                ];
                b.terminal(name, mg, r);
                ports.push((name, side));
            }
        }
    }
    let mut ground_names: Vec<String> = Vec::new();
    let mut ground_rects: Vec<R> = Vec::new();
    if diag_variant {
        // 45-degree bend: grounds are exact support-line bands.
        let br = &branches[0];
        let ks = trace_half_diag(w, mr.width, g);
        let s_in = Off {
            axis: w / 2 + gap,
            diag: ks + diag_shift(gap, g),
        };
        let s_out = Off {
            axis: span,
            diag: s_in.diag + diag_shift(gnd_w, g),
        };
        if line != Line::Ms {
            let left = band_path(&br.pts, s_out, s_in).map_err(|e| gen_err(kind, e))?;
            let right =
                band_path(&br.pts, s_in.neg(), s_out.neg()).map_err(|e| gen_err(kind, e))?;
            for (i, poly) in [left, right].into_iter().enumerate() {
                b.polygon(mg, &poly);
                let bb = crate::builder::ring_bbox(&poly);
                // Terminal on the straight first arm.
                let y0 = if i == 0 { w / 2 + gap } else { -span };
                let t = [bb[0], y0, bb[0] + gnd_w.min(10_000), y0 + gnd_w];
                let name = if i == 0 {
                    "GND".to_owned()
                } else {
                    "GND2".to_owned()
                };
                b.terminal(&name, mg, t);
                ground_names.push(name);
            }
        }
        let plane = band_path(&br.pts, s_out, s_out.neg()).map_err(|e| gen_err(kind, e))?;
        if line != Line::Cpw {
            b.polygon(rg, &plane);
            if line == Line::Ms {
                let bb = crate::builder::ring_bbox(&plane);
                b.terminal("GND", rg, [bb[0], -span, bb[0] + 2000, span]);
                ground_names.push("GND".into());
            }
        }
        if line == Line::Gcpw {
            // Fences along the straight arms' ground centrelines.
            let fp = fence_pitch(rc, &p)?;
            let pad = 2000;
            let yc = w / 2 + gap + gnd_w / 2;
            let x0 = br.pts[0][0];
            let x1 = br.pts[1][0];
            let mut x = x0 + pad;
            while x + pad / 2 <= x1 - span {
                for y in [yc, -yc] {
                    via_stack_fill(
                        rc,
                        &mut b,
                        &refm,
                        &metal,
                        [x - pad / 2, y - pad / 2, x + pad / 2, y + pad / 2],
                    )?;
                }
                x += fp;
            }
            let ytop = br.pts[3][1];
            let mut y = br.pts[2][1] + span;
            while y + pad / 2 <= ytop - pad {
                for xc in [-yc, yc] {
                    via_stack_fill(
                        rc,
                        &mut b,
                        &refm,
                        &metal,
                        [xc - pad / 2, y - pad / 2, xc + pad / 2, y + pad / 2],
                    )?;
                }
                y += fp;
            }
        }
    } else {
        let slot_ext = |e: End| match e {
            End::Port(..) | End::Short => 0,
            End::Open => gap,
            End::Joint => w / 2 + gap,
        };
        let out_ext = |e: End| match e {
            End::Port(..) => 0,
            End::Open => gap + gnd_w,
            End::Short => gnd_w,
            End::Joint => span,
        };
        let slots = branch_rects(&branches, w / 2 + gap, slot_ext, w / 2 + gap);
        let outer = branch_rects(&branches, span, out_ext, span);
        if line != Line::Ms {
            for o in &outer {
                for piece in rect_minus(*o, &slots) {
                    ground_rects.push(piece);
                }
            }
            ground_rects.sort_unstable();
            ground_rects.dedup();
            for r in &ground_rects {
                b.rect(mg, *r);
            }
            for (i, comp) in components(&ground_rects).iter().enumerate() {
                let name = if i == 0 {
                    "GND".to_owned()
                } else {
                    format!("GND{}", i + 1)
                };
                b.terminal(&name, mg, largest(comp));
                ground_names.push(name);
            }
        }
        if line != Line::Cpw {
            for o in &outer {
                b.rect(rg, *o);
            }
            if line == Line::Ms {
                b.terminal("GND", rg, largest(&outer));
                ground_names.push("GND".into());
            }
        }
        if line == Line::Gcpw {
            let fp = fence_pitch(rc, &p)?;
            let pad = 2000;
            let mut cand: Vec<[i64; 2]> = Vec::new();
            for r in &ground_rects {
                let (wx, wy) = (r[2] - r[0], r[3] - r[1]);
                if wx.min(wy) < pad + 2 * 500 {
                    continue;
                }
                if wx >= wy {
                    let yc = floor_to((r[1] + r[3]) / 2, g);
                    let n = (wx - pad - 1000) / fp + 1;
                    let x0 = r[0] + floor_to((wx - (n - 1) * fp) / 2, g);
                    for k in 0..n {
                        cand.push([x0 + k * fp, yc]);
                    }
                } else {
                    let xc = floor_to((r[0] + r[2]) / 2, g);
                    let n = (wy - pad - 1000) / fp + 1;
                    let y0 = r[1] + floor_to((wy - (n - 1) * fp) / 2, g);
                    for k in 0..n {
                        cand.push([xc, y0 + k * fp]);
                    }
                }
            }
            // Pieces of one ground overlap: keep a deterministic subset whose stacked pads
            // stay one TopMetal1 spacing apart.
            cand.sort_unstable();
            cand.dedup();
            let keep_d = pad + 1640;
            let mut kept: Vec<[i64; 2]> = Vec::new();
            for c in cand {
                if kept
                    .iter()
                    .all(|k| (k[0] - c[0]).abs() >= keep_d || (k[1] - c[1]).abs() >= keep_d)
                {
                    kept.push(c);
                }
            }
            for c in kept {
                via_stack_fill(
                    rc,
                    &mut b,
                    &refm,
                    &metal,
                    [
                        c[0] - pad / 2,
                        c[1] - pad / 2,
                        c[0] + pad / 2,
                        c[1] + pad / 2,
                    ],
                )?;
            }
        }
        if variant == "short_stub" && line == Line::Ms {
            // Short the stub end to the reference plane.
            let top = stub;
            via_stack_fill(rc, &mut b, &refm, &metal, [-w / 2, top - w, w / 2, top])?;
        }
    }
    if wide_tiers_ambiguous(rc, &metal, &sig_polys) {
        return Err(gen_err(
            kind,
            "a 45-degree signal edge falls in the wide-metal body window; change len or chamfer by a few um",
        ));
    }
    if no_fill {
        let all = b.bbox().unwrap_or([-hl, -span, hl, span]);
        fill_exclusion(rc, &mut b, all, halo);
    }
    let refs: Vec<&str> = ground_names.iter().map(String::as_str).collect();
    let port_list: Vec<(&str, Side, &[&str])> = ports
        .iter()
        .map(|(n, s)| (*n, *s, refs.as_slice()))
        .collect();
    let total: f64 = branches
        .iter()
        .map(|br| crate::rf::arc_len_nm(&br.pts))
        .sum();
    let (ax, dg) = branches
        .iter()
        .map(|br| crate::rf::arc_len(&br.pts))
        .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    let mut norm = Norm::default();
    norm.um("w", w)
        .um("gap", gap)
        .um("gnd_w", gnd_w)
        .um("len", len)
        .set("variant", &variant)
        .set("metal", &metal)
        .set("ref_metal", &refm)
        .flag("no_fill", no_fill)
        .um("halo", halo)
        .set("centerline_axis_nm", ax)
        .set("centerline_diag_steps", dg)
        .set("centerline_um", format!("{:.4}", total / 1000.0))
        .set("em_ports", encode_ports(&port_list));
    if matches!(
        variant.as_str(),
        "tee" | "cross" | "open_stub" | "short_stub"
    ) {
        norm.um("stub_len", stub);
    }
    if mitred {
        norm.set("miter", format!("{miter:.3}"));
    }
    if line == Line::Gcpw {
        norm.um("via_fence_pitch", fence_pitch(rc, &p)?);
    }
    b.finish(rc.pdk, kind, norm.0)
}

/// Via-fence pitch: requested pitch, at most lambda/20 at `f_ghz` in SiO2 (eps_r 4.1), at least
/// the stacked-pad pitch (2 um pad + 1.64 um TopMetal1 spacing).
pub(crate) fn fence_pitch(rc: &Recipe, p: &P<'_>) -> EditResult<i64> {
    let g = rc.grid;
    let req = len_or(p, &["via_fence_pitch", "fence_pitch"], 20_000)?;
    let f = p.si(&["f_ghz"])?.unwrap_or(100.0);
    let lambda_nm = 299_792_458.0 / (f * 1e9 * 4.1_f64.sqrt()) * 1e9;
    let max = (lambda_nm / 20.0).floor() as i64;
    Ok(ceil_to(req.min(max).max(3640), 2 * g))
}

/// `coupler_90`: quarter-wave coupled-line 90-degree hybrid. Params `style` (`edge` |
/// `broadside` | `lange`), `w` (5 um), `s` (coupling gap, 2 um; edge / lange), `len` (coupled
/// length, 200 um), `lead_len` (20 um), `ref_plane` (1: Metal1 reference plane + `GND`),
/// `no_fill`, `halo`. Ports: `P1` input (A west), `P2` through (A east), `P3` coupled (B west),
/// `P4` isolated (B east).
///
/// # Errors
/// Bad parameters.
pub fn coupler_90(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "coupler_90";
    ihp_only(rc, kind)?;
    let p = P::new(kind, params);
    let g = rc.grid;
    let style = p.str_or("style", "edge").to_ascii_lowercase();
    let w = ceil_to(len_or(&p, &["w"], 5000)?.max(2000), 2 * g);
    let s = ceil_to(
        len_or(&p, &["s", "gap"], 2000)?
            .max(2000)
            .max(metal_space(rc, "tm2", w)),
        2 * g,
    );
    let len = ceil_to(len_or(&p, &["len", "l"], 200_000)?, 2 * g);
    let lead = ceil_to(len_or(&p, &["lead_len", "lead"], 20_000)?.max(2 * w), 2 * g);
    let no_fill = p.flag("no_fill", true);
    let halo = ceil_to(len_or(&p, &["halo"], 5000)?, g);
    let ref_plane = p.flag("ref_plane", true);
    let (tm2, tm1) = (mgds(rc, "tm2"), mgds(rc, "tm1"));
    let mut b = Builder::new();
    let hl = len / 2;
    let mut tm2_polys = Vec::new();
    let tip = |b: &mut Builder, name: &str, layer, at: [i64; 2], east: bool, w: i64| {
        let r = if east {
            [at[0] - w, at[1] - w / 2, at[0], at[1] + w / 2]
        } else {
            [at[0], at[1] - w / 2, at[0] + w, at[1] + w / 2]
        };
        b.terminal(name, layer, r);
    };
    match style.as_str() {
        "edge" | "broadside" => {
            let broad = style == "broadside";
            let ya = if broad { 0 } else { (w + s) / 2 };
            let bo = ceil_to(2 * w + s, 2 * g);
            let path_a = vec![
                [-hl - bo - lead, ya + bo],
                [-hl - bo, ya + bo],
                [-hl, ya],
                [hl, ya],
                [hl + bo, ya + bo],
                [hl + bo + lead, ya + bo],
            ];
            let path_b: Vec<[i64; 2]> = path_a.iter().map(|q| [q[0], -q[1]]).collect();
            let pa = trace45(&path_a, w, 2000, g).map_err(|e| gen_err(kind, e))?;
            let pb = trace45(&path_b, w, if broad { 1640 } else { 2000 }, g)
                .map_err(|e| gen_err(kind, e))?;
            b.polygon(tm2, &pa);
            let lb = if broad { tm1 } else { tm2 };
            b.polygon(lb, &pb);
            tm2_polys.push(pa);
            if !broad {
                tm2_polys.push(pb);
            }
            let xe = hl + bo + lead;
            tip(&mut b, "P1", tm2, [-xe, ya + bo], false, w);
            tip(&mut b, "P2", tm2, [xe, ya + bo], true, w);
            tip(&mut b, "P3", lb, [-xe, -ya - bo], false, w);
            tip(&mut b, "P4", lb, [xe, -ya - bo], true, w);
        }
        "lange" => {
            // Fingers f0..f3 top to bottom; A = f0 + f2, B = f1 + f3.
            let pf = w + s;
            let y = |i: i64| (3 * pf) / 2 - i * pf;
            let sb = s.max(2000);
            let wb = w;
            let xv = w / 2 + 500;
            // West: A bar joins f0/f2 beyond the f1/f3 ends; B bridge (TopMetal1) under f2.
            let xbw = -hl - sb - wb;
            for i in [0, 2] {
                b.rect(tm2, [xbw, y(i) - w / 2, hl, y(i) + w / 2]);
            }
            for i in [1, 3] {
                b.rect(tm2, [-hl, y(i) - w / 2, hl + sb + wb, y(i) + w / 2]);
            }
            b.rect(tm2, [xbw, y(2) - w / 2, xbw + wb, y(0) + w / 2]);
            // East: B bar joins f1/f3 beyond the f0/f2 ends; A bridge under f1.
            let xbe = hl + sb;
            b.rect(tm2, [xbe, y(3) - w / 2, xbe + wb, y(1) + w / 2]);
            let bridge = |b: &mut Builder, x: i64, ia: i64, ib: i64| -> EditResult<()> {
                b.rect(tm1, [x - w / 2, y(ib) - w / 2, x + w / 2, y(ia) + w / 2]);
                for i in [ia, ib] {
                    via_stack_fill(
                        rc,
                        b,
                        "tm1",
                        "tm2",
                        [x - w / 2, y(i) - w / 2, x + w / 2, y(i) + w / 2],
                    )?;
                }
                Ok(())
            };
            bridge(&mut b, -hl + xv, 1, 3)?;
            bridge(&mut b, hl - xv, 0, 2)?;
            // Leads: P1 from the west A bar, P3 from f3 extended west, P2 from f0 extended east,
            // P4 from the east B bar.
            let xw = xbw - lead;
            let xe = xbe + wb + lead;
            b.rect(tm2, [xw, y(1) - w / 2, xbw, y(1) + w / 2]);
            b.rect(tm2, [xw, y(3) - w / 2, -hl, y(3) + w / 2]);
            b.rect(tm2, [hl, y(0) - w / 2, xe, y(0) + w / 2]);
            b.rect(tm2, [xbe + wb, y(2) - w / 2, xe, y(2) + w / 2]);
            tip(&mut b, "P1", tm2, [xw, y(1)], false, w);
            tip(&mut b, "P3", tm2, [xw, y(3)], false, w);
            tip(&mut b, "P2", tm2, [xe, y(0)], true, w);
            tip(&mut b, "P4", tm2, [xe, y(2)], true, w);
        }
        other => {
            return Err(gen_err(
                kind,
                format!("style must be edge, broadside or lange, not '{other}'"),
            ));
        }
    }
    if wide_tiers_ambiguous(rc, "tm2", &tm2_polys) {
        return Err(gen_err(
            kind,
            "a 45-degree lead edge falls in the wide-metal body window; change w or lead_len",
        ));
    }
    let mut refs: Vec<&str> = Vec::new();
    if ref_plane {
        let bb = b.bbox().unwrap_or([0; 4]);
        let plane = [bb[0], bb[1] - 5000, bb[2], bb[3] + 5000];
        b.rect(rc.strap, plane);
        b.terminal("GND", rc.strap, plane);
        refs.push("GND");
    }
    if no_fill {
        let all = b.bbox().unwrap_or([0; 4]);
        fill_exclusion(rc, &mut b, all, halo);
    }
    let (wsts, wste) = (Side::W, Side::E);
    let mut norm = Norm::default();
    norm.set("style", &style)
        .um("w", w)
        .um("s", s)
        .um("len", len)
        .um("lead_len", lead)
        .flag("ref_plane", ref_plane)
        .flag("no_fill", no_fill)
        .um("halo", halo)
        .set(
            "em_ports",
            encode_ports(&[
                ("P1", wsts, &refs[..]),
                ("P2", wste, &refs[..]),
                ("P3", wsts, &refs[..]),
                ("P4", wste, &refs[..]),
            ]),
        );
    b.finish(rc.pdk, kind, norm.0)
}

/// `wilkinson`: equal-split divider. Params `w` (arm width, 5 um), `w_in` (input / output line
/// width, 10 um), `len` (arm centreline length from the junction to the output node, default
/// 300 um), `lead_len` (20 um), `r_iso` (100 ohm), `r_model` (`rsil` | `rppd`), `r_w` (1 um)
/// or `r_l`, `ref_plane` (1), `no_fill`, `halo`. Ports `P1` (input, west), `P2`, `P3`
/// (outputs, east).
///
/// # Errors
/// Bad parameters, an arm length too short for the resistor, or a resistor below one square.
pub fn wilkinson(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "wilkinson";
    ihp_only(rc, kind)?;
    let p = P::new(kind, params);
    let g = rc.grid;
    let w = ceil_to(len_or(&p, &["w"], 5000)?.max(2000), 2 * g);
    let w_in = ceil_to(len_or(&p, &["w_in"], 10_000)?.max(2000), 2 * g);
    let len = ceil_to(len_or(&p, &["len", "l"], 300_000)?, 2 * g);
    let lead = ceil_to(len_or(&p, &["lead_len", "lead"], 20_000)?.max(w_in), 2 * g);
    let model = p.str_or("r_model", "rsil").to_ascii_lowercase();
    if model != "rsil" && model != "rppd" {
        return Err(gen_err(kind, "r_model must be rsil or rppd"));
    }
    let mut rp = BTreeMap::new();
    rp.insert("w".to_owned(), p.str_or("r_w", "1").to_owned());
    match (p.raw("r_l"), p.si(&["r_iso", "r"])?) {
        (Some(l), _) => {
            rp.insert("l".to_owned(), l.to_owned());
        }
        (None, r) => {
            rp.insert("r".to_owned(), format!("{}", r.unwrap_or(100.0)));
        }
    }
    let res = crate::passive::resistor(rc, &model, &model, &rp)?;
    let rmeta = res
        .cell
        .generator
        .clone()
        .map(|m| m.params)
        .unwrap_or_default();
    let (rb, plus, minus) = {
        let bb = res
            .cell
            .shapes
            .iter()
            .filter_map(|s| match s.geom {
                rustlayout_edit::Geometry::Rect { x0, y0, x1, y1 } => Some([x0, y0, x1, y1]),
                _ => None,
            })
            .fold([i64::MAX, i64::MAX, i64::MIN, i64::MIN], |a, r| {
                [
                    a[0].min(r[0]),
                    a[1].min(r[1]),
                    a[2].max(r[2]),
                    a[3].max(r[3]),
                ]
            });
        let t = |n: &str| {
            res.cell
                .terminals
                .iter()
                .find(|t| t.name == n)
                .map(|t| t.rect)
        };
        (
            bb,
            t("PLUS").ok_or_else(|| gen_err(kind, "resistor PLUS"))?,
            t("MINUS").ok_or_else(|| gen_err(kind, "resistor MINUS"))?,
        )
    };
    let res_h = rb[3] - rb[1];
    let tm2 = mgds(rc, "tm2");
    // Outputs at y = +-yo; arms: J -> north to Y -> east to X1 -> south to yo.
    let yo = ceil_to(res_h / 2 + 2500 + w / 2, 2 * g);
    let ytop = yo + 2 * w + 4000;
    let x1 = len - 2 * ytop + yo;
    if x1 < w + 4000 {
        return Err(gen_err(
            kind,
            format!(
                "len too short (needs >= {} um)",
                um_str(2 * ytop - yo + w + 4000)
            ),
        ));
    }
    let mut b = Builder::new();
    let xt = x1 + lead;
    let arm_u = vec![[0, 0], [0, ytop], [x1, ytop], [x1, yo], [xt, yo]];
    let arm_l: Vec<[i64; 2]> = arm_u.iter().map(|q| [q[0], -q[1]]).collect();
    let mut polys = Vec::new();
    for arm in [&arm_u, &arm_l] {
        let poly = trace45(arm, w, 2000, g).map_err(|e| gen_err(kind, e))?;
        b.polygon(tm2, &poly);
        polys.push(poly);
    }
    // Input line.
    b.rect(tm2, [-lead, -w_in / 2, w / 2, w_in / 2]);
    // Output widening to w_in after the node.
    let xo = x1 + w / 2 + 2000;
    for sgn in [1, -1] {
        let yc = sgn * yo;
        b.rect(tm2, [xo, yc - w_in / 2, xt, yc + w_in / 2]);
    }
    // Isolation resistor centred at (x1, 0) with M2 straps to M2->TM2 stacks under the nodes.
    let tx = floor_to(x1 - (rb[0] + rb[2]) / 2, g);
    let ty = floor_to(-(rb[1] + rb[3]) / 2, g);
    for s in &res.cell.shapes {
        if let rustlayout_edit::Geometry::Rect {
            x0,
            y0,
            x1: xx1,
            y1,
        } = s.geom
        {
            b.rect((s.layer, s.purpose), [x0 + tx, y0 + ty, xx1 + tx, y1 + ty]);
        }
    }
    let bus = rc.bus;
    let sw = rc.bus_w.max(300);
    for (t, sgn) in [(minus, 1i64), (plus, -1i64)] {
        let cx = floor_to((t[0] + t[2]) / 2 + tx, g);
        let cy = (t[1] + t[3]) / 2 + ty;
        let node = [x1, sgn * yo];
        let pads = crate::via::stack_at(rc, &mut b, node[0], node[1], &rc.bus_name, "tm2", 1, 1)?;
        let m2pad = pads.first().map_or([0; 4], |q| q.1);
        // M2 strap from the resistor terminal bar up / down to the stack's M2 pad.
        let _ = cx;
        b.rect(
            bus,
            [
                node[0] - sw / 2,
                cy.min(m2pad[1]),
                node[0] + sw / 2,
                cy.max(m2pad[3]),
            ],
        );
    }
    let ambiguous = wide_tiers_ambiguous(rc, "tm2", &polys);
    if ambiguous {
        return Err(gen_err(
            kind,
            "arm geometry falls in the wide-metal body window; adjust len",
        ));
    }
    b.terminal("P1", tm2, [-lead, -w_in / 2, -lead + w_in, w_in / 2]);
    b.terminal("P2", tm2, [xt - w_in, yo - w_in / 2, xt, yo + w_in / 2]);
    b.terminal("P3", tm2, [xt - w_in, -yo - w_in / 2, xt, -yo + w_in / 2]);
    let mut refs: Vec<&str> = Vec::new();
    let ref_plane = p.flag("ref_plane", true);
    if ref_plane {
        let bb = b.bbox().unwrap_or([0; 4]);
        let plane = [bb[0], bb[1] - 5000, bb[2], bb[3] + 5000];
        // Keep the plane 2 um away from the resistor (its Metal1 heads).
        let keep = [
            rb[0] + tx - 2000,
            rb[1] + ty - 2000,
            rb[2] + tx + 2000,
            rb[3] + ty + 2000,
        ];
        let pieces = rect_minus(plane, &[keep]);
        for r in &pieces {
            b.rect(rc.strap, *r);
        }
        let big = largest(&pieces);
        b.terminal("GND", rc.strap, big);
        refs.push("GND");
    }
    let no_fill = p.flag("no_fill", true);
    let halo = ceil_to(len_or(&p, &["halo"], 5000)?, g);
    if no_fill {
        let all = b.bbox().unwrap_or([0; 4]);
        fill_exclusion(rc, &mut b, all, halo);
    }
    let arm_len = crate::rf::arc_len(&arm_u[..4]);
    let mut norm = Norm::default();
    norm.um("w", w)
        .um("w_in", w_in)
        .um("len", len)
        .set("arm_len_nm", arm_len.0)
        .um("lead_len", lead)
        .set("r_model", &model)
        .set("r_iso", rmeta.get("r").cloned().unwrap_or_default())
        .set("r_w", rmeta.get("w").cloned().unwrap_or_default())
        .set("r_l", rmeta.get("l").cloned().unwrap_or_default())
        .flag("ref_plane", ref_plane)
        .flag("no_fill", no_fill)
        .um("halo", halo)
        .set(
            "em_ports",
            encode_ports(&[
                ("P1", Side::W, &refs[..]),
                ("P2", Side::E, &refs[..]),
                ("P3", Side::E, &refs[..]),
            ]),
        );
    b.finish(rc.pdk, kind, norm.0)
}
