//! Multi-threaded pure-Rust CPU software rasterizer for headless rendering & XOR diff.
//!
//! Used by `--device cpu` (default) and headless CI environments without GPU drivers,
//! and provides the CPU baseline for `--device auto` selection and GPU speedup benchmarks.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use rayon::prelude::*;
use rustlayout_core::{
    Affine2D, CameraState, LayerKey, LayoutOverlay, PointI32, PointI64, RectI32, RectI64, Result,
};
use rustlayout_db::{DrawItem, LayoutDb, QueryBudget, QueryConfig, query_viewport};
use rustlayout_gds::{CellId, path_to_polygon};
use rustlayout_style::{LayerStyle, LayerStyleTable, Rgba8, StipplePattern};

use crate::overlay::{OverlayStats, composite_overlays_rgba};
use crate::renderer::{PassTimings, RenderOptions, RenderStats, write_rgba_png};
use crate::vram::VramStats;

#[derive(Default)]
struct LayerWork {
    rect_slices: Vec<(u32, u32, Affine2D)>,
    polys: Vec<(CellId, u16, u32, Affine2D)>,
    paths: Vec<(CellId, u16, u32, Affine2D)>,
    lod_quads: Vec<(RectI64, u8)>,
}

/// Rasterizes a layout on CPU threads using Rayon and writes the final RGBA8 image to PNG.
///
/// # Errors
/// Returns [`rustlayout_core::LayoutError`] if overlay compositing or PNG writing fails.
pub fn render_to_png_with_overlay_cpu(
    db: &LayoutDb,
    top_cell: CellId,
    camera: &CameraState,
    styles: &LayerStyleTable,
    options: RenderOptions,
    overlays: &[LayoutOverlay],
    out_path: &Path,
) -> Result<(RenderStats, OverlayStats)> {
    let (mut rgba, stats) = render_to_rgba_cpu(db, top_cell, camera, styles, options)?;
    let overlay_stats = if overlays.is_empty() {
        OverlayStats::default()
    } else {
        composite_overlays_rgba(&mut rgba, camera, overlays)?
    };
    write_rgba_png(
        out_path,
        camera.viewport_width,
        camera.viewport_height,
        &rgba,
    )?;
    Ok((stats, overlay_stats))
}

