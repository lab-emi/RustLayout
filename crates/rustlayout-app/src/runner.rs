// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Direct `winit 0.30` event loop + `wgpu 30` swapchain + zero-copy `egui-wgpu 0.37` host.
//!
//! Uses `ControlFlow::Wait` when idle (0% CPU/GPU at rest!) and wakes instantaneously on user
//! input, trackpad pinch gestures, drag-and-drop, or background layout loader completion.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::TextureId;
use egui_dock::DockState;
use rustlayout_core::{CameraState, LayoutError, Result};
use rustlayout_render::{
    GpuContext, LayoutRenderer, RenderOptions, composite_overlays_rgba, write_rgba_png,
};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowAttributes, WindowId};

use crate::loader::LoadTarget;
use crate::menu::AppAction;
use crate::panels::{DockTab, ViewportBridge, default_dock_state, draw_workbench_ui};
use crate::state::{LaunchConfig, WorkbenchState, default_recent_store_path};
use crate::theme::apply_theme;

/// Custom wakeup event sent from background loader threads or menu actions into `winit`.
#[derive(Debug, Clone, Copy)]
enum UserEvent {
    BackgroundUpdate,
    DrainActions,
}

struct OffscreenTarget {
    #[allow(dead_code)]
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    tex_id: TextureId,
    width: u32,
    height: u32,
}

struct GpuWindowState {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    layout_renderer: LayoutRenderer,
    egui_ctx: egui::Context,
    egui_winit: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    viewport_target: Option<OffscreenTarget>,
    minimap_target: Option<OffscreenTarget>,
    gpu_info: String,
    last_frame_instant: Instant,
}

impl GpuWindowState {
    fn new(window: Arc<Window>, max_vram_mib: u64, dark_theme: bool) -> Result<Self> {
        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);

        let instance = Arc::new(wgpu::Instance::new(
            wgpu::InstanceDescriptor::new_without_display_handle(),
        ));
        let surface = instance
            .create_surface(Arc::clone(&window))
            .map_err(|e| LayoutError::Render(format!("wgpu create_surface failed: {e}")))?;

