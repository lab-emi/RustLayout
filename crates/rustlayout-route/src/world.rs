// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Routing world: the metal stack, the flattened cell with per-shape net ownership derived
//! from exact geometric connectivity (metals + inter-metal cuts only, never diffusion or poly),
//! and the named terminals of every net.

use std::collections::{BTreeMap, BTreeSet};

use rustlayout_edit::{
    CellDoc, EditError, EditResult, ErrorCode, InstanceRec, LayoutDoc, RouteOptions,
};
use rustlayout_pcell::Recipe;
use rustlayout_tech::TechRules;
use rustlayout_tech::geom::{FlatRect, Placement, Rect, flatten, overlaps, touches};

pub(crate) fn route_err(msg: impl Into<String>) -> EditError {
    EditError::new(ErrorCode::Route, msg)
}

/// One routing metal of the world stack.
#[derive(Debug, Clone)]
pub(crate) struct Layer {
    /// Deck name (`m2`, `met1`, ...).
    pub name: String,
    /// Drawing pair.
    pub gds: (u16, u16),
    /// Minimum spacing.
    pub space: i64,
    /// Wide-metal tiers `(min_width, min_run, space)`.
    pub wide: Vec<(i64, i64, i64)>,
    /// Preferred direction is horizontal.
    pub horizontal: bool,
    /// Largest via pad side landing on this layer.
    pub pad: i64,
}

impl Layer {
    /// Spacing required next to an obstacle (wide tiers applied by its narrow dimension).
    pub fn space_for(&self, r: Rect) -> i64 {
        let narrow = (r[2] - r[0]).min(r[3] - r[1]);
        self.wide
            .iter()
            .filter(|(w, _, _)| narrow >= *w)
            .map(|(_, _, s)| *s)
            .fold(self.space, i64::max)
    }
}

/// A named connection point of a net.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terminal {
    /// Net.
    pub net: String,
    /// Instance uid (`None` for a cell pin or a shield pseudo-terminal).
    pub inst: Option<String>,
    /// Terminal / pin name.
    pub name: String,
    /// Routing-stack layer index.
    pub layer: usize,
    /// Landing rectangle in cell coordinates.
    pub rect: Rect,
    /// Existing geometric component (terminals sharing one are already connected).
    pub comp: Option<usize>,
}

impl Terminal {
    /// Center point.
    #[must_use]
    pub fn center(&self) -> [i64; 2] {
        [
            (self.rect[0] + self.rect[2]) / 2,
            (self.rect[1] + self.rect[3]) / 2,
        ]
    }
}

/// An obstacle on a routing layer.
#[derive(Debug, Clone)]
pub(crate) struct Obs {
    pub rect: Rect,
    pub net: Option<String>,
    pub space: i64,
}

/// Disjoint-set forest.
#[derive(Debug, Clone)]
pub(crate) struct Dsu(Vec<usize>);

impl Dsu {
    pub fn new(n: usize) -> Self {
        Self((0..n).collect())
    }
    pub fn find(&mut self, mut a: usize) -> usize {
        while self.0[a] != a {
            self.0[a] = self.0[self.0[a]];
            a = self.0[a];
        }
        a
    }
    pub fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            let (lo, hi) = (ra.min(rb), ra.max(rb));
            self.0[hi] = lo;
        }
    }
}

/// Conductor class of a GDS pair: metal index or cut index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cond {
    Metal(usize),
    Cut(usize),
}

/// Exact geometric connectivity of a flattened cell (metals and inter-metal cuts).
#[derive(Debug, Clone)]
pub struct Connectivity {
    /// Flattened rectangles.
    pub rects: Vec<FlatRect>,
    /// Metal index (into `TechRules::metals`) of each rectangle, if it is a metal.
    pub metal: Vec<Option<usize>>,
    /// Component id of each rectangle (conductors only; others map to themselves).
    pub comp: Vec<usize>,
    /// Net owning each component (absent: unknown; conflicting seeds are recorded in `shorts`).
    pub comp_net: BTreeMap<usize, String>,
    /// Components seeded by two or more different nets: `(component, nets)`.
    pub shorts: Vec<(usize, Vec<String>)>,
    /// Every terminal of every net of the cell (instance terminals with connectivity + pins).
    pub terminals: Vec<Terminal>,
    /// Metal index of each terminal.
    pub term_metal: Vec<usize>,
    /// Component of each terminal (`None` when no drawn metal overlaps it).
    pub term_comp: Vec<Option<usize>>,
}

