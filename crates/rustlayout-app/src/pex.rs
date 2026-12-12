// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Direct zero-reparse `RustRCX` parasitic extraction bridge for [`LayoutDb`]
//! (supporting `.gds`, `.gds.gz`, `.oas`, and zero-copy `.rlay` layouts).

use std::collections::BTreeMap;
use std::time::Instant;

use rustlayout_core::{Affine2D, PointI64, RectI64};
use rustlayout_db::LayoutDb;
use rustlayout_gds::CellId;
use rustlayout_style::PdkPreset;
use rustrcx_core::geom::Rect as RcxRect;
use rustrcx_formats::overlay::ParasiticOverlay;
use rustrcx_formats::spice::{ExtractionMode, SpiceSubckt};
use rustrcx_gds::{
    FlattenedLayout, GdsExtractConfig, GdsExtractionResult, GdsLabel, extract_flattened_layout,
    path_to_rects, polygon_to_rects,
};
use rustrcx_profile::{Corner, GdsLayerPair, PdkKind, ProcessStack, builtin_stack};
use rustrcx_solver::{
    Bem3dConfig, Fd3dConfig, ReduceMode, SolverEngine, reduce_rc_network, refine_with_3d_solver,
};

/// Port policy of a `RustRCX` `.SUBCKT` netlist emitted by `RustLayout`.
///
/// `RustRCX`'s `GdsExtractionResult::to_spice_subckt` (`rustrcx-gds/src/pipeline.rs`) exports the
/// labeled external port nets as `.SUBCKT` ports, but when a layout carries **no** port label it
/// falls back to exporting **every extracted net** as a port. That netlist has no meaningful
/// interface for LVS or post-layout simulation, so `RustLayout` guards it here (using only the
/// pinned `RustRCX` API, without modifying `RustRCX`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpicePortPolicy {
    /// Keep `RustRCX`'s output byte-for-byte; a portless fallback is reported as a warning.
    #[default]
    AllowPortlessFallback,
    /// Refuse the portless fallback: the layout must carry labeled external ports.
    RequireLabeledPorts,
}

/// A `.SUBCKT` netlist plus a warning when its port list came from the portless fallback.
#[derive(Debug, Clone)]
pub struct PexSpiceNetlist {
    /// The netlist.
    pub subckt: SpiceSubckt,
    /// Set when the layout had no labeled external ports and every extracted net became a port
    /// (not a valid LVS / post-layout simulation interface).
    pub portless_fallback_warning: Option<String>,
}

/// Labeled external ports of an extraction (net order of `RustRCX`).
#[must_use]
pub fn labeled_port_nets(extraction: &GdsExtractionResult) -> Vec<String> {
    extraction
        .layout
        .nets
        .iter()
        .filter(|n| n.is_port)
        .map(|n| n.name.clone())
        .collect()
}

/// Build the `.SUBCKT` netlist of `extraction` under `policy`, guarding the `RustRCX` portless
/// fallback (see [`SpicePortPolicy`]).
///
/// * [`SpicePortPolicy::AllowPortlessFallback`] without `expected_ports`: `RustRCX`'s netlist,
///   unchanged; a portless layout sets [`PexSpiceNetlist::portless_fallback_warning`].
/// * [`SpicePortPolicy::RequireLabeledPorts`]: refuses a layout without labeled ports; otherwise
///   the netlist is identical to the default one (labeled ports in `RustRCX` order).
/// * `expected_ports` (always strict): the header lists exactly those ports in that order; each
///   must match a labeled port (exactly, else ASCII case-insensitively, in which case the node
///   is renamed to the expected spelling throughout the netlist).
///
/// # Errors
/// Returns a message when strict port qualification fails (no labeled ports, an empty, duplicate,
/// or missing expected port).
pub fn pex_spice_subckt(
    extraction: &GdsExtractionResult,
    substrate_net: &str,
    policy: SpicePortPolicy,
    expected_ports: Option<&[String]>,
) -> Result<PexSpiceNetlist, String> {
    let cell = &extraction.layout.top_cell;
    let labeled = labeled_port_nets(extraction);
    let strict = policy == SpicePortPolicy::RequireLabeledPorts || expected_ports.is_some();
    if labeled.is_empty() {
        if strict {
            return Err(format!(
                "strict SPICE ports rejected for cell '{cell}': the layout has zero labeled \
                 external ports (refusing RustRCX's all-nets portless fallback)"
            ));
        }
        return Ok(PexSpiceNetlist {
            subckt: extraction.to_spice_subckt(substrate_net),
            portless_fallback_warning: Some(format!(
                "cell '{cell}' has no labeled external ports: RustRCX exported all {} extracted \
                 nets as .SUBCKT ports (portless fallback); add port labels or pass \
                 --require-ports / --ports",
                extraction.layout.nets.len()
            )),
        });
    }
    let mut subckt = extraction.to_spice_subckt(substrate_net);
    if let Some(expected) = expected_ports {
        subckt.ports = order_expected_ports(&mut subckt, cell, &labeled, expected)?;
    }
    Ok(PexSpiceNetlist {
        subckt,
        portless_fallback_warning: None,
    })
}