/// Renders a layout into a straight RGBA8 viewport buffer on CPU threads.
///
/// # Errors
/// Returns [`rustlayout_core::LayoutError`] on internal rendering failures.
pub fn render_to_rgba_cpu(
    db: &LayoutDb,
    top_cell: CellId,
    camera: &CameraState,
    styles: &LayerStyleTable,
    options: RenderOptions,
) -> Result<(Vec<u8>, RenderStats)> {
    let t_total = Instant::now();
    let w = camera.viewport_width.max(1) as usize;
    let h = camera.viewport_height.max(1) as usize;

    let visible_layers: Vec<&LayerStyle> = styles.layers.iter().filter(|l| l.visible).collect();
    let visible_set: HashSet<LayerKey> = visible_layers.iter().map(|l| l.layer).collect();

    let t_cull = Instant::now();
    let (by_layer, rects_drawn, poly_buckets, lod_quads_drawn) =
        collect_draw_work(db, top_cell, camera, options, &visible_set);
    let cull_ms = t_cull.elapsed().as_secs_f64() * 1000.0;

    let t_raster = Instant::now();
    let layer_masks: Vec<(&LayerStyle, Option<Vec<[u8; 2]>>)> = visible_layers
        .par_iter()
        .map(|&style| {
            let mask = by_layer.get(&style.layer).map(|work| {
                rasterize_layer_mask(
                    db,
                    work,
                    camera,
                    w,
                    h,
                    options.draw_borders && style.width > 0,
                    options.border_width_px.max(1.0),
                )
            });
            (style, mask)
        })
        .collect();
    let raster_ms = t_raster.elapsed().as_secs_f64() * 1000.0;

    let t_comp = Instant::now();
    let bg = styles.background;
    let mut rgba = vec![0u8; w * h * 4];
    rgba.par_chunks_mut(w * 4)
        .enumerate()
        .for_each(|(y, row_bytes)| {
            for x in 0..w {
                let off = x * 4;
                row_bytes[off] = bg.r;
                row_bytes[off + 1] = bg.g;
                row_bytes[off + 2] = bg.b;
                row_bytes[off + 3] = 255;
            }
            let row_base = y * w;
            for (style, mask_opt) in &layer_masks {
                let Some(mask) = mask_opt.as_deref() else {
                    continue;
                };
                let draw_border = options.draw_borders && style.width > 0;
                let stipple: Option<&StipplePattern> = if options.draw_stipples {
                    Some(styles.stipples.get(style.stipple_id))
                } else {
                    None
                };
                let fill = style.fill_color;
                let frame = style.frame_color;
                let opacity = style.opacity.clamp(0.0, 1.0);
                let mask_row = &mask[row_base..row_base + w];

                for (x, &[fill_u8, border_u8]) in mask_row.iter().enumerate() {
                    if fill_u8 == 0 && border_u8 == 0 {
                        continue;
                    }
                    let off = x * 4;
                    if draw_border && border_u8 > 127 {
                        row_bytes[off] = frame.r;
                        row_bytes[off + 1] = frame.g;
                        row_bytes[off + 2] = frame.b;
                        row_bytes[off + 3] = 255;
                        continue;
                    }
                    if fill_u8 == 0 {
                        continue;
                    }
                    let fill_cov = f32::from(fill_u8) / 255.0;
                    let alpha = if let Some(pat) = stipple {
                        if pat.sample(x as u32, y as u32) {
                            fill_cov * opacity
                        } else if fill_u8 < 254 {
                            fill_cov * opacity * 0.45
                        } else {
                            continue;
                        }
                    } else {
                        fill_cov * opacity
                    };
                    blend_over_f32(&mut row_bytes[off..off + 4], fill, alpha);
                }
            }
        });
    let composite_ms = t_comp.elapsed().as_secs_f64() * 1000.0;

    let stats = RenderStats {
        timings: PassTimings {
            cull_ms,
            upload_ms: 0.0,
            raster_ms,
            composite_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        },
        composite_only_hit: false,
        overview_hit: false,
        draw_calls: layer_masks.iter().filter(|(_, m)| m.is_some()).count() as u32,
        rects_drawn,
        poly_buckets_drawn: poly_buckets,
        lod_quads_drawn,
        vram: VramStats::default(),
        layer_cache_vram_bytes: 0,
    };

    Ok((rgba, stats))
}

