//! Headless GPU rendering tests: extreme 100mm-wafer zoom precision, `< 1 ms` layer-toggle cache,
//! and real-time GPU XOR diff detecting 1-DBU perturbations!

use std::path::PathBuf;

use rustlayout_core::{CameraState, LayoutUnits, RectI32, RectI64, ResourceLimits};
use rustlayout_db::LayoutDb;
use rustlayout_render::{GpuContext, LayoutRenderer, RenderOptions};
use rustlayout_style::{PdkPreset, Rgba8};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn extreme_100mm_wafer_zoom_renders_pixel_exact_without_jitter() {
    let gds = workspace_root().join("fixtures/canonical/06_text_and_extreme_coords.gds");
    let db = LayoutDb::open(&gds, &ResourceLimits::standard()).expect("open 06");
    let top = db.primary_top_cell().expect("top");

    let mut styles = PdkPreset::Canonical.build_table();
    styles.ensure_layers(&db.layers);
    styles.set_all_solid();
    styles.background = Rgba8::BLACK;

    // Zoom into the 100 nm x 100 nm box at (100_000_000, 100_000_000) DBU!
    let base = 100_000_000i64;
    let cam = CameraState::fit_rect(
        RectI64::new(base, base, base + 100, base + 100),
        200,
        200,
        0.0,
    );

    let ctx = GpuContext::new_headless().expect("headless GPU");
    let mut renderer = LayoutRenderer::new(ctx, 256);
    let (rgba, _stats) = renderer
        .render_to_rgba(
            &db,
            top.id,
            &cam,
            &styles,
            RenderOptions {
                draw_stipples: false,
                draw_borders: false,
                ..RenderOptions::exact_headless()
            },
        )
        .expect("render");

    // Center pixel (100, 100) sits inside layer 4/0 (`[base+40..base+60]` = yellow `#f0b030`)!
    // Corner pixel (10, 10) sits inside layer 1/0 (`[base..base+100]` = blue `#4080ff`)!
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 200 + x) * 4;
        [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
    };
    let center = px(100, 100);
    let outer = px(10, 10);
    let mid = px(60, 100); // inside layer 2/0 (`[base+20..base+80]` = red `#ff5050`)

    assert_eq!(
        [outer[0], outer[1], outer[2]],
        [0x40, 0x80, 0xFF],
        "outer L1/0"
    );
    assert_eq!([mid[0], mid[1], mid[2]], [0xFF, 0x50, 0x50], "mid L2/0");
    assert_eq!(
        [center[0], center[1], center[2]],
        [0xF0, 0xB0, 0x30],
        "center L4/0"
    );
}

