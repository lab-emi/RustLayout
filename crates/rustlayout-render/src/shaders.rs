//! Inline WGSL shaders for vertex-pulled RectI32, AREF GPU instancing, polygons/edges, HLOD,
//! WGSL compute frustum culling, per-layer mask compositing, and real-time GPU XOR diff.

/// Shared camera-relative 16-bit integer split helper + vertex-pulled `RectI32` + native `AREF`
/// GPU instancing shader writing coverage (`R`) and analytical 1px border (`G`) into a layer's
/// `RG8Unorm` mask texture.
pub const RECT_MASK_WGSL: &str = r#"
struct CameraUniform {
    inv_half_extent: vec2<f32>,
    viewport_px: vec2<f32>,
    dbu_per_pixel: f32,
    border_width_px: f32,
    _pad: vec2<f32>,
};

struct BatchUniform {
    // 2x2 linear matrix (m00, m01, m10, m11)
    mat: vec4<f32>,
    // Exact f64-precomputed world residual (M * local_pivot + t - camera_center)
    residual_world: vec2<f32>,
    // Integer cell-local pivot close to camera (for overflow-free exact 16-bit split subtraction!)
    local_pivot: vec2<i32>,
    // World-space AREF column and row step vectors (0 for non-AREF SREF/root batches)
    col_step_world: vec2<f32>,
    row_step_world: vec2<f32>,
    // Number of rects in this batch slice (for SREF/AREF instancing: inst_idx / rects_per_inst)
    rects_per_inst: u32,
    // Number of columns in clamped visible AREF sub-block (1 for non-AREF)
    aref_vis_cols: u32,
    // Starting index into the bound RectI32 storage slab
    rect_base: u32,
    // Flags: bit 0 = draw analytical 1px border, bit 1 = multi-instance SREF array mode
    flags: u32,
};

struct InstanceMeta {
    first_batch_idx: u32,
    rects_per_inst: u32,
    rect_base: u32,
    flags: u32,
};

@group(0) @binding(0) var<uniform> cam: CameraUniform;
@group(1) @binding(0) var<storage, read> rects: array<vec4<i32>>;
@group(2) @binding(0) var<storage, read> batches: array<BatchUniform>;
@group(3) @binding(0) var<uniform> draw_info: InstanceMeta;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local_px: vec2<f32>,
    @location(1) size_px: vec2<f32>,
};

