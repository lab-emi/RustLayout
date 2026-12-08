//! Browser WebGPU WASM session bindings for real RustLayout GDS/RLAY interactive rendering.
//!
//! Runs the real `rustlayout-db` spatial BVH/HLOD database and `rustlayout-render` `wgpu` WGSL
//! pipeline directly on the user's browser WebGPU device over an `<canvas>` surface.

use std::collections::{HashMap, HashSet};
use std::fmt;

use rustlayout_core::{CameraState, LayerKey, PointI64, RectI64, ResourceLimits};
use rustlayout_db::{LayoutDb, PickShapeKind, pick_point};
use rustlayout_gds::CellId;
use rustlayout_render::{GpuContext, LayoutRenderer, RenderOptions};
use rustlayout_style::{LayerStyle, LayerStyleTable, PdkPreset, Rgba8, StippleCatalog};
use serde::Serialize;
use wasm_bindgen::prelude::*;
use web_sys::HtmlCanvasElement;

#[derive(Debug, Clone, Serialize)]
struct LayerInfoJs {
    layer: u16,
    datatype: u16,
    key: String,
    name: String,
    color: String,
    visible: bool,
    z_order: i32,
    shape_count: u64,
    unique_shapes: u64,
    category: &'static str,
    default_core: bool,
}

#[derive(Debug, Clone, Serialize)]
struct CameraInfoJs {
    center_x_um: f64,
    center_y_um: f64,
    dbu_per_pixel: f64,
    um_per_pixel: f64,
    zoom_vs_fit: f64,
    viewport_width: u32,
    viewport_height: u32,
    visible_bbox_um: [f64; 4],
    die_bbox_um: [f64; 4],
    um_per_dbu: f64,
}

#[derive(Debug, Clone, Serialize)]
struct LayoutSummaryJs {
    lib_name: String,
    top_cell: String,
    cell_count: usize,
    total_rects: usize,
    total_bvh_nodes: usize,
    geometry_layers: usize,
    die_bbox_um: [f64; 4],
    um_per_dbu: f64,
    load_ms: f64,
    from_cache: bool,
    has_baseline: bool,
    xor_mode: bool,
}

#[derive(Debug, Clone, Serialize)]
struct FrameStatsJs {
    total_ms: f64,
    cull_ms: f64,
    upload_ms: f64,
    raster_ms: f64,
    composite_ms: f64,
    composite_only_hit: bool,
    overview_hit: bool,
    draw_calls: u32,
    rects_drawn: u64,
    poly_buckets_drawn: u32,
    lod_quads_drawn: u64,
    xor_mode: bool,
    interactive: bool,
}

#[derive(Debug, Clone, Serialize)]
struct PickHitJs {
    instance_path: String,
    cell_name: String,
    layer: u16,
    datatype: u16,
    layer_key: String,
    layer_name: String,
    layer_color: String,
    kind: &'static str,
    bbox_um: [f64; 4],
    width_um: f64,
    height_um: f64,
    text: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PickResultJs {
    x_um: f64,
    y_um: f64,
    hit: Option<PickHitJs>,
    hits: Vec<PickHitJs>,
}

#[derive(Debug, Clone, Serialize)]
struct AdapterInfoJs {
    adapter_name: String,
    backend: String,
    surface_format: String,
    max_buffer_size: u64,
    max_storage_buffer_binding_size: u64,
}

/// Interactive browser WebGPU rendering session backed by real `RustLayout`.
#[wasm_bindgen]
pub struct RustLayoutWebGpuSession {
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    renderer: LayoutRenderer,
    db: LayoutDb,
    root_cell: CellId,
    baseline_db: Option<(LayoutDb, CellId)>,
    xor_mode: bool,
    styles: LayerStyleTable,
    preset: PdkPreset,
    camera: CameraState,
    die_bbox_dbu: RectI64,
    fit_dbu_per_pixel: f64,
    inst_geom_counts: HashMap<LayerKey, u64>,
    raw_geom_counts: HashMap<LayerKey, u64>,
    draw_stipples: bool,
    draw_borders: bool,
}

impl fmt::Debug for RustLayoutWebGpuSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RustLayoutWebGpuSession")
            .field("lib_name", &self.db.lib_name)
            .field(
                "viewport",
                &(self.surface_config.width, self.surface_config.height),
            )
            .field("xor_mode", &self.xor_mode)
            .finish()
    }
}

fn to_js<T: Serialize>(value: &T) -> Result<JsValue, JsValue> {
    serde_wasm_bindgen::to_value(value).map_err(|e| JsValue::from_str(&e.to_string()))
}

fn parse_preset(name: &str) -> PdkPreset {
    match name.trim().to_ascii_lowercase().as_str() {
        "ihp-sg13g2" | "ihp_sg13g2" | "sg13g2" => PdkPreset::IhpSg13g2,
        "sky130" | "sky130a" => PdkPreset::Sky130A,
        "gf180" | "gf180mcu" | "gf180mcud" => PdkPreset::Gf180McuD,
        "canonical" => PdkPreset::Canonical,
        _ => PdkPreset::Auto,
    }
}

