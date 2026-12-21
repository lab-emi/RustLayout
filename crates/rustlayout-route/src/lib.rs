// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `rustlayout-route`: deterministic integer-DBU, multi-layer, DRC-aware Manhattan A* router
//! for `rustlayout.edit.v1` (ADR-05, Phase 6).
//!
//! - **Track grid**: nodes on the PDK routing pitch (IHP 600 nm, SKY130 700 nm, GF180 800 nm)
//!   over a metal stack starting at the PCell bus metal; preferred directions alternate
//!   (odd metals horizontal) with a non-preferred penalty.
//! - **Exact spacing**: every wire edge and via pad is checked against every flattened shape
//!   with the deck's (wide-metal aware) spacing. Same-net geometry must either merge along an
//!   edge or keep full spacing (no notches). Net ownership of PCell internals is derived from
//!   exact metal/cut connectivity seeded by the instances' named terminals.
//! - **Via stacks** are emitted as `add_via_stack` ops built by the real `via_stack` generator,
//!   so obstacle geometry equals the streamed geometry.
//! - **Named-terminal attachment**: route ends and via stacks landing on a PCell terminal carry
//!   `TermRef`s, so `set_pcell_params` re-snaps them (or reports a flyline).
//! - **Differential pairs** (`RouteOptions::pair`) are routed as mirror images about the pair's
//!   axis when legal; **shielding** (`RouteOptions::shield`) adds same-layer shield wires of the
//!   shield net on both adjacent tracks and ties them into that net's routing tree.
//! - [`rf`]: RF routing geometry (45-degree / mitered bends, 45-degree tapers, symmetric and
//!   length-matched differential pairs with exact arc lengths, lambda/20 via fences).
//! - [`Connectivity`] doubles as the open/short checker used by SDL (flylines, ECO proofs).

#![deny(unsafe_code)]

pub mod rf;
mod search;
mod world;

use std::collections::{BTreeMap, BTreeSet};

use rustlayout_edit::{
    EditResult, LayoutDoc, LayoutOp, RouteEnd, RouteOptions, RouteProvider, TermRef,
};
use rustlayout_tech::geom::{Rect, path_rects};
use serde::Serialize;

use crate::search::{Blocks, Costs, astar};
pub use crate::world::{Connectivity, Terminal};
use crate::world::{World, default_stack, route_err};

/// The installed router back-end for `route_net`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GridRouter;

impl RouteProvider for GridRouter {
    fn route(
        &self,
        doc: &LayoutDoc,
        cell: &str,
        nets: &[String],
        options: &RouteOptions,
    ) -> EditResult<Vec<LayoutOp>> {
        let plan: Vec<(String, RouteOptions)> =
            nets.iter().map(|n| (n.clone(), options.clone())).collect();
        let out = route_plan(doc, cell, &plan, 1)?;
        if let Some(f) = out.failed.first() {
            return Err(route_err(format!(
                "net '{}' could not be completed: {}",
                f.net, f.reason
            )));
        }
        Ok(out.ops)
    }
}

/// Per-net routing summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct NetReport {
    /// Net.
    pub net: String,
    /// Terminals connected (pins + instance terminals + shield pieces).
    pub terminals: usize,
    /// Total wire spine length in DBU.
    pub wire_dbu: i64,
    /// Via stacks placed.
    pub vias: usize,
    /// Differential partner routed as an exact mirror image (`None`: not a pair).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symmetric: Option<bool>,
    /// Shield wires kept.
    #[serde(skip_serializing_if = "is_zero")]
    pub shield_segments: usize,
}

const fn is_zero(v: &usize) -> bool {
    *v == 0
}

/// A net (or one connection of it) the router could not complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RouteFailure {
    /// Net.
    pub net: String,
    /// Reason.
    pub reason: String,
    /// Center of the connected part.
    pub from: [i64; 2],
    /// Center of the unreachable terminal.
    pub to: [i64; 2],
}

/// Result of routing a plan.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RouteOutcome {
    /// Primitive `add_route` / `add_via_stack` ops (apply in order).
    pub ops: Vec<LayoutOp>,
    /// Completed nets.
    pub routed: Vec<NetReport>,
    /// Incomplete nets (already-routed connections of a failed net are dropped).
    pub failed: Vec<RouteFailure>,
    /// Rip-up rounds used.
    pub rounds: usize,
}