// Exact overflow-free integer subtraction across full i32::MIN..=i32::MAX without f32 mantissa loss near camera.
fn diff_i32_to_f32(p: vec2<i32>, pivot: vec2<i32>) -> vec2<f32> {
    let p_hi = p >> vec2<u32>(16u, 16u);
    let p_lo = p & vec2<i32>(65535, 65535);
    let q_hi = pivot >> vec2<u32>(16u, 16u);
    let q_lo = pivot & vec2<i32>(65535, 65535);
    return vec2<f32>(p_hi - q_hi) * 65536.0 + vec2<f32>(p_lo - q_lo);
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, @builtin(instance_index) iid: u32) -> VsOut {
    let rpi = max(draw_info.rects_per_inst, 1u);
    let local_rect_idx = iid % rpi;
    let inst_num = iid / rpi;

    var batch_idx = draw_info.first_batch_idx;
    var aref_col = 0.0;
    var aref_row = 0.0;
    if ((draw_info.flags & 2u) != 0u) {
        // Multi-SREF GPU instanced draw: each instance has its own BatchUniform!
        batch_idx = draw_info.first_batch_idx + inst_num;
    } else {
        let b0 = batches[batch_idx];
        let vcols = max(b0.aref_vis_cols, 1u);
        aref_col = f32(inst_num % vcols);
        aref_row = f32(inst_num / vcols);
    }
    let batch = batches[batch_idx];

    let r = rects[draw_info.rect_base + local_rect_idx];
    var corner_uv = vec2<f32>(0.0, 0.0);
    var expand_sign = vec2<f32>(-1.0, -1.0);
    var pt_i = vec2<i32>(r.x, r.y);
    switch (vid) {
        case 0u: { pt_i = vec2<i32>(r.x, r.y); corner_uv = vec2<f32>(0.0, 0.0); expand_sign = vec2<f32>(-1.0, -1.0); }
        case 1u: { pt_i = vec2<i32>(r.z, r.y); corner_uv = vec2<f32>(1.0, 0.0); expand_sign = vec2<f32>(1.0, -1.0); }
        case 2u: { pt_i = vec2<i32>(r.z, r.w); corner_uv = vec2<f32>(1.0, 1.0); expand_sign = vec2<f32>(1.0, 1.0); }
        case 3u: { pt_i = vec2<i32>(r.x, r.y); corner_uv = vec2<f32>(0.0, 0.0); expand_sign = vec2<f32>(-1.0, -1.0); }
        case 4u: { pt_i = vec2<i32>(r.z, r.w); corner_uv = vec2<f32>(1.0, 1.0); expand_sign = vec2<f32>(1.0, 1.0); }
        default: { pt_i = vec2<i32>(r.x, r.w); corner_uv = vec2<f32>(0.0, 1.0); expand_sign = vec2<f32>(-1.0, 1.0); }
    }

    let d = diff_i32_to_f32(pt_i, batch.local_pivot);
    let world_rel = vec2<f32>(
        batch.mat.x * d.x + batch.mat.y * d.y,
        batch.mat.z * d.x + batch.mat.w * d.y,
    ) + batch.residual_world + aref_col * batch.col_step_world + aref_row * batch.row_step_world;

    var ndc = world_rel * cam.inv_half_extent;

    // Screen-space size of the rectangle edges
    let span = diff_i32_to_f32(vec2<i32>(r.z, r.w), vec2<i32>(r.x, r.y));
    let axis_x = vec2<f32>(batch.mat.x, batch.mat.z);
    let axis_y = vec2<f32>(batch.mat.y, batch.mat.w);
    let w_px = length(axis_x) * abs(span.x) / cam.dbu_per_pixel;
    let h_px = length(axis_y) * abs(span.y) / cam.dbu_per_pixel;
    var size_px = vec2<f32>(w_px, h_px);

    // Centered 1px border expansion matches KLayout <width>1</width> frame perimeter pixels!
    if ((draw_info.flags & 1u) != 0u && cam.border_width_px > 0.0) {
        let half_b = 0.5 * cam.border_width_px;
        let ux = normalize(axis_x);
        let uy = normalize(axis_y);
        let world_pad = (ux * expand_sign.x + uy * expand_sign.y) * (half_b * cam.dbu_per_pixel);
        ndc = (world_rel + world_pad) * cam.inv_half_extent;
        size_px = size_px + vec2<f32>(cam.border_width_px, cam.border_width_px);
    }
    // Align WebGPU half-pixel sample centers with integer viewport pixel coordinates (matches KLayout)
    ndc = ndc + vec2<f32>(1.0 / cam.viewport_px.x, 1.0 / cam.viewport_px.y);

    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.local_px = corner_uv * size_px;
    out.size_px = size_px;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    var border = 0.0;
    if ((draw_info.flags & 1u) != 0u && cam.border_width_px > 0.0) {
        let dx = min(in.local_px.x, in.size_px.x - in.local_px.x);
        let dy = min(in.local_px.y, in.size_px.y - in.local_px.y);
        if (min(dx, dy) < cam.border_width_px) {
            border = 1.0;
        }
    }
    // R = fill coverage (1.0), G = crisp border edge (0.0 or 1.0)
    return vec4<f32>(1.0, border, 0.0, 1.0);
}
"#;

/// Vertex-pulled triangulated polygon/path interior mask shader (`RG8Unorm`: `R = 1.0`).
pub const POLY_MASK_WGSL: &str = r#"
struct CameraUniform {
    inv_half_extent: vec2<f32>,
    viewport_px: vec2<f32>,
    dbu_per_pixel: f32,
    border_width_px: f32,
    _pad: vec2<f32>,
};