        let adapter = Arc::new(
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            }))
            .map_err(|e| LayoutError::Render(format!("no compatible GPU adapter: {e}")))?,
        );

        let limits = adapter.limits();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("rustlayout-app-device"),
            required_features: wgpu::Features::empty(),
            required_limits: limits,
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
        }))
        .map_err(|e| LayoutError::Render(format!("wgpu request_device failed: {e}")))?;

        let device = Arc::new(device);
        let queue = Arc::new(queue);

        let caps = surface.get_capabilities(&adapter);
        // Prefer non-sRGB Rgba8Unorm / Bgra8Unorm so egui gamma-space rendering & CAD colors match KLayout
        let surface_format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .unwrap_or(caps.formats[0]);

        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width,
            height,
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &surface_config);

        let gpu_ctx =
            GpuContext::from_external(instance, adapter, Arc::clone(&device), Arc::clone(&queue));
        let gpu_info = format!(
            "{} ({})",
            gpu_ctx.capabilities.adapter_name, gpu_ctx.capabilities.backend
        );
        let layout_renderer = LayoutRenderer::new(gpu_ctx, max_vram_mib);

        let egui_ctx = egui::Context::default();
        apply_theme(&egui_ctx, dark_theme);

        let egui_winit = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let egui_renderer = egui_wgpu::Renderer::new(
            &device,
            surface_format,
            egui_wgpu::RendererOptions::default(),
        );

        Ok(Self {
            window,
            surface,
            surface_config,
            device,
            queue,
            layout_renderer,
            egui_ctx,
            egui_winit,
            egui_renderer,
            viewport_target: None,
            minimap_target: None,
            gpu_info,
            last_frame_instant: Instant::now(),
        })
    }

    fn ensure_offscreen(
        device: &wgpu::Device,
        egui_renderer: &mut egui_wgpu::Renderer,
        slot: &mut Option<OffscreenTarget>,
        label: &str,
        width: u32,
        height: u32,
    ) -> TextureId {
        let w = width.max(1);
        let h = height.max(1);
        if let Some(existing) = slot.as_ref() {
            if existing.width == w && existing.height == h {
                return existing.tex_id;
            }
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let tex_id = match slot.take() {
            Some(old) => {
                egui_renderer.update_egui_texture_from_wgpu_texture(
                    device,
                    &view,
                    wgpu::FilterMode::Nearest,
                    old.tex_id,
                );
                old.tex_id
            }
            None => egui_renderer.register_native_texture(device, &view, wgpu::FilterMode::Nearest),
        };
        *slot = Some(OffscreenTarget {
            texture,
            view,
            tex_id,
            width: w,
            height: h,
        });
        tex_id
    }

    fn resize_surface(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface.configure(&self.device, &self.surface_config);
    }

    fn render_frame(
        &mut self,
        state: &mut WorkbenchState,
        dock: &mut DockState<DockTab>,
        bridge: &mut ViewportBridge,
    ) -> bool {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_frame_instant)
            .as_secs_f64()
            .clamp(0.0005, 0.2);
        self.last_frame_instant = now;

        let animating = state.step_camera_animation(dt);
        if state.needs_renderer_reset {
            self.layout_renderer.reset_caches();
            state.needs_renderer_reset = false;
        }

        // Render offscreen GPU viewport texture (zero CPU readback!)
        let [vp_w, vp_h] = if bridge.desired_viewport_px[0] > 0 && bridge.desired_viewport_px[1] > 0
        {
            bridge.desired_viewport_px
        } else {
            [
                (self.surface_config.width * 3 / 5).max(1),
                (self.surface_config.height * 4 / 5).max(1),
            ]
        };
        state.resize_viewport(vp_w, vp_h);

        let vp_tex_id = Self::ensure_offscreen(
            &self.device,
            &mut self.egui_renderer,
            &mut self.viewport_target,
            "rustlayout-viewport-offscreen",
            vp_w,
            vp_h,
        );
        if state.db.is_some() {
            bridge.viewport_tex_id = Some(vp_tex_id);
        } else {
            bridge.viewport_tex_id = None;
            bridge.minimap_tex_id = None;
            bridge.viewport_camera = None;
        }
        bridge.viewport_tex_size = [vp_w, vp_h];

        if state.viewport_dirty {
            bridge.viewport_camera = None;
            if let (Some(db), Some(top_id), Some(target)) = (
                state.db.as_ref(),
                state.top_cell,
                self.viewport_target.as_ref(),
            ) {
                let opts = state.render_options();
                let res = if state.diff_enabled {
                    if let Some(ref diff_db) = state.diff_db {
                        let top_b = diff_db
                            .primary_top_cell()
                            .map_or(rustlayout_gds::CellId(0), |c| c.id);
                        self.layout_renderer.render_xor_diff_to_view(
                            db,
                            top_id,
                            diff_db,
                            top_b,
                            &state.camera,
                            &state.styles,
                            opts,
                            &target.view,
                            wgpu::TextureFormat::Rgba8Unorm,
                            false,
                        )
                    } else {
                        self.layout_renderer.render_to_view(
                            db,
                            top_id,
                            &state.camera,
                            &state.styles,
                            opts,
                            &target.view,
                            wgpu::TextureFormat::Rgba8Unorm,
                            false,
                        )
                    }
                } else {
                    self.layout_renderer.render_to_view(
                        db,
                        top_id,
                        &state.camera,
                        &state.styles,
                        opts,
                        &target.view,
                        wgpu::TextureFormat::Rgba8Unorm,
                        false,
                    )
                };
                if let Ok(stats) = res {
                    bridge.viewport_camera = Some(state.camera);
                    state.last_render_stats = stats;
                    let inst_fps = 1000.0 / stats.timings.total_ms.max(0.5);
                    if state.smoothed_fps <= 0.1 {
                        state.smoothed_fps = inst_fps;
                    } else {
                        state.smoothed_fps = state.smoothed_fps * 0.85 + inst_fps * 0.15;
                    }
                }
            }
            state.viewport_dirty = false;
        }

        // Lazily render 256x256 Minimap thumbnail when layout/top/layers change
        if state.minimap_dirty {
            if let (Some(db), Some(top_id)) = (state.db.as_ref(), state.top_cell) {
                let top_box = db.cells[top_id.index()].bbox;
                if !top_box.is_empty() {
                    let mini_id = Self::ensure_offscreen(
                        &self.device,
                        &mut self.egui_renderer,
                        &mut self.minimap_target,
                        "rustlayout-minimap-offscreen",
                        256,
                        256,
                    );
                    bridge.minimap_tex_id = Some(mini_id);
                    if let Some(ref target) = self.minimap_target {
                        let mini_cam = CameraState::fit_rect(top_box, 256, 256, 0.04);
                        let mini_opts = RenderOptions {
                            lod_threshold_px: 2.0,
                            enable_layer_cache: false,
                            ..state.render_options()
                        };
                        let _ = self.layout_renderer.render_to_view(
                            db,
                            top_id,
                            &mini_cam,
                            &state.styles,
                            mini_opts,
                            &target.view,
                            wgpu::TextureFormat::Rgba8Unorm,
                            false,
                        );
                    }
                }
            }
            state.minimap_dirty = false;
        }

        // Run egui immediate-mode frame (`egui 0.37` `run_ui`)
        let raw_input = self.egui_winit.take_egui_input(&self.window);
        let mut full_output = self.egui_ctx.run_ui(raw_input, |ui| {
            draw_workbench_ui(ui, state, dock, bridge);
        });
        if bridge.theme_changed {
            apply_theme(&self.egui_ctx, state.dark_theme);
            bridge.theme_changed = false;
        }
        self.egui_winit
            .handle_platform_output(&self.window, full_output.platform_output);

        let paint_jobs = self
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);

        for (id, deltas) in &full_output.textures_delta.set {
            for delta in deltas {
                self.egui_renderer
                    .update_texture(&self.device, &self.queue, *id, delta);
            }
        }
        let textures_to_free = std::mem::take(&mut full_output.textures_delta.free);
        full_output.textures_delta.clear();

        let surface_tex = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.surface_config);
                for id in &textures_to_free {
                    self.egui_renderer.free_texture(id);
                }
                return true;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => {
                for id in &textures_to_free {
                    self.egui_renderer.free_texture(id);
                }
                return false;
            }
        };
        let surface_view = surface_tex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let screen_desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.surface_config.width, self.surface_config.height],
            pixels_per_point: full_output.pixels_per_point,
        };

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustlayout-egui-encoder"),
            });
        let extra_cmds = self.egui_renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &paint_jobs,
            &screen_desc,
        );
        {
            let rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rustlayout-swapchain-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &surface_view,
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
            self.egui_renderer
                .render(&mut rpass_static, &paint_jobs, &screen_desc);
        }

        self.queue.submit(
            extra_cmds
                .into_iter()
                .chain(std::iter::once(encoder.finish())),
        );
        self.queue.present(surface_tex);

        for id in &textures_to_free {
            self.egui_renderer.free_texture(id);
        }

        let egui_wants_repaint = full_output
            .viewport_output
            .values()
            .any(|v| v.repaint_delay < Duration::from_secs(10));
        animating || state.viewport_dirty || state.is_loading || egui_wants_repaint
    }
}

