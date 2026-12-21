// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RF routing geometry: exact 45-degree bends and miters on the 5 nm grid, 45-degree tapers,
//! symmetric / trombone-matched differential pairs with exact `a + b sqrt 2` arc lengths,
//! lambda/20 via fences, and a TopMetal2 RF layout built from them that the real `rustdrc`
//! (when available) reports clean.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use rustlayout_pcell::builder::Builder;
use rustlayout_pcell::probe::{gds_bytes, probe_doc};
use rustlayout_pcell::recipe;
use rustlayout_pcell::rf::{SQRT2, trace45, via_stack_fill};
use rustlayout_route::rf::{
    ArcLen, MirrorAxis, chamfer_path, coupled_pair, fence_pitch, is_grid_45, is_grid_45_ring,
    mitered_bend90, symmetric_pair, taper45, via_fence,
};
use rustlayout_tech::{ToolPaths, run_drc};

const G: i64 = 5;

#[test]
fn arc_length_comparisons_are_exact() {
    // 1414 < 1000 sqrt 2 (1414.21...) < 1415.
    let a = ArcLen {
        axis: 1414,
        diag: 0,
    };
    let b = ArcLen {
        axis: 0,
        diag: 1000,
    };
    assert_eq!(a.exact_cmp(b), Ordering::Less);
    assert_eq!(
        ArcLen {
            axis: 1415,
            diag: 0
        }
        .exact_cmp(b),
        Ordering::Greater
    );
    assert!(a.within(b, 1));
    assert!(!a.within(b, 0));
    assert_eq!(
        ArcLen::of(&[[0, 0], [100, 0], [200, 100]]),
        ArcLen {
            axis: 100,
            diag: 100
        }
    );
}

#[test]
fn chamfered_path_is_exact_45_on_grid() {
    let man = [
        [0, 0],
        [50_000, 0],
        [50_000, 40_000],
        [-20_000, 40_000],
        [-20_000, 90_000],
    ];
    let c = 7_003; // rounded down to the grid
    let p = chamfer_path(&man, c, G).unwrap_or_else(|e| panic!("{e}"));
    assert!(is_grid_45(&p, G), "{p:?}");
    let (l0, l1) = (ArcLen::of(&man), ArcLen::of(&p));
    // Three corners: each removes 2c of axis length and adds c of diagonal.
    let cg = 7_000;
    assert_eq!(
        l1,
        ArcLen {
            axis: l0.axis - 6 * cg,
            diag: 3 * cg
        }
    );
    assert!(l1.exact_cmp(l0) == Ordering::Less);
    assert!(
        chamfer_path(&man, 30_000, G).is_err(),
        "legs too short must fail closed"
    );
}

#[test]
fn mitered_bends_all_orientations() {
    let dirs = [[1, 0], [0, 1], [-1, 0], [0, -1]];
    for din in dirs {
        for dout in dirs {
            let r = mitered_bend90([10_000, -5_000], din, dout, 10_000, 20_000, 0.5, G);
            if din[0] * dout[0] + din[1] * dout[1] != 0 {
                assert!(r.is_err(), "{din:?} -> {dout:?}");
                continue;
            }
            let ring = r.unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(ring.len(), 7, "{ring:?}");
            assert!(is_grid_45_ring(&ring, G), "{ring:?}");
        }
    }
    // A square corner has no diagonal edge.
    let sq = mitered_bend90([0, 0], [1, 0], [0, 1], 4_000, 10_000, 0.0, G).unwrap_or_default();
    assert_eq!(sq.len(), 6);
}

#[test]
fn taper_is_45_degree() {
    let t = taper45([0, 0], [0, 1], 30_000, 4_000, 20_000, G).unwrap_or_else(|e| panic!("{e}"));
    assert!(is_grid_45_ring(&t, G), "{t:?}");
    assert!(
        t.contains(&[-2_000, 0]) && t.contains(&[10_000, 8_000]),
        "{t:?}"
    );
    assert!(taper45([0, 0], [1, 0], 5_000, 4_000, 20_000, G).is_err());
}