struct BatchUniform {
    mat: vec4<f32>,
    residual_world: vec2<f32>,
    local_pivot: vec2<i32>,
    col_step_world: vec2<f32>,
    row_step_world: vec2<f32>,
    rects_per_inst: u32,
    aref_vis_cols: u32,
    rect_base: u32,
    flags: u32,
};

@group(0) @binding(0) var<uniform> cam: CameraUniform;
@group(1) @binding(0) var<storage, read> verts: array<vec2<i32>>;
@group(1) @binding(1) var<storage, read> indices: array<u32>;
@group(2) @binding(0) var<uniform> batch: BatchUniform;

fn diff_i32_to_f32(p: vec2<i32>, pivot: vec2<i32>) -> vec2<f32> {
    let p_hi = p >> vec2<u32>(16u, 16u);
    let p_lo = p & vec2<i32>(65535, 65535);
    let q_hi = pivot >> vec2<u32>(16u, 16u);
    let q_lo = pivot & vec2<i32>(65535, 65535);
    return vec2<f32>(p_hi - q_hi) * 65536.0 + vec2<f32>(p_lo - q_lo);
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
    let idx = indices[batch.rect_base + vid];
    let pt_i = verts[idx];
    let d = diff_i32_to_f32(pt_i, batch.local_pivot);
    let world_rel = vec2<f32>(
        batch.mat.x * d.x + batch.mat.y * d.y,
        batch.mat.z * d.x + batch.mat.w * d.y,
    ) + batch.residual_world;
    let ndc = world_rel * cam.inv_half_extent + vec2<f32>(1.0 / cam.viewport_px.x, 1.0 / cam.viewport_px.y);
    return vec4<f32>(ndc, 0.0, 1.0);
}

@fragment
fn fs_main() -> @location(0) vec4<f32> {
    return vec4<f32>(1.0, 0.0, 0.0, 1.0);
}
"#;

/// Screen-space 1px crisp outline quad shader for general polygons and paths (`G = 1.0`).
pub const EDGE_MASK_WGSL: &str = r#"
struct CameraUniform {
    inv_half_extent: vec2<f32>,
    viewport_px: vec2<f32>,
    dbu_per_pixel: f32,
    border_width_px: f32,
    _pad: vec2<f32>,
};

struct BatchUniform {
    mat: vec4<f32>,
    residual_world: vec2<f32>,
    local_pivot: vec2<i32>,
    col_step_world: vec2<f32>,
    row_step_world: vec2<f32>,
    rects_per_inst: u32,
    aref_vis_cols: u32,
    rect_base: u32,
    flags: u32,
};

@group(0) @binding(0) var<uniform> cam: CameraUniform;
@group(1) @binding(0) var<storage, read> edges: array<vec4<i32>>;
@group(2) @binding(0) var<uniform> batch: BatchUniform;

