// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Per-PDK construction recipe: layer roles and the rule values the generators build to,
//! taken from the RustDRC deck (via [`TechRules`]) with documented fallbacks for rules the
//! deck does not encode.

use rustlayout_tech::rules::canonical_pdk;
use rustlayout_tech::{Gds, TechRules};

/// Device-level process recipe.
#[derive(Debug, Clone)]
pub struct Recipe {
    /// Tech rules.
    pub t: TechRules,
    /// Canonical PDK id.
    pub pdk: &'static str,
    /// Manufacturing grid.
    pub grid: i64,
    /// Track pitch.
    pub pitch: i64,
    /// Bus / route wire width.
    pub bus_w: i64,
    /// Device active (diffusion) drawing layer.
    pub active: Gds,
    /// Tap diffusion layer (SKY130 `tap`; active elsewhere).
    pub tap: Gds,
    /// Poly.
    pub poly: Gds,
    /// Contact (diffusion/poly to the strap conductor).
    pub cont: Gds,
    /// Strap conductor (IHP/GF180 Metal1, SKY130 li1).
    pub strap: Gds,
    /// Strap conductor deck name.
    pub strap_name: String,
    /// Strap-to-bus cut (IHP/GF180 Via1, SKY130 mcon).
    pub scut: Gds,
    /// Bus conductor (IHP/GF180 Metal2, SKY130 met1).
    pub bus: Gds,
    /// Bus conductor deck name.
    pub bus_name: String,
    /// N-well.
    pub nwell: Gds,
    /// P+ implant (IHP pSD, SKY130 psdm, GF180 Pplus).
    pub pimp: Gds,
    /// N+ implant (`None` for IHP where n+ is the default).
    pub nimp: Option<Gds>,
    /// Contact size.
    pub cont_w: i64,
    /// Contact spacing.
    pub cont_s: i64,
    /// Diffusion enclosure of contact.
    pub act_enc: i64,
    /// Poly enclosure of contact.
    pub poly_enc: i64,
    /// Poly contact to diffusion spacing.
    pub cpoly_act: i64,
    /// Diffusion contact to gate spacing.
    pub cont_gate: i64,
    /// Strap conductor min width / spacing / area.
    pub strap_w: i64,
    /// Strap spacing.
    pub strap_s: i64,
    /// Strap min area.
    pub strap_area: i64,
    /// `(min, opposite)` strap enclosure of contact.
    pub strap_enc_cont: (i64, i64),
    /// Strap-cut size / spacing.
    pub scut_w: i64,
    /// Strap-cut spacing.
    pub scut_s: i64,
    /// `(min, opposite)` strap enclosure of the strap cut.
    pub strap_enc_scut: (i64, i64),
    /// `(min, opposite)` bus enclosure of the strap cut.
    pub bus_enc_scut: (i64, i64),
    /// Bus min spacing.
    pub bus_s: i64,
    /// Bus min area.
    pub bus_area: i64,
    /// Poly min width / spacing / area.
    pub poly_w: i64,
    /// Poly spacing.
    pub poly_s: i64,
    /// Poly min area.
    pub poly_area: i64,
    /// Diffusion min width / spacing / area.
    pub act_w: i64,
    /// Diffusion spacing.
    pub act_s: i64,
    /// Diffusion min area.
    pub act_area: i64,
    /// Field poly to diffusion spacing.
    pub poly_act: i64,
    /// Gate end-cap extension past diffusion.
    pub endcap: i64,
    /// N-well enclosure of diffusion.
    pub nwell_enc: i64,
    /// N-well min width.
    pub nwell_w: i64,
    /// Implant enclosure of diffusion.
    pub imp_enc: i64,
}

fn nz(v: i64, fallback: i64) -> i64 {
    if v > 0 { v } else { fallback }
}