/// Renders a visual XOR diff of two layouts into an RGBA8 buffer on CPU threads.
///
/// Matches the GPU `XOR_DIFF_WGSL` palette (`A \ B` Copper, `B \ A` Mint, `A ∩ B` neutral slate).
///
/// # Errors
/// Returns [`rustlayout_core::LayoutError`] on internal rendering failures.
pub fn render_xor_diff_to_rgba_cpu(
    db_a: &LayoutDb,
    top_a: CellId,
    db_b: &LayoutDb,
    top_b: CellId,
    camera: &CameraState,
    styles: &LayerStyleTable,
    options: RenderOptions,
) -> Result<(Vec<u8>, u64, RenderStats)> {
    let t_total = Instant::now();
    let w = camera.viewport_width.max(1) as usize;
    let h = camera.viewport_height.max(1) as usize;

    let visible_set: HashSet<LayerKey> = styles
        .layers
        .iter()
        .filter(|l| l.visible)
        .map(|l| l.layer)
        .collect();

    let t_cull = Instant::now();
    let (work_a, rects_a, polys_a, lod_a) =
        collect_draw_work(db_a, top_a, camera, options, &visible_set);
    let (work_b, rects_b, polys_b, lod_b) =
        collect_draw_work(db_b, top_b, camera, options, &visible_set);
    let cull_ms = t_cull.elapsed().as_secs_f64() * 1000.0;

    let t_raster = Instant::now();
    let (cov_a, cov_b) = rayon::join(
        || rasterize_union_coverage(db_a, &work_a, camera, w, h),
        || rasterize_union_coverage(db_b, &work_b, camera, w, h),
    );
    let raster_ms = t_raster.elapsed().as_secs_f64() * 1000.0;

    let t_comp = Instant::now();
    let bg = styles.background;
    let copper = Rgba8::SIGNAL_FORGE_COPPER;
    let mint = Rgba8::SIGNAL_FORGE_MINT;
    let both = Rgba8::rgb(0x4C, 0x5A, 0x6A);
    let mut rgba = vec![0u8; w * h * 4];
    let diff_pixels: u64 = rgba
        .par_chunks_mut(w * 4)
        .enumerate()
        .map(|(y, row_bytes)| {
            let mut row_diff = 0u64;
            let row_base = y * w;
            for x in 0..w {
                let a_on = cov_a[row_base + x] > 12;
                let b_on = cov_b[row_base + x] > 12;
                let off = x * 4;
                let color = match (a_on, b_on) {
                    (true, false) => {
                        row_diff += 1;
                        copper
                    }
                    (false, true) => {
                        row_diff += 1;
                        mint
                    }
                    (true, true) => both,
                    (false, false) => bg,
                };
                row_bytes[off] = color.r;
                row_bytes[off + 1] = color.g;
                row_bytes[off + 2] = color.b;
                row_bytes[off + 3] = 255;
            }
            row_diff
        })
        .sum();
    let composite_ms = t_comp.elapsed().as_secs_f64() * 1000.0;

    let stats = RenderStats {
        timings: PassTimings {
            cull_ms,
            upload_ms: 0.0,
            raster_ms,
            composite_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        },
        composite_only_hit: false,
        overview_hit: false,
        draw_calls: 2,
        rects_drawn: rects_a + rects_b,
        poly_buckets_drawn: polys_a + polys_b,
        lod_quads_drawn: lod_a + lod_b,
        vram: VramStats::default(),
        layer_cache_vram_bytes: 0,
    };

    Ok((rgba, diff_pixels, stats))
}