fn diff_i32_to_f32(p: vec2<i32>, pivot: vec2<i32>) -> vec2<f32> {
    let p_hi = p >> vec2<u32>(16u, 16u);
    let p_lo = p & vec2<i32>(65535, 65535);
    let q_hi = pivot >> vec2<u32>(16u, 16u);
    let q_lo = pivot & vec2<i32>(65535, 65535);
    return vec2<f32>(p_hi - q_hi) * 65536.0 + vec2<f32>(p_lo - q_lo);
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, @builtin(instance_index) iid: u32) -> @builtin(position) vec4<f32> {
    let seg = edges[batch.rect_base + iid];
    let d0 = diff_i32_to_f32(vec2<i32>(seg.x, seg.y), batch.local_pivot);
    let d1 = diff_i32_to_f32(vec2<i32>(seg.z, seg.w), batch.local_pivot);
    let w0 = vec2<f32>(batch.mat.x * d0.x + batch.mat.y * d0.y, batch.mat.z * d0.x + batch.mat.w * d0.y) + batch.residual_world;
    let w1 = vec2<f32>(batch.mat.x * d1.x + batch.mat.y * d1.y, batch.mat.z * d1.x + batch.mat.w * d1.y) + batch.residual_world;

    let n0 = w0 * cam.inv_half_extent;
    let n1 = w1 * cam.inv_half_extent;
    let p0 = n0 * 0.5 * cam.viewport_px;
    let p1 = n1 * 0.5 * cam.viewport_px;
    let dir = p1 - p0;
    let len = max(length(dir), 0.0001);
    let perp = vec2<f32>(-dir.y, dir.x) / len * (0.5 * max(cam.border_width_px, 1.0));

    var p_px = p0;
    switch (vid) {
        case 0u: { p_px = p0 - perp; }
        case 1u: { p_px = p1 - perp; }
        case 2u: { p_px = p1 + perp; }
        case 3u: { p_px = p0 - perp; }
        case 4u: { p_px = p1 + perp; }
        default: { p_px = p0 + perp; }
    }
    let ndc = p_px / (0.5 * cam.viewport_px) + vec2<f32>(1.0 / cam.viewport_px.x, 1.0 / cam.viewport_px.y);
    return vec4<f32>(ndc, 0.0, 1.0);
}

@fragment
fn fs_main() -> @location(0) vec4<f32> {
    return vec4<f32>(1.0, 1.0, 0.0, 1.0);
}
"#;

/// HLOD collapsed density proxy quad shader (`RG8Unorm`: `R = density`, `G = 0`).
pub const HLOD_MASK_WGSL: &str = r#"
struct CameraUniform {
    inv_half_extent: vec2<f32>,
    viewport_px: vec2<f32>,
    dbu_per_pixel: f32,
    border_width_px: f32,
    _pad: vec2<f32>,
};

struct HlodQuadGpu {
    // Camera-relative world bounds (min_x, min_y, max_x, max_y) in f32
    bounds_rel: vec4<f32>,
    // Quantized visual coverage density in [0.0, 1.0]
    density: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
};

@group(0) @binding(0) var<uniform> cam: CameraUniform;
@group(1) @binding(0) var<storage, read> quads: array<HlodQuadGpu>;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) density: f32,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, @builtin(instance_index) iid: u32) -> VsOut {
    let q = quads[iid];
    var p = vec2<f32>(q.bounds_rel.x, q.bounds_rel.y);
    switch (vid) {
        case 0u: { p = vec2<f32>(q.bounds_rel.x, q.bounds_rel.y); }
        case 1u: { p = vec2<f32>(q.bounds_rel.z, q.bounds_rel.y); }
        case 2u: { p = vec2<f32>(q.bounds_rel.z, q.bounds_rel.w); }
        case 3u: { p = vec2<f32>(q.bounds_rel.x, q.bounds_rel.y); }
        case 4u: { p = vec2<f32>(q.bounds_rel.z, q.bounds_rel.w); }
        default: { p = vec2<f32>(q.bounds_rel.x, q.bounds_rel.w); }
    }
    var out: VsOut;
    out.pos = vec4<f32>(p * cam.inv_half_extent, 0.0, 1.0);
    // Gamma-lift sparse fill density slightly so sub-pixel metal fill remains visually accurate
    out.density = clamp(pow(q.density, 0.65), 0.12, 1.0);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return vec4<f32>(in.density, 0.0, 0.0, 1.0);
}
"#;

/// WGSL Compute Frustum & Sub-Pixel Culler populating `DrawIndirectArgs` for resident GPU chunks.
pub const CULL_COMPUTE_WGSL: &str = r#"
struct CullUniform {
    // Camera-relative frustum bounds (min_x, min_y, max_x, max_y)
    frustum_rel: vec4<f32>,
    // Number of candidate chunks to test
    chunk_count: u32,
    // Minimum screen extent in world DBU
    min_extent_dbu: f32,
    _pad: vec2<u32>,
};

struct ChunkDesc {
    bounds_rel: vec4<f32>,
    rect_start: u32,
    rect_count: u32,
    max_extent_dbu: f32,
    _pad: u32,
};