/// Routes `plan` (net + options, in order) inside `cell`; nets that fail are retried first in
/// up to `rounds` deterministic rip-up rounds. The best round (fewest failures) is returned.
///
/// # Errors
/// Unknown cell / PDK or an invalid routing layer.
pub fn route_plan(
    doc: &LayoutDoc,
    cell: &str,
    plan: &[(String, RouteOptions)],
    rounds: usize,
) -> EditResult<RouteOutcome> {
    let pdk = doc
        .pdk
        .clone()
        .ok_or_else(|| route_err("routing needs a document PDK"))?;
    let rc = rustlayout_pcell::recipe(&pdk)?;
    let conn = Connectivity::build(doc, cell, &rc.t)?;
    let mut order = order_plan(plan);
    let base_opts = plan.first().map(|p| p.1.clone()).unwrap_or_default();
    let stack = default_stack(rc, &base_opts)?;
    let routed_nets: BTreeSet<&str> = order.iter().map(|p| p.0.as_str()).collect();
    let term_lo = conn
        .terminals
        .iter()
        .filter(|t| routed_nets.contains(t.net.as_str()))
        .map(|t| t.layer)
        .min()
        .unwrap_or(usize::MAX);
    let lo = stack.first().copied().unwrap_or(1).min(term_lo);
    let hi = stack.last().copied().unwrap_or(lo).max(lo + 1);
    let width = base_opts.width.unwrap_or(rc.t.route_width);
    let world0 = World::build(doc, cell, rc, &conn, [lo, hi], width, base_opts.region)?;
    let mut best: Option<RouteOutcome> = None;
    for round in 0..rounds.max(1) {
        let mut world = world0.clone();
        let out = run_round(&mut world, cell, &order);
        let failed: BTreeSet<String> = out.failed.iter().map(|f| f.net.clone()).collect();
        let better = best
            .as_ref()
            .is_none_or(|b| out.failed.len() < b.failed.len());
        let done = out.failed.is_empty();
        if better {
            let mut o = out;
            o.rounds = round + 1;
            best = Some(o);
        }
        if done {
            break;
        }
        let (mut first, rest): (Vec<_>, Vec<_>) =
            order.into_iter().partition(|p| failed.contains(&p.0));
        first.extend(rest);
        order = first;
    }
    best.ok_or_else(|| route_err("no routing round ran"))
}

/// Orders a plan so shielded nets precede their shield nets (which are appended if absent).
fn order_plan(plan: &[(String, RouteOptions)]) -> Vec<(String, RouteOptions)> {
    let mut out: Vec<(String, RouteOptions)> = Vec::new();
    let mut seen = BTreeSet::new();
    for p in plan {
        if seen.insert(p.0.clone()) {
            out.push(p.clone());
        }
    }
    let shields: Vec<String> = out.iter().filter_map(|p| p.1.shield.clone()).collect();
    for s in shields {
        let last = out
            .iter()
            .rposition(|p| p.1.shield.as_deref() == Some(s.as_str()))
            .unwrap_or(0);
        match out.iter().position(|p| p.0 == s) {
            Some(pos) if pos < last => {
                let item = out.remove(pos);
                let last = out
                    .iter()
                    .rposition(|p| p.1.shield.as_deref() == Some(s.as_str()))
                    .unwrap_or(0);
                out.insert(last + 1, item);
            }
            Some(_) => {}
            None => out.push((s, RouteOptions::default())),
        }
    }
    out
}

/// A routed connection: node path and its end terminals (indices into the net terminal list).
struct PathRec {
    nodes: Vec<usize>,
    start: Option<usize>,
    end: Option<usize>,
}

/// Pending shield pieces per shield net: `(pseudo terminal, op, shapes)`.
type Pending = BTreeMap<String, Vec<(Terminal, LayoutOp)>>;