fn collect_draw_work(
    db: &LayoutDb,
    top_cell: CellId,
    camera: &CameraState,
    options: RenderOptions,
    visible_set: &HashSet<LayerKey>,
) -> (HashMap<LayerKey, LayerWork>, u64, u32, u64) {
    let mut by_layer: HashMap<LayerKey, LayerWork> = HashMap::new();
    let mut rects_drawn = 0u64;
    let mut poly_buckets = 0u32;
    let mut lod_quads_drawn = 0u64;

    let qcfg = QueryConfig {
        root_cell: top_cell,
        viewport: camera.visible_world_rect(),
        dbu_per_pixel: camera.dbu_per_pixel,
        lod_threshold_px: options.lod_threshold_px,
        max_depth: options.max_depth,
        visible_layers: Some(visible_set.clone()),
        budget: QueryBudget {
            max_items: options.max_query_items,
        },
    };

    let _ = query_viewport(db, &qcfg, |item| match item {
        DrawItem::RectSlice {
            layer,
            rect_start,
            rect_len,
            transform,
            ..
        } => {
            rects_drawn += u64::from(rect_len);
            by_layer
                .entry(layer)
                .or_default()
                .rect_slices
                .push((rect_start, rect_len, transform));
        }
        DrawItem::Polygon {
            cell,
            bucket_idx,
            poly_idx,
            layer,
            transform,
        } => {
            poly_buckets = poly_buckets.saturating_add(1);
            by_layer
                .entry(layer)
                .or_default()
                .polys
                .push((cell, bucket_idx, poly_idx, transform));
        }
        DrawItem::Path {
            cell,
            bucket_idx,
            path_idx,
            layer,
            transform,
        } => {
            poly_buckets = poly_buckets.saturating_add(1);
            by_layer
                .entry(layer)
                .or_default()
                .paths
                .push((cell, bucket_idx, path_idx, transform));
        }
        DrawItem::LodQuad {
            layer,
            bbox_world,
            density,
        } => {
            lod_quads_drawn += 1;
            by_layer
                .entry(layer)
                .or_default()
                .lod_quads
                .push((bbox_world, density));
        }
        DrawItem::ArefBatch {
            target_cell,
            base_transform,
            aref,
            col_range: (c0, c1),
            row_range: (r0, r1),
        } => {
            let child = &db.cells[target_cell.index()];
            let parent_lin = aref
                .transform
                .linear
                .inverse()
                .map_or(base_transform.linear, |inv| {
                    base_transform.linear.compose(inv)
                });
            let (csx, csy) = aref.col_step_f64();
            let (rsx, rsy) = aref.row_step_f64();
            let [p00, p01, p10, p11] = parent_lin.matrix_f64();
            let col_step_x = p00 * csx + p01 * csy;
            let col_step_y = p10 * csx + p11 * csy;
            let row_step_x = p00 * rsx + p01 * rsy;
            let row_step_y = p10 * rsx + p11 * rsy;

            for r in r0..=r1 {
                for c in c0..=c1 {
                    let tx = base_transform.tx
                        + (f64::from(c) * col_step_x + f64::from(r) * row_step_x).round() as i64;
                    let ty = base_transform.ty
                        + (f64::from(c) * col_step_y + f64::from(r) * row_step_y).round() as i64;
                    let inst_tf = Affine2D {
                        linear: base_transform.linear,
                        tx,
                        ty,
                    };
                    for (bidx, bucket) in child.layers.iter().enumerate() {
                        if !visible_set.contains(&bucket.layer) {
                            continue;
                        }
                        let entry = by_layer.entry(bucket.layer).or_default();
                        if !bucket.rects.is_empty() {
                            rects_drawn += bucket.rects.len;
                            entry.rect_slices.push((
                                bucket.rects.start as u32,
                                bucket.rects.len as u32,
                                inst_tf,
                            ));
                        }
                        for p_idx in 0..bucket.polys.len() {
                            poly_buckets = poly_buckets.saturating_add(1);
                            entry
                                .polys
                                .push((target_cell, bidx as u16, p_idx as u32, inst_tf));
                        }
                        for p_idx in 0..bucket.paths.len() {
                            poly_buckets = poly_buckets.saturating_add(1);
                            entry
                                .paths
                                .push((target_cell, bidx as u16, p_idx as u32, inst_tf));
                        }
                    }
                }
            }
        }
        DrawItem::Text { .. } => {}
    });

    (by_layer, rects_drawn, poly_buckets, lod_quads_drawn)
}

fn rasterize_union_coverage(
    db: &LayoutDb,
    by_layer: &HashMap<LayerKey, LayerWork>,
    camera: &CameraState,
    w: usize,
    h: usize,
) -> Vec<u8> {
    let works: Vec<&LayerWork> = by_layer.values().collect();
    if works.is_empty() {
        return vec![0u8; w * h];
    }
    let masks: Vec<Vec<[u8; 2]>> = works
        .par_iter()
        .map(|work| rasterize_layer_mask(db, work, camera, w, h, false, 0.0))
        .collect();
    let mut union = vec![0u8; w * h];
    for mask in &masks {
        for (dst, &[cov, _]) in union.iter_mut().zip(mask.iter()) {
            if cov > *dst {
                *dst = cov;
            }
        }
    }
    union
}