struct DrawIndirectArgs {
    vertex_count: u32,
    instance_count: u32,
    first_vertex: u32,
    first_instance: u32,
};

@group(0) @binding(0) var<uniform> cull: CullUniform;
@group(0) @binding(1) var<storage, read> chunks: array<ChunkDesc>;
@group(0) @binding(2) var<storage, read_write> out_args: array<DrawIndirectArgs>;
@group(0) @binding(3) var<storage, read_write> counter: atomic<u32>;

@compute @workgroup_size(64)
fn cs_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let idx = gid.x;
    if (idx >= cull.chunk_count) {
        return;
    }
    let ch = chunks[idx];
    let visible = ch.bounds_rel.z >= cull.frustum_rel.x
        && ch.bounds_rel.x <= cull.frustum_rel.z
        && ch.bounds_rel.w >= cull.frustum_rel.y
        && ch.bounds_rel.y <= cull.frustum_rel.w
        && ch.max_extent_dbu >= cull.min_extent_dbu;
    if (visible) {
        let slot = atomicAdd(&counter, 1u);
        out_args[slot] = DrawIndirectArgs(6u, ch.rect_count, 0u, ch.rect_start);
    }
}
"#;

/// Fullscreen per-layer mask compositor applying live fill/frame colors, 32x32 screen-space stipple
/// bitmasks, and opacity in `< 0.5 ms` without touching geometry!
pub const COMPOSITE_WGSL: &str = r#"
struct LayerCompositeUniform {
    fill_color: vec4<f32>,
    frame_color: vec4<f32>,
    // x = stipple_id, y = draw_stipple (0/1), z = draw_border (0/1), w = shift_px_x
    params: vec4<u32>,
    // x = shift_px_x (f32), y = shift_px_y (f32), z = opacity, w = viewport_width
    extras: vec4<f32>,
};

@group(0) @binding(0) var mask_tex: texture_2d<f32>;
@group(0) @binding(1) var<storage, read> stipple_words: array<u32>;
@group(0) @binding(2) var<uniform> layer: LayerCompositeUniform;

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
    var pos = vec2<f32>(-1.0, -1.0);
    switch (vid) {
        case 0u: { pos = vec2<f32>(-1.0, -1.0); }
        case 1u: { pos = vec2<f32>(3.0, -1.0); }
        default: { pos = vec2<f32>(-1.0, 3.0); }
    }
    return vec4<f32>(pos, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) frag_coord: vec4<f32>) -> @location(0) vec4<f32> {
    let dims = textureDimensions(mask_tex);
    let px = vec2<i32>(i32(frag_coord.x - layer.extras.x), i32(frag_coord.y - layer.extras.y));
    if (px.x < 0 || px.y < 0 || px.x >= i32(dims.x) || px.y >= i32(dims.y)) {
        discard;
    }
    let m = textureLoad(mask_tex, px, 0);
    let fill_cov = m.r;
    let border_cov = m.g;
    if (fill_cov <= 0.001 && border_cov <= 0.001) {
        discard;
    }

    // Crisp solid border takes priority over stippled fill (matches KLayout frame semantics!)
    if (layer.params.z != 0u && border_cov > 0.5) {
        return vec4<f32>(layer.frame_color.rgb, 1.0);
    }

    if (fill_cov <= 0.001) {
        discard;
    }

    // Native physical-pixel 32x32 bitmask stipple evaluation
    if (layer.params.y != 0u) {
        let sx = u32(frag_coord.x) & 31u;
        let sy = u32(frag_coord.y) & 31u;
        let word = stipple_words[layer.params.x * 32u + sy];
        let bit = (word >> sx) & 1u;
        // Keep HLOD sub-pixel density clouds smoothly visible even with sparse stipples
        if (bit == 0u) {
            if (fill_cov < 0.995) {
                return vec4<f32>(layer.fill_color.rgb, fill_cov * layer.extras.z * 0.45);
            }
            discard;
        }
    }

    return vec4<f32>(layer.fill_color.rgb, fill_cov * layer.extras.z);
}
"#;

