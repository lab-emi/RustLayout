//! Headless GPU renderer for capturing crisp Signal Forge v2 desktop workbench screenshots.
//!
//! Renders the real `wgpu` layout viewport + minimap + `egui` / `egui_dock` desktop UI
//! (menu bar, toolbar, hierarchy, layers, inspector, ruler, scale bar, HUD) offscreen to PNG.

use std::path::PathBuf;
use std::sync::Arc;

use rustlayout_app::theme::apply_theme;
use rustlayout_app::{
    LaunchConfig, Ruler, ViewportBridge, WorkbenchState, default_dock_state, draw_workbench_ui,
};
use rustlayout_core::{CameraState, LayerKey, PointI64, RectI64, ResourceLimits};
use rustlayout_db::LayoutDb;
use rustlayout_render::{GpuContext, LayoutRenderer, RenderOptions, write_rgba_png};
use rustlayout_style::PdkPreset;

fn readback_rgba(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    tex: &wgpu::Texture,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let unpadded_bpr = width * 4;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_bpr = unpadded_bpr.div_ceil(align) * align;
    let buf_size = u64::from(padded_bpr) * u64::from(height);

    let staging = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("ui-capture-readback"),
        size: buf_size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("ui-capture-copy"),
    });
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &staging,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bpr),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(std::iter::once(enc.finish()));

    let slice = staging.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |res| {
        let _ = tx.send(res);
    });
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: None,
    });
    rx.recv()
        .expect("readback channel closed")
        .expect("buffer map failed");

    let mapped = slice.get_mapped_range().expect("mapped buffer range");
    let mut out = vec![0u8; (width * height * 4) as usize];
    for row in 0..height as usize {
        let src_start = row * (padded_bpr as usize);
        let dst_start = row * (unpadded_bpr as usize);
        out[dst_start..dst_start + (unpadded_bpr as usize)]
            .copy_from_slice(&mapped[src_start..src_start + (unpadded_bpr as usize)]);
    }
    drop(mapped);
    staging.unmap();
    out
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("Usage: capture_ui <input.gds|rlay> <output.png> [preset] [x0,y0,x1,y1]");
        std::process::exit(2);
    }
    let input_path = PathBuf::from(&args[1]);
    let out_path = PathBuf::from(&args[2]);
    let preset = match args.get(3).map(String::as_str) {
        Some("ihp-sg13g2") => PdkPreset::IhpSg13g2,
        Some("gf180mcu-d") => PdkPreset::Gf180McuD,
        Some("canonical") => PdkPreset::Canonical,
        Some("auto") => PdkPreset::Auto,
        _ => PdkPreset::Sky130A,
    };

    let logical_w = 1360.0_f32;
    let logical_h = 800.0_f32;
    let ppp = 1.5_f32;
    let phys_w = (logical_w * ppp).round() as u32;
    let phys_h = (logical_h * ppp).round() as u32;

    let gpu_ctx = GpuContext::new_headless()?;
    let gpu_info = format!(
        "{} ({})",
        gpu_ctx.capabilities.adapter_name, gpu_ctx.capabilities.backend
    );
    let device = Arc::clone(&gpu_ctx.device);
    let queue = Arc::clone(&gpu_ctx.queue);
    let mut layout_renderer = LayoutRenderer::new(gpu_ctx, 1024);

    let db = Arc::new(LayoutDb::open(&input_path, &ResourceLimits::standard())?);
    let mut state = WorkbenchState::new(LaunchConfig {
        preset,
        ..LaunchConfig::default()
    });
    state.gpu_info = gpu_info;
    state.attach_primary_db(Arc::clone(&db), input_path.clone(), db.timings.total_ms);

    // Hide macro-wide blockage/boundary/well marker layers if requested for clean metal visibility
    for hidden in [
        LayerKey::new(8, 29),
        LayerKey::new(10, 29),
        LayerKey::new(30, 29),
        LayerKey::new(50, 29),
        LayerKey::new(189, 4),
        LayerKey::new(25, 0),
        LayerKey::new(31, 0),
        LayerKey::new(14, 0),
        LayerKey::new(16, 0),
    ] {
        if let Some(st) = state.styles.get_mut(hidden) {
            st.visible = false;
        }
    }

    // Root is already expanded by `reset_for_db`; expand first couple of child branches for rich tree view
    let rows = state.hierarchy.visible_rows(&db).to_vec();
    for row in rows.iter().skip(1).filter(|r| r.has_children).take(2) {
        state.hierarchy.toggle_expand(row.node_key);
    }

    let egui_ctx = egui::Context::default();
    apply_theme(&egui_ctx, true);
    let mut egui_renderer = egui_wgpu::Renderer::new(
        &device,
        wgpu::TextureFormat::Rgba8Unorm,
        egui_wgpu::RendererOptions::default(),
    );
    let mut dock = default_dock_state();
    let mut bridge = ViewportBridge::default();

    let make_raw = |time: f64| {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(logical_w, logical_h),
            )),
            time: Some(time),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(ppp);
        raw
    };

    // Pass 1 (2 warmup frames): settle egui_dock split geometry and upload font atlas textures
    for f in 0..2 {
        let mut warm = egui_ctx.run_ui(make_raw(f64::from(f) * 0.016), |ui| {
            draw_workbench_ui(ui, &mut state, &mut dock, &mut bridge);
        });
        for (id, deltas) in &warm.textures_delta.set {
            for delta in deltas {
                egui_renderer.update_texture(&device, &queue, *id, delta);
            }
        }
        warm.textures_delta.clear();
    }

    let vp_w = bridge.desired_viewport_px[0].clamp(1, phys_w);
    let vp_h = bridge.desired_viewport_px[1].clamp(1, phys_h);
    state.resize_viewport(vp_w, vp_h);

    // Optional zoomed camera framing
    if let Some(bbox_str) = args.get(4) {
        let parts: Vec<i64> = bbox_str
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        if parts.len() == 4 {
            let rect = RectI64::from_corners(parts[0], parts[1], parts[2], parts[3]);
            state.zoom_to_rect(rect, 0.0);
            state.camera = state.target_camera;
        }
    } else {
        state.zoom_fit();
        state.camera = state.target_camera;
    }

    // Populate a realistic selection hit and magnetic ruler inside the framed viewport
    let vp_rect = state.camera.visible_world_rect();
    let cx = (vp_rect.min_x + vp_rect.max_x) / 2;
    let cy = (vp_rect.min_y + vp_rect.max_y) / 2;
    let dx = (vp_rect.width() / 6) as i64;
    let dy = (vp_rect.height() / 5) as i64;
    state.cursor_world = Some(PointI64::new(cx, cy));
    state.pick_at_world(PointI64::new(cx, cy));
    state.rulers.push(Ruler {
        start: PointI64::new(cx - dx, cy + dy),
        end: PointI64::new(cx + dx, cy + dy),
        label: "R1".to_owned(),
    });

    // Render offscreen GPU viewport texture
    let vp_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("capture-viewport"),
        size: wgpu::Extent3d {
            width: vp_w.max(1),
            height: vp_h.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let vp_view = vp_tex.create_view(&wgpu::TextureViewDescriptor::default());
    let top_id = state.top_cell.expect("top cell present");
    let vp_opts = RenderOptions {
        lod_threshold_px: 1.0,
        enforce_upload_budget: false,
        enable_layer_cache: true,
        ..state.render_options()
    };
    // Warmup GPU chunk upload & pipelines, then capture steady-state interactive frame telemetry
    let _ = layout_renderer.render_to_view(
        &db,
        top_id,
        &state.camera,
        &state.styles,
        vp_opts,
        &vp_view,
        wgpu::TextureFormat::Rgba8Unorm,
        true,
    )?;
    // Slight camera pan-and-return or fresh render without cold shader compilation
    let mut steady_opts = vp_opts;
    steady_opts.enable_layer_cache = false;
    let stats = layout_renderer.render_to_view(
        &db,
        top_id,
        &state.camera,
        &state.styles,
        steady_opts,
        &vp_view,
        wgpu::TextureFormat::Rgba8Unorm,
        false,
    )?;
    state.last_render_stats = stats;
    state.smoothed_fps = 1000.0 / stats.timings.total_ms.max(0.5);
    bridge.viewport_tex_id =
        Some(egui_renderer.register_native_texture(&device, &vp_view, wgpu::FilterMode::Nearest));

    // Render 256x256 minimap texture
    let mini_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("capture-minimap"),
        size: wgpu::Extent3d {
            width: 256,
            height: 256,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let mini_view = mini_tex.create_view(&wgpu::TextureViewDescriptor::default());
    let top_box = db.cells[top_id.index()].bbox;
    let mini_cam = CameraState::fit_rect(top_box, 256, 256, 0.04);
    let _ = layout_renderer.render_to_view(
        &db,
        top_id,
        &mini_cam,
        &state.styles,
        RenderOptions {
            lod_threshold_px: 0.5,
            enable_layer_cache: false,
            ..state.render_options()
        },
        &mini_view,
        wgpu::TextureFormat::Rgba8Unorm,
        true,
    )?;
    bridge.minimap_tex_id =
        Some(egui_renderer.register_native_texture(&device, &mini_view, wgpu::FilterMode::Nearest));

    // Pass 2: composite full desktop UI + viewport + minimap to offscreen Rgba8Unorm target
    let mut full_output = egui_ctx.run_ui(make_raw(0.016), |ui| {
        draw_workbench_ui(ui, &mut state, &mut dock, &mut bridge);
    });
    let paint_jobs = egui_ctx.tessellate(full_output.shapes, full_output.pixels_per_point);
    for (id, deltas) in &full_output.textures_delta.set {
        for delta in deltas {
            egui_renderer.update_texture(&device, &queue, *id, delta);
        }
    }
    full_output.textures_delta.clear();

    let out_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("capture-final-ui"),
        size: wgpu::Extent3d {
            width: phys_w,
            height: phys_h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let out_view = out_tex.create_view(&wgpu::TextureViewDescriptor::default());
    let screen_desc = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [phys_w, phys_h],
        pixels_per_point: full_output.pixels_per_point,
    };

    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("capture-egui-encoder"),
    });
    let extra = egui_renderer.update_buffers(&device, &queue, &mut enc, &paint_jobs, &screen_desc);
    {
        let rpass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("capture-egui-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &out_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.043,
                        g: 0.071,
                        b: 0.106,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let mut rpass_static = rpass.forget_lifetime();
        egui_renderer.render(&mut rpass_static, &paint_jobs, &screen_desc);
    }
    queue.submit(extra.into_iter().chain(std::iter::once(enc.finish())));

    let rgba = readback_rgba(&device, &queue, &out_tex, phys_w, phys_h);
    write_rgba_png(&out_path, phys_w, phys_h, &rgba)?;
    eprintln!(
        "Captured {phys_w}x{phys_h} UI showcase -> {}",
        out_path.display()
    );
    Ok(())
}