fn select_root_cell(db: &LayoutDb) -> Result<CellId, JsValue> {
    if let Some(top) = db.primary_top_cell() {
        return Ok(top.id);
    }
    db.cells
        .first()
        .map(|c| c.id)
        .ok_or_else(|| JsValue::from_str("loaded layout contains no cells"))
}

fn compute_layer_geometry_counts(
    db: &LayoutDb,
    root: CellId,
) -> (HashMap<LayerKey, u64>, HashMap<LayerKey, u64>) {
    let n = db.cells.len();
    let mut visited = vec![false; n];
    let mut postorder = Vec::with_capacity(n);

    // Iterative post-order traversal from `root` to build a topological order without recursion overflow.
    let mut dfs_stack: Vec<(usize, bool)> = vec![(root.index(), false)];
    while let Some((ci, expanded)) = dfs_stack.pop() {
        if ci >= n {
            continue;
        }
        if expanded {
            postorder.push(ci);
            continue;
        }
        if visited[ci] {
            continue;
        }
        visited[ci] = true;
        dfs_stack.push((ci, true));
        let cell = &db.cells[ci];
        for sref in &cell.srefs {
            let ti = sref.target.index();
            if ti < n && !visited[ti] {
                dfs_stack.push((ti, false));
            }
        }
        for aref in &cell.arefs {
            let ti = aref.target.index();
            if ti < n && !visited[ti] {
                dfs_stack.push((ti, false));
            }
        }
    }

    let mut mult = vec![0u64; n];
    if root.index() < n {
        mult[root.index()] = 1;
    }
    for &ci in postorder.iter().rev() {
        let m = mult[ci];
        if m == 0 {
            continue;
        }
        let cell = &db.cells[ci];
        for sref in &cell.srefs {
            let ti = sref.target.index();
            if ti < n {
                mult[ti] = mult[ti].saturating_add(m);
            }
        }
        for aref in &cell.arefs {
            let ti = aref.target.index();
            if ti < n {
                let copies = u64::from(aref.cols).saturating_mul(u64::from(aref.rows));
                mult[ti] = mult[ti].saturating_add(m.saturating_mul(copies));
            }
        }
    }

    let mut inst_counts: HashMap<LayerKey, u64> = HashMap::new();
    let mut raw_counts: HashMap<LayerKey, u64> = HashMap::new();
    for (ci, cell) in db.cells.iter().enumerate() {
        let m = mult[ci];
        for bucket in &cell.layers {
            let geom = bucket.rects.len + (bucket.polys.len() + bucket.paths.len()) as u64;
            if geom == 0 {
                continue;
            }
            *raw_counts.entry(bucket.layer).or_insert(0) += geom;
            if m > 0 {
                let entry = inst_counts.entry(bucket.layer).or_insert(0);
                *entry = entry.saturating_add(geom.saturating_mul(m));
            }
        }
    }
    (inst_counts, raw_counts)
}

fn is_sg13g2_core_layer(key: LayerKey) -> bool {
    matches!(
        (key.layer, key.datatype),
        (31, 0)
            | (1, 0)
            | (5, 0)
            | (6, 0)
            | (8, 0)
            | (19, 0)
            | (10, 0)
            | (29, 0)
            | (30, 0)
            | (49, 0)
            | (50, 0)
            | (66, 0)
            | (67, 0)
            | (125, 0)
            | (126, 0)
            | (133, 0)
            | (134, 0)
    )
}

fn sg13g2_layer_category(key: LayerKey) -> &'static str {
    match (key.layer, key.datatype) {
        (31, 0) | (1, 0) | (5, 0) | (14, 0) => "feol",
        (6, 0) | (19, 0) | (29, 0) | (49, 0) | (66, 0) | (125, 0) | (133, 0) => "via",
        (8, 0) | (10, 0) | (30, 0) | (50, 0) | (67, 0) | (126, 0) | (134, 0) => "metal",
        (_, 2) => "pin",
        _ => "aux",
    }
}

