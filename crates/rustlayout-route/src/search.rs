// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Per-net blocking maps (exact spacing to every obstacle, with merge-or-space semantics for
//! same-net geometry) and a deterministic multi-source A* over the track grid.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rustlayout_tech::geom::{Rect, gap, touches};

use crate::world::{World, shares_edge};

/// Blocking maps of one net (indexed like [`World::idx`]).
#[derive(Debug, Clone)]
pub(crate) struct Blocks {
    /// A via pad centred on the node would violate spacing.
    pub pad: Vec<bool>,
    /// The wire from the node to its `+x` neighbour would violate spacing.
    pub eh: Vec<bool>,
    /// The wire from the node to its `+y` neighbour would violate spacing.
    pub ev: Vec<bool>,
}

/// Open interval `(lo, hi)` of node coordinates mapped to clamped node indices.
fn span(lo: i64, hi: i64, p: i64, base: i64, n: usize) -> Option<(usize, usize)> {
    let a = lo.div_euclid(p) + 1;
    let b = (hi + p - 1).div_euclid(p) - 1;
    let a = (a - base).max(0);
    let b = (b - base).min(n as i64 - 1);
    (a <= b).then(|| {
        (
            usize::try_from(a).unwrap_or(0),
            usize::try_from(b).unwrap_or(0),
        )
    })
}

fn conflicts(r: Rect, o: Rect, s: i64, own: bool) -> bool {
    let (gx, gy) = gap(r, o);
    if gx >= s || gy >= s {
        return false;
    }
    !(own && touches(r, o) && shares_edge(r, o))
}

impl Blocks {
    /// Builds the blocking maps of `net`.
    pub fn new(w: &World, net: &str) -> Self {
        let total = w.plane() * w.layers.len();
        let mut b = Self {
            pad: vec![false; total],
            eh: vec![false; total],
            ev: vec![false; total],
        };
        let p = w.pitch;
        let h = w.width / 2;
        for (k, layer) in w.layers.iter().enumerate() {
            let hp = layer.pad / 2;
            for o in &w.obs[k] {
                let own = o.net.as_deref() == Some(net);
                let s = o.space.max(layer.space);
                let r = o.rect;
                // Pads.
                if let (Some((ia, ib)), Some((ja, jb))) = (
                    span(r[0] - s - hp, r[2] + s + hp, p, w.i0, w.nx),
                    span(r[1] - s - hp, r[3] + s + hp, p, w.j0, w.ny),
                ) {
                    for j in ja..=jb {
                        for i in ia..=ib {
                            let n = w.idx(k, i, j);
                            if b.pad[n] {
                                continue;
                            }
                            let [x, y] = w.xy(i, j);
                            if conflicts([x - hp, y - hp, x + hp, y + hp], r, s, own) {
                                b.pad[n] = true;
                            }
                        }
                    }
                }
                // Horizontal edges (node i -> i + 1).
                if let (Some((ia, ib)), Some((ja, jb))) = (
                    span(r[0] - s - h - p, r[2] + s + h, p, w.i0, w.nx),
                    span(r[1] - s - h, r[3] + s + h, p, w.j0, w.ny),
                ) {
                    for j in ja..=jb {
                        for i in ia..=ib {
                            let n = w.idx(k, i, j);
                            if b.eh[n] {
                                continue;
                            }
                            let [x, y] = w.xy(i, j);
                            if conflicts([x - h, y - h, x + p + h, y + h], r, s, own) {
                                b.eh[n] = true;
                            }
                        }
                    }
                }
                // Vertical edges (node j -> j + 1).
                if let (Some((ia, ib)), Some((ja, jb))) = (
                    span(r[0] - s - h, r[2] + s + h, p, w.i0, w.nx),
                    span(r[1] - s - h - p, r[3] + s + h, p, w.j0, w.ny),
                ) {
                    for j in ja..=jb {
                        for i in ia..=ib {
                            let n = w.idx(k, i, j);
                            if b.ev[n] {
                                continue;
                            }
                            let [x, y] = w.xy(i, j);
                            if conflicts([x - h, y - h, x + h, y + p + h], r, s, own) {
                                b.ev[n] = true;
                            }
                        }
                    }
                }
            }
            // Grid border: no edge leaves the grid.
            for j in 0..w.ny {
                let n = w.idx(k, w.nx - 1, j);
                b.eh[n] = true;
            }
            for i in 0..w.nx {
                let n = w.idx(k, i, w.ny - 1);
                b.ev[n] = true;
            }
        }
        b
    }
}