/// Real-time GPU Visual XOR Diff compositor (`A \ B` Copper, `B \ A` Mint, `A ∩ B` neutral slate).
pub const XOR_DIFF_WGSL: &str = r#"
struct XorUniform {
    color_a_only: vec4<f32>,
    color_b_only: vec4<f32>,
    color_both: vec4<f32>,
};

@group(0) @binding(0) var mask_a: texture_2d<f32>;
@group(0) @binding(1) var mask_b: texture_2d<f32>;
@group(0) @binding(2) var<uniform> xor_u: XorUniform;

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
    var pos = vec2<f32>(-1.0, -1.0);
    switch (vid) {
        case 0u: { pos = vec2<f32>(-1.0, -1.0); }
        case 1u: { pos = vec2<f32>(3.0, -1.0); }
        default: { pos = vec2<f32>(-1.0, 3.0); }
    }
    return vec4<f32>(pos, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) frag_coord: vec4<f32>) -> @location(0) vec4<f32> {
    let px = vec2<i32>(i32(frag_coord.x), i32(frag_coord.y));
    let ta = textureLoad(mask_a, px, 0).rgb;
    let tb = textureLoad(mask_b, px, 0).rgb;
    let a = max(ta.r, max(ta.g, ta.b)) > 0.04;
    let b = max(tb.r, max(tb.g, tb.b)) > 0.04;
    if (a && !b) {
        return xor_u.color_a_only;
    }
    if (!a && b) {
        return xor_u.color_b_only;
    }
    if (a && b) {
        let d = abs(ta - tb);
        if (max(d.r, max(d.g, d.b)) > 0.04) {
            let lum_a = dot(ta, vec3<f32>(0.299, 0.587, 0.114));
            let lum_b = dot(tb, vec3<f32>(0.299, 0.587, 0.114));
            if (lum_b >= lum_a) {
                return xor_u.color_b_only;
            }
            return xor_u.color_a_only;
        }
        return xor_u.color_both;
    }
    discard;
    return vec4<f32>(0.0);
}
"#;

/// 2x2 mipmap downsample shader for `RG8Unorm` per-layer die overview masks (`R = fill`, `G = border`).
/// Preserves thin isolated routing tracks via mild max-pooling blend while keeping area density faithful.
pub const MIP_DOWNSAMPLE_WGSL: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
    var pos = vec2<f32>(-1.0, -1.0);
    switch (vid) {
        case 0u: { pos = vec2<f32>(-1.0, -1.0); }
        case 1u: { pos = vec2<f32>(3.0, -1.0); }
        default: { pos = vec2<f32>(-1.0, 3.0); }
    }
    return vec4<f32>(pos, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) frag_coord: vec4<f32>) -> @location(0) vec4<f32> {
    let dims = vec2<i32>(textureDimensions(src_tex));
    let base = vec2<i32>(i32(frag_coord.x) * 2, i32(frag_coord.y) * 2);
    let max_c = max(dims - vec2<i32>(1, 1), vec2<i32>(0, 0));
    let p00 = clamp(base, vec2<i32>(0, 0), max_c);
    let p10 = clamp(base + vec2<i32>(1, 0), vec2<i32>(0, 0), max_c);
    let p01 = clamp(base + vec2<i32>(0, 1), vec2<i32>(0, 0), max_c);
    let p11 = clamp(base + vec2<i32>(1, 1), vec2<i32>(0, 0), max_c);

    let s00 = textureLoad(src_tex, p00, 0).rg;
    let s10 = textureLoad(src_tex, p10, 0).rg;
    let s01 = textureLoad(src_tex, p01, 0).rg;
    let s11 = textureLoad(src_tex, p11, 0).rg;

    let avg = 0.25 * (s00 + s10 + s01 + s11);
    let max_r = max(max(s00.r, s10.r), max(s01.r, s11.r));
    // Gentle thin-wire preservation without inflating dense multi-layer stacks into pastel haze
    let out_r = mix(avg.r, max_r, 0.12);
    let out_g = avg.g * 0.72;
    return vec4<f32>(out_r, out_g, 0.0, 1.0);
}
"#;

