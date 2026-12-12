// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 5 exit gate 2: 512 deterministic randomized edits across a multi-cell hierarchy,
//! 512 undos back to the initial `revision_sha256`, 512 redos forward to the final one.

use std::collections::BTreeMap;

use rustlayout_edit::{
    ArraySpec, Constraint, Edge, EditBatch, EditSession, Geometry, LayoutDoc, LayoutOp, MirrorAxis,
    PathEndType, PinDirection, PinUse, SymmetryAxis, UNDO_CAPACITY,
};

const STEPS: usize = 512;
const CELLS: [&str; 4] = ["TOP", "A", "B", "C"];
/// Acyclic `(parent, master)` placements: TOP > {A, B, C}, A > C, B > C.
const PLACEMENTS: [(&str, &str); 5] = [
    ("TOP", "A"),
    ("TOP", "B"),
    ("TOP", "C"),
    ("A", "C"),
    ("B", "C"),
];
const KINDS: [&str; 15] = [
    "add_rect",
    "add_polygon",
    "add_path",
    "add_pin",
    "add_text",
    "place_instance",
    "set_instance_params",
    "move",
    "mirror",
    "rotate",
    "stretch_edge",
    "delete",
    "set_net",
    "set_lock",
    "set_constraint",
];

/// xorshift64* — tiny, deterministic, dependency-free.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).expect("fits")
    }

    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        let span = u64::try_from(hi - lo + 1).expect("span");
        lo + i64::try_from(self.next() % span).expect("fits")
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.below(den) < num
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn s(v: &str) -> String {
    v.to_owned()
}

fn seed_doc() -> LayoutDoc {
    let doc = LayoutDoc::new("TOP", Some(s("ihp-sg13g2")), 1000).expect("doc");
    let mut session = EditSession::new(doc).expect("session");
    let ops = CELLS[1..]
        .iter()
        .map(|c| LayoutOp::CreateCell { name: s(c) })
        .collect();
    session.apply_batch(EditBatch::new("", ops)).expect("seed");
    session.into_doc()
}

/// Uids of a cell, optionally filtered to geometric records (shapes, pins, texts, instances).
fn uids(doc: &LayoutDoc, cell: &str, kinds: &str) -> Vec<String> {
    let c = doc.cell(cell).expect("cell");
    let mut out = Vec::new();
    if kinds.contains('s') {
        out.extend(c.shapes.iter().map(|r| r.uid.clone()));
    }
    if kinds.contains('p') {
        out.extend(c.pins.iter().map(|r| r.uid.clone()));
    }
    if kinds.contains('t') {
        out.extend(c.texts.iter().map(|r| r.uid.clone()));
    }
    if kinds.contains('i') {
        out.extend(c.instances.iter().map(|r| r.uid.clone()));
    }
    if kinds.contains('c') {
        out.extend(c.constraints.iter().map(|r| r.uid.clone()));
    }
    out
}