/// Validate `expected` against the `labeled` ports and rename case-insensitive matches in place.
fn order_expected_ports(
    subckt: &mut SpiceSubckt,
    cell: &str,
    labeled: &[String],
    expected: &[String],
) -> Result<Vec<String>, String> {
    if expected.is_empty() {
        return Err("strict SPICE ports rejected: the expected port list is empty".to_owned());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut missing = Vec::new();
    let mut rename: BTreeMap<String, String> = BTreeMap::new();
    for want in expected {
        if !seen.insert(want.to_ascii_lowercase()) {
            return Err(format!(
                "strict SPICE ports rejected: duplicate expected port '{want}'"
            ));
        }
        let found = labeled
            .iter()
            .find(|p| *p == want)
            .or_else(|| labeled.iter().find(|p| p.eq_ignore_ascii_case(want)));
        match found {
            Some(found) if found != want => {
                rename.insert(found.clone(), want.clone());
            }
            Some(_) => {}
            None => missing.push(want.as_str()),
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "strict SPICE ports rejected for cell '{cell}': missing labeled external port(s) \
             [{}] (labeled: [{}])",
            missing.join(", "),
            labeled.join(", ")
        ));
    }
    if !rename.is_empty() {
        let remap = |node: &mut String| {
            if let Some(canonical) = rename.get(node.as_str()) {
                node.clone_from(canonical);
            }
        };
        for device in &mut subckt.devices {
            device.nodes_mut().for_each(remap);
        }
        for r in &mut subckt.resistors {
            remap(&mut r.node_a);
            remap(&mut r.node_b);
        }
        for c in &mut subckt.capacitors {
            remap(&mut c.node_a);
            remap(&mut c.node_b);
        }
    }
    Ok(expected.to_vec())
}

const MAX_FLATTEN_DEPTH: usize = 128;
const MAX_FLATTEN_SHAPES: usize = 8_000_000;

/// User-configurable options for running `RustRCX` inside `RustLayout`.
#[derive(Debug, Clone)]
pub struct PexRunConfig {
    /// PDK identifier (`"auto"`, `"sky130A"`, `"ihp-sg13g2"`, `"gf180mcuD"`).
    pub pdk: String,
    /// Process corner (`min`, `nom`, `max`).
    pub corner: Corner,
    /// Extraction solver engine (`2.5D`, `3D-FD`, `3D-BEM`, or `Hybrid`).
    pub engine: SolverEngine,
    /// Parasitic mode (`C`, `CC`, `R`, `RC`, `RCC`).
    pub mode: ExtractionMode,
    /// Optional RC network reduction method (`none`, `floating`, `ticer`).
    pub reduction: ReduceMode,
    /// Optional spatial clipping region in DBU (e.g., current viewport).
    pub region_dbu: Option<RectI64>,
    /// Substrate reference net name for SPICE export.
    pub substrate_net: String,
    /// Active UI PDK preset hint for `"auto"` PDK detection.
    pub preset_hint: PdkPreset,
}

impl Default for PexRunConfig {
    fn default() -> Self {
        Self {
            pdk: "auto".to_owned(),
            corner: Corner::Nom,
            engine: SolverEngine::Pex25d,
            mode: ExtractionMode::RCC,
            reduction: ReduceMode::None,
            region_dbu: None,
            substrate_net: "gnd".to_owned(),
            preset_hint: PdkPreset::Auto,
        }
    }
}