struct WorkbenchApp {
    state: WorkbenchState,
    dock: DockState<DockTab>,
    bridge: ViewportBridge,
    gpu: Option<GpuWindowState>,
    proxy: EventLoopProxy<UserEvent>,
    init_error: Option<LayoutError>,
}

impl WorkbenchApp {
    fn dialog_start_dir(&self) -> Option<PathBuf> {
        self.state
            .primary_path
            .as_deref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
    }

    fn default_export_stem(&self) -> String {
        self.state
            .primary_path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .map_or_else(|| "rustlayout_view".to_owned(), str::to_owned)
    }

    fn build_file_dialog(&self, title: &str) -> rfd::FileDialog {
        let mut dlg = rfd::FileDialog::new().set_title(title);
        if let Some(dir) = self.dialog_start_dir() {
            dlg = dlg.set_directory(dir);
        }
        if let Some(ref gpu) = self.gpu {
            dlg = dlg.set_parent(gpu.window.as_ref());
        }
        dlg
    }

    fn export_viewport_png(&mut self, out_path: &std::path::Path) {
        let (Some(gpu), Some(db), Some(top_id)) = (
            self.gpu.as_mut(),
            self.state.db.as_ref(),
            self.state.top_cell,
        ) else {
            self.state.status_message = "No layout loaded to export PNG".to_owned();
            return;
        };

        let mut opts = self.state.render_options();
        opts.lod_threshold_px = 0.0;
        opts.enforce_upload_budget = false;
        opts.enable_layer_cache = false;
        opts.max_query_items = 0;

        let t0 = Instant::now();
        let cam = self.state.camera;
        let res = if let Some(diff_db) = self
            .state
            .diff_db
            .as_ref()
            .filter(|_| self.state.diff_enabled)
        {
            let top_b = diff_db
                .primary_top_cell()
                .map_or(rustlayout_gds::CellId(0), |c| c.id);
            gpu.layout_renderer
                .render_xor_diff_to_rgba(db, top_id, diff_db, top_b, &cam, &self.state.styles, opts)
                .and_then(|(mut rgba, _, _)| {
                    composite_overlays_rgba(&mut rgba, &cam, &self.state.overlays)?;
                    write_rgba_png(out_path, cam.viewport_width, cam.viewport_height, &rgba)
                })
        } else {
            gpu.layout_renderer
                .render_to_png_with_overlay(
                    db,
                    top_id,
                    &cam,
                    &self.state.styles,
                    opts,
                    &self.state.overlays,
                    out_path,
                )
                .map(|_| ())
        };

        match res {
            Ok(()) => {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                self.state.status_message = format!(
                    "Exported {} ({}x{}) in {ms:.1} ms",
                    out_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("viewport.png"),
                    cam.viewport_width,
                    cam.viewport_height
                );
            }
            Err(e) => {
                self.state.status_message = format!("PNG export failed: {e}");
            }
        }
    }