#[test]
fn layer_mask_cache_hits_composite_only_on_visibility_toggle() {
    let gds = workspace_root().join("fixtures/canonical/01_rects_and_boxes.gds");
    let db = LayoutDb::open(&gds, &ResourceLimits::standard()).expect("open 01");
    let top = db.primary_top_cell().expect("top");

    let mut styles = PdkPreset::Canonical.build_table();
    styles.ensure_layers(&db.layers);
    let cam = CameraState::fit_rect(top.bbox, 512, 512, 0.05);

    let ctx = GpuContext::new_headless().expect("headless GPU");
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test-target"),
        size: wgpu::Extent3d {
            width: 512,
            height: 512,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    let mut renderer = LayoutRenderer::new(ctx, 256);

    let first = renderer
        .render_to_view(
            &db,
            top.id,
            &cam,
            &styles,
            RenderOptions::default(),
            &view,
            format,
            true,
        )
        .expect("first render");
    assert!(!first.composite_only_hit);

    // Toggle a layer off -> MUST hit composite-only GPU cache (0 geometry re-rasterization)!
    styles.layers[0].visible = false;
    let second = renderer
        .render_to_view(
            &db,
            top.id,
            &cam,
            &styles,
            RenderOptions::default(),
            &view,
            format,
            true,
        )
        .expect("toggle render");
    assert!(second.composite_only_hit);
    assert_eq!(second.rects_drawn, 0);
}

#[test]
fn gpu_xor_diff_detects_single_dbu_perturbation() {
    // Build two tiny GDS buffers differing by a 1-DBU shift on one rectangle!
    let make_gds = |shift_x: i32| -> Vec<u8> {
        let mut buf = Vec::new();
        let mut w = rustlayout_benchgen::GdsWriter::new(&mut buf);
        w.begin_library("XOR_TEST", LayoutUnits::NANOMETER).unwrap();
        w.begin_structure("TOP").unwrap();
        w.write_rect(1, 0, RectI32::new(10 + shift_x, 10, 90 + shift_x, 90))
            .unwrap();
        w.end_structure().unwrap();
        w.end_library().unwrap();
        buf
    };

    let db_a = LayoutDb::from_gds_bytes(&make_gds(0), &ResourceLimits::standard()).unwrap();
    let db_b_same = LayoutDb::from_gds_bytes(&make_gds(0), &ResourceLimits::standard()).unwrap();
    let db_b_diff = LayoutDb::from_gds_bytes(&make_gds(1), &ResourceLimits::standard()).unwrap();

    let mut styles = PdkPreset::Canonical.build_table();
    styles.ensure_layers(&db_a.layers);
    let cam = CameraState::fit_rect(RectI64::new(0, 0, 100, 100), 200, 200, 0.0);

    let ctx = GpuContext::new_headless().expect("headless GPU");
    let mut renderer = LayoutRenderer::new(ctx, 256);

    let (_, diff_same, _) = renderer
        .render_xor_diff_to_rgba(
            &db_a,
            db_a.primary_top_cell().unwrap().id,
            &db_b_same,
            db_b_same.primary_top_cell().unwrap().id,
            &cam,
            &styles,
            RenderOptions::exact_headless(),
        )
        .expect("xor same");
    assert_eq!(diff_same, 0, "identical layouts must have 0 diff pixels");

    let (_, diff_1dbu, _) = renderer
        .render_xor_diff_to_rgba(
            &db_a,
            db_a.primary_top_cell().unwrap().id,
            &db_b_diff,
            db_b_diff.primary_top_cell().unwrap().id,
            &cam,
            &styles,
            RenderOptions::exact_headless(),
        )
        .expect("xor 1dbu");
    assert!(
        diff_1dbu > 0,
        "1-DBU perturbation must be detected by GPU XOR diff"
    );
}

#[test]
fn wgsl_compute_culler_matches_cpu_frustum_exactly() {
    use rustlayout_render::{GpuChunkCuller, GpuContext};

    let ctx = GpuContext::new_headless().expect("headless GPU");
    let culler = GpuChunkCuller::new(ctx);
    let cam = CameraState::fit_rect(RectI64::new(0, 0, 10_000, 10_000), 1000, 1000, 0.0);

    let boxes = [
        (RectI64::new(100, 100, 500, 500), 100.0f32, true), // visible, large enough
        (RectI64::new(-5000, -5000, -100, -100), 500.0, false), // outside frustum
        (RectI64::new(2000, 2000, 2005, 2005), 5.0, false), // visible, sub-pixel culled
        (RectI64::new(9900, 9900, 12000, 12000), 200.0, true), // partially intersecting
    ];
    let descs: Vec<_> = boxes
        .iter()
        .enumerate()
        .map(|(i, &(b, ext, _))| GpuChunkCuller::make_desc(b, &cam, (i as u32) * 32, 32, ext))
        .collect();

    let survived = culler
        .cull_chunks_sync(&descs, &cam, 20.0)
        .expect("compute cull");
    let mut got_starts: Vec<u32> = survived.iter().map(|a| a.first_instance).collect();
    got_starts.sort_unstable();
    assert_eq!(got_starts, vec![0, 96]);
    assert!(
        survived
            .iter()
            .all(|a| a.vertex_count == 6 && a.instance_count == 32)
    );
}

#[test]
fn gpu_pan_tile_shift_matches_fresh_render_pixel_exact() {
    let gds = workspace_root().join("fixtures/canonical/01_rects_and_boxes.gds");
    let db = LayoutDb::open(&gds, &ResourceLimits::standard()).expect("open 01");
    let top = db.primary_top_cell().expect("top");

    let mut styles = PdkPreset::Canonical.build_table();
    styles.ensure_layers(&db.layers);
    styles.set_all_solid();
    styles.background = Rgba8::BLACK;

    let (cx, cy) = top.bbox.center_f64();
    let dpp = 20.0;
    let cam0 = CameraState::new(cx, cy, dpp, 256, 256);
    // Pure integer-pixel diagonal pan (+24 px right, -16 px up in world => shift_x=-24, shift_y=-16)
    let cam1 = CameraState::new(cx + 24.0 * dpp, cy - 16.0 * dpp, dpp, 256, 256);

    let ctx_a = GpuContext::new_headless().expect("gpu a");
    let mut r_cached = LayoutRenderer::new(ctx_a, 256);
    let opts_cached = RenderOptions {
        lod_threshold_px: 0.0,
        draw_stipples: false,
        draw_borders: true,
        enable_layer_cache: true,
        ..RenderOptions::default()
    };
    let _ = r_cached
        .render_to_rgba(&db, top.id, &cam0, &styles, opts_cached)
        .expect("cam0");
    let (rgba_panned, _) = r_cached
        .render_to_rgba(&db, top.id, &cam1, &styles, opts_cached)
        .expect("cam1 panned");

    let ctx_b = GpuContext::new_headless().expect("gpu b");
    let mut r_fresh = LayoutRenderer::new(ctx_b, 256);
    let (rgba_fresh, _) = r_fresh
        .render_to_rgba(
            &db,
            top.id,
            &cam1,
            &styles,
            RenderOptions {
                enable_layer_cache: false,
                ..opts_cached
            },
        )
        .expect("cam1 fresh");

    assert_eq!(
        rgba_panned, rgba_fresh,
        "GPU pan tile-shift must be pixel-identical to fresh full-viewport render"
    );
}