/// Fullscreen trilinear-filtered per-layer overview mask compositor.
/// Maps screen pixels to exact die overview UVs with live colors, stipples, opacity, and smooth borders.
pub const OVERVIEW_COMPOSITE_WGSL: &str = r#"
struct OverviewCompositeUniform {
    fill_color: vec4<f32>,
    frame_color: vec4<f32>,
    // x = stipple_id, y = draw_stipple (0/1), z = draw_border (0/1), w = unused
    params: vec4<u32>,
    // x = u0, y = v0, z = scale_u, w = scale_v (exact f64-precomputed linear frag_coord -> UV)
    uv_xform: vec4<f32>,
    // x = opacity, y = mip_lod, z = unused, w = unused
    extras: vec4<f32>,
};

@group(0) @binding(0) var mask_tex: texture_2d<f32>;
@group(0) @binding(1) var mask_sampler: sampler;
@group(0) @binding(2) var<storage, read> stipple_words: array<u32>;
@group(0) @binding(3) var<uniform> layer: OverviewCompositeUniform;

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
    var pos = vec2<f32>(-1.0, -1.0);
    switch (vid) {
        case 0u: { pos = vec2<f32>(-1.0, -1.0); }
        case 1u: { pos = vec2<f32>(3.0, -1.0); }
        default: { pos = vec2<f32>(-1.0, 3.0); }
    }
    return vec4<f32>(pos, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) frag_coord: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = layer.uv_xform.xy + frag_coord.xy * layer.uv_xform.zw;
    if (uv.x < 0.0 || uv.y < 0.0 || uv.x > 1.0 || uv.y > 1.0) {
        discard;
        return vec4<f32>(0.0);
    }

    let m = textureSampleLevel(mask_tex, mask_sampler, uv, layer.extras.y);
    let fill_cov = m.r;
    let border_cov = m.g;
    if (fill_cov <= 0.004 && border_cov <= 0.004) {
        discard;
        return vec4<f32>(0.0);
    }

    let draw_border = layer.params.z != 0u;
    if (draw_border && layer.extras.y <= 0.25 && border_cov > 0.5) {
        return vec4<f32>(layer.frame_color.rgb, 1.0);
    }

    var fill_alpha = 0.0;
    if (fill_cov > 0.004) {
        if (layer.params.y != 0u) {
            let sx = u32(frag_coord.x) & 31u;
            let sy = u32(frag_coord.y) & 31u;
            let word = stipple_words[layer.params.x * 32u + sy];
            let bit = (word >> sx) & 1u;
            if (bit != 0u) {
                fill_alpha = fill_cov * layer.extras.x;
            } else if (fill_cov < 0.995) {
                fill_alpha = fill_cov * layer.extras.x * 0.22;
            }
        } else {
            fill_alpha = fill_cov * layer.extras.x;
        }
    }

    if (draw_border && border_cov > 0.04) {
        let border_fade = clamp(1.0 - layer.extras.y * 0.38, 0.20, 1.0);
        let b_alpha = clamp(border_cov * border_fade * layer.extras.x, 0.0, 0.85);
        let out_alpha = b_alpha + fill_alpha * (1.0 - b_alpha);
        if (out_alpha <= 0.004) {
            discard;
            return vec4<f32>(0.0);
        }
        let out_rgb = (layer.frame_color.rgb * b_alpha + layer.fill_color.rgb * fill_alpha * (1.0 - b_alpha)) / out_alpha;
        return vec4<f32>(out_rgb, out_alpha);
    }

    if (fill_alpha <= 0.004) {
        discard;
        return vec4<f32>(0.0);
    }
    return vec4<f32>(layer.fill_color.rgb, fill_alpha);
}
"#;
