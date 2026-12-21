// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! IHP SG13G2 split-gate MOS varactor `sg13_hv_svaricap` (alias `svaricap`), a clean-room
//! accumulation-mode MOS capacitor (Razavi, *RF Microelectronics*, MOS varactors): thick-oxide
//! gate fingers over one N+ Activ plate inside NWell + nBuLay, alternating between two gate
//! nets `G1` / `G2` with contacted N+ diffusion (`W`, the well / plate terminal) between every
//! finger, the `SVaricap` recognition text on `TEXT` inside every plate, and a contacted
//! substrate ring `BN`.
//!
//! Parameters: `w` finger width (um, default 3.74), `l` gate length (um, default 0.8, the
//! 3.3 V `Gat.a3` minimum 0.45 applies), `nx` G1/G2 finger pairs per row, `ny` rows, `m`
//! multiplier (extra pairs per row).

use std::collections::BTreeMap;

use rustlayout_edit::{EditResult, GeneratedCell};
use rustlayout_tech::Gds;

use crate::builder::{Builder, gen_err};
use crate::mos::{RowDev, RowSpec, build_row, hv_rules};
use crate::params::{P, um_str};
use crate::recipe::Recipe;
use crate::rf::{Norm, ceil_to, floor_to, ptap_ring};
use crate::rf_passive::{ihp_only, len_or};

const NBULAY: Gds = (32, 0);
const TEXT: Gds = (63, 0);

/// `sg13_hv_svaricap` generator.
///
/// # Errors
/// Bad parameters or a non-IHP PDK.
pub fn svaricap(rc: &Recipe, params: &BTreeMap<String, String>) -> EditResult<GeneratedCell> {
    let kind = "sg13_hv_svaricap";
    ihp_only(rc, kind)?;
    let p = P::new(kind, params);
    let g = rc.grid;
    let w = ceil_to(len_or(&p, &["w"], 3740)?, g);
    let l = ceil_to(len_or(&p, &["l"], 800)?, g);
    if l < hv_rules::NMOS_MIN_L {
        return Err(gen_err(
            kind,
            format!("l = {} um below the 0.45 um thick-oxide minimum", um_str(l)),
        ));
    }
    if !(1000..=20_000).contains(&w) {
        return Err(gen_err(kind, "w must be within 1..20 um"));
    }
    let nx = p.int(&["nx"], 1, 1, 32)?;
    let ny = p.int(&["ny"], 1, 1, 8)?;
    let m = p.int(&["m"], 1, 1, 16)?;
    let pairs = nx * m;
    let devs = vec![
        RowDev {
            label: "C1".into(),
            d: "W".into(),
            g: "G1".into(),
            s: "W".into(),
        },
        RowDev {
            label: "C2".into(),
            d: "W".into(),
            g: "G2".into(),
            s: "W".into(),
        },
    ];
    let seq: Vec<usize> = (0..pairs).flat_map(|_| [0usize, 1]).collect();
    let spec = RowSpec {
        pmos: false,
        w,
        l,
        rows: vec![seq; ny as usize],
        devs,
        dummies: 0,
        tap: false,
        bulk: "BN".into(),
        hv: true,
    };
    let mut b = Builder::new();
    build_row(rc, &spec, &mut b, kind)?;
    // Plates (one N+ Activ per row) carry the recognition text.
    let plates: Vec<[i64; 4]> = b
        .rects()
        .iter()
        .filter(|(l, _)| *l == rc.active)
        .map(|(_, r)| *r)
        .collect();
    if plates.is_empty() {
        return Err(gen_err(kind, "no plate diffusion"));
    }
    let mut act_bb = plates[0];
    for r in &plates {
        b.text(
            TEXT,
            [
                floor_to((r[0] + r[2]) / 2, g),
                floor_to((r[1] + r[3]) / 2, g),
            ],
            "SVaricap",
        );
        act_bb = [
            act_bb[0].min(r[0]),
            act_bb[1].min(r[1]),
            act_bb[2].max(r[2]),
            act_bb[3].max(r[3]),
        ];
    }
    let enc = hv_rules::NWELL_ENC.max(rc.nwell_enc);
    let nw = [
        act_bb[0] - enc,
        act_bb[1] - enc,
        act_bb[2] + enc,
        act_bb[3] + enc,
    ];
    b.rect(rc.nwell, nw);
    b.rect(NBULAY, nw);
    let gap = ceil_to(len_or(&p, &["ring_gap"], 1500)?, 2 * g);
    let bb = b.bbox().unwrap_or(nw);
    let inner = [bb[0] - gap, bb[1] - gap, bb[2] + gap, bb[3] + gap];
    ptap_ring(rc, &mut b, inner, "BN");
    let mut norm = Norm::default();
    norm.set("model", "sg13_hv_svaricap")
        .um("w", w)
        .um("l", l)
        .set("nx", nx)
        .set("ny", ny)
        .set("m", m)
        .set("fingers", pairs)
        .um("ring_gap", gap);
    b.finish(rc.pdk, kind, norm.0)
}