impl Recipe {
    /// Recipe for a PDK alias.
    ///
    /// # Errors
    /// Unknown PDK.
    pub fn new(pdk: &str) -> Result<Self, String> {
        let canon = canonical_pdk(pdk).ok_or_else(|| format!("unknown PDK '{pdk}'"))?;
        let t = TechRules::builtin(canon)?;
        let r = match canon {
            "ihp-sg13g2" => {
                let strap = "m1";
                let bus = "m2";
                Self::assemble(
                    t,
                    canon,
                    Roles {
                        active: "active",
                        tap: "active",
                        poly: "poly",
                        cont: "cont",
                        strap,
                        scut: "v1",
                        bus,
                        nwell: "nwell",
                        pimp: "psd",
                        nimp: None,
                    },
                    Fallbacks {
                        act_enc: 70,
                        cont_gate: 110,
                        poly_act: 70,
                        endcap: 180,
                        nwell_enc: 310,
                        imp_enc: 180,
                        strap_enc_cont: (0, 50),
                    },
                )
            }
            "sky130A" => Self::assemble(
                t,
                canon,
                Roles {
                    active: "active",
                    tap: "tap",
                    poly: "poly",
                    cont: "licon",
                    strap: "li1",
                    scut: "mcon",
                    bus: "m1",
                    nwell: "nwell",
                    pimp: "psdm",
                    nimp: Some("nsdm"),
                },
                Fallbacks {
                    act_enc: 60,
                    cont_gate: 60,
                    poly_act: 75,
                    endcap: 130,
                    nwell_enc: 180,
                    imp_enc: 130,
                    strap_enc_cont: (0, 80),
                },
            ),
            _ => Self::assemble(
                t,
                canon,
                Roles {
                    active: "active",
                    tap: "active",
                    poly: "poly",
                    cont: "cont",
                    strap: "m1",
                    scut: "v1",
                    bus: "m2",
                    nwell: "nwell",
                    pimp: "pplus",
                    nimp: Some("nplus"),
                },
                Fallbacks {
                    act_enc: 70,
                    cont_gate: 150,
                    poly_act: 100,
                    endcap: 220,
                    nwell_enc: 430,
                    imp_enc: 180,
                    strap_enc_cont: (5, 60),
                },
            ),
        };
        Ok(r)
    }

    fn assemble(t: TechRules, pdk: &'static str, ro: Roles, fb: Fallbacks) -> Self {
        let g = |n: &str| t.gds(n);
        let enc = |o: &str, i: &str| t.enc(o, i);
        let cont_enc = enc(ro.strap, ro.cont);
        let strap_enc_cont = (
            cont_enc.0.max(fb.strap_enc_cont.0),
            cont_enc.1.max(fb.strap_enc_cont.1),
        );
        let scut_below = t
            .cut_between(ro.strap, ro.bus)
            .map(|c| (c.enc_below.first().copied().unwrap_or((0, 0)), c.enc_above))
            .unwrap_or(((0, 0), (0, 0)));
        let act_enc_deck = enc(ro.active, ro.cont).0;
        let poly_enc_deck = enc(ro.poly, ro.cont).0;
        Self {
            pdk,
            grid: t.grid,
            pitch: t.track_pitch,
            bus_w: t.route_width,
            active: g(ro.active),
            tap: g(ro.tap),
            poly: g(ro.poly),
            cont: g(ro.cont),
            strap: g(ro.strap),
            strap_name: ro.strap.to_owned(),
            scut: g(ro.scut),
            bus: g(ro.bus),
            bus_name: ro.bus.to_owned(),
            nwell: g(ro.nwell),
            pimp: g(ro.pimp),
            nimp: ro.nimp.map(g),
            cont_w: t.width(ro.cont),
            cont_s: t.space(ro.cont),
            act_enc: act_enc_deck.max(fb.act_enc),
            poly_enc: nz(poly_enc_deck, 70),
            cpoly_act: nz(t.space2(ro.cont, ro.active), 150),
            cont_gate: t.space2(ro.cont, ro.poly).max(fb.cont_gate),
            strap_w: t.width(ro.strap),
            strap_s: t.space(ro.strap),
            strap_area: t.area(ro.strap),
            strap_enc_cont,
            scut_w: t.width(ro.scut),
            scut_s: t.space(ro.scut),
            strap_enc_scut: scut_below.0,
            bus_enc_scut: scut_below.1,
            bus_s: t.space(ro.bus),
            bus_area: t.area(ro.bus),
            poly_w: t.width(ro.poly),
            poly_s: t.space(ro.poly),
            poly_area: t.area(ro.poly),
            act_w: t.width(ro.active),
            act_s: t.space(ro.active),
            act_area: t.area(ro.active),
            poly_act: t.space2(ro.poly, ro.active).max(fb.poly_act),
            endcap: fb.endcap,
            nwell_enc: fb.nwell_enc,
            nwell_w: nz(t.width(ro.nwell), 840),
            imp_enc: fb.imp_enc,
            t,
        }
    }