    fn handle_pending_actions(&mut self, event_loop: &ActiveEventLoop) {
        let actions = self.bridge.take_actions();
        if actions.is_empty() {
            return;
        }
        for action in actions {
            match action {
                AppAction::OpenLayoutDialog => {
                    let picked = self
                        .build_file_dialog("Open IC Layout")
                        .add_filter(
                            "IC Layouts (GDSII, OASIS, RLAY, RLAYOUT)",
                            &["gds", "gds2", "gz", "oas", "oasis", "rlay", "rlayout"],
                        )
                        .add_filter("KLayout Layer Properties", &["lyp"])
                        .add_filter("All Files", &["*"])
                        .pick_file();
                    if let Some(path) = picked {
                        self.state.open_file_async(path, LoadTarget::Primary);
                    }
                }
                AppAction::OpenDiffDialog => {
                    let picked = self
                        .build_file_dialog("Open XOR Diff Reference Layout")
                        .add_filter(
                            "IC Layouts (GDSII, OASIS, RLAY, RLAYOUT)",
                            &["gds", "gds2", "gz", "oas", "oasis", "rlay", "rlayout"],
                        )
                        .add_filter("All Files", &["*"])
                        .pick_file();
                    if let Some(path) = picked {
                        self.state.open_file_async(path, LoadTarget::Diff);
                    }
                }
                AppAction::LoadLypDialog => {
                    let picked = self
                        .build_file_dialog("Load KLayout Layer Properties (.lyp)")
                        .add_filter("KLayout Layer Properties", &["lyp", "xml"])
                        .add_filter("All Files", &["*"])
                        .pick_file();
                    if let Some(path) = picked {
                        self.bridge.lyp_input = path.display().to_string();
                        self.state.load_lyp(&path);
                    }
                }
                AppAction::SaveLypDialog => {
                    let picked = self
                        .build_file_dialog("Save KLayout Layer Properties (.lyp)")
                        .add_filter("KLayout Layer Properties", &["lyp"])
                        .set_file_name("layers.lyp")
                        .save_file();
                    if let Some(path) = picked {
                        self.bridge.lyp_input = path.display().to_string();
                        self.state.save_lyp(&path);
                    }
                }
                AppAction::WatchFocusDialog => {
                    let picked = self
                        .build_file_dialog("Watch Cross-Probe Focus JSON")
                        .add_filter("JSON Focus File", &["json"])
                        .add_filter("All Files", &["*"])
                        .pick_file();
                    if let Some(path) = picked {
                        self.state.set_focus_watch_path(Some(path));
                    }
                }
                AppAction::ExportPngDialog => {
                    let default_name = format!("{}.png", self.default_export_stem());
                    let picked = self
                        .build_file_dialog("Export Viewport Image (.png)")
                        .add_filter("PNG Image", &["png"])
                        .set_file_name(&default_name)
                        .save_file();
                    if let Some(path) = picked {
                        self.export_viewport_png(&path);
                    }
                }
                AppAction::SaveRlayDialog => {
                    let default_name = format!("{}.rlay", self.default_export_stem());
                    let picked = self
                        .build_file_dialog("Save Zero-Copy Cache (.rlay)")
                        .add_filter("RustLayout Cache", &["rlay"])
                        .set_file_name(&default_name)
                        .save_file();
                    if let Some(path) = picked {
                        self.state.save_rlay_async(path);
                    }
                }
                AppAction::NewRlayoutDialog => {
                    let picked = self
                        .build_file_dialog("New Editable Layout (.rlayout)")
                        .add_filter("RustLayout Document", &["rlayout"])
                        .set_file_name("layout.rlayout")
                        .save_file();
                    if let Some(path) = picked {
                        let top = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
                            .unwrap_or("TOP")
                            .to_owned();
                        if let Err(e) = self.state.new_rlayout(&path, &top, None) {
                            self.state.status_message = format!("New layout failed: {e}");
                        }
                    }
                }
                AppAction::SaveRlayoutAsDialog => {
                    let default_name = format!("{}.rlayout", self.default_export_stem());
                    let picked = self
                        .build_file_dialog("Save Editable Layout (.rlayout)")
                        .add_filter("RustLayout Document", &["rlayout"])
                        .set_file_name(&default_name)
                        .save_file();
                    if let Some(path) = picked {
                        self.state.edit_save_as(&path);
                    }
                }
                AppAction::ExportGdsDialog => {
                    let default_name = format!("{}.gds", self.default_export_stem());
                    let picked = self
                        .build_file_dialog("Export GDSII (.gds)")
                        .add_filter("GDSII Stream", &["gds"])
                        .set_file_name(&default_name)
                        .save_file();
                    if let Some(path) = picked {
                        self.state.edit_export_gds(&path);
                    }
                }
                AppAction::ApplyOpsDialog => {
                    let picked = self
                        .build_file_dialog("Apply Op Batch (rustlayout.edit.v1)")
                        .add_filter("Edit batch", &["json"])
                        .pick_file();
                    if let Some(path) = picked {
                        self.state.edit_apply_ops(&path);
                    }
                }
                AppAction::Quit => {
                    event_loop.exit();
                    return;
                }
            }
        }
        if let Some(ref gpu) = self.gpu {
            if self.state.window_title_dirty {
                gpu.window.set_title(&self.state.window_title());
                self.state.window_title_dirty = false;
            }
            gpu.window.request_redraw();
        }
    }
}