fn run_round(world: &mut World, cell: &str, plan: &[(String, RouteOptions)]) -> RouteOutcome {
    let mut out = RouteOutcome::default();
    let mut pending: Pending = BTreeMap::new();
    let mut done: BTreeSet<String> = BTreeSet::new();
    for (net, opts) in plan {
        if done.contains(net) {
            continue;
        }
        let reserved = reserved_map(world, net);
        match route_net(world, cell, net, &reserved, &mut pending, &mut out.ops) {
            Ok((mut rep, paths)) => {
                done.insert(net.clone());
                if let Some(partner) = opts.pair.as_ref().filter(|p| !done.contains(*p)) {
                    let reserved_b = reserved_map(world, partner);
                    match mirror_partner(world, cell, net, partner, &paths, &mut out.ops) {
                        Some(prep) => {
                            rep.symmetric = Some(true);
                            out.routed.push(prep);
                        }
                        None => {
                            rep.symmetric = Some(false);
                            match route_net(
                                world,
                                cell,
                                partner,
                                &reserved_b,
                                &mut pending,
                                &mut out.ops,
                            ) {
                                Ok((mut prep, _)) => {
                                    prep.symmetric = Some(false);
                                    out.routed.push(prep);
                                }
                                Err(f) => out.failed.push(f),
                            }
                        }
                    }
                    done.insert(partner.clone());
                }
                if let Some(shield) = opts.shield.as_ref() {
                    rep.shield_segments = add_shields(world, cell, net, shield, &mut pending);
                }
                out.routed.push(rep);
            }
            Err(f) => out.failed.push(f),
        }
    }
    out
}

/// Pin-access reservation: other nets' terminal access nodes (and the node above them).
fn reserved_map(w: &World, net: &str) -> Vec<bool> {
    let plane = w.plane();
    let mut r = vec![false; plane * w.layers.len()];
    for t in &w.terminals {
        if t.net == net {
            continue;
        }
        for n in w.nodes_in(t.layer, t.rect) {
            r[n] = true;
            if n + plane < r.len() {
                r[n + plane] = true;
            }
        }
    }
    r
}

fn rect_gap(a: Rect, b: Rect) -> i64 {
    let (gx, gy) = rustlayout_tech::geom::gap(a, b);
    gx + gy
}

#[allow(clippy::too_many_lines)]
fn route_net(
    world: &mut World,
    cell: &str,
    net: &str,
    reserved: &[bool],
    pending: &mut Pending,
    ops: &mut Vec<LayoutOp>,
) -> Result<(NetReport, Vec<PathRec>), RouteFailure> {
    let mut terms: Vec<Terminal> = world
        .terminals
        .iter()
        .filter(|t| t.net == net)
        .cloned()
        .collect();
    terms.sort_by(|a, b| {
        (&a.inst, &a.name, a.rect, a.layer).cmp(&(&b.inst, &b.name, b.rect, b.layer))
    });
    let real = terms.len();
    let pieces = pending.remove(net).unwrap_or_default();
    terms.extend(pieces.iter().map(|p| p.0.clone()));
    let mut rep = NetReport {
        net: net.to_owned(),
        terminals: terms.len(),
        ..NetReport::default()
    };
    if terms.len() < 2 {
        return Ok((rep, Vec::new()));
    }
    let blocks = Blocks::new(world, net);
    let total = world.plane() * world.layers.len();
    let access: Vec<Vec<usize>> = terms
        .iter()
        .map(|t| world.nodes_in(t.layer, t.rect))
        .collect();
    for (ti, a) in access.iter().enumerate().take(real) {
        if a.is_empty() {
            return Err(RouteFailure {
                net: net.to_owned(),
                reason: format!(
                    "terminal {}{} has no on-grid access point",
                    terms[ti]
                        .inst
                        .as_ref()
                        .map(|i| format!("{i}."))
                        .unwrap_or_default(),
                    terms[ti].name
                ),
                from: terms[ti].center(),
                to: terms[ti].center(),
            });
        }
    }
    let mut owner: BTreeMap<usize, usize> = BTreeMap::new();
    for (ti, a) in access.iter().enumerate() {
        for &n in a {
            owner.entry(n).or_insert(ti);
        }
    }
    let mut in_tree = vec![false; total];
    let mut tree: Vec<usize> = Vec::new();
    let mut connected = vec![false; terms.len()];
    let mut handled = vec![false; terms.len()];
    // Terminals already joined by existing geometry form one island.
    let island = |t: usize| terms[t].comp;
    let join = |t: usize,
                connected: &mut Vec<bool>,
                handled: &mut Vec<bool>,
                in_tree: &mut Vec<bool>,
                tree: &mut Vec<usize>| {
        for u in 0..terms.len() {
            if u == t || (island(t).is_some() && island(u) == island(t)) {
                connected[u] = true;
                handled[u] = true;
                for &n in &access[u] {
                    if !in_tree[n] {
                        in_tree[n] = true;
                        tree.push(n);
                    }
                }
            }
        }
    };
    join(0, &mut connected, &mut handled, &mut in_tree, &mut tree);
    let mut paths = Vec::new();
    let costs = Costs::default();
    loop {
        let next = (0..terms.len())
            .filter(|&t| !handled[t] && !access[t].is_empty())
            .min_by_key(|&t| {
                let d = (0..terms.len())
                    .filter(|&c| connected[c])
                    .map(|c| rect_gap(terms[t].rect, terms[c].rect))
                    .min()
                    .unwrap_or(i64::MAX);
                (t >= real, d, t)
            });
        let Some(t) = next else { break };
        handled[t] = true;
        if access[t].iter().any(|&n| in_tree[n]) {
            join(t, &mut connected, &mut handled, &mut in_tree, &mut tree);
            continue;
        }
        let mut target = vec![false; total];
        for &n in &access[t] {
            target[n] = true;
        }
        match astar(world, &blocks, &tree, &target, reserved, costs) {
            Some(path) => {
                for &n in &path {
                    if !in_tree[n] {
                        in_tree[n] = true;
                        tree.push(n);
                    }
                }
                join(t, &mut connected, &mut handled, &mut in_tree, &mut tree);
                let start = path.first().and_then(|n| owner.get(n).copied());
                let end = path.last().and_then(|n| owner.get(n).copied());
                paths.push(PathRec {
                    nodes: path,
                    start,
                    end,
                });
            }
            None if t >= real => {
                // Unreachable shield piece: dropped (never streamed).
                rep.terminals -= 1;
            }
            None => {
                let from = terms
                    .iter()
                    .enumerate()
                    .filter(|(c, _)| connected[*c] && *c != t)
                    .map(|(_, c)| c.center())
                    .min_by_key(|c| {
                        let tc = terms[t].center();
                        (c[0] - tc[0]).abs() + (c[1] - tc[1]).abs()
                    })
                    .unwrap_or_else(|| terms[0].center());
                return Err(RouteFailure {
                    net: net.to_owned(),
                    reason: format!(
                        "no legal path to terminal {}{}",
                        terms[t]
                            .inst
                            .as_ref()
                            .map(|i| format!("{i}."))
                            .unwrap_or_default(),
                        terms[t].name
                    ),
                    from,
                    to: terms[t].center(),
                });
            }
        }
    }
    // Shield pieces that joined the tree are streamed.
    for (pi, (_, op)) in pieces.into_iter().enumerate() {
        let ti = real + pi;
        if connected[ti] {
            ops.push(op);
            rep.shield_segments += 1;
        }
    }
    for p in &paths {
        let (w_dbu, v) = emit(world, cell, net, &terms, p, ops);
        rep.wire_dbu += w_dbu;
        rep.vias += v;
    }
    Ok((rep, paths))
}