/// Search costs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Costs {
    pub pref: u32,
    pub nonpref: u32,
    pub low_layer: u32,
    pub via: u32,
    pub reserved: u32,
}

impl Default for Costs {
    fn default() -> Self {
        Self {
            pref: 10,
            nonpref: 30,
            low_layer: 6,
            via: 30,
            reserved: 25,
        }
    }
}

/// Multi-source A* from `sources` to any node with `target[n]`. `reserved[n]` marks pin-access
/// nodes of other nets (penalised, not blocked). Returns the node path source -> target.
pub(crate) fn astar(
    w: &World,
    b: &Blocks,
    sources: &[usize],
    target: &[bool],
    reserved: &[bool],
    costs: Costs,
) -> Option<Vec<usize>> {
    let total = w.plane() * w.layers.len();
    // Target bounding box for the heuristic.
    let (mut ia, mut ib, mut ja, mut jb, mut ka, mut kb) =
        (usize::MAX, 0usize, usize::MAX, 0usize, usize::MAX, 0usize);
    for (n, &t) in target.iter().enumerate() {
        if t {
            let (k, i, j) = w.kij(n);
            ia = ia.min(i);
            ib = ib.max(i);
            ja = ja.min(j);
            jb = jb.max(j);
            ka = ka.min(k);
            kb = kb.max(k);
        }
    }
    if ia == usize::MAX {
        return None;
    }
    let step_min = u64::from(costs.pref);
    let hfun = |n: usize| -> u64 {
        let (k, i, j) = w.kij(n);
        let dx = ia.saturating_sub(i) + i.saturating_sub(ib);
        let dy = ja.saturating_sub(j) + j.saturating_sub(jb);
        let dk = ka.saturating_sub(k) + k.saturating_sub(kb);
        (dx + dy) as u64 * step_min + dk as u64 * u64::from(costs.via)
    };
    let mut g = vec![u64::MAX; total];
    let mut parent = vec![usize::MAX; total];
    let mut heap = BinaryHeap::new();
    let mut src: Vec<usize> = sources.to_vec();
    src.sort_unstable();
    src.dedup();
    for &s in &src {
        g[s] = 0;
        heap.push(Reverse((hfun(s), 0u64, s)));
    }
    let plane = w.plane();
    while let Some(Reverse((_, gc, n))) = heap.pop() {
        if gc > g[n] {
            continue;
        }
        if target[n] {
            let mut path = vec![n];
            let mut c = n;
            while parent[c] != usize::MAX {
                c = parent[c];
                path.push(c);
            }
            path.reverse();
            return Some(path);
        }
        let (k, i, j) = w.kij(n);
        let layer = &w.layers[k];
        let low = if k == 0 { costs.low_layer } else { 0 };
        let (hc, vc) = if layer.horizontal {
            (costs.pref + low, costs.nonpref + low)
        } else {
            (costs.nonpref + low, costs.pref + low)
        };
        let mut moves: [(usize, u32); 6] = [(usize::MAX, 0); 6];
        if !b.eh[n] {
            moves[0] = (n + 1, hc);
        }
        if i > 0 && !b.eh[n - 1] {
            moves[1] = (n - 1, hc);
        }
        if !b.ev[n] {
            moves[2] = (n + w.nx, vc);
        }
        if j > 0 && !b.ev[n - w.nx] {
            moves[3] = (n - w.nx, vc);
        }
        if k + 1 < w.layers.len() && !b.pad[n] && !b.pad[n + plane] {
            moves[4] = (n + plane, costs.via);
        }
        if k > 0 && !b.pad[n] && !b.pad[n - plane] {
            moves[5] = (n - plane, costs.via);
        }
        for (m, c) in moves {
            if m == usize::MAX {
                continue;
            }
            let extra = if reserved[m] && !target[m] {
                u64::from(costs.reserved)
            } else {
                0
            };
            let ng = gc + u64::from(c) + extra;
            if ng < g[m] {
                g[m] = ng;
                parent[m] = n;
                heap.push(Reverse((ng + hfun(m), ng, m)));
            }
        }
    }
    None
}