fn metal_of_pair(t: &TechRules, pair: (u16, u16)) -> Option<usize> {
    t.metals
        .iter()
        .position(|m| m.gds == pair || m.pin == Some(pair))
}

/// Metal of a terminal / pin pair: drawing, pin, or label purpose (a labelled pin rectangle
/// names the conductor drawn under it).
fn terminal_metal(t: &TechRules, pair: (u16, u16)) -> Option<usize> {
    metal_of_pair(t, pair).or_else(|| t.metals.iter().position(|m| m.label == Some(pair)))
}

/// Terminal rectangles of an instance in parent coordinates: `(name, net, pair, rect)`.
fn instance_terminals(
    doc: &LayoutDoc,
    inst: &InstanceRec,
) -> Vec<(String, String, (u16, u16), Rect)> {
    let Some(master) = doc.cell(&inst.cell) else {
        return Vec::new();
    };
    let xf = Placement::of_instance(inst, 0, 0);
    let mut out = Vec::new();
    for (tname, net) in &inst.conns {
        if tname == "net" || net.is_empty() {
            continue;
        }
        if let Some(t) = master.terminal(tname) {
            out.push((
                tname.clone(),
                net.clone(),
                (t.layer, t.purpose),
                xf.rect(t.rect),
            ));
        } else {
            for p in master.pins.iter().filter(|p| &p.name == tname) {
                out.push((
                    tname.clone(),
                    net.clone(),
                    (p.layer, p.purpose),
                    xf.rect(p.rect),
                ));
            }
        }
    }
    out
}