/// Emits ops for one node path; returns `(wire length, via count)` and records obstacles.
fn emit(
    world: &mut World,
    cell: &str,
    net: &str,
    terms: &[Terminal],
    p: &PathRec,
    ops: &mut Vec<LayoutOp>,
) -> (i64, usize) {
    let pts: Vec<(usize, [i64; 2])> = p
        .nodes
        .iter()
        .map(|&n| {
            let (k, i, j) = world.kij(n);
            (k, world.xy(i, j))
        })
        .collect();
    // Runs of equal layer.
    let mut runs: Vec<(usize, Vec<[i64; 2]>)> = Vec::new();
    for (k, xy) in &pts {
        match runs.last_mut() {
            Some((rk, v)) if rk == k => v.push(*xy),
            _ => runs.push((*k, vec![*xy])),
        }
    }
    // Via transitions (merged through single-node runs).
    let mut vias: Vec<([i64; 2], usize, usize)> = Vec::new();
    for w in runs.windows(2) {
        let at = w[0].1[w[0].1.len() - 1];
        let (a, b) = (w[0].0, w[1].0);
        match vias.last_mut() {
            Some((vat, lo, hi)) if *vat == at && w[0].1.len() == 1 => {
                *lo = (*lo).min(a).min(b);
                *hi = (*hi).max(a).max(b);
            }
            _ => vias.push((at, a.min(b), a.max(b))),
        }
    }
    let term_ref = |t: Option<usize>, end: RouteEnd| -> Option<TermRef> {
        let t = &terms[t?];
        Some(TermRef {
            inst: t.inst.clone()?,
            terminal: t.name.clone(),
            end,
        })
    };
    let start_xy = pts.first().map(|p| p.1);
    let end_xy = pts.last().map(|p| p.1);
    let start_ref = term_ref(p.start, RouteEnd::Start);
    let end_ref = term_ref(p.end, RouteEnd::End);
    let mut shapes: Vec<(usize, Rect)> = Vec::new();
    let mut wire = 0;
    let wires: Vec<(usize, Vec<[i64; 2]>)> = runs
        .into_iter()
        .filter(|(_, v)| v.len() >= 2)
        .map(|(k, v)| (k, simplify(&v)))
        .collect();
    let nw = wires.len();
    for (wi, (k, v)) in wires.into_iter().enumerate() {
        let mut attach = Vec::new();
        if wi == 0 && Some(v[0]) == start_xy {
            attach.extend(start_ref.clone());
        }
        if wi + 1 == nw && Some(v[v.len() - 1]) == end_xy {
            attach.extend(end_ref.clone());
        }
        for r in path_rects(&v, world.width, rustlayout_edit::PathEndType::Square) {
            shapes.push((k, r));
        }
        for sgm in v.windows(2) {
            world
                .routed
                .entry(net.to_owned())
                .or_default()
                .push((k, sgm[0], sgm[1]));
        }
        wire += v
            .windows(2)
            .map(|s| (s[1][0] - s[0][0]).abs() + (s[1][1] - s[0][1]).abs())
            .sum::<i64>();
        let gds = world.layers[k].gds;
        ops.push(LayoutOp::AddRoute {
            cell: cell.to_owned(),
            uid: None,
            net: net.to_owned(),
            layer: gds.0,
            purpose: gds.1,
            width: world.width,
            pts: v,
            attach,
        });
    }
    let nv = vias.len();
    for (at, lo, hi) in vias {
        let attach = if Some(at) == start_xy {
            start_ref.clone()
        } else if Some(at) == end_xy {
            end_ref.clone()
        } else {
            None
        };
        if let Some(rects) = world.vias.get(&(lo, hi)) {
            for &(k, r) in rects {
                shapes.push((k, [r[0] + at[0], r[1] + at[1], r[2] + at[0], r[3] + at[1]]));
            }
        }
        ops.push(LayoutOp::AddViaStack {
            cell: cell.to_owned(),
            uid: None,
            at,
            bottom: world.layers[lo].name.clone(),
            top: world.layers[hi].name.clone(),
            rows: 1,
            cols: 1,
            net: Some(net.to_owned()),
            attach,
        });
    }
    world.add_shapes(net, &shapes);
    (wire, nv)
}