fn pick_some(rng: &mut Rng, pool: &[String], max: usize) -> Vec<String> {
    let k = 1 + rng.below(max.min(pool.len()));
    let mut out: Vec<String> = Vec::with_capacity(k);
    while out.len() < k {
        let u = rng.pick(pool).clone();
        if !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

fn rect(rng: &mut Rng) -> [i64; 4] {
    let x = rng.range(-50_000, 50_000);
    let y = rng.range(-50_000, 50_000);
    [x, y, x + rng.range(10, 4000), y + rng.range(10, 4000)]
}

/// Draws one op. `None` when the drawn kind has no eligible target (the caller redraws).
fn gen_op(rng: &mut Rng, doc: &LayoutDoc, serial: usize) -> Option<LayoutOp> {
    let cell = s(rng.pick(&CELLS));
    let layer = u16::try_from(rng.range(1, 12)).expect("layer");
    let net = |rng: &mut Rng| rng.chance(1, 2).then(|| format!("N{}", rng.below(8)));
    let op = match rng.below(KINDS.len()) {
        0 => LayoutOp::AddRect {
            cell,
            uid: None,
            layer,
            purpose: 0,
            rect: rect(rng),
            net: net(rng),
        },
        1 => {
            let [x, y, x1, y1] = rect(rng);
            let pts = if rng.chance(1, 2) {
                vec![[x, y], [x1, y], [x, y1]]
            } else {
                let (mx, my) = ((x + x1) / 2, (y + y1) / 2);
                vec![[x, y], [x1, y], [x1, my], [mx, my], [mx, y1], [x, y1]]
            };
            LayoutOp::AddPolygon {
                cell,
                uid: None,
                layer,
                purpose: 0,
                pts,
                net: net(rng),
            }
        }
        2 => {
            let mut p = [rng.range(-50_000, 50_000), rng.range(-50_000, 50_000)];
            let mut pts = vec![p];
            for k in 0..rng.range(1, 3) {
                p[usize::from(k % 2 == 1)] += rng.range(100, 3000);
                pts.push(p);
            }
            let end_type = match rng.below(4) {
                0 => PathEndType::Flush,
                1 => PathEndType::Square,
                2 => PathEndType::Round,
                _ => PathEndType::Custom {
                    bgn_ext: rng.range(0, 100),
                    end_ext: rng.range(0, 100),
                },
            };
            LayoutOp::AddPath {
                cell,
                uid: None,
                layer,
                purpose: 0,
                pts,
                width: 2 * rng.range(1, 200),
                end_type,
                net: net(rng),
            }
        }
        3 => LayoutOp::AddPin {
            cell,
            uid: None,
            name: format!("P{serial}"),
            layer,
            purpose: 2,
            rect: rect(rng),
            direction: *rng.pick(&[
                PinDirection::Input,
                PinDirection::Output,
                PinDirection::Inout,
            ]),
            pin_use: *rng.pick(&[
                PinUse::Signal,
                PinUse::Analog,
                PinUse::Power,
                PinUse::Ground,
            ]),
            net: net(rng),
        },
        4 => LayoutOp::AddText {
            cell,
            uid: None,
            text: format!("t{serial}"),
            layer: 63,
            purpose: 0,
            pos: [rng.range(-50_000, 50_000), rng.range(-50_000, 50_000)],
        },
        5 => {
            let (parent, master) = *rng.pick(&PLACEMENTS);
            let array = rng.chance(1, 5).then(|| ArraySpec {
                cols: u16::try_from(rng.range(1, 3)).expect("cols"),
                rows: u16::try_from(rng.range(1, 3)).expect("rows"),
                col_pitch: [rng.range(5_000, 20_000), 0],
                row_pitch: [0, rng.range(5_000, 20_000)],
            });
            LayoutOp::PlaceInstance {
                cell: s(parent),
                uid: None,
                name: None,
                master: s(master),
                origin: [rng.range(-100_000, 100_000), rng.range(-100_000, 100_000)],
                mirror_x: rng.chance(1, 2),
                angle_deg: *rng.pick(&[0, 90, 180, 270]),
                schem_uid: rng.chance(1, 3).then(|| format!("schem:{serial}")),
                pcell: None,
                array,
                conns: Default::default(),
            }
        }
        6 => {
            // Parameterise instances wherever they live (leaf cell C never has any).
            let hosts: Vec<&str> = CELLS
                .into_iter()
                .filter(|c| !uids(doc, c, "i").is_empty())
                .collect();
            if hosts.is_empty() {
                return None;
            }
            let cell = s(rng.pick(&hosts));
            let pool = uids(doc, &cell, "i");
            let key = s(rng.pick(&["w", "l", "nf", "m"]));
            let value = rng.chance(3, 4).then(|| format!("{}u", rng.range(1, 20)));
            LayoutOp::SetInstanceParams {
                uid: rng.pick(&pool).clone(),
                cell,
                kind: rng.chance(1, 2).then(|| s("ihp_sg13g2.nmos")),
                params: BTreeMap::from([(key, value)]),
                schem_uid: rng.chance(1, 4).then(|| format!("schem:p{serial}")),
                name: rng.chance(1, 4).then(|| format!("X{serial}")),
                conns: Default::default(),
            }
        }
        7..=9 => {
            let pool = uids(doc, &cell, "spti");
            if pool.is_empty() {
                return None;
            }
            let uids = pick_some(rng, &pool, 3);
            match rng.below(3) {
                0 => LayoutOp::Move {
                    cell,
                    uids,
                    dx: rng.range(-5000, 5000),
                    dy: rng.range(-5000, 5000),
                },
                1 => LayoutOp::Mirror {
                    cell,
                    uids,
                    axis: *rng.pick(&[MirrorAxis::X, MirrorAxis::Y]),
                    about: rng.range(-20_000, 20_000),
                },
                _ => LayoutOp::Rotate {
                    cell,
                    uids,
                    angle_deg: *rng.pick(&[90, 180, 270]),
                    center: [rng.range(-20_000, 20_000), rng.range(-20_000, 20_000)],
                },
            }
        }
        10 => {
            let c = doc.cell(&cell).expect("cell");
            let mut pool: Vec<String> = c
                .shapes
                .iter()
                .filter(|r| !matches!(r.geom, Geometry::Path { .. }))
                .map(|r| r.uid.clone())
                .collect();
            pool.extend(c.pins.iter().map(|r| r.uid.clone()));
            if pool.is_empty() {
                return None;
            }
            let edge = *rng.pick(&[Edge::Left, Edge::Right, Edge::Bottom, Edge::Top]);
            let outward = rng.range(1, 2000);
            let delta = if matches!(edge, Edge::Left | Edge::Bottom) {
                -outward
            } else {
                outward
            };
            LayoutOp::StretchEdge {
                uid: rng.pick(&pool).clone(),
                cell,
                edge,
                delta: if rng.chance(1, 4) {
                    -delta.signum() * rng.range(1, 5)
                } else {
                    delta
                },
            }
        }
        11 => {
            let pool = uids(doc, &cell, "sptic");
            if pool.is_empty() {
                return None;
            }
            LayoutOp::Delete {
                uids: pick_some(rng, &pool, 2),
                cell,
            }
        }
        12 => {
            let pool = uids(doc, &cell, "sp");
            if pool.is_empty() {
                return None;
            }
            LayoutOp::SetNet {
                uids: pick_some(rng, &pool, 2),
                net: net(rng),
                cell,
            }
        }
        13 => {
            let pool = uids(doc, &cell, "si");
            if pool.is_empty() {
                return None;
            }
            LayoutOp::SetLock {
                uids: pick_some(rng, &pool, 2),
                // Bias to unlocking so the design does not freeze over 512 steps.
                locked: rng.chance(1, 3),
                cell,
            }
        }
        _ => {
            let members = uids(doc, &cell, "si");
            let existing = uids(doc, &cell, "c");
            let rule = match rng.below(4) {
                0 if !members.is_empty() => Constraint::Symmetry {
                    axis: *rng.pick(&[SymmetryAxis::Vertical, SymmetryAxis::Horizontal]),
                    coord: rng.range(-10_000, 10_000),
                    members: pick_some(rng, &members, 2),
                },
                1 if !members.is_empty() => Constraint::MatchGroup {
                    members: pick_some(rng, &members, 3),
                },
                2 => Constraint::Keepout {
                    rect: rect(rng),
                    layers: vec![[layer, 0]],
                },
                _ => Constraint::Custom {
                    name: s("min_spacing"),
                    params: BTreeMap::from([(s("value"), format!("{}", rng.range(1, 999)))]),
                },
            };
            LayoutOp::SetConstraint {
                uid: (!existing.is_empty() && rng.chance(1, 3))
                    .then(|| rng.pick(&existing).clone()),
                cell,
                rule,
            }
        }
    };
    Some(op)
}

struct Run {
    session: EditSession,
    initial_bytes: Vec<u8>,
    revs: Vec<String>,
    kind_counts: BTreeMap<&'static str, usize>,
    rejected: usize,
}

fn run(seed: u64) -> Run {
    let mut session = EditSession::new(seed_doc()).expect("session");
    let initial_bytes = session.doc().to_canonical_bytes().expect("bytes");
    let mut revs = vec![session.revision().to_owned()];
    let mut rng = Rng(seed);
    let mut kind_counts = BTreeMap::new();
    let mut rejected = 0;
    let mut attempts = 0;
    while revs.len() <= STEPS {
        attempts += 1;
        assert!(attempts < 20 * STEPS, "generator starved");
        let Some(op) = gen_op(&mut rng, session.doc(), attempts) else {
            continue;
        };
        let kind = op.name();
        let before = session.revision().to_owned();
        let batch = EditBatch::new(before.clone(), vec![op]);
        match session.apply_batch(batch) {
            Ok(report) => {
                assert_eq!(report.base_rev, before);
                *kind_counts.entry(kind).or_insert(0) += 1;
                revs.push(report.revision);
            }
            Err(err) => {
                // Legal rejections (locked target, folded stretch, ...) are all-or-nothing.
                assert_eq!(err.op_index, Some(0), "{err}");
                assert_eq!(
                    session.revision(),
                    before,
                    "rejected {kind} mutated the session"
                );
                rejected += 1;
            }
        }
    }
    Run {
        session,
        initial_bytes,
        revs,
        kind_counts,
        rejected,
    }
}

#[test]
fn undo_redo_512_randomized_ops_restore_exact_revisions() {
    let Run {
        mut session,
        initial_bytes,
        revs,
        kind_counts,
        rejected,
    } = run(0x5EED_0005_2026_0001);
    assert_eq!(revs.len(), STEPS + 1);
    assert_eq!(UNDO_CAPACITY, STEPS);
    assert_eq!(session.undo_depth(), STEPS);
    assert_eq!(session.journal().len(), STEPS);
    for kind in KINDS {
        let n = kind_counts.get(kind).copied().unwrap_or(0);
        assert!(
            n >= 8,
            "op kind {kind} only applied {n} times: {kind_counts:?}"
        );
    }
    let records: usize = session.doc().record_count();
    assert!(records > 100, "final design too small ({records} records)");
    let final_rev = revs[STEPS].clone();
    let final_bytes = session.doc().to_canonical_bytes().expect("bytes");
    assert_eq!(session.doc().revision_sha256().expect("rev"), final_rev);

    // The effective journal replayed on a fresh session reproduces every revision exactly
    // (deterministic uid derivation + base_rev locking), i.e. the op log *is* the design.
    let mut replay = EditSession::new(seed_doc()).expect("replay");
    for (i, batch) in session.journal().iter().enumerate() {
        let report = replay.apply_batch(batch.clone()).expect("replay batch");
        assert_eq!(report.revision, revs[i + 1], "replay diverged at step {i}");
    }

    // 512 undos.
    for i in (0..STEPS).rev() {
        assert!(session.undo(), "undo {i}");
        assert_eq!(session.revision(), revs[i], "undo to step {i}");
        if i % 64 == 0 {
            // Spot-check the cached revision against a from-scratch recomputation.
            assert_eq!(session.doc().revision_sha256().expect("rev"), revs[i]);
        }
    }
    assert!(!session.undo(), "undo stack must be exhausted");
    assert_eq!(session.revision(), revs[0]);
    assert_eq!(session.doc().revision_sha256().expect("rev"), revs[0]);
    assert_eq!(
        session.doc().to_canonical_bytes().expect("bytes"),
        initial_bytes
    );
    assert_eq!(session.redo_depth(), STEPS);
    assert!(session.journal().is_empty());

    // 512 redos.
    for (i, rev) in revs.iter().enumerate().skip(1) {
        assert!(session.redo(), "redo {i}");
        assert_eq!(session.revision(), rev, "redo to step {i}");
    }
    assert!(!session.redo(), "redo stack must be exhausted");
    assert_eq!(session.revision(), final_rev);
    assert_eq!(session.doc().revision_sha256().expect("rev"), final_rev);
    assert_eq!(
        session.doc().to_canonical_bytes().expect("bytes"),
        final_bytes
    );
    assert_eq!(session.journal().len(), STEPS);

    // Same seed, same design: the generator and the op engine are deterministic end to end.
    let again = run(0x5EED_0005_2026_0001);
    assert_eq!(again.revs, revs);
    assert_eq!(again.rejected, rejected);
    // The final design compiles and exports.
    let gds = session.doc().to_gds_bytes().expect("gds");
    assert_eq!(gds, again.session.doc().to_gds_bytes().expect("gds"));
    eprintln!(
        "undo_redo_512: initial {} final {} ({records} records, {rejected} rejected draws, kinds {kind_counts:?})",
        revs[0], final_rev
    );
}

#[test]
fn bounded_history_drops_oldest_and_new_edit_clears_redo() {
    let mut session = EditSession::with_capacity(seed_doc(), 4).expect("session");
    let mut revs = vec![session.revision().to_owned()];
    for i in 0..6_i64 {
        let report = session
            .apply_op(LayoutOp::AddRect {
                cell: s("A"),
                uid: None,
                layer: 1,
                purpose: 0,
                rect: [i * 100, 0, i * 100 + 50, 50],
                net: None,
            })
            .expect("add");
        revs.push(report.revision);
    }
    assert_eq!(session.undo_depth(), 4);
    for i in (2..6).rev() {
        assert!(session.undo());
        assert_eq!(session.revision(), revs[i]);
    }
    assert!(!session.undo(), "oldest two entries were evicted");
    assert_eq!(session.revision(), revs[2]);
    assert!(session.redo());
    assert_eq!(session.revision(), revs[3]);
    session
        .apply_op(LayoutOp::CreateCell { name: s("D") })
        .expect("branch");
    assert_eq!(session.redo_depth(), 0, "a new edit clears the redo stack");
    assert!(!session.redo());
}