/// Complete parasitic extraction output returned to `RustLayout` CLI and GUI.
#[derive(Debug, Clone)]
pub struct PexRunOutput {
    /// Resolved PDK identifier.
    pub pdk: String,
    /// Corner used.
    pub corner: Corner,
    /// Engine label string.
    pub engine: String,
    /// End-to-end wall-clock runtime in milliseconds.
    pub elapsed_ms: f64,
    /// Full `RustRCX` extraction result (devices, nets, distributed RC network).
    pub extraction: GdsExtractionResult,
    /// Spatial parasitic overlay (`rustrcx.overlay.v1`) for GUI inspection & cross-probing.
    pub overlay: ParasiticOverlay,
}

/// Detect the most likely open PDK name from a `LayoutDb`'s `(layer, datatype)` signatures
/// and optional `PdkPreset` hint.
#[must_use]
pub fn detect_pdk_name(db: &LayoutDb, hint: PdkPreset) -> &'static str {
    match hint {
        PdkPreset::Sky130A => return "sky130A",
        PdkPreset::IhpSg13g2 => return "ihp-sg13g2",
        PdkPreset::Gf180McuD => return "gf180mcuD",
        PdkPreset::Auto | PdkPreset::Canonical => {}
    }
    let has = |l: u16, d: u16| db.layers.iter().any(|k| k.layer == l && k.datatype == d);
    // SKY130A signatures: met1 68/20, li1 67/20, poly 66/20
    if has(68, 20) || has(67, 20) || has(69, 20) {
        return "sky130A";
    }
    // GF180MCU D signatures: Metal1 34/0, Metal2 36/0, Poly2 30/0, Contact 33/0
    if (has(34, 0) && has(30, 0)) || has(36, 0) || has(42, 0) {
        return "gf180mcuD";
    }
    // IHP SG13G2 signatures: Metal1 8/0, Metal2 10/0, GatPoly 5/0, Activ 1/0
    if has(8, 0) || has(10, 0) || has(5, 0) {
        return "ihp-sg13g2";
    }
    "ihp-sg13g2"
}

/// Flatten a cell inside [`LayoutDb`] directly into a `rustrcx_gds::FlattenedLayout`
/// without re-reading the source file from disk (supports `.gds`, `.gds.gz`, `.oas`, `.rlay`).
///
/// # Errors
/// Returns an error string if `top_cell` is invalid, hierarchy depth exceeds limits,
/// or flattened shape count exceeds the safety budget.
pub fn flatten_layout_db(
    db: &LayoutDb,
    top_cell: CellId,
    region: Option<RectI64>,
) -> Result<FlattenedLayout, String> {
    let cell = db
        .cells
        .get(top_cell.index())
        .ok_or_else(|| format!("invalid top cell id {}", top_cell.0))?;
    let dbu_per_um = db.units.um_to_dbu(1.0);
    if !dbu_per_um.is_finite() || dbu_per_um <= 0.0 {
        return Err("layout has invalid non-positive DBU scale".to_owned());
    }

    let mut layers: BTreeMap<GdsLayerPair, Vec<RcxRect>> = BTreeMap::new();
    let mut labels: Vec<GdsLabel> = Vec::new();
    let mut bbox: Option<RcxRect> = None;
    let mut raw_shape_count = 0usize;

    flatten_cell_recursive(
        db,
        top_cell,
        Affine2D::IDENTITY,
        region,
        0,
        &mut layers,
        &mut labels,
        &mut bbox,
        &mut raw_shape_count,
    )?;

    Ok(FlattenedLayout {
        top_cell: cell.name.clone(),
        dbu_per_um,
        layers,
        labels,
        cut_instances: Vec::new(),
        bbox,
        raw_shape_count,
    })
}