fn build_style_table(preset: PdkPreset, db_layers: &[LayerKey]) -> LayerStyleTable {
    let mut table = LayerStyleTable::new();
    table.background = Rgba8::rgb(0x09, 0x0D, 0x13);

    if preset == PdkPreset::IhpSg13g2 {
        // Ordered back-to-front IHP SG13G2 stack with authentic PDK colors & clean stipples.
        let specs: &[(u16, u16, &str, Rgba8, &str, f32, bool)] = &[
            (
                31,
                0,
                "NWell",
                Rgba8::rgb(0x28, 0x90, 0x68),
                "I3",
                0.50,
                true,
            ),
            (
                14,
                0,
                "pSD",
                Rgba8::rgb(0xCC, 0xB8, 0x99),
                "I3",
                0.45,
                false,
            ),
            (
                1,
                0,
                "Activ",
                Rgba8::rgb(0x38, 0xD0, 0x58),
                "I5",
                0.72,
                true,
            ),
            (
                5,
                0,
                "GatPoly",
                Rgba8::rgb(0xF0, 0x48, 0x48),
                "I7",
                0.85,
                true,
            ),
            (6, 0, "Cont", Rgba8::rgb(0xE8, 0xD8, 0x40), "I0", 0.92, true),
            (
                8,
                0,
                "Metal1",
                Rgba8::rgb(0x40, 0x90, 0xFF),
                "I5",
                0.84,
                true,
            ),
            (
                8,
                2,
                "Metal1.pin",
                Rgba8::rgb(0x70, 0xC0, 0xFF),
                "I1",
                0.75,
                false,
            ),
            (
                8,
                29,
                "Metal1.res",
                Rgba8::rgb(0xBF, 0x40, 0x26),
                "I2",
                0.70,
                false,
            ),
            (
                19,
                0,
                "Via1",
                Rgba8::rgb(0xF0, 0xB0, 0x30),
                "I0",
                0.92,
                true,
            ),
            (
                10,
                0,
                "Metal2",
                Rgba8::rgb(0xF0, 0x60, 0xA8),
                "I9",
                0.84,
                true,
            ),
            (
                10,
                2,
                "Metal2.pin",
                Rgba8::rgb(0xF6, 0x90, 0xC4),
                "I1",
                0.75,
                false,
            ),
            (
                10,
                29,
                "Metal2.res",
                Rgba8::rgb(0xBF, 0x40, 0x26),
                "I2",
                0.70,
                false,
            ),
            (
                29,
                0,
                "Via2",
                Rgba8::rgb(0x38, 0xD8, 0xD8),
                "I0",
                0.92,
                true,
            ),
            (
                30,
                0,
                "Metal3",
                Rgba8::rgb(0x48, 0xD8, 0x98),
                "I4",
                0.84,
                true,
            ),
            (
                30,
                2,
                "Metal3.pin",
                Rgba8::rgb(0x88, 0xEC, 0xBE),
                "I1",
                0.75,
                false,
            ),
            (
                30,
                29,
                "Metal3.res",
                Rgba8::rgb(0xBF, 0x40, 0x26),
                "I2",
                0.70,
                false,
            ),
            (
                49,
                0,
                "Via3",
                Rgba8::rgb(0xF0, 0x8A, 0x4B),
                "I0",
                0.92,
                true,
            ),
            (
                50,
                0,
                "Metal4",
                Rgba8::rgb(0xC8, 0x78, 0xFF),
                "I8",
                0.84,
                true,
            ),
            (
                50,
                2,
                "Metal4.pin",
                Rgba8::rgb(0xDF, 0xAA, 0xFF),
                "I1",
                0.75,
                false,
            ),
            (
                66,
                0,
                "Via4",
                Rgba8::rgb(0xFF, 0xE0, 0x60),
                "I0",
                0.92,
                true,
            ),
            (
                67,
                0,
                "Metal5",
                Rgba8::rgb(0xF0, 0x98, 0x40),
                "I10",
                0.86,
                true,
            ),
            (
                125,
                0,
                "TopVia1",
                Rgba8::rgb(0xFF, 0xE6, 0xBF),
                "I0",
                0.92,
                true,
            ),
            (
                126,
                0,
                "TopMetal1",
                Rgba8::rgb(0x50, 0xE0, 0xE8),
                "I11",
                0.86,
                true,
            ),
            (
                126,
                2,
                "TopMetal1.pin",
                Rgba8::rgb(0x8C, 0xEE, 0xF4),
                "I1",
                0.75,
                false,
            ),
            (
                133,
                0,
                "TopVia2",
                Rgba8::rgb(0xFF, 0x9E, 0x44),
                "I0",
                0.92,
                true,
            ),
            (
                134,
                0,
                "TopMetal2",
                Rgba8::rgb(0xFF, 0xB0, 0x60),
                "I10",
                0.86,
                true,
            ),
            (
                25,
                0,
                "SRAM.mark",
                Rgba8::rgb(0xF5, 0xD7, 0x42),
                "I1",
                0.70,
                false,
            ),
            (
                16,
                0,
                "DigiBnd",
                Rgba8::rgb(0xFF, 0x5C, 0x5C),
                "I1",
                0.65,
                false,
            ),
            (
                99,
                31,
                "Recog.diode",
                Rgba8::rgb(0x8E, 0x58, 0xFF),
                "I1",
                0.65,
                false,
            ),
            (
                189,
                4,
                "prBoundary",
                Rgba8::rgb(0xA8, 0xB8, 0xC8),
                "I1",
                0.75,
                false,
            ),
            (
                235,
                4,
                "prBoundary.alt",
                Rgba8::rgb(0x94, 0xA8, 0xBC),
                "I1",
                0.70,
                false,
            ),
        ];

        for (idx, &(layer, dt, name, color, stipple, opacity, visible)) in specs.iter().enumerate()
        {
            table.upsert(LayerStyle {
                layer: LayerKey::new(layer, dt),
                name: name.to_owned(),
                fill_color: color,
                frame_color: color,
                stipple_id: StippleCatalog::SOLID_ID,
                stipple_code: stipple.to_owned(),
                visible,
                valid: true,
                transparent: false,
                width: 1,
                opacity,
                z_order: idx as i32,
            });
        }
        // Any extra unmapped layers present in the GDS get deterministic fallback styles (off by default).
        let before = table.layers.len();
        table.ensure_layers(db_layers);
        for extra in &mut table.layers[before..] {
            extra.visible = false;
        }
    } else {
        table = preset.build_table();
        table.background = Rgba8::rgb(0x09, 0x0D, 0x13);
        table.ensure_layers(db_layers);
    }

    table
}