fn top_component(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

impl Connectivity {
    /// Builds the connectivity of `cell`.
    ///
    /// # Errors
    /// Unknown cell.
    pub fn build(doc: &LayoutDoc, cell: &str, t: &TechRules) -> EditResult<Self> {
        let c: &CellDoc = doc
            .cell(cell)
            .ok_or_else(|| route_err(format!("unknown cell '{cell}'")))?;
        let rects = flatten(doc, cell, None);
        let by_name: BTreeMap<&str, &InstanceRec> =
            c.instances.iter().map(|i| (i.name.as_str(), i)).collect();
        // Inter-metal cuts only: `(gds, below metals, above metal)`.
        let cuts: Vec<((u16, u16), Vec<usize>, usize)> = t
            .cuts
            .iter()
            .filter_map(|cu| {
                let above = t.metal_index(&cu.above)?;
                let below: Vec<usize> = cu.below.iter().filter_map(|b| t.metal_index(b)).collect();
                (!below.is_empty()).then_some((cu.gds, below, above))
            })
            .collect();
        let classify = |pair: (u16, u16)| -> Option<Cond> {
            if let Some(m) = metal_of_pair(t, pair) {
                return Some(Cond::Metal(m));
            }
            cuts.iter().position(|cu| cu.0 == pair).map(Cond::Cut)
        };
        let conds: Vec<Option<Cond>> = rects
            .iter()
            .map(|r| classify((r.layer, r.purpose)))
            .collect();
        let n = rects.len();
        let mut dsu = Dsu::new(n);
        // Same-metal touching rectangles (sweep by x0).
        let mut per_metal: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        let mut per_cut: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (i, cnd) in conds.iter().enumerate() {
            match cnd {
                Some(Cond::Metal(m)) => per_metal.entry(*m).or_default().push(i),
                Some(Cond::Cut(k)) => per_cut.entry(*k).or_default().push(i),
                None => {}
            }
        }
        for idx in per_metal.values_mut() {
            idx.sort_by_key(|&i| (rects[i].rect[0], i));
            for a in 0..idx.len() {
                let ra = rects[idx[a]].rect;
                for &ib in &idx[a + 1..] {
                    let rb = rects[ib].rect;
                    if rb[0] > ra[2] {
                        break;
                    }
                    if touches(ra, rb) && shares_edge(ra, rb) {
                        dsu.union(idx[a], ib);
                    }
                }
            }
        }
        let max_w: BTreeMap<usize, i64> = per_metal
            .iter()
            .map(|(m, idx)| {
                let w = idx
                    .iter()
                    .map(|&i| rects[i].rect[2] - rects[i].rect[0])
                    .max()
                    .unwrap_or(0);
                (*m, w)
            })
            .collect();
        for (k, idx) in &per_cut {
            let (_, below, above) = &cuts[*k];
            for &ci in idx {
                let rc = rects[ci].rect;
                for m in below.iter().chain(std::iter::once(above)) {
                    let Some(ms) = per_metal.get(m) else { continue };
                    let reach = max_w.get(m).copied().unwrap_or(0);
                    let lo = ms.partition_point(|&i| rects[i].rect[0] < rc[0] - reach);
                    for &mi in &ms[lo..] {
                        let rm = rects[mi].rect;
                        if rm[0] > rc[2] {
                            break;
                        }
                        if overlaps(rc, rm) {
                            dsu.union(ci, mi);
                        }
                    }
                }
            }
        }
        let comp: Vec<usize> = (0..n).map(|i| dsu.find(i)).collect();
        // Seeds.
        let mut seeds: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
        for (i, r) in rects.iter().enumerate() {
            if !matches!(conds[i], Some(Cond::Metal(_))) {
                continue;
            }
            let net = if r.path.is_empty() {
                r.net.clone()
            } else {
                let head = top_component(&r.path);
                by_name
                    .get(head)
                    .and_then(|inst| inst.conns.get("net"))
                    .filter(|_| head == r.path)
                    .cloned()
            };
            if let Some(net) = net.filter(|n| !n.is_empty()) {
                seeds.entry(comp[i]).or_default().insert(net);
            }
        }
        let mut terminals = Vec::new();
        let mut term_metal = Vec::new();
        for inst in &c.instances {
            for (name, net, pair, rect) in instance_terminals(doc, inst) {
                let Some(m) = terminal_metal(t, pair) else {
                    continue;
                };
                terminals.push(Terminal {
                    net,
                    inst: Some(inst.uid.clone()),
                    name,
                    layer: m,
                    rect,
                    comp: None,
                });
                term_metal.push(m);
            }
        }
        for p in &c.pins {
            let Some(m) = terminal_metal(t, (p.layer, p.purpose)) else {
                continue;
            };
            terminals.push(Terminal {
                net: p.net.clone().unwrap_or_else(|| p.name.clone()),
                inst: None,
                name: p.name.clone(),
                layer: m,
                rect: p.rect,
                comp: None,
            });
            term_metal.push(m);
        }
        let mut term_comp = Vec::new();
        if let Some(_first) = terminals.first() {
            for (ti, term) in terminals.iter().enumerate() {
                let m = term_metal[ti];
                let found = per_metal.get(&m).and_then(|ms| {
                    ms.iter()
                        .copied()
                        .find(|&i| overlaps(rects[i].rect, term.rect))
                        .map(|i| comp[i])
                });
                if let Some(cid) = found {
                    seeds.entry(cid).or_default().insert(term.net.clone());
                }
                term_comp.push(found);
            }
        }
        for (t, c) in terminals.iter_mut().zip(&term_comp) {
            t.comp = *c;
        }
        let mut comp_net = BTreeMap::new();
        let mut shorts = Vec::new();
        for (cid, nets) in seeds {
            if nets.len() == 1 {
                if let Some(n) = nets.into_iter().next() {
                    comp_net.insert(cid, n);
                }
            } else {
                shorts.push((cid, nets.into_iter().collect()));
            }
        }
        let metal = conds
            .iter()
            .map(|c| match c {
                Some(Cond::Metal(m)) => Some(*m),
                _ => None,
            })
            .collect();
        Ok(Self {
            rects,
            metal,
            comp,
            comp_net,
            shorts,
            terminals,
            term_metal,
            term_comp,
        })
    }

    /// Net owning rectangle `i` (`None`: unconnected to any named net, or shorted).
    #[must_use]
    pub fn net_of(&self, i: usize) -> Option<&str> {
        self.comp_net.get(&self.comp[i]).map(String::as_str)
    }

    /// Terminals of each net grouped into connected islands (by component).
    #[must_use]
    pub fn islands(&self) -> BTreeMap<String, Vec<Vec<usize>>> {
        let mut by_net: BTreeMap<String, BTreeMap<usize, Vec<usize>>> = BTreeMap::new();
        for (ti, term) in self.terminals.iter().enumerate() {
            let key = self.term_comp[ti].unwrap_or(usize::MAX - ti);
            by_net
                .entry(term.net.clone())
                .or_default()
                .entry(key)
                .or_default()
                .push(ti);
        }
        by_net
            .into_iter()
            .map(|(n, m)| (n, m.into_values().collect()))
            .collect()
    }
}

/// Whether two touching rectangles share a boundary segment of positive length (or overlap),
/// i.e. are electrically merged rather than meeting at a single corner point.
#[must_use]
pub(crate) const fn shares_edge(a: Rect, b: Rect) -> bool {
    let ox = a[0] < b[2] && b[0] < a[2];
    let oy = a[1] < b[3] && b[1] < a[3];
    ox || oy
}

/// A straight routed segment `(layer, a, b)`.
pub(crate) type Segment = (usize, [i64; 2], [i64; 2]);

/// Routing world for one cell.
#[derive(Debug, Clone)]
pub(crate) struct World {
    pub layers: Vec<Layer>,
    pub pitch: i64,
    pub width: i64,
    pub i0: i64,
    pub j0: i64,
    pub nx: usize,
    pub ny: usize,
    pub obs: Vec<Vec<Obs>>,
    /// Exact via pads per `(lo, hi)` layer range: `(layer, rect relative to the via center)`.
    pub vias: BTreeMap<(usize, usize), Vec<(usize, Rect)>>,
    pub terminals: Vec<Terminal>,
    /// Straight wire segments routed per net in this round: `(layer, a, b)`.
    pub routed: BTreeMap<String, Vec<Segment>>,
}

/// Deck name of the default lowest routing metal (the PCell bus metal).
pub(crate) fn default_stack(rc: &Recipe, opts: &RouteOptions) -> EditResult<Vec<usize>> {
    let t = &rc.t;
    if !opts.layers.is_empty() {
        let mut v = Vec::new();
        for l in &opts.layers {
            let name = rustlayout_pcell::via::metal_name(rc, l)
                .ok_or_else(|| route_err(format!("unknown routing layer '{l}'")))?;
            v.push(t.metal_index(&name).unwrap_or(0));
        }
        v.sort_unstable();
        v.dedup();
        return Ok(v);
    }
    let lo = t.metal_index(&rc.bus_name).unwrap_or(1);
    let hi = (lo + 3).min(t.metals.len() - 1);
    Ok((lo..=hi).collect())
}

impl World {
    /// Builds the world for `cell` routing on metals `span = [lo, hi]` (TechRules indices),
    /// optionally confined to `region`.
    pub fn build(
        doc: &LayoutDoc,
        cell: &str,
        rc: &Recipe,
        conn: &Connectivity,
        span: [usize; 2],
        width: i64,
        region: Option<Rect>,
    ) -> EditResult<Self> {
        let [lo, hi] = span;
        let t = &rc.t;
        let pitch = t.track_pitch;
        let pdk = rc.pdk;
        // Via geometry from the real via_stack generator.
        let mut vias = BTreeMap::new();
        let mut pads = vec![0i64; hi - lo + 1];
        for a in lo..=hi {
            for b in a + 1..=hi {
                let mut gp = BTreeMap::new();
                gp.insert("bottom".to_owned(), t.metals[a].name.clone());
                gp.insert("top".to_owned(), t.metals[b].name.clone());
                let g = rustlayout_pcell::generate(pdk, "via_stack", &gp)?;
                let mut v = Vec::new();
                for s in &g.cell.shapes {
                    let Some(m) = metal_of_pair(t, (s.layer, s.purpose)) else {
                        continue;
                    };
                    if !(lo..=hi).contains(&m) {
                        continue;
                    }
                    for r in rustlayout_tech::geom::geometry_rects(&s.geom) {
                        v.push((m - lo, r));
                        if b == a + 1 {
                            pads[m - lo] = pads[m - lo].max(r[2] - r[0]).max(r[3] - r[1]);
                        }
                    }
                }
                vias.insert((a - lo, b - lo), v);
            }
        }
        let layers: Vec<Layer> = (lo..=hi)
            .map(|m| {
                let mr = &t.metals[m];
                Layer {
                    name: mr.name.clone(),
                    gds: mr.gds,
                    space: mr.space,
                    wide: mr.wide.clone(),
                    horizontal: m % 2 == 1,
                    pad: pads[m - lo].max(width),
                }
            })
            .collect();
        // Bounds.
        let bounds = match (region, &doc.contract, doc.top_cell == cell) {
            (Some(r), _, _) => r,
            (None, Some(ct), true) if ct.size_dbu.is_some() => {
                let s = ct.size_dbu.unwrap_or([0, 0]);
                [0, 0, s[0], s[1]]
            }
            _ => {
                let bb = rustlayout_tech::geom::bbox_of(conn.rects.iter().map(|r| r.rect))
                    .unwrap_or([0, 0, pitch, pitch]);
                rustlayout_tech::geom::grow(bb, 3 * pitch)
            }
        };
        let half = layers.iter().map(|l| l.pad).max().unwrap_or(width) / 2;
        let i0 = (bounds[0] + half + pitch - 1).div_euclid(pitch);
        let i1 = (bounds[2] - half).div_euclid(pitch);
        let j0 = (bounds[1] + half + pitch - 1).div_euclid(pitch);
        let j1 = (bounds[3] - half).div_euclid(pitch);
        if i1 < i0 || j1 < j0 {
            return Err(route_err("routing area is smaller than one track"));
        }
        let nx = usize::try_from(i1 - i0 + 1).unwrap_or(0);
        let ny = usize::try_from(j1 - j0 + 1).unwrap_or(0);
        if nx.saturating_mul(ny) > 4_000_000 {
            return Err(route_err("routing grid exceeds 4M nodes per layer"));
        }
        let mut obs: Vec<Vec<Obs>> = vec![Vec::new(); layers.len()];
        for (i, r) in conn.rects.iter().enumerate() {
            let Some(m) = conn.metal[i] else { continue };
            if !(lo..=hi).contains(&m) {
                continue;
            }
            let l = &layers[m - lo];
            obs[m - lo].push(Obs {
                rect: r.rect,
                net: conn.net_of(i).map(str::to_owned),
                space: l.space_for(r.rect),
            });
        }
        let terminals = conn
            .terminals
            .iter()
            .filter(|t| (lo..=hi).contains(&t.layer))
            .map(|t| Terminal {
                layer: t.layer - lo,
                ..t.clone()
            })
            .collect();
        let _ = cell;
        Ok(Self {
            layers,
            pitch,
            width,
            i0,
            j0,
            nx,
            ny,
            obs,
            vias,
            terminals,
            routed: BTreeMap::new(),
        })
    }

    /// Node count per layer.
    pub const fn plane(&self) -> usize {
        self.nx * self.ny
    }

    /// Node index.
    pub const fn idx(&self, k: usize, i: usize, j: usize) -> usize {
        k * self.nx * self.ny + j * self.nx + i
    }

    /// `(k, i, j)` of a node index.
    pub const fn kij(&self, n: usize) -> (usize, usize, usize) {
        let p = self.nx * self.ny;
        let k = n / p;
        let r = n % p;
        (k, r % self.nx, r / self.nx)
    }

    /// Node coordinates.
    pub fn xy(&self, i: usize, j: usize) -> [i64; 2] {
        [
            (self.i0 + i as i64) * self.pitch,
            (self.j0 + j as i64) * self.pitch,
        ]
    }

    /// Grid nodes inside `r` (closed) on layer `k`.
    pub fn nodes_in(&self, k: usize, r: Rect) -> Vec<usize> {
        let p = self.pitch;
        let ia = (r[0] + p - 1).div_euclid(p).max(self.i0);
        let ib = r[2].div_euclid(p).min(self.i0 + self.nx as i64 - 1);
        let ja = (r[1] + p - 1).div_euclid(p).max(self.j0);
        let jb = r[3].div_euclid(p).min(self.j0 + self.ny as i64 - 1);
        let mut v = Vec::new();
        for j in ja..=jb {
            for i in ia..=ib {
                v.push(self.idx(
                    k,
                    usize::try_from(i - self.i0).unwrap_or(0),
                    usize::try_from(j - self.j0).unwrap_or(0),
                ));
            }
        }
        v
    }

    /// Adds routed geometry of `net` as obstacles.
    pub fn add_shapes(&mut self, net: &str, shapes: &[(usize, Rect)]) {
        for &(k, r) in shapes {
            let space = self.layers[k].space_for(r);
            self.obs[k].push(Obs {
                rect: r,
                net: Some(net.to_owned()),
                space,
            });
        }
    }
}