#[test]
fn symmetric_pair_lengths_equal_exactly() {
    let p = [
        [2_000, 0],
        [2_000, 30_000],
        [12_000, 40_000],
        [12_000, 90_000],
    ];
    let pair =
        symmetric_pair(&p, MirrorAxis::X(0), 2_000, 2_000, G).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(pair.len_p, pair.len_n);
    assert_eq!(pair.n[2], [-12_000, 40_000]);
    assert!(symmetric_pair(&p, MirrorAxis::X(5_000), 2_000, 2_000, G).is_err());
    assert!(
        symmetric_pair(&p, MirrorAxis::X(0), 4_000, 2_000, G).is_err(),
        "too close to the axis"
    );
}

fn u_center() -> Vec<[i64; 2]> {
    // Two left turns: the left (p) conductor is the inner, shorter one.
    let man = [[0, 0], [400_000, 0], [400_000, 150_000], [0, 150_000]];
    chamfer_path(&man, 20_000, G).unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn coupled_pair_trombone_matches_within_2um() {
    let c = u_center();
    let (s, w) = (4_000, 6_000);
    let pair = coupled_pair(&c, s, w, 2_000, G).unwrap_or_else(|e| panic!("{e}"));
    assert!(is_grid_45(&pair.p, G) && is_grid_45(&pair.n, G));
    let t = pair
        .trombone
        .unwrap_or_else(|| panic!("a U-turn pair needs a trombone"));
    assert!(t.height > 0);
    assert!(
        pair.len_p.within(pair.len_n, 2_000),
        "{}",
        pair.mismatch_nm()
    );
    assert!(pair.mismatch_nm().abs() <= 2_000.0);
    // Without the trombone the offsets differ by far more than the tolerance.
    let raw = coupled_pair(&c, s, w, 1_000_000, G).unwrap_or_else(|e| panic!("{e}"));
    assert!(raw.trombone.is_none());
    assert!(raw.mismatch_nm().abs() > 10_000.0, "{}", raw.mismatch_nm());
    // Deterministic.
    assert_eq!(coupled_pair(&c, s, w, 2_000, G).ok(), Some(pair));
}

#[test]
fn via_fence_pitch_and_sites() {
    let (p, lambda) = fence_pitch(20_000, 100.0, 4.1, 3_640, G);
    assert_eq!(p, 20_000);
    assert!((lambda - 299_792_458.0 / (100.0 * 4.1f64.sqrt())).abs() < 1.0);
    let (p2, l2) = fence_pitch(20_000, 1_000.0, 4.1, 3_640, G);
    assert!(p2 as f64 <= l2 / 20.0 && p2 % G == 0 && p2 > 7_000, "{p2}");
    let (p3, _) = fence_pitch(20_000, 20_000.0, 4.1, 3_640, G);
    assert_eq!(p3, 3_640, "clamped to the via minimum pitch");
    let path = [[0, 0], [100_000, 0], [150_000, 50_000]];
    let sites = via_fence(&path, 15_000, p, G).unwrap_or_else(|e| panic!("{e}"));
    assert!(sites.iter().all(|s| s[0] % G == 0 && s[1] % G == 0));
    let north: Vec<_> = sites.iter().filter(|s| s[1] == 15_000).collect();
    assert_eq!(north.len(), 5);
    assert!(north.windows(2).all(|w| w[1][0] - w[0][0] == p));
    // Diagonal piece: consecutive sites along one side are at most `p` apart (arc).
    let diag: Vec<_> = sites
        .iter()
        .filter(|s| s[0] > 100_000 && s[1] - s[0] > -100_000 - 20_000 && s[1] > s[0] - 100_000)
        .collect();
    for w in diag.windows(2) {
        let d = ((w[1][0] - w[0][0]) as f64).hypot((w[1][1] - w[0][1]) as f64);
        if (w[1][0] - w[0][0]).abs() == (w[1][1] - w[0][1]).abs() {
            assert!(d <= p as f64 + 1e-6, "{d}");
        }
    }
}

/// A TopMetal2 RF arrangement drawn entirely with the helpers above: a trombone-matched
/// coupled pair, a mitered bend, a 45-degree taper and a TopMetal1/TopMetal2 via fence.
#[test]
fn rf_route_geometry_is_drc_clean() {
    let rc = recipe("ihp-sg13g2").unwrap_or_else(|e| panic!("{e}"));
    let tm2 = rc.t.metal("tm2").map(|m| m.gds).unwrap_or((134, 0));
    let tm1 = rc.t.metal("tm1").map(|m| m.gds).unwrap_or((126, 0));
    let mut b = Builder::new();
    // 5 um traces stay at the TopMetal2 wide-metal threshold (TM2.bR applies above 5 um).
    let (s, w) = (4_000, 5_000);
    let pair = coupled_pair(&u_center(), s, w, 2_000, G).unwrap_or_else(|e| panic!("{e}"));
    for line in [&pair.p, &pair.n] {
        let poly = trace45(line, w, 2_000, G).unwrap_or_else(|e| panic!("{e}"));
        assert!(is_grid_45_ring(&poly, G));
        b.polygon(tm2, &poly);
    }
    let bend = mitered_bend90([600_000, 0], [1, 0], [0, 1], 10_000, 30_000, 0.5, G)
        .unwrap_or_else(|e| panic!("{e}"));
    b.polygon(tm2, &bend);
    let taper = taper45([600_000, 30_000], [0, 1], 40_000, 10_000, 30_000, G)
        .unwrap_or_else(|e| panic!("{e}"));
    b.polygon(tm2, &taper);
    // Fence along a straight line beside the bend's input leg.
    let (pitch, _) = fence_pitch(20_000, 100.0, 4.1, 3_640, G);
    let sites = via_fence(&[[480_000, -60_000], [560_000, -60_000]], 12_000, pitch, G)
        .unwrap_or_else(|e| panic!("{e}"));
    b.rect(tm2, [480_000, -65_000, 560_000, -55_000]);
    for c in &sites {
        let r = [c[0] - 1_000, c[1] - 1_000, c[0] + 1_000, c[1] + 1_000];
        b.rect(tm1, r);
        b.rect(tm2, r);
        via_stack_fill(rc, &mut b, "tm1", "tm2", r).unwrap_or_else(|e| panic!("{e}"));
    }
    let p0 = pair.p[0];
    b.terminal(
        "P",
        tm2,
        [p0[0], p0[1] - w / 2, p0[0] + 2_000, p0[1] + w / 2],
    );
    let cell = b
        .finish(rc.pdk, "rf_route_test", BTreeMap::new())
        .unwrap_or_else(|e| panic!("{e}"));
    let tools = ToolPaths::discover(None);
    if tools.rustdrc.is_none() {
        assert!(
            std::env::var_os("RUSTLAYOUT_REQUIRE_TOOLS").is_none(),
            "rustdrc required"
        );
        return;
    }
    let probe = probe_doc(rc, &cell).unwrap_or_else(|e| panic!("{e}"));
    let dir = std::env::temp_dir().join(format!("rustlayout-rf-route-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    let gds = dir.join("rf_route.gds");
    std::fs::write(
        &gds,
        gds_bytes(&probe.doc).unwrap_or_else(|e| panic!("{e}")),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let drc =
        run_drc(&tools, &gds, "ihp-sg13g2", Some("TOP"), None).unwrap_or_else(|e| panic!("{e}"));
    assert!(drc.clean, "DRC: {:?}", drc.rule_counts);
    let _ = SQRT2;
}