fn push_rect(
    pair: GdsLayerPair,
    r: RcxRect,
    region: Option<RectI64>,
    layers: &mut BTreeMap<GdsLayerPair, Vec<RcxRect>>,
    bbox: &mut Option<RcxRect>,
    raw_shape_count: &mut usize,
) -> Result<(), String> {
    if r.lx >= r.ux || r.ly >= r.uy {
        return Ok(());
    }
    let clipped = if let Some(clip) = region {
        let lx = r.lx.max(clip.min_x);
        let ly = r.ly.max(clip.min_y);
        let ux = r.ux.min(clip.max_x);
        let uy = r.uy.min(clip.max_y);
        if lx >= ux || ly >= uy {
            return Ok(());
        }
        RcxRect { lx, ly, ux, uy }
    } else {
        r
    };
    *raw_shape_count += 1;
    if *raw_shape_count > MAX_FLATTEN_SHAPES {
        return Err(format!(
            "flattened layout exceeds safety budget of {MAX_FLATTEN_SHAPES} shapes; extract a smaller viewport region"
        ));
    }
    *bbox = Some(match *bbox {
        Some(b) => RcxRect {
            lx: b.lx.min(clipped.lx),
            ly: b.ly.min(clipped.ly),
            ux: b.ux.max(clipped.ux),
            uy: b.uy.max(clipped.uy),
        },
        None => clipped,
    });
    layers.entry(pair).or_default().push(clipped);
    Ok(())
}

fn flatten_cell_recursive(
    db: &LayoutDb,
    cell_id: CellId,
    xf: Affine2D,
    region: Option<RectI64>,
    depth: usize,
    layers: &mut BTreeMap<GdsLayerPair, Vec<RcxRect>>,
    labels: &mut Vec<GdsLabel>,
    bbox: &mut Option<RcxRect>,
    raw_shape_count: &mut usize,
) -> Result<(), String> {
    if depth > MAX_FLATTEN_DEPTH {
        return Err(format!(
            "cell hierarchy exceeds maximum depth {MAX_FLATTEN_DEPTH}"
        ));
    }
    let Some(cell) = db.cells.get(cell_id.index()) else {
        return Ok(());
    };
    if let Some(clip) = region {
        if !cell.bbox.is_empty() {
            let world_bb = xf.transform_rect_i64(cell.bbox);
            if world_bb.max_x < clip.min_x
                || world_bb.min_x > clip.max_x
                || world_bb.max_y < clip.min_y
                || world_bb.min_y > clip.max_y
            {
                return Ok(());
            }
        }
    }

    let all_rects = db.rects.as_slice();
    let all_pts = db.points.as_slice();

    for bucket in &cell.layers {
        let pair = GdsLayerPair::new(bucket.layer.layer as i16, bucket.layer.datatype as i16);

        // Rectangles
        let rect_slice = &all_rects[bucket.rects.as_range()];
        for r in rect_slice {
            let r64 = RectI64::from_corners(
                i64::from(r.min_x),
                i64::from(r.min_y),
                i64::from(r.max_x),
                i64::from(r.max_y),
            );
            let tr = xf.transform_rect_i64(r64);
            push_rect(
                pair,
                RcxRect {
                    lx: tr.min_x,
                    ly: tr.min_y,
                    ux: tr.max_x,
                    uy: tr.max_y,
                },
                region,
                layers,
                bbox,
                raw_shape_count,
            )?;
        }

        // Polygons
        let poly_pts = &all_pts[bucket.poly_points.as_range()];
        for poly in &bucket.polys {
            let s = poly.vertex_start as usize;
            let e = s + poly.vertex_len as usize;
            if e > poly_pts.len() || poly.vertex_len < 3 {
                continue;
            }
            let world_pts: Vec<[i64; 2]> = poly_pts[s..e]
                .iter()
                .map(|p| {
                    let wp = xf.transform_point_i64(PointI64::new(i64::from(p.x), i64::from(p.y)));
                    [wp.x, wp.y]
                })
                .collect();
            for rect in polygon_to_rects(&world_pts) {
                push_rect(pair, rect, region, layers, bbox, raw_shape_count)?;
            }
        }

        // Paths
        let path_pts = &all_pts[bucket.path_points.as_range()];
        for path in &bucket.paths {
            let s = path.vertex_start as usize;
            let e = s + path.vertex_len as usize;
            if e > path_pts.len() || path.vertex_len < 2 {
                continue;
            }
            let world_pts: Vec<[i64; 2]> = path_pts[s..e]
                .iter()
                .map(|p| {
                    let wp = xf.transform_point_i64(PointI64::new(i64::from(p.x), i64::from(p.y)));
                    [wp.x, wp.y]
                })
                .collect();
            let width = i64::from(path.width.abs());
            let (bgnextn, endextn) = match path.pathtype {
                1 | 2 => (width / 2, width / 2),
                4 => (i64::from(path.bgnextn), i64::from(path.endextn)),
                _ => (0, 0),
            };
            for rect in path_to_rects(
                &world_pts,
                width,
                i16::from(path.pathtype),
                bgnextn,
                endextn,
            ) {
                push_rect(pair, rect, region, layers, bbox, raw_shape_count)?;
            }
        }

        // Text labels
        for t in &bucket.texts {
            let wp = xf.transform_point_i64(PointI64::new(
                i64::from(t.position.x),
                i64::from(t.position.y),
            ));
            if let Some(clip) = region {
                if wp.x < clip.min_x || wp.x > clip.max_x || wp.y < clip.min_y || wp.y > clip.max_y
                {
                    continue;
                }
            }
            labels.push(GdsLabel {
                layer: pair,
                text: t.text.clone(),
                at: [wp.x, wp.y],
                is_top: depth == 0,
            });
        }
    }

    for sref in &cell.srefs {
        let child_xf = xf.compose(sref.transform);
        flatten_cell_recursive(
            db,
            sref.target,
            child_xf,
            region,
            depth + 1,
            layers,
            labels,
            bbox,
            raw_shape_count,
        )?;
    }

    for aref in &cell.arefs {
        let count = usize::from(aref.cols) * usize::from(aref.rows);
        if count > 1_000_000 {
            return Err(format!(
                "AREF instance count {count} exceeds extraction budget"
            ));
        }
        for col in 0..aref.cols {
            for row in 0..aref.rows {
                let child_xf = xf.compose(aref.instance_transform(col, row));
                flatten_cell_recursive(
                    db,
                    aref.target,
                    child_xf,
                    region,
                    depth + 1,
                    layers,
                    labels,
                    bbox,
                    raw_shape_count,
                )?;
            }
        }
    }

    Ok(())
}