impl ApplicationHandler<UserEvent> for WorkbenchApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu.is_some() {
            return;
        }
        let attrs = WindowAttributes::default()
            .with_title(self.state.window_title())
            .with_inner_size(LogicalSize::new(1512.0, 982.0));
        match event_loop.create_window(attrs) {
            Ok(win) => {
                let win = Arc::new(win);
                match GpuWindowState::new(win, self.state.max_vram_mib, self.state.dark_theme) {
                    Ok(gpu) => {
                        self.state.gpu_info = gpu.gpu_info.clone();
                        self.state.window_title_dirty = false;
                        gpu.window.request_redraw();
                        self.gpu = Some(gpu);
                    }
                    Err(e) => {
                        self.init_error = Some(e);
                        event_loop.exit();
                    }
                }
            }
            Err(e) => {
                self.init_error = Some(LayoutError::Render(format!("window creation failed: {e}")));
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::BackgroundUpdate => {
                if self.state.poll_background() {
                    if let Some(ref gpu) = self.gpu {
                        if self.state.window_title_dirty {
                            gpu.window.set_title(&self.state.window_title());
                            self.state.window_title_dirty = false;
                        }
                        gpu.window.request_redraw();
                    }
                }
            }
            UserEvent::DrainActions => {
                self.handle_pending_actions(event_loop);
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(ref mut gpu) = self.gpu else {
            return;
        };
        let resp = gpu.egui_winit.on_window_event(&gpu.window, &event);
        if resp.repaint {
            gpu.window.request_redraw();
        }

        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::Resized(new_size) => {
                gpu.resize_surface(new_size.width, new_size.height);
                self.state.viewport_dirty = true;
                gpu.window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let s = gpu.window.inner_size();
                gpu.resize_surface(s.width, s.height);
                self.state.viewport_dirty = true;
                gpu.window.request_redraw();
            }
            WindowEvent::PinchGesture { delta, .. } => {
                // Native macOS trackpad pinch-to-zoom directly around viewport cursor!
                let cursor = self.bridge.last_viewport_cursor_px.unwrap_or((
                    f64::from(self.state.camera.viewport_width) * 0.5,
                    f64::from(self.state.camera.viewport_height) * 0.5,
                ));
                let factor = (-delta).exp().clamp(0.5, 2.0);
                self.state.zoom_at_pixel(cursor.0, cursor.1, factor);
                gpu.window.request_redraw();
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left | MouseButton::Middle | MouseButton::Right,
                ..
            } => {
                if self.state.in_motion {
                    self.state.in_motion = false;
                    self.state.viewport_dirty = true;
                    gpu.window.request_redraw();
                }
            }
            WindowEvent::DroppedFile(path) => {
                self.state.open_file_async(path, LoadTarget::Primary);
                gpu.window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                let _ = self.state.poll_background();
                let need_more = gpu.render_frame(&mut self.state, &mut self.dock, &mut self.bridge);
                if self.state.window_title_dirty {
                    gpu.window.set_title(&self.state.window_title());
                    self.state.window_title_dirty = false;
                }
                if !self.bridge.pending_actions.is_empty() {
                    let _ = self.proxy.send_event(UserEvent::DrainActions);
                }
                if need_more {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(
                        Instant::now() + Duration::from_millis(8),
                    ));
                    gpu.window.request_redraw();
                } else if self.state.focus_watcher.is_some() {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(
                        Instant::now() + Duration::from_millis(250),
                    ));
                } else {
                    // 0% CPU / GPU idle at rest!
                    event_loop.set_control_flow(ControlFlow::Wait);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.poll_background() {
            if let Some(ref gpu) = self.gpu {
                gpu.window.request_redraw();
            }
        }
        if self.state.is_loading {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(33),
            ));
        }
    }
}

/// Launches the interactive RustLayout desktop workbench window (`rustlayout view`).
///
/// # Errors
/// Returns [`LayoutError::Render`] if window or `wgpu` surface initialization fails.
pub fn run_viewer(mut config: LaunchConfig) -> Result<()> {
    if config.recent_store_path.is_none() {
        config.recent_store_path = default_recent_store_path();
    }
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| LayoutError::Render(format!("event loop creation failed: {e}")))?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let state = WorkbenchState::new(config);
    let proxy_clone = proxy.clone();
    state.loader.set_wakeup(Arc::new(move || {
        let _ = proxy_clone.send_event(UserEvent::BackgroundUpdate);
    }));

    let mut app = WorkbenchApp {
        state,
        dock: default_dock_state(),
        bridge: ViewportBridge::default(),
        gpu: None,
        proxy,
        init_error: None,
    };

    event_loop
        .run_app(&mut app)
        .map_err(|e| LayoutError::Render(format!("event loop exited with error: {e}")))?;

    if let Some(err) = app.init_error {
        return Err(err);
    }
    Ok(())
}