fn rasterize_layer_mask(
    db: &LayoutDb,
    work: &LayerWork,
    camera: &CameraState,
    w: usize,
    h: usize,
    draw_border: bool,
    border_width_px: f32,
) -> Vec<[u8; 2]> {
    let mut mask = vec![[0u8; 2]; w * h];
    let rects = db.rects.as_slice();
    let bw = border_width_px.round().max(1.0) as usize;

    // 1. Rectangles
    for &(start, len, tf) in &work.rect_slices {
        let slice = &rects[start as usize..(start as usize + len as usize)];
        if tf.as_d4().is_some() {
            for &r in slice {
                let wr = tf.transform_rect_i64(rect_i32_to_i64(r));
                raster_axis_rect(&mut mask, w, h, camera, wr, 255, draw_border, bw);
            }
        } else {
            let mut poly_px = [(0.0f64, 0.0f64); 4];
            for &r in slice {
                let corners = [
                    PointI64::new(i64::from(r.min_x), i64::from(r.min_y)),
                    PointI64::new(i64::from(r.max_x), i64::from(r.min_y)),
                    PointI64::new(i64::from(r.max_x), i64::from(r.max_y)),
                    PointI64::new(i64::from(r.min_x), i64::from(r.max_y)),
                ];
                for (dst, pt) in poly_px.iter_mut().zip(corners) {
                    *dst = camera.world_dbu_to_screen(tf.transform_point_i64(pt));
                }
                raster_polygon_px(&mut mask, w, h, &poly_px, draw_border);
            }
        }
    }

    // 2. Polygons
    let mut scratch_px: Vec<(f64, f64)> = Vec::new();
    for &(cell_id, bucket_idx, poly_idx, tf) in &work.polys {
        let bucket = &db.cells[cell_id.index()].layers[bucket_idx as usize];
        let poly = &bucket.polys[poly_idx as usize];
        let verts = db.polygon_vertices(bucket, poly);
        project_points(verts, tf, camera, &mut scratch_px);
        raster_polygon_px(&mut mask, w, h, &scratch_px, draw_border);
    }

    // 3. Paths
    for &(cell_id, bucket_idx, path_idx, tf) in &work.paths {
        let bucket = &db.cells[cell_id.index()].layers[bucket_idx as usize];
        let path = &bucket.paths[path_idx as usize];
        let spine = db.path_vertices(bucket, path);
        let boundary =
            path_to_polygon(spine, path.width, path.pathtype, path.bgnextn, path.endextn);
        project_points(&boundary, tf, camera, &mut scratch_px);
        raster_polygon_px(&mut mask, w, h, &scratch_px, draw_border);
    }

    // 4. HLOD density quads
    for &(bbox_world, density) in &work.lod_quads {
        let lifted = ((f32::from(density) / 255.0).powf(0.65).clamp(0.12, 1.0) * 255.0)
            .round()
            .clamp(1.0, 255.0) as u8;
        raster_axis_rect(&mut mask, w, h, camera, bbox_world, lifted, false, 0);
    }

    mask
}

#[inline]
fn rect_i32_to_i64(r: RectI32) -> RectI64 {
    RectI64::new(
        i64::from(r.min_x),
        i64::from(r.min_y),
        i64::from(r.max_x),
        i64::from(r.max_y),
    )
}

#[inline]
fn project_points(
    verts: &[PointI32],
    tf: Affine2D,
    camera: &CameraState,
    out: &mut Vec<(f64, f64)>,
) {
    out.clear();
    out.reserve(verts.len());
    for &p in verts {
        let wp = tf.transform_point_i64(PointI64::new(i64::from(p.x), i64::from(p.y)));
        out.push(camera.world_dbu_to_screen(wp));
    }
}

#[inline]
fn raster_axis_rect(
    mask: &mut [[u8; 2]],
    w: usize,
    h: usize,
    camera: &CameraState,
    wr: RectI64,
    cov: u8,
    draw_border: bool,
    border_px: usize,
) {
    if wr.is_empty() {
        return;
    }
    let (left_f, top_f) = camera.world_dbu_to_screen(PointI64::new(wr.min_x, wr.max_y));
    let (right_f, bottom_f) = camera.world_dbu_to_screen(PointI64::new(wr.max_x, wr.min_y));

    let pad = if draw_border { 0.5 } else { 0.0 };
    let x0 = ((left_f - pad).floor() as i64).clamp(0, w as i64) as usize;
    let x1 = ((right_f + pad).ceil() as i64).clamp(0, w as i64) as usize;
    let y0 = ((top_f - pad).floor() as i64).clamp(0, h as i64) as usize;
    let y1 = ((bottom_f + pad).ceil() as i64).clamp(0, h as i64) as usize;

    if x0 >= x1 || y0 >= y1 {
        return;
    }

    if !draw_border || border_px == 0 {
        for y in y0..y1 {
            let row = &mut mask[y * w + x0..y * w + x1];
            for px in row {
                if cov > px[0] {
                    px[0] = cov;
                }
            }
        }
        return;
    }

    let b = border_px;
    for y in y0..y1 {
        let y_edge = (y - y0) < b || (y1 - 1 - y) < b;
        let row = &mut mask[y * w + x0..y * w + x1];
        if y_edge {
            for px in row {
                if cov > px[0] {
                    px[0] = cov;
                }
                px[1] = 255;
            }
        } else {
            let len = row.len();
            let b_clamped = b.min(len);
            for px in &mut row[..b_clamped] {
                if cov > px[0] {
                    px[0] = cov;
                }
                px[1] = 255;
            }
            if len > 2 * b_clamped {
                for px in &mut row[b_clamped..len - b_clamped] {
                    if cov > px[0] {
                        px[0] = cov;
                    }
                }
            }
            for px in &mut row[len - b_clamped..] {
                if cov > px[0] {
                    px[0] = cov;
                }
                px[1] = 255;
            }
        }
    }
}