/// Drops collinear interior points of a Manhattan spine.
fn simplify(v: &[[i64; 2]]) -> Vec<[i64; 2]> {
    let mut out: Vec<[i64; 2]> = Vec::with_capacity(v.len());
    for &p in v {
        if out.last() == Some(&p) {
            continue;
        }
        if out.len() >= 2 {
            let a = out[out.len() - 2];
            let b = out[out.len() - 1];
            if (a[0] == b[0] && b[0] == p[0]) || (a[1] == b[1] && b[1] == p[1]) {
                out.pop();
            }
        }
        out.push(p);
    }
    out
}

/// Routes `partner` as the mirror image of `net`'s paths about the pair axis when every
/// mirrored edge / via is legal and every partner terminal is reached.
fn mirror_partner(
    world: &mut World,
    cell: &str,
    net: &str,
    partner: &str,
    paths: &[PathRec],
    ops: &mut Vec<LayoutOp>,
) -> Option<NetReport> {
    let ta: Vec<&Terminal> = world.terminals.iter().filter(|t| t.net == net).collect();
    let mut tb: Vec<Terminal> = world
        .terminals
        .iter()
        .filter(|t| t.net == partner)
        .cloned()
        .collect();
    tb.sort_by(|a, b| {
        (&a.inst, &a.name, a.rect, a.layer).cmp(&(&b.inst, &b.name, b.rect, b.layer))
    });
    if ta.is_empty() || tb.is_empty() || paths.is_empty() {
        return None;
    }
    let mean = |v: &mut dyn Iterator<Item = i64>| -> i64 {
        let (s, c) = v.fold((0i64, 0i64), |(s, c), x| (s + x, c + 1));
        s / c.max(1)
    };
    let ca = mean(&mut ta.iter().map(|t| t.center()[0]));
    let cb = mean(&mut tb.iter().map(|t| t.center()[0]));
    let p = world.pitch;
    let a2 = ((ca + cb) as f64 / p as f64).round() as i64; // in pitch units
    let blocks = Blocks::new(world, partner);
    let plane = world.plane();
    let mirror = |n: usize| -> Option<usize> {
        let (k, i, j) = world.kij(n);
        let mi = a2 - 2 * world.i0 - i as i64;
        (0..world.nx as i64)
            .contains(&mi)
            .then(|| world.idx(k, usize::try_from(mi).unwrap_or(0), j))
    };
    let mut mpaths = Vec::new();
    let mut nodes: BTreeSet<usize> = BTreeSet::new();
    for path in paths {
        let m: Option<Vec<usize>> = path.nodes.iter().map(|&n| mirror(n)).collect();
        let m = m?;
        for w in m.windows(2) {
            let (a, b) = (w[0].min(w[1]), w[0].max(w[1]));
            let legal = if b - a == 1 {
                !blocks.eh[a]
            } else if b - a == world.nx {
                !blocks.ev[a]
            } else if b - a == plane {
                !blocks.pad[a] && !blocks.pad[b]
            } else {
                false
            };
            if !legal {
                return None;
            }
        }
        nodes.extend(m.iter().copied());
        mpaths.push(m);
    }
    let access: Vec<Vec<usize>> = tb.iter().map(|t| world.nodes_in(t.layer, t.rect)).collect();
    if access.iter().any(|a| !a.iter().any(|n| nodes.contains(n))) {
        return None;
    }
    let mut owner: BTreeMap<usize, usize> = BTreeMap::new();
    for (ti, a) in access.iter().enumerate() {
        for &n in a {
            owner.entry(n).or_insert(ti);
        }
    }
    let mut rep = NetReport {
        net: partner.to_owned(),
        terminals: tb.len(),
        symmetric: Some(true),
        ..NetReport::default()
    };
    for m in mpaths {
        let start = m.first().and_then(|n| owner.get(n).copied());
        let end = m.last().and_then(|n| owner.get(n).copied());
        let pr = PathRec {
            nodes: m,
            start,
            end,
        };
        let (w, v) = emit(world, cell, partner, &tb, &pr, ops);
        rep.wire_dbu += w;
        rep.vias += v;
    }
    Some(rep)
}