    /// Rounds up to the grid.
    #[must_use]
    pub fn up(&self, v: i64) -> i64 {
        let g = self.grid;
        v.div_euclid(g) * g + if v.rem_euclid(g) == 0 { 0 } else { g }
    }

    /// Rounds down to the grid.
    #[must_use]
    pub fn down(&self, v: i64) -> i64 {
        v.div_euclid(self.grid) * self.grid
    }

    /// Rounds up to an even multiple of the grid (so the half-size stays on grid).
    #[must_use]
    pub fn up2(&self, v: i64) -> i64 {
        let g = 2 * self.grid;
        v.div_euclid(g) * g + if v.rem_euclid(g) == 0 { 0 } else { g }
    }

    /// Smallest track coordinate `>= v`.
    #[must_use]
    pub fn track_up(&self, v: i64) -> i64 {
        let p = self.pitch;
        v.div_euclid(p) * p + if v.rem_euclid(p) == 0 { 0 } else { p }
    }

    /// Largest track coordinate `<= v`.
    #[must_use]
    pub fn track_down(&self, v: i64) -> i64 {
        v.div_euclid(self.pitch) * self.pitch
    }

    /// Strap width able to carry a contact and a strap cut.
    #[must_use]
    pub fn strap_width(&self) -> i64 {
        self.up2(
            self.strap_w
                .max(self.cont_w + 2 * self.strap_enc_cont.0)
                .max(self.scut_w + 2 * self.strap_enc_scut.0),
        )
    }

    /// Square side satisfying a min area for a pad `w` wide.
    #[must_use]
    pub fn len_for_area(&self, w: i64, area: i64) -> i64 {
        if w <= 0 {
            return 0;
        }
        self.up2((area + w - 1) / w)
    }

    /// GDS pair of a metal by deck name.
    #[must_use]
    pub fn gds(&self, name: &str) -> Gds {
        self.t.gds(name)
    }
}

struct Roles {
    active: &'static str,
    tap: &'static str,
    poly: &'static str,
    cont: &'static str,
    strap: &'static str,
    scut: &'static str,
    bus: &'static str,
    nwell: &'static str,
    pimp: &'static str,
    nimp: Option<&'static str>,
}

struct Fallbacks {
    act_enc: i64,
    cont_gate: i64,
    poly_act: i64,
    endcap: i64,
    nwell_enc: i64,
    imp_enc: i64,
    strap_enc_cont: (i64, i64),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipes_resolve() {
        for p in ["ihp", "sky130", "gf180"] {
            let r = Recipe::new(p).unwrap_or_else(|e| panic!("{e}"));
            assert!(r.cont_w > 0 && r.scut_w > 0 && r.poly_w > 0, "{p}: {r:?}");
            assert!(r.strap_width() >= r.strap_w, "{p}");
        }
        let ihp = Recipe::new("ihp").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(ihp.strap_width(), 210);
        assert_eq!(
            (ihp.cont_w, ihp.act_enc, ihp.poly_enc, ihp.cpoly_act),
            (160, 70, 70, 140)
        );
        assert_eq!(ihp.strap_enc_scut, (10, 50));
        assert_eq!(ihp.bus_enc_scut, (5, 50));
    }
}