/// Resolve the [`ProcessStack`] for a [`PexRunConfig`].
///
/// # Errors
/// Returns an error string if the PDK preset name is unknown.
pub fn resolve_process_stack(db: &LayoutDb, cfg: &PexRunConfig) -> Result<ProcessStack, String> {
    let pdk_name = if cfg.pdk.eq_ignore_ascii_case("auto") || cfg.pdk.is_empty() {
        detect_pdk_name(db, cfg.preset_hint)
    } else {
        cfg.pdk.as_str()
    };
    let kind = PdkKind::parse(pdk_name).ok_or_else(|| {
        format!("unknown PDK '{pdk_name}'; expected sky130A, ihp-sg13g2, or gf180mcuD")
    })?;
    Ok(builtin_stack(kind, cfg.corner))
}

/// Run full `RustRCX` parasitic extraction directly on a cell inside [`LayoutDb`].
///
/// # Errors
/// Returns an error string on stack resolution, flattening, or extraction failure.
pub fn run_layout_pex(
    db: &LayoutDb,
    top_cell: CellId,
    cfg: &PexRunConfig,
) -> Result<PexRunOutput, String> {
    let t0 = Instant::now();
    let stack = resolve_process_stack(db, cfg)?;
    let flat = flatten_layout_db(db, top_cell, cfg.region_dbu)?;

    let extract_cfg = GdsExtractConfig {
        cell: Some(flat.top_cell.clone()),
        mode: cfg.mode,
        ..GdsExtractConfig::default()
    };
    let base = extract_flattened_layout(&flat, &stack, &extract_cfg);

    let (mut result, _cap3d) = refine_with_3d_solver(
        base,
        &stack,
        cfg.engine,
        cfg.mode,
        &Fd3dConfig::default(),
        &Bem3dConfig::default(),
        extract_cfg.fvm_grid_max,
    );

    if cfg.reduction != ReduceMode::None {
        let (reduced, _stats) = reduce_rc_network(&result.network, cfg.reduction);
        result.network = reduced;
    }

    let overlay = result.to_overlay();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    Ok(PexRunOutput {
        pdk: stack.pdk.as_str().to_owned(),
        corner: cfg.corner,
        engine: result.engine.clone(),
        elapsed_ms,
        extraction: result,
        overlay,
    })
}