/// Adds shield wires of `shield` on both tracks adjacent to every straight segment of `net`
/// routed in this round, as pending pseudo-terminals of the shield net.
fn add_shields(
    world: &mut World,
    cell: &str,
    net: &str,
    shield: &str,
    pending: &mut Pending,
) -> usize {
    // Straight routed segments of `net` (never PCell geometry).
    let mut segs: Vec<(usize, [i64; 2], [i64; 2])> = world
        .routed
        .get(net)
        .map(|v| v.iter().map(|&(k, a, b)| (k, a.min(b), a.max(b))).collect())
        .unwrap_or_default();
    let h = world.width / 2;
    segs.sort_unstable();
    segs.dedup();
    let blocks = Blocks::new(world, shield);
    let p = world.pitch;
    let mut count = 0;
    let mut new_shapes: Vec<(usize, Rect)> = Vec::new();
    for (k, a, b) in segs {
        let horizontal = a[1] == b[1];
        for side in [-1i64, 1] {
            let (a2, b2) = if horizontal {
                ([a[0], a[1] + side * p], [b[0], b[1] + side * p])
            } else {
                ([a[0] + side * p, a[1]], [b[0] + side * p, b[1]])
            };
            let Some(na) = node_at(world, k, a2) else {
                continue;
            };
            let Some(nb) = node_at(world, k, b2) else {
                continue;
            };
            let stride = if horizontal { 1 } else { world.nx };
            // Maximal legal runs between na and nb.
            let mut run_start = na;
            let mut n = na;
            let mut runs = Vec::new();
            while n < nb {
                let blocked = if horizontal {
                    blocks.eh[n]
                } else {
                    blocks.ev[n]
                };
                if blocked {
                    if n > run_start {
                        runs.push((run_start, n));
                    }
                    run_start = n + stride;
                }
                n += stride;
            }
            if nb > run_start {
                runs.push((run_start, nb));
            }
            for (s, e) in runs {
                let (_, si, sj) = world.kij(s);
                let (_, ei, ej) = world.kij(e);
                let ps = world.xy(si, sj);
                let pe = world.xy(ei, ej);
                let rect = [ps[0] - h, ps[1] - h, pe[0] + h, pe[1] + h];
                if new_shapes
                    .iter()
                    .any(|(kk, r)| *kk == k && rustlayout_tech::geom::overlaps(*r, rect))
                {
                    continue;
                }
                new_shapes.push((k, rect));
                let gds = world.layers[k].gds;
                let op = LayoutOp::AddRoute {
                    cell: cell.to_owned(),
                    uid: None,
                    net: shield.to_owned(),
                    layer: gds.0,
                    purpose: gds.1,
                    width: world.width,
                    pts: vec![ps, pe],
                    attach: Vec::new(),
                };
                let term = Terminal {
                    net: shield.to_owned(),
                    inst: None,
                    name: format!("shield:{net}"),
                    layer: k,
                    rect,
                    comp: None,
                };
                pending
                    .entry(shield.to_owned())
                    .or_default()
                    .push((term, op));
                count += 1;
            }
        }
    }
    world.add_shapes(shield, &new_shapes);
    count
}