fn rect_i64_to_um(r: RectI64, um_per_dbu: f64) -> [f64; 4] {
    if r.is_empty() {
        return [0.0, 0.0, 0.0, 0.0];
    }
    [
        (r.min_x as f64) * um_per_dbu,
        (r.min_y as f64) * um_per_dbu,
        (r.max_x as f64) * um_per_dbu,
        (r.max_y as f64) * um_per_dbu,
    ]
}

#[wasm_bindgen]
impl RustLayoutWebGpuSession {
    /// Initializes a real WebGPU `RustLayout` session bound to `canvas` and loads the given
    /// `.rlay` snapshot or `.gds` / `.gds.gz` byte stream.
    #[wasm_bindgen]
    pub async fn create(
        canvas: HtmlCanvasElement,
        bytes: &[u8],
        preset: &str,
    ) -> Result<Self, JsValue> {
        console_error_panic_hook::set_once();

        let width = canvas.width().max(1);
        let height = canvas.height().max(1);

        let limits = ResourceLimits::default();
        let db = LayoutDb::from_bytes_auto(bytes, &limits)
            .map_err(|e| JsValue::from_str(&format!("failed to load layout: {e}")))?;
        let root_cell = select_root_cell(&db)?;

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::BROWSER_WEBGPU,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = create_canvas_surface(&instance, canvas)?;

        let ctx = GpuContext::init_with_instance_async(instance, Some(&surface))
            .await
            .map_err(|e| JsValue::from_str(&format!("WebGPU init failed: {e}")))?;

        let caps = surface.get_capabilities(&ctx.adapter);
        // Prefer non-sRGB surface format so Rgba8 colors match headless RustLayout PNG parity.
        let surface_format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| JsValue::from_str("WebGPU surface has no supported formats"))?;
        let present_mode = caps
            .present_modes
            .iter()
            .copied()
            .find(|&m| m == wgpu::PresentMode::Fifo)
            .unwrap_or_else(|| caps.present_modes[0]);
        let alpha_mode = caps
            .alpha_modes
            .iter()
            .copied()
            .find(|&m| m == wgpu::CompositeAlphaMode::Opaque)
            .unwrap_or_else(|| caps.alpha_modes[0]);

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width,
            height,
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: Vec::new(),
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&ctx.device, &surface_config);

        let renderer = LayoutRenderer::new(ctx, 256);
        let pdk_preset = parse_preset(preset);
        let styles = build_style_table(pdk_preset, &db.layers);
        let (inst_geom_counts, raw_geom_counts) = compute_layer_geometry_counts(&db, root_cell);

        let die_bbox_dbu = db.cells[root_cell.index()].bbox;
        let camera = CameraState::fit_rect(die_bbox_dbu, width, height, 0.03);
        let fit_dbu_per_pixel = camera.dbu_per_pixel;

        Ok(Self {
            surface,
            surface_config,
            renderer,
            db,
            root_cell,
            baseline_db: None,
            xor_mode: false,
            styles,
            preset: pdk_preset,
            camera,
            die_bbox_dbu,
            fit_dbu_per_pixel,
            inst_geom_counts,
            raw_geom_counts,
            draw_stipples: true,
            draw_borders: true,
        })
    }

    /// Replaces the active layout while reusing the existing WebGPU device, shaders, and surface.
    #[wasm_bindgen]
    pub fn load_layout(
        &mut self,
        bytes: &[u8],
        preserve_camera: bool,
        preserve_visibility: bool,
    ) -> Result<JsValue, JsValue> {
        let prev_vis: HashMap<LayerKey, bool> = if preserve_visibility {
            self.styles
                .layers
                .iter()
                .map(|l| (l.layer, l.visible))
                .collect()
        } else {
            HashMap::new()
        };

        let limits = ResourceLimits::default();
        let db = LayoutDb::from_bytes_auto(bytes, &limits)
            .map_err(|e| JsValue::from_str(&format!("failed to load layout: {e}")))?;
        let root_cell = select_root_cell(&db)?;
        let (inst_geom_counts, raw_geom_counts) = compute_layer_geometry_counts(&db, root_cell);

        let mut styles = build_style_table(self.preset, &db.layers);
        if preserve_visibility {
            for layer in &mut styles.layers {
                if let Some(&vis) = prev_vis.get(&layer.layer) {
                    layer.visible = vis;
                }
            }
        }

        let die_bbox_dbu = db.cells[root_cell.index()].bbox;
        let fit_cam = CameraState::fit_rect(
            die_bbox_dbu,
            self.surface_config.width,
            self.surface_config.height,
            0.03,
        );
        self.fit_dbu_per_pixel = fit_cam.dbu_per_pixel;
        if !preserve_camera {
            self.camera = fit_cam;
        }

        self.db = db;
        self.root_cell = root_cell;
        self.styles = styles;
        self.inst_geom_counts = inst_geom_counts;
        self.raw_geom_counts = raw_geom_counts;
        self.renderer.reset_caches();

        self.summary()
    }

    /// Loads a baseline layout (e.g., D0) for real-time GPU XOR diff rendering.
    #[wasm_bindgen]
    pub fn load_baseline(&mut self, bytes: &[u8]) -> Result<(), JsValue> {
        let limits = ResourceLimits::default();
        let db = LayoutDb::from_bytes_auto(bytes, &limits)
            .map_err(|e| JsValue::from_str(&format!("failed to load baseline layout: {e}")))?;
        let root = select_root_cell(&db)?;
        self.baseline_db = Some((db, root));
        Ok(())
    }

    /// Clears the loaded baseline layout and disables XOR mode.
    #[wasm_bindgen]
    pub fn clear_baseline(&mut self) {
        self.baseline_db = None;
        self.xor_mode = false;
    }

    /// Enables or disables real-time GPU XOR diff mode (requires `load_baseline` first).
    #[wasm_bindgen]
    pub fn set_xor_mode(&mut self, enabled: bool) {
        self.xor_mode = enabled && self.baseline_db.is_some();
    }

    /// Toggles stipple patterns and 1px analytical borders.
    #[wasm_bindgen]
    pub fn set_render_flags(&mut self, draw_stipples: bool, draw_borders: bool) {
        self.draw_stipples = draw_stipples;
        self.draw_borders = draw_borders;
    }

    /// Resizes the WebGPU swapchain surface and updates camera viewport dimensions (physical px).
    #[wasm_bindgen]
    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.surface_config.width == w && self.surface_config.height == h {
            return;
        }
        let max_dim = self
            .renderer
            .context()
            .device
            .limits()
            .max_texture_dimension_2d
            .max(1);
        let clamped_w = w.min(max_dim);
        let clamped_h = h.min(max_dim);

        let old_fit = self.fit_dbu_per_pixel.max(1e-6);
        let zoom_ratio = old_fit / self.camera.dbu_per_pixel.max(1e-6);

        self.surface_config.width = clamped_w;
        self.surface_config.height = clamped_h;
        self.surface
            .configure(&self.renderer.context().device, &self.surface_config);

        let new_fit = CameraState::fit_rect(self.die_bbox_dbu, clamped_w, clamped_h, 0.03);
        self.fit_dbu_per_pixel = new_fit.dbu_per_pixel;
        self.camera.viewport_width = clamped_w;
        self.camera.viewport_height = clamped_h;
        self.camera.dbu_per_pixel = (self.fit_dbu_per_pixel / zoom_ratio.max(0.25)).clamp(
            CameraState::MIN_DBU_PER_PIXEL,
            CameraState::MAX_DBU_PER_PIXEL,
        );
    }

    /// Resets the camera to fit the entire die bounding box.
    #[wasm_bindgen]
    pub fn fit_die(&mut self) {
        self.camera = CameraState::fit_rect(
            self.die_bbox_dbu,
            self.surface_config.width,
            self.surface_config.height,
            0.03,
        );
        self.fit_dbu_per_pixel = self.camera.dbu_per_pixel;
    }

    /// Fits the camera to a micron rectangle `[x0, y0, x1, y1]` with optional fractional margin.
    #[wasm_bindgen]
    pub fn fit_rect_um(&mut self, x0: f64, y0: f64, x1: f64, y1: f64, margin: f64) {
        let dbu_per_um = 1.0 / self.um_per_dbu();
        let rect = RectI64::from_corners(
            (x0 * dbu_per_um).round() as i64,
            (y0 * dbu_per_um).round() as i64,
            (x1 * dbu_per_um).round() as i64,
            (y1 * dbu_per_um).round() as i64,
        );
        self.camera = CameraState::fit_rect(
            rect,
            self.surface_config.width,
            self.surface_config.height,
            margin.clamp(0.0, 0.5),
        );
    }

    /// Zooms by `factor` (`< 1.0` zooms in, `> 1.0` zooms out) anchored at physical pixel `(px, py)`.
    #[wasm_bindgen]
    pub fn zoom_at_pixel(&mut self, px: f64, py: f64, factor: f64) {
        let max_dpp = (self.fit_dbu_per_pixel * 2.5).min(CameraState::MAX_DBU_PER_PIXEL);
        let min_dpp = 0.05; // 0.05 nm/px = 20 px per nm (razor-sharp down to 1 nm DBU grid!)
        let clamped_target = (self.camera.dbu_per_pixel * factor).clamp(min_dpp, max_dpp);
        let effective_factor = clamped_target / self.camera.dbu_per_pixel;
        self.camera.zoom_at_pixel(px, py, effective_factor);
    }

    /// Pans the camera by physical pixel delta `(dx, dy)`.
    #[wasm_bindgen]
    pub fn pan_by_pixels(&mut self, dx: f64, dy: f64) {
        self.camera.pan_by_pixels(dx, dy);
    }

    /// Projects a world coordinate `(x_um, y_um)` to physical canvas pixels `[px, py]`.
    #[wasm_bindgen]
    pub fn world_to_screen_um(&self, x_um: f64, y_um: f64) -> Vec<f64> {
        let dbu_per_um = 1.0 / self.um_per_dbu();
        let (px, py) = self
            .camera
            .world_to_screen(x_um * dbu_per_um, y_um * dbu_per_um);
        vec![px, py]
    }

    /// Projects a physical canvas pixel `(px, py)` to world microns `[x_um, y_um]`.
    #[wasm_bindgen]
    pub fn screen_to_world_um(&self, px: f64, py: f64) -> Vec<f64> {
        let um_per_dbu = self.um_per_dbu();
        let (wx, wy) = self.camera.screen_to_world(px, py);
        vec![wx * um_per_dbu, wy * um_per_dbu]
    }

    /// Returns current camera state in microns and zoom factor relative to full-die fit.
    #[wasm_bindgen]
    pub fn get_camera_info(&self) -> Result<JsValue, JsValue> {
        let um_per_dbu = self.um_per_dbu();
        let vis = self.camera.visible_world_rect();
        to_js(&CameraInfoJs {
            center_x_um: self.camera.center_x * um_per_dbu,
            center_y_um: self.camera.center_y * um_per_dbu,
            dbu_per_pixel: self.camera.dbu_per_pixel,
            um_per_pixel: self.camera.dbu_per_pixel * um_per_dbu,
            zoom_vs_fit: self.fit_dbu_per_pixel / self.camera.dbu_per_pixel.max(1e-9),
            viewport_width: self.camera.viewport_width,
            viewport_height: self.camera.viewport_height,
            visible_bbox_um: rect_i64_to_um(vis, um_per_dbu),
            die_bbox_um: rect_i64_to_um(self.die_bbox_dbu, um_per_dbu),
            um_per_dbu,
        })
    }

    /// Returns loaded layout summary metadata.
    #[wasm_bindgen]
    pub fn summary(&self) -> Result<JsValue, JsValue> {
        let um_per_dbu = self.um_per_dbu();
        let top_cell = self.db.cells[self.root_cell.index()].name.clone();
        to_js(&LayoutSummaryJs {
            lib_name: self.db.lib_name.clone(),
            top_cell,
            cell_count: self.db.cells.len(),
            total_rects: self.db.total_rects(),
            total_bvh_nodes: self.db.total_bvh_nodes(),
            geometry_layers: self.inst_geom_counts.len(),
            die_bbox_um: rect_i64_to_um(self.die_bbox_dbu, um_per_dbu),
            um_per_dbu,
            load_ms: self.db.timings.total_ms,
            from_cache: self.db.timings.from_cache,
            has_baseline: self.baseline_db.is_some(),
            xor_mode: self.xor_mode,
        })
    }

    /// Returns detected WebGPU adapter & surface capabilities.
    #[wasm_bindgen]
    pub fn adapter_info(&self) -> Result<JsValue, JsValue> {
        let caps = &self.renderer.context().capabilities;
        let name = if caps.adapter_name.trim().is_empty() {
            format!("WebGPU ({})", caps.backend)
        } else {
            caps.adapter_name.clone()
        };
        to_js(&AdapterInfoJs {
            adapter_name: name,
            backend: caps.backend.clone(),
            surface_format: format!("{:?}", self.surface_config.format),
            max_buffer_size: caps.max_buffer_size,
            max_storage_buffer_binding_size: caps.max_storage_buffer_binding_size,
        })
    }

    /// Lists all real geometry layers actually present in the loaded GDS/RLAY in Z-order.
    #[wasm_bindgen]
    pub fn list_layers(&self) -> Result<JsValue, JsValue> {
        let mut out = Vec::new();
        for style in &self.styles.layers {
            let inst_count = self
                .inst_geom_counts
                .get(&style.layer)
                .copied()
                .unwrap_or(0);
            let raw_count = self.raw_geom_counts.get(&style.layer).copied().unwrap_or(0);
            if inst_count == 0 && raw_count == 0 {
                continue;
            }
            out.push(LayerInfoJs {
                layer: style.layer.layer,
                datatype: style.layer.datatype,
                key: style.layer.to_string(),
                name: style.name.clone(),
                color: style.fill_color.to_hex_rgb(),
                visible: style.visible,
                z_order: style.z_order,
                shape_count: inst_count.max(raw_count),
                unique_shapes: raw_count,
                category: sg13g2_layer_category(style.layer),
                default_core: is_sg13g2_core_layer(style.layer),
            });
        }
        to_js(&out)
    }

    /// Sets visibility for a single `(layer, datatype)` key (`< 1 ms` cached re-composite!).
    #[wasm_bindgen]
    pub fn set_layer_visible(&mut self, layer: u16, datatype: u16, visible: bool) {
        if let Some(style) = self.styles.get_mut(LayerKey::new(layer, datatype)) {
            style.visible = visible;
        }
    }

    /// Shows or hides all layers at once.
    #[wasm_bindgen]
    pub fn set_all_layers_visible(&mut self, visible: bool) {
        self.styles.set_all_visible(visible);
    }

    /// Applies a named quick layer filter (`"core"`, `"metals"`, `"feol"`, `"vias"`, `"all"`, `"none"`).
    #[wasm_bindgen]
    pub fn apply_layer_preset(&mut self, preset: &str) {
        let mode = preset.trim().to_ascii_lowercase();
        for style in &mut self.styles.layers {
            let has_geom = self.inst_geom_counts.contains_key(&style.layer)
                || self.raw_geom_counts.contains_key(&style.layer);
            if !has_geom {
                style.visible = false;
                continue;
            }
            let cat = sg13g2_layer_category(style.layer);
            style.visible = match mode.as_str() {
                "all" => true,
                "none" => false,
                "metals" => cat == "metal",
                "feol" => cat == "feol" || style.layer == LayerKey::new(6, 0),
                "vias" => cat == "via",
                _ => is_sg13g2_core_layer(style.layer),
            };
        }
    }

    /// Solos a single `(layer, datatype)` key (hides all other layers).
    #[wasm_bindgen]
    pub fn solo_layer(&mut self, layer: u16, datatype: u16) {
        self.styles.solo_layer(LayerKey::new(layer, datatype));
    }

    /// Exact hierarchical point pick at physical canvas pixel `(px, py)` across visible layers.
    #[wasm_bindgen]
    pub fn pick(&self, px: f64, py: f64) -> Result<JsValue, JsValue> {
        let um_per_dbu = self.um_per_dbu();
        let (wx, wy) = self.camera.screen_to_world(px, py);
        let world_pt = PointI64::new(wx.round() as i64, wy.round() as i64);
        let tol = (self.camera.dbu_per_pixel * 2.0).ceil().max(1.0) as i64;

        let visible: HashSet<LayerKey> = self
            .styles
            .layers
            .iter()
            .filter(|l| l.visible)
            .map(|l| l.layer)
            .collect();

        let mut raw_hits = pick_point(
            &self.db,
            self.root_cell,
            world_pt,
            tol,
            usize::MAX,
            Some(&visible),
            12,
        );
        // Sort topmost visible Z-order first, then smallest area for precise selection.
        raw_hits.sort_by(|a, b| {
            let za = self.styles.get(a.layer).map_or(0, |s| s.z_order);
            let zb = self.styles.get(b.layer).map_or(0, |s| s.z_order);
            zb.cmp(&za).then_with(|| {
                a.area_dbu2
                    .partial_cmp(&b.area_dbu2)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });

        let hits: Vec<PickHitJs> = raw_hits
            .into_iter()
            .map(|h| {
                let style = self.styles.get(h.layer);
                let bbox_um = rect_i64_to_um(h.world_bbox, um_per_dbu);
                PickHitJs {
                    instance_path: h.instance_path,
                    cell_name: h.cell_name,
                    layer: h.layer.layer,
                    datatype: h.layer.datatype,
                    layer_key: h.layer.to_string(),
                    layer_name: style.map_or_else(|| h.layer.to_string(), |s| s.name.clone()),
                    layer_color: style
                        .map_or_else(|| "#94a3b8".to_owned(), |s| s.fill_color.to_hex_rgb()),
                    kind: match h.kind {
                        PickShapeKind::Rect => "rect",
                        PickShapeKind::Polygon => "polygon",
                        PickShapeKind::Path => "path",
                        PickShapeKind::Text => "text",
                    },
                    bbox_um,
                    width_um: (bbox_um[2] - bbox_um[0]).abs(),
                    height_um: (bbox_um[3] - bbox_um[1]).abs(),
                    text: h.text,
                }
            })
            .collect();

        let hit = hits.first().cloned();
        to_js(&PickResultJs {
            x_um: wx * um_per_dbu,
            y_um: wy * um_per_dbu,
            hit,
            hits,
        })
    }

    /// Renders one frame into the bound WebGPU canvas surface.
    ///
    /// Pass `interactive = true` during active drag/wheel motion (HLOD 1.5 px), and
    /// `interactive = false` when settled for exact full-detail transistor rendering (`tau_lod = 0`).
    #[wasm_bindgen]
    pub fn render(&mut self, interactive: bool) -> Result<JsValue, JsValue> {
        let surface_tex = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface
                    .configure(&self.renderer.context().device, &self.surface_config);
                match self.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(tex)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
                    other => {
                        return Err(JsValue::from_str(&format!(
                            "WebGPU surface acquisition failed after reconfigure: {other:?}"
                        )));
                    }
                }
            }
            other => {
                return Err(JsValue::from_str(&format!(
                    "WebGPU surface unavailable: {other:?}"
                )));
            }
        };

        let view = surface_tex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        // Display-pixel Nyquist resolution-aware LOD:
        // - Global/macro zoom: mipmapped per-layer GPU overview pyramid (< 0.5 ms / 60–120 FPS).
        // - Vector motion: collapse sub-1.8px features cleanly via Hilbert SREF/rect BVH.
        // - Settled medium zoom (> 200 nm/px): collapse strictly sub-pixel (< 0.65 px) features.
        // - Transistor-scale zoom (<= 200 nm/px): 0.0 px exact every-rectangle vector fidelity.
        let lod_threshold_px = if interactive {
            1.8
        } else if self.camera.dbu_per_pixel > 200.0 {
            0.65
        } else {
            0.0
        };
        let options = RenderOptions {
            lod_threshold_px,
            max_depth: usize::MAX,
            draw_stipples: self.draw_stipples,
            draw_borders: self.draw_borders,
            border_width_px: 1.0,
            enforce_upload_budget: false,
            enable_layer_cache: true,
            enable_overview_cache: true,
            overview_interactive: interactive,
            max_query_items: 0,
        };

        let stats = if self.xor_mode {
            if let Some((ref base_db, base_root)) = self.baseline_db {
                self.renderer
                    .render_xor_diff_to_view(
                        base_db,
                        base_root,
                        &self.db,
                        self.root_cell,
                        &self.camera,
                        &self.styles,
                        options,
                        &view,
                        self.surface_config.format,
                        false,
                    )
                    .map_err(|e| JsValue::from_str(&format!("WebGPU XOR render failed: {e}")))?
            } else {
                self.renderer
                    .render_to_view(
                        &self.db,
                        self.root_cell,
                        &self.camera,
                        &self.styles,
                        options,
                        &view,
                        self.surface_config.format,
                        false,
                    )
                    .map_err(|e| JsValue::from_str(&format!("WebGPU render failed: {e}")))?
            }
        } else {
            self.renderer
                .render_to_view(
                    &self.db,
                    self.root_cell,
                    &self.camera,
                    &self.styles,
                    options,
                    &view,
                    self.surface_config.format,
                    false,
                )
                .map_err(|e| JsValue::from_str(&format!("WebGPU render failed: {e}")))?
        };

        self.renderer.context().queue.present(surface_tex);

        to_js(&FrameStatsJs {
            total_ms: stats.timings.total_ms,
            cull_ms: stats.timings.cull_ms,
            upload_ms: stats.timings.upload_ms,
            raster_ms: stats.timings.raster_ms,
            composite_ms: stats.timings.composite_ms,
            composite_only_hit: stats.composite_only_hit,
            overview_hit: stats.overview_hit,
            draw_calls: stats.draw_calls,
            rects_drawn: stats.rects_drawn,
            poly_buckets_drawn: stats.poly_buckets_drawn,
            lod_quads_drawn: stats.lod_quads_drawn,
            xor_mode: self.xor_mode,
            interactive,
        })
    }

    fn um_per_dbu(&self) -> f64 {
        let v = self.db.units.meters_per_dbu * 1.0e6;
        if v.is_finite() && v > 0.0 { v } else { 0.001 }
    }
}

#[cfg(target_arch = "wasm32")]
fn create_canvas_surface(
    instance: &wgpu::Instance,
    canvas: HtmlCanvasElement,
) -> Result<wgpu::Surface<'static>, JsValue> {
    instance
        .create_surface(wgpu::SurfaceTarget::Canvas(canvas))
        .map_err(|e| JsValue::from_str(&format!("WebGPU surface creation failed: {e}")))
}

#[cfg(not(target_arch = "wasm32"))]
fn create_canvas_surface(
    _instance: &wgpu::Instance,
    _canvas: HtmlCanvasElement,
) -> Result<wgpu::Surface<'static>, JsValue> {
    Err(JsValue::from_str(
        "RustLayoutWebGpuSession::create is only supported on wasm32 targets",
    ))
}