fn raster_polygon_px(
    mask: &mut [[u8; 2]],
    w: usize,
    h: usize,
    pts: &[(f64, f64)],
    draw_border: bool,
) {
    let n = pts.len();
    if n < 3 {
        return;
    }
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(_, y) in pts {
        if y < min_y {
            min_y = y;
        }
        if y > max_y {
            max_y = y;
        }
    }
    let y0 = (min_y.floor() as i64).clamp(0, h as i64) as usize;
    let y1 = (max_y.ceil() as i64).clamp(0, h as i64) as usize;
    if y0 >= y1 {
        return;
    }

    let mut xs: Vec<f64> = Vec::with_capacity(16);
    for y in y0..y1 {
        let sy = y as f64 + 0.5;
        xs.clear();
        for i in 0..n {
            let (x_a, y_a) = pts[i];
            let (x_b, y_b) = pts[(i + 1) % n];
            if (y_a <= sy && y_b > sy) || (y_b <= sy && y_a > sy) {
                let t = (sy - y_a) / (y_b - y_a);
                xs.push(x_a + t * (x_b - x_a));
            }
        }
        if xs.len() < 2 {
            continue;
        }
        xs.sort_by(f64::total_cmp);
        for pair in xs.as_chunks::<2>().0 {
            let x0 = (pair[0].floor() as i64).clamp(0, w as i64) as usize;
            let x1 = (pair[1].ceil() as i64).clamp(0, w as i64) as usize;
            if x0 < x1 {
                for px in &mut mask[y * w + x0..y * w + x1] {
                    px[0] = 255;
                }
            }
        }
    }

    if draw_border {
        for i in 0..n {
            let (x_a, y_a) = pts[i];
            let (x_b, y_b) = pts[(i + 1) % n];
            draw_edge_line(mask, w, h, x_a, y_a, x_b, y_b);
        }
    }
}

fn draw_edge_line(mask: &mut [[u8; 2]], w: usize, h: usize, x0: f64, y0: f64, x1: f64, y1: f64) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let steps = dx.abs().max(dy.abs()).ceil().clamp(1.0, 16_384.0) as usize;
    let inv = 1.0 / (steps as f64);
    for s in 0..=steps {
        let t = s as f64 * inv;
        let ix = (x0 + dx * t).round() as i64;
        let iy = (y0 + dy * t).round() as i64;
        if ix >= 0 && iy >= 0 && (ix as usize) < w && (iy as usize) < h {
            let px = &mut mask[(iy as usize) * w + (ix as usize)];
            px[0] = 255;
            px[1] = 255;
        }
    }
}

#[inline]
fn blend_over_f32(dst: &mut [u8], src: Rgba8, alpha: f32) {
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    dst[0] = (f32::from(src.r) * a + f32::from(dst[0]) * inv)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[1] = (f32::from(src.g) * a + f32::from(dst[1]) * inv)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[2] = (f32::from(src.b) * a + f32::from(dst[2]) * inv)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[3] = 255;
}