fn node_at(w: &World, k: usize, xy: [i64; 2]) -> Option<usize> {
    let p = w.pitch;
    if xy[0].rem_euclid(p) != 0 || xy[1].rem_euclid(p) != 0 {
        return None;
    }
    let i = xy[0] / p - w.i0;
    let j = xy[1] / p - w.j0;
    ((0..w.nx as i64).contains(&i) && (0..w.ny as i64).contains(&j)).then(|| {
        w.idx(
            k,
            usize::try_from(i).unwrap_or(0),
            usize::try_from(j).unwrap_or(0),
        )
    })
}

/// Open / short audit of a cell from exact geometry: `(net, islands)` for every net whose
/// terminals form more than one island, and every shorted component's nets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ConnectivityAudit {
    /// Nets with disconnected terminal islands: `(net, island count)`.
    pub opens: Vec<(String, usize)>,
    /// Shorted nets per component.
    pub shorts: Vec<Vec<String>>,
    /// Flylines (minimum spanning connections between islands of open nets).
    pub flylines: Vec<FlylineHint>,
}

/// An unrouted connection between two islands of a net.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FlylineHint {
    /// Net.
    pub net: String,
    /// From point.
    pub from: [i64; 2],
    /// To point.
    pub to: [i64; 2],
}

/// Audits `cell` for opens (terminal islands) and shorts.
///
/// # Errors
/// Unknown cell / PDK.
pub fn audit(doc: &LayoutDoc, cell: &str) -> EditResult<ConnectivityAudit> {
    let pdk = doc
        .pdk
        .clone()
        .ok_or_else(|| route_err("connectivity audit needs a document PDK"))?;
    let rc = rustlayout_pcell::recipe(&pdk)?;
    let conn = Connectivity::build(doc, cell, &rc.t)?;
    let mut a = ConnectivityAudit::default();
    for (net, islands) in conn.islands() {
        if islands.len() <= 1 {
            continue;
        }
        a.opens.push((net.clone(), islands.len()));
        // Prim's MST over islands by closest terminal centers.
        let centers: Vec<Vec<[i64; 2]>> = islands
            .iter()
            .map(|isl| isl.iter().map(|&t| conn.terminals[t].center()).collect())
            .collect();
        let mut inside = vec![false; islands.len()];
        inside[0] = true;
        for _ in 1..islands.len() {
            let mut best: Option<(i64, usize, [i64; 2], [i64; 2])> = None;
            for (ai, ain) in inside.iter().enumerate() {
                if !ain {
                    continue;
                }
                for (bi, bin) in inside.iter().enumerate() {
                    if *bin {
                        continue;
                    }
                    for pa in &centers[ai] {
                        for pb in &centers[bi] {
                            let d = (pa[0] - pb[0]).abs() + (pa[1] - pb[1]).abs();
                            if best.is_none_or(|b| (d, bi) < (b.0, b.1)) {
                                best = Some((d, bi, *pa, *pb));
                            }
                        }
                    }
                }
            }
            if let Some((_, bi, pa, pb)) = best {
                inside[bi] = true;
                a.flylines.push(FlylineHint {
                    net: net.clone(),
                    from: pa,
                    to: pb,
                });
            }
        }
    }
    a.shorts = conn.shorts.iter().map(|(_, n)| n.clone()).collect();
    Ok(a)
}
