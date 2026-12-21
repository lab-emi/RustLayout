// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Unified `rustlayout` CLI binary.

#![deny(unsafe_code)]

mod edit_cmd;
mod em_cmd;
mod sdl_cmd;

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand, ValueEnum};
use rusteda_compute::device::{
    DEVICE_ENV_VAR, DeviceChoice, DeviceDecision, PrecisionClass, TaskKind, WorkloadProfile,
    select_device,
};
use rustlayout_app::{
    FocusPayload, LaunchConfig, PexRunConfig, SpicePortPolicy, layout_hint_rect, pex_spice_subckt,
    read_focus_payload, resolve_focus, run_layout_pex, run_viewer,
};
use rustlayout_core::{
    CameraState, LayerKey, LayoutError, LayoutOverlay, OverlayLimits, RectI64, ResourceLimits,
};
use rustlayout_db::{
    BuildTimings, CellDb, ExactXorReport, LayoutDb, PickHit, QueryBudget, QueryConfig, QueryStats,
    XorConfig, XorError, XorLimits, exact_xor, pick_box, query_viewport,
};
use rustlayout_edit::{open_layout_db, open_parsed_layout};
use rustlayout_gds::ParseTimings;
use rustlayout_render::{
    GpuContext, LayoutRenderer, OverlayStats, RenderOptions, RenderStats,
    render_to_png_with_overlay_cpu, render_to_rgba_cpu, render_xor_diff_to_rgba_cpu,
    write_rgba_png,
};
use rustlayout_style::{LayerStyleTable, PdkPreset, Rgba8};
use rustrcx_formats::spice::{ExtractionMode, write_spice_subckt};
use rustrcx_profile::Corner;
use rustrcx_solver::{ReduceMode, SolverEngine};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum DeviceArg {
    /// Pure-Rust CPU execution (default across the RustEDA suite).
    Cpu,
    /// Require GPU acceleration (wgpu Metal/Vulkan).
    Gpu,
    /// Task- and hardware-aware CPU/GPU selection.
    Auto,
    /// Require Apple Silicon Metal GPU execution.
    Metal,
    /// Require NVIDIA CUDA GPU execution.
    Cuda,
}

impl From<DeviceArg> for DeviceChoice {
    fn from(value: DeviceArg) -> Self {
        match value {
            DeviceArg::Cpu => Self::Cpu,
            DeviceArg::Gpu => Self::Gpu,
            DeviceArg::Auto => Self::Auto,
            DeviceArg::Metal => Self::Metal,
            DeviceArg::Cuda => Self::Cuda,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PresetArg {
    Auto,
    #[value(alias = "sky130A", alias = "sky130")]
    Sky130a,
    #[value(alias = "sg13g2", alias = "ihp_sg13g2")]
    IhpSg13g2,
    #[value(alias = "gf180mcuD", alias = "gf180mcud", alias = "gf180")]
    Gf180mcuD,
    Canonical,
}

impl From<PresetArg> for PdkPreset {
    fn from(v: PresetArg) -> Self {
        match v {
            PresetArg::Auto => Self::Auto,
            PresetArg::Sky130a => Self::Sky130A,
            PresetArg::IhpSg13g2 => Self::IhpSg13g2,
            PresetArg::Gf180mcuD => Self::Gf180McuD,
            PresetArg::Canonical => Self::Canonical,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "rustlayout",
    version,
    about = "Pure-Rust, GPU-accelerated GB-scale GDSII/OASIS IC layout viewer & toolkit",
    after_help = "\
Examples:
  rustlayout info chip.gds --format json
  rustlayout render chip.gds --out chip.png --preset ihp-sg13g2 --device auto
  rustlayout diff golden.gds tapeout.gds --fail-on-diff
  rustlayout diff golden.gds tapeout.gds --exact-dbu --out diff.png --device gpu
  rustlayout bench chip.gds --frames 120 --device gpu
  rustlayout pex chip.gds --pdk ihp-sg13g2 --out-spef chip.spef
  rustlayout pex amp.gds --out-spice amp.spice --require-ports
  rustlayout focus amp.gds --message layout_focus.json --format json
  rustlayout view amp.gds --watch-focus layout_focus.json
  rustlayout new sar_cmp.rlayout --top sar_cmp --pdk ihp-sg13g2 --format json
  rustlayout edit sar_cmp.rlayout --ops layout_ops.json --base-rev sha256:... --format json
  rustlayout export-gds sar_cmp.rlayout --out sar_cmp.gds --format json"
)]
struct Cli {
    /// Compute accelerator (`auto` default, `cpu`, `gpu`, `metal`, `cuda`).
    #[arg(
        long,
        global = true,
        value_enum,
        default_value_t = DeviceArg::Auto,
        env = DEVICE_ENV_VAR
    )]
    device: DeviceArg,
    /// CPU worker threads (`0` = all logical cores).
    #[arg(long, global = true, default_value_t = 0)]
    threads: usize,
    /// Output format (`text` or `json`).
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
    /// Suppress non-essential human-readable output.
    #[arg(short = 'q', long, global = true)]
    quiet: bool,
    /// Emit verbose device-selection and timing diagnostics to stderr.
    #[arg(short = 'v', long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Command,
}

/// `rustlayout sdl` actions.
#[derive(Debug, Subcommand)]
enum SdlAction {
    /// Sync a layout with its schematic / netlist: a non-destructive 3-way ECO against the
    /// sync ledger (`<stem>.sdl.json`), or Generate All From Source on a layout without bound
    /// devices. Plans by default (`--dry-run`); `--apply` writes the layout and ledger only when
    /// the ECO introduces no silent open and no short (exit 1 otherwise).
    Sync {
        /// Target `.rlayout` document.
        file: PathBuf,
        /// Source `.rschem` (v1 / v2) or SPICE / CDL file(s) (repeatable).
        #[arg(long, required = true)]
        from: Vec<PathBuf>,
        /// Source subcircuit (default: the layout cell when defined, else the last one).
        #[arg(long)]
        top: Option<String>,
        /// Layout cell (default: the top cell).
        #[arg(long)]
        cell: Option<String>,
        /// Locked `abstract.json` contract: outline + pin slots, green / amber pin markers.
        #[arg(long)]
        contract: Option<PathBuf>,
        /// Sync ledger path (default: `<stem>.sdl.json` next to the layout).
        #[arg(long)]
        ledger: Option<PathBuf>,
        /// Placement region `x0,y0,x1,y1` (DBU) for a first full generation.
        #[arg(long, allow_hyphen_values = true)]
        region: Option<String>,
        /// Plan only (default).
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        /// Write the layout and the ledger.
        #[arg(long)]
        apply: bool,
        /// Optimistic lock: required current layout revision.
        #[arg(long)]
        base_rev: Option<String>,
        /// Write the reviewable `rustlayout.edit.v1` batch here.
        #[arg(long)]
        out_ops: Option<PathBuf>,
        /// Route every open net (new devices, detached route ends) with the grid router.
        #[arg(long)]
        route: bool,
        /// Write contract pin markers as a `rustlayout.overlay.v1` overlay here.
        #[arg(long)]
        out_overlay: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Inspect GDSII/.rlay metadata, cell hierarchy, layer counts, bounding box, and timings.
    Info {
        /// Path to the input `.gds`, `.rlay`, or editable `.rlayout` file.
        file: PathBuf,
        /// Optional top cell name override.
        #[arg(long)]
        top: Option<String>,
        /// Emit structured `rusteda.v1` JSON output.
        #[arg(long)]
        json: bool,
        /// Use strict hostile-input resource limits.
        #[arg(long)]
        strict_limits: bool,
    },
    /// Spatial viewport or box query against a `.gds` or `.rlay` layout.
    Query {
        /// Path to `.gds`, `.rlay`, or `.rlayout`.
        file: PathBuf,
        /// Query bbox in DBU as `x0,y0,x1,y1` (defaults to top cell bbox).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Optional comma-separated layer filter (e.g., `68/20,69/20`).
        #[arg(long)]
        layers: Option<String>,
        /// Optional top cell override.
        #[arg(long)]
        top: Option<String>,
        /// Screen width in pixels for HLOD traversal benchmark mode.
        #[arg(long, default_value_t = 3024)]
        width: u32,
        /// Screen height in pixels for HLOD traversal benchmark mode.
        #[arg(long, default_value_t = 1964)]
        height: u32,
        /// HLOD threshold `tau_lod` in pixels (`0.0` = exact shape pick mode).
        #[arg(long, default_value_t = 0.0)]
        lod_px: f64,
        /// Maximum picked shape records to return in exact pick mode.
        #[arg(long, default_value_t = 64)]
        max_hits: usize,
        /// Emit structured `rusteda.v1` JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Build or open zero-copy `.rlay` memory-mapped spatial caches.
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    /// Headless render of a `.gds` or `.rlay` layout to PNG (CPU Rayon or GPU wgpu).
    Render {
        /// Path to `.gds`, `.rlay`, or `.rlayout`.
        file: PathBuf,
        /// Output PNG path.
        #[arg(long)]
        out: PathBuf,
        /// Apply a `rustlayout.overlay.v1` JSON file (repeatable).
        #[arg(long, value_name = "PATH")]
        overlay: Vec<PathBuf>,
        /// Optional KLayout `.lyp` layer properties file.
        #[arg(long)]
        lyp: Option<PathBuf>,
        /// Built-in PDK preset (ignored when `--lyp` is given).
        #[arg(long, value_enum, ignore_case = true, default_value_t = PresetArg::Auto)]
        preset: PresetArg,
        /// Optional top cell override.
        #[arg(long)]
        top: Option<String>,
        /// Optional viewport DBU bbox `x0,y0,x1,y1` (defaults to top cell bbox + margin).
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Fractional margin around top bbox when `--bbox` is omitted.
        #[arg(long, default_value_t = 0.02)]
        margin: f64,
        /// Output image width in pixels.
        #[arg(long, default_value_t = 1920)]
        width: u32,
        /// Output image height in pixels (defaults to aspect-matched height from --width, clamped to 64..=8192).
        #[arg(long)]
        height: Option<u32>,
        /// HLOD threshold `tau_lod` in pixels (`0.0` = exact geometry, `2.0` = fast macro render).
        #[arg(long, default_value_t = 0.0)]
        lod_px: f64,
        /// Optional comma-separated visible layer subset (hides all other layers).
        #[arg(long)]
        layers: Option<String>,
        /// Force solid fills (`I0`, opacity 1.0) for exact geometric coverage parity checks.
        #[arg(long)]
        solid: bool,
        /// Disable 1px analytical borders.
        #[arg(long)]
        no_borders: bool,
        /// Maximum VRAM chunk pool budget in MiB.
        #[arg(long, default_value_t = 1024)]
        max_vram_mib: u64,
        /// Emit structured `rusteda.v1` JSON receipt.
        #[arg(long)]
        json: bool,
    },
    /// Compare layout coverage with an exact DBU check, a visual XOR PNG, or both.
    Diff {
        /// Reference layout A (`.gds` or `.rlay`).
        a: PathBuf,
        /// Target layout B (`.gds` or `.rlay`).
        b: PathBuf,
        /// Output diff PNG path (required unless --exact-dbu or --fail-on-diff is given).
        #[arg(long, required_unless_present_any = ["exact_dbu", "fail_on_diff"])]
        out: Option<PathBuf>,
        /// Compare the full mask geometry in integer DBU. All top cells contribute by default.
        #[arg(long)]
        exact_dbu: bool,
        /// Run the exact check and exit with status 1 if it finds differences.
        #[arg(long)]
        fail_on_diff: bool,
        /// Comma-separated layer/datatype filter (e.g. `68/20,69/20`).
        #[arg(long)]
        layers: Option<String>,
        /// Compare and render this cell from layout A.
        #[arg(long)]
        top_a: Option<String>,
        /// Compare and render this cell from layout B.
        #[arg(long)]
        top_b: Option<String>,
        /// Optional KLayout `.lyp` file.
        #[arg(long)]
        lyp: Option<PathBuf>,
        /// Optional shared PNG viewport bbox `x0,y0,x1,y1`.
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Output width in pixels.
        #[arg(long, default_value_t = 1920)]
        width: u32,
        /// Output height in pixels.
        #[arg(long, default_value_t = 1080)]
        height: u32,
        /// Emit structured `rusteda.v1` JSON receipt.
        #[arg(long)]
        json: bool,
    },
    /// Run a simulated multi-frame GPU camera flythrough & layer-toggle benchmark (Phase 4/6 gate).
    Bench {
        /// Input `.gds`, `.gds.gz`, `.oas`, or `.rlay` layout.
        file: PathBuf,
        /// Optional second layout for real-time GPU Visual XOR Diff FPS benchmarking.
        #[arg(long)]
        diff: Option<PathBuf>,
        /// Optional `.lyp` layer properties file.
        #[arg(long)]
        lyp: Option<PathBuf>,
        /// Number of flythrough frames (pan + full-chip-to-100nm continuous zoom).
        #[arg(long, default_value_t = 600)]
        frames: u32,
        /// Number of rapid layer-toggle frames to measure composite-only latency.
        #[arg(long, default_value_t = 40)]
        toggle_frames: u32,
        /// Simulated viewport width in physical pixels (Retina default 3024).
        #[arg(long, default_value_t = 3024)]
        width: u32,
        /// Simulated viewport height in physical pixels (Retina default 1964).
        #[arg(long, default_value_t = 1964)]
        height: u32,
        /// Hard GPU VRAM pool cap in MiB.
        #[arg(long, default_value_t = 512)]
        max_vram_mib: u64,
        /// HLOD threshold in pixels during motion.
        #[arg(long, default_value_t = 2.0)]
        lod_px: f64,
        /// Emit structured `rusteda.v1` JSON receipt.
        #[arg(long)]
        json: bool,
    },
    /// Compute binary foreground pixel IoU between two same-sized PNG renders (KLayout visual parity).
    PngIou {
        /// First PNG (e.g., RustLayout render).
        a: PathBuf,
        /// Second PNG (e.g., KLayout reference render).
        b: PathBuf,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Extract RC parasitics & devices directly from a `.gds`, `.gds.gz`, `.oas`, or `.rlay` layout via `RustRCX`.
    Pex {
        /// Path to the input `.gds`, `.gds.gz`, `.oas`, or `.rlay` layout.
        file: PathBuf,
        /// Optional top cell name override.
        #[arg(long)]
        top: Option<String>,
        /// Target PDK (`auto`, `sky130A`, `ihp-sg13g2`, `gf180mcuD`).
        #[arg(long, default_value = "auto")]
        pdk: String,
        /// Process corner (`min`, `nom`, `max`).
        #[arg(long, default_value = "nom")]
        corner: String,
        /// Extraction solver engine (`2.5d`, `3d-fd`, `3d-bem`, `hybrid`).
        #[arg(long, default_value = "2.5d")]
        engine: String,
        /// Extraction mode (`c`, `cc`, `r`, `rc`, `rcc`).
        #[arg(long, default_value = "rcc")]
        mode: String,
        /// Optional RC reduction (`none`, `floating`, `ticer`).
        #[arg(long, default_value = "none")]
        reduce: String,
        /// TICER time-constant threshold in ps.
        #[arg(long, default_value_t = 1.0)]
        ticer_tau_ps: f64,
        /// Optional clipping bbox in DBU `x0,y0,x1,y1`.
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Substrate net name for SPICE output.
        #[arg(long, default_value = "gnd")]
        substrate: String,
        /// Optional output SPICE netlist path.
        #[arg(long)]
        out_spice: Option<PathBuf>,
        /// Refuse the `RustRCX` portless fallback for `--out-spice` (a layout without labeled
        /// external ports otherwise exports every extracted net as a `.SUBCKT` port, with a
        /// warning on stderr).
        #[arg(long)]
        require_ports: bool,
        /// Exact `.SUBCKT` port order for `--out-spice` (comma-separated labeled ports; strict).
        #[arg(long, value_delimiter = ',', value_name = "NET,...")]
        ports: Option<Vec<String>>,
        /// Optional output IEEE 1481 SPEF path.
        #[arg(long)]
        out_spef: Option<PathBuf>,
        /// Optional output `rustrcx.overlay.v1` JSON path.
        #[arg(long)]
        out_overlay: Option<PathBuf>,
        /// Emit structured JSON summary to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Resolve a cross-probe focus file (`rusteda.focus.v1` or legacy `rustlayout.focus.v1`)
    /// against a layout headlessly: matched cells / labels, exact DBU highlight boxes, and the
    /// targets that are not in the layout.
    Focus {
        /// Path to the input `.gds`, `.gds.gz`, `.oas`, or `.rlay` layout.
        file: PathBuf,
        /// Focus message JSON file.
        #[arg(long)]
        message: PathBuf,
        /// Optional top cell name override.
        #[arg(long)]
        top: Option<String>,
        /// Exit with status 1 when any semantic target is not found.
        #[arg(long)]
        fail_on_missing: bool,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Create a new empty editable `.rlayout` document (`rustlayout.design.v1`).
    New {
        /// Output `.rlayout` path.
        file: PathBuf,
        /// Top cell name.
        #[arg(long)]
        top: String,
        /// Optional PDK identifier recorded in the document.
        #[arg(long)]
        pdk: Option<String>,
        /// Database units per micrometer.
        #[arg(long, default_value_t = rustlayout_edit::DEFAULT_DBU_PER_UM)]
        dbu_per_um: u32,
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
    /// Apply a `rustlayout.edit.v1` op batch atomically (all-or-nothing) to a `.rlayout`.
    /// Exits 2 and leaves the file byte-identical on a stale `base_rev` or any failing op.
    Edit {
        /// Target `.rlayout` document.
        file: PathBuf,
        /// `rustlayout.edit.v1` batch JSON (or a bare op array); `-` reads stdin.
        #[arg(long)]
        ops: PathBuf,
        /// Optimistic lock: required current document revision (`sha256:<hex>`).
        #[arg(long)]
        base_rev: Option<String>,
        /// Validate and report without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// RustLayout <-> RustEMS bridge (`rustems` runs as a subprocess): `em export-ports`,
    /// `em solve`, `em overlay`, `em export-coupled-gds`, `em export-jacobian`.
    Em {
        #[command(subcommand)]
        action: em_cmd::EmAction,
    },
    /// Schematic-driven layout: `sdl sync` (Generate All From Source / non-destructive ECO).
    Sdl {
        #[command(subcommand)]
        action: SdlAction,
    },
    /// Run signoff checks on a `.rlayout` through the real RustDRC / RustLVS / RustRCX binaries
    /// (subprocesses). Exit 0 pass, 1 fail, 2 error.
    Check {
        /// Source `.rlayout` document.
        file: PathBuf,
        /// PDK override (default: the document PDK).
        #[arg(long)]
        pdk: Option<String>,
        /// Run DRC (main suite).
        #[arg(long)]
        drc: bool,
        /// Run LVS against `--schematic` (layout-bound flat netlist).
        #[arg(long)]
        lvs: bool,
        /// Schematic `.rschem` or SPICE / CDL file(s) for LVS (repeatable).
        #[arg(long)]
        schematic: Vec<PathBuf>,
        /// Schematic subcircuit (default: the layout top cell when defined).
        #[arg(long)]
        schematic_top: Option<String>,
        /// Run parasitic extraction.
        #[arg(long)]
        pex: bool,
        /// Strict PEX port list (comma-separated; default: the top-cell pin names).
        #[arg(long, value_delimiter = ',')]
        expected_ports: Option<Vec<String>>,
        /// Extracted SPICE output path.
        #[arg(long)]
        out_spice: Option<PathBuf>,
        /// SPEF output path.
        #[arg(long)]
        out_spef: Option<PathBuf>,
        /// Artifact directory (default: `<stem>.check/` next to the layout).
        #[arg(long)]
        work_dir: Option<PathBuf>,
    },
    /// Export the Tier 2 macro abstract against a locked `rusteda.macro-abstract.v1` contract:
    /// `conforming` (interface_rev unchanged, exit 0) or `deviation` with a diff (exit 1).
    AbstractExport {
        /// Source `.rlayout` document.
        file: PathBuf,
        /// Locked contract `abstract.json`.
        #[arg(long)]
        contract: PathBuf,
        /// Write the CLASS BLOCK LEF here.
        #[arg(long)]
        out_lef: Option<PathBuf>,
        /// Write the GDSII here.
        #[arg(long)]
        out_gds: Option<PathBuf>,
        /// Write the updated `abstract.json` here.
        #[arg(long)]
        out_abstract: Option<PathBuf>,
    },
    /// Case B back-annotation: layout finger splits / dummies -> reviewable `rustschem.edit.v2`
    /// (and `rustschem.edit.v1`) batches. Nothing is written to the sheet.
    Backannotate {
        /// Source `.rlayout` document.
        file: PathBuf,
        /// Target `.rschem` sheet.
        #[arg(long)]
        to_schem: PathBuf,
        /// Layout cell (default: the top cell).
        #[arg(long)]
        cell: Option<String>,
        /// Sheet revision to lock the batches to.
        #[arg(long)]
        base_rev: Option<String>,
        /// Write the `rustschem.edit.v2` batch here.
        #[arg(long)]
        out_ops: Option<PathBuf>,
        /// Write the `rustschem.edit.v1` batch here.
        #[arg(long)]
        out_ops_v1: Option<PathBuf>,
    },
    /// Export a `.rlayout` document to a byte-deterministic GDSII stream.
    ExportGds {
        /// Source `.rlayout` document.
        file: PathBuf,
        /// Output `.gds` path (written atomically).
        #[arg(long)]
        out: PathBuf,
    },
    /// Launch the interactive GPU-accelerated Signal Forge v2 desktop layout workbench.
    View {
        /// Optional primary `.gds`, `.gds.gz`, `.oas`, `.rlay`, or editable `.rlayout` file to open
        /// immediately (`.rlayout` opens with the interactive editing tools enabled).
        file: Option<PathBuf>,
        /// Apply a `rustlayout.overlay.v1` JSON file (repeatable).
        #[arg(long, value_name = "PATH")]
        overlay: Vec<PathBuf>,
        /// Optional KLayout `.lyp` layer properties file.
        #[arg(long)]
        lyp: Option<PathBuf>,
        /// Built-in PDK style preset (used when `--lyp` is omitted).
        #[arg(long, value_enum, ignore_case = true, default_value_t = PresetArg::Auto)]
        preset: PresetArg,
        /// Optional top cell name override.
        #[arg(long)]
        top: Option<String>,
        /// Optional secondary layout for real-time GPU Visual XOR Diff (`A \ B` Copper, `B \ A` Mint).
        #[arg(long)]
        diff: Option<PathBuf>,
        /// Cross-probe focus file shared with RustSchem / RustROAD / RustSTA: accepts semantic
        /// `rusteda.focus.v1` messages (instance / net targets resolved against the layout; a
        /// `hint` is used as DBU only for `layout:<top>`) and legacy `rustlayout.focus.v1` DBU
        /// payloads. `Focus Schematic` publishes the selection to the same file (own echo ignored).
        #[arg(long)]
        watch_focus: Option<PathBuf>,
        /// Hard GPU VRAM chunk pool ceiling in MiB.
        #[arg(long, default_value_t = 1024)]
        max_vram_mib: u64,
        /// HLOD threshold in physical pixels during interactive pan/zoom.
        #[arg(long, default_value_t = 2.0)]
        lod_px: f64,
    },
}

#[derive(Debug, Subcommand)]
enum CacheAction {
    /// Parse a `.gds`, build the Hilbert 4-wide BVH + HLOD index, and write a `.rlay` file.
    Build {
        /// Input `.gds` path.
        input: PathBuf,
        /// Output `.rlay` cache path.
        #[arg(long)]
        out: PathBuf,
        /// Emit JSON receipt.
        #[arg(long)]
        json: bool,
    },
    /// Benchmark opening an existing `.rlay` cache via zero-copy `mmap` and running a viewport query.
    Open {
        /// Input `.rlay` cache path.
        input: PathBuf,
        /// HLOD traversal threshold in pixels for smoke query.
        #[arg(long, default_value_t = 2.0)]
        lod_px: f64,
        /// Emit JSON receipt.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Serialize)]
struct LayerSummary {
    layer: u16,
    datatype: u16,
    total_shapes: u64,
    rects: u64,
    polygons: u64,
    paths: u64,
    texts: u64,
    nodes: u64,
}

#[derive(Debug, Serialize)]
struct InfoReport {
    schema: &'static str,
    file: String,
    lib_name: String,
    file_bytes: u64,
    dbu_um: f64,
    cell_count: usize,
    top_cells: Vec<String>,
    primary_top_cell: Option<String>,
    top_bbox_dbu: Option<[i64; 4]>,
    sref_count: u64,
    aref_count: u64,
    layers: BTreeMap<String, LayerSummary>,
    estimated_memory_bytes: u64,
    timings: ParseTimings,
}

#[derive(Debug, Serialize)]
struct QueryReport {
    schema: &'static str,
    file: String,
    top_cell: String,
    bbox_dbu: [i64; 4],
    lod_px: f64,
    load_timings: BuildTimings,
    query_ms: f64,
    traversal_stats: QueryStats,
    hits: Vec<PickHit>,
}

#[derive(Debug, Serialize)]
struct CacheBuildReport {
    schema: &'static str,
    input: String,
    output: String,
    input_bytes: u64,
    cache_bytes: u64,
    cell_count: usize,
    total_rects: usize,
    total_bvh_nodes: usize,
    build_timings: BuildTimings,
    write_ms: f64,
}

#[derive(Debug, Serialize)]
struct CacheOpenReport {
    schema: &'static str,
    input: String,
    open_ms: f64,
    cell_count: usize,
    total_rects: usize,
    total_bvh_nodes: usize,
    full_die_query_ms: f64,
    full_die_stats: QueryStats,
}

#[derive(Debug, Serialize)]
struct RenderReport {
    schema: &'static str,
    file: String,
    out: String,
    device_requested: String,
    device_selected: String,
    adapter: String,
    backend: String,
    width: u32,
    height: u32,
    bbox_dbu: [i64; 4],
    load_ms: f64,
    render_stats: RenderStats,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    overlay: Option<OverlayStats>,
    total_ms: f64,
}

#[derive(Debug, Serialize)]
struct DiffReport {
    schema: &'static str,
    a: String,
    b: String,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    visual: Option<VisualDiffReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exact_dbu: Option<ExactDiffOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exact_elapsed_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    render_error: Option<String>,
}

#[derive(Debug, Serialize)]
struct VisualDiffReport {
    out: String,
    device_requested: String,
    device_selected: String,
    width: u32,
    height: u32,
    diff_pixels: u64,
    total_pixels: u64,
    diff_percent: f64,
    render_stats: RenderStats,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ExactDiffOutcome {
    Verified {
        #[serde(flatten)]
        report: ExactXorReport,
    },
    Unverified {
        message: String,
        error: XorError,
    },
}

#[derive(Debug, Clone, Serialize)]
struct FrameSample {
    frame: u32,
    dbu_per_pixel: f64,
    cull_ms: f64,
    upload_ms: f64,
    raster_ms: f64,
    composite_ms: f64,
    total_ms: f64,
    draw_calls: u32,
    rects_drawn: u64,
    lod_quads_drawn: u64,
    upload_bytes: u64,
    deferred_chunks: u32,
}

#[derive(Debug, Serialize)]
struct BenchReport {
    schema: &'static str,
    file: String,
    device_requested: String,
    device_selected: String,
    adapter: String,
    backend: String,
    width: u32,
    height: u32,
    frames: u32,
    toggle_frames: u32,
    max_vram_mib: u64,
    load_timings: BuildTimings,
    p50_frame_ms: f64,
    p95_frame_ms: f64,
    p99_frame_ms: f64,
    max_frame_ms: f64,
    avg_frame_ms: f64,
    p50_toggle_ms: f64,
    p95_toggle_ms: f64,
    peak_vram_mib: f64,
    vram_evictions: u64,
    worst_frames: Vec<FrameSample>,
}

#[derive(Debug, Serialize)]
struct PngIouReport {
    width: u32,
    height: u32,
    fg_a: u64,
    fg_b: u64,
    intersection: u64,
    union: u64,
    iou: f64,
    exact_pixel_match_ratio: f64,
}

fn parse_bbox_str(s: &str) -> Result<RectI64, LayoutError> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 4 {
        return Err(LayoutError::InvalidLayerSpec {
            spec: s.to_owned(),
            reason: "expected x0,y0,x1,y1 integer DBU coordinates".to_owned(),
        });
    }
    let parse_i64 = |v: &str| {
        v.trim()
            .parse::<i64>()
            .map_err(|e| LayoutError::InvalidLayerSpec {
                spec: s.to_owned(),
                reason: format!("invalid coordinate '{v}': {e}"),
            })
    };
    Ok(RectI64::from_corners(
        parse_i64(parts[0])?,
        parse_i64(parts[1])?,
        parse_i64(parts[2])?,
        parse_i64(parts[3])?,
    ))
}

fn parse_layer_filter(s: &str) -> Result<HashSet<LayerKey>, LayoutError> {
    let mut set = HashSet::new();
    for item in s.split(',') {
        let trimmed = item.trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.parse::<LayerKey>()?);
        }
    }
    Ok(set)
}

fn load_styles(
    lyp: Option<&Path>,
    preset: PdkPreset,
    db: &LayoutDb,
) -> Result<LayerStyleTable, LayoutError> {
    let mut table = match lyp {
        Some(path) => LayerStyleTable::from_lyp_file(path)?,
        None => preset.build_table(),
    };
    table.ensure_layers(&db.layers);
    Ok(table)
}

fn select_diff_top<'a>(
    db: &'a LayoutDb,
    name: Option<&str>,
) -> Result<Option<&'a CellDb>, LayoutError> {
    name.map(|name| {
        db.cell_id(name)
            .and_then(|id| db.cells.get(id.index()))
            .ok_or_else(|| LayoutError::CellNotFound(name.to_owned()))
    })
    .transpose()
}

fn choose_render_device(
    requested: DeviceChoice,
    task: TaskKind,
    width: u32,
    height: u32,
    shapes: usize,
    frames: u32,
    threads: usize,
    verbose: bool,
) -> Result<DeviceDecision, LayoutError> {
    let pixels = u64::from(width.max(1)).saturating_mul(u64::from(height.max(1)));
    let shape_work = (shapes as u64).max(1);
    let ops_per_px = 18.0 + (shape_work as f64 / pixels.max(1) as f64) * 40.0;
    let workload = WorkloadProfile {
        task,
        elements: pixels.max(shape_work),
        parallel_width: pixels,
        sync_barriers: u64::from(frames.max(1)),
        ops_per_elem_barrier: ops_per_px,
        bytes_per_elem_barrier: 32.0,
        transfer_bytes: pixels
            .saturating_mul(4)
            .saturating_add(shape_work.saturating_mul(16)),
        working_set_bytes: pixels
            .saturating_mul(24)
            .saturating_add(shape_work.saturating_mul(24)),
        precision: PrecisionClass::F32,
        gpu_kernel_available: true,
        cpu_threads: threads,
        gpu_warm: frames > 1,
    };
    let decision = select_device(requested, &workload)
        .map_err(|e| LayoutError::Render(format!("device selection failed: {e}")))?;
    if verbose {
        eprintln!("[rustlayout] {}", decision.summary_line());
    }
    Ok(decision)
}

fn render_diff_png(
    a: &LayoutDb,
    top_a: Option<&CellDb>,
    b: &LayoutDb,
    top_b: Option<&CellDb>,
    lyp: Option<&Path>,
    bbox: Option<&str>,
    width: u32,
    height: u32,
    layers: Option<&HashSet<LayerKey>>,
    out: &Path,
    device: DeviceChoice,
    threads: usize,
    verbose: bool,
) -> Result<VisualDiffReport, LayoutError> {
    let top_a = top_a
        .or_else(|| a.primary_top_cell())
        .ok_or_else(|| LayoutError::CellNotFound("<no top cell A>".to_owned()))?;
    let top_b = top_b
        .or_else(|| b.primary_top_cell())
        .ok_or_else(|| LayoutError::CellNotFound("<no top cell B>".to_owned()))?;
    let view_box = bbox
        .map(parse_bbox_str)
        .transpose()?
        .unwrap_or_else(|| top_a.bbox.union(top_b.bbox));
    let cam = CameraState::fit_rect(
        view_box,
        width,
        height,
        if bbox.is_some() { 0.0 } else { 0.02 },
    );
    let mut styles = load_styles(lyp, PdkPreset::Auto, a)?;
    styles.ensure_layers(&b.layers);
    styles.background = Rgba8::SIGNAL_FORGE_INK;
    if let Some(keep) = layers {
        for style in &mut styles.layers {
            style.visible = keep.contains(&style.layer);
        }
    }

    let mut decision = choose_render_device(
        device,
        TaskKind::LayoutXorDiff,
        width,
        height,
        a.total_rects() + b.total_rects(),
        1,
        threads,
        verbose,
    )?;

    let gpu_ctx = if decision.uses_gpu() {
        match GpuContext::new_headless() {
            Ok(ctx) => Some(ctx),
            Err(_) if device.allows_cpu_fallback() => {
                decision.selected = rusteda_compute::BackendKind::Cpu;
                decision.reason = "gpu_adapter_unavailable_fallback_to_cpu".into();
                None
            }
            Err(err) => return Err(err),
        }
    } else {
        None
    };

    let (rgba, diff_pixels, render_stats) = if let Some(ctx) = gpu_ctx {
        let mut renderer = LayoutRenderer::new(ctx, 1024);
        renderer.render_xor_diff_to_rgba(
            a,
            top_a.id,
            b,
            top_b.id,
            &cam,
            &styles,
            RenderOptions::exact_headless(),
        )?
    } else {
        render_xor_diff_to_rgba_cpu(
            a,
            top_a.id,
            b,
            top_b.id,
            &cam,
            &styles,
            RenderOptions::exact_headless(),
        )?
    };
    write_rgba_png(out, width, height, &rgba)?;
    let total_pixels = u64::from(width) * u64::from(height);
    Ok(VisualDiffReport {
        out: out.display().to_string(),
        device_requested: device.name().to_owned(),
        device_selected: decision.selected.name().to_owned(),
        width,
        height,
        diff_pixels,
        total_pixels,
        diff_percent: 100.0 * diff_pixels as f64 / total_pixels.max(1) as f64,
        render_stats,
    })
}

#[expect(clippy::print_stdout, reason = "CLI human summary output")]
fn print_diff_summary(diff: &DiffReport) {
    match &diff.exact_dbu {
        Some(ExactDiffOutcome::Verified { report }) => {
            let mut area = report.total_diff_area_dbu2.to_string();
            if let Some(fraction) = &report.total_diff_area_fraction_dbu2 {
                area = format!("{area} + {}/{}", fraction.numerator, fraction.denominator);
            }
            println!(
                "Exact DBU XOR | identical={} | {} diff boxes, {} DBU² across {} checked layers in {:.3} ms",
                report.identical,
                report.total_diff_boxes,
                area,
                report.layers_checked,
                report.elapsed_ms,
            );
        }
        Some(ExactDiffOutcome::Unverified { message, .. }) => {
            eprintln!("Exact DBU XOR unverified ({message})");
        }
        None => {}
    }
    if let Some(visual) = &diff.visual {
        println!(
            "XOR diff -> {} | diff_pixels={} ({:.3}%) in {:.1} ms",
            visual.out,
            visual.diff_pixels,
            visual.diff_percent,
            visual.render_stats.timings.total_ms,
        );
    }
    if let Some(error) = &diff.render_error {
        eprintln!("XOR PNG failed ({error})");
    }
}

fn read_png_rgba(path: &Path) -> Result<(u32, u32, Vec<u8>), LayoutError> {
    let file = File::open(path).map_err(|e| LayoutError::io(path, e))?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| {
        LayoutError::Render(format!("PNG decode failed for {}: {e}", path.display()))
    })?;
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| LayoutError::Render(format!("PNG frame read failed: {e}")))?;
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for rgb in bytes.as_chunks::<3>().0 {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for &g in bytes {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for ga in bytes.as_chunks::<2>().0 {
                out.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
            out
        }
        other => {
            return Err(LayoutError::Render(format!(
                "unsupported PNG color type: {other:?}"
            )));
        }
    };
    Ok((info.width, info.height, rgba))
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let format = cli.format;
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            if matches!(format, OutputFormat::Json) {
                let payload = serde_json::json!({
                    "schema": "rusteda.v1",
                    "status": "error",
                    "error": err.to_string(),
                });
                eprintln!("{payload}");
            } else {
                eprintln!("error: {err}");
            }
            ExitCode::from(2)
        }
    }
}

/// Headless `rustlayout focus` report.
#[derive(Debug, Serialize)]
struct FocusReport {
    /// `rusteda.focus.v1` or `rustlayout.focus.v1` (legacy).
    schema: String,
    origin: Option<String>,
    seq: Option<u64>,
    top_cell: String,
    found: Vec<String>,
    missing: Vec<String>,
    highlights: Vec<rustlayout_app::CrossProbeHighlight>,
    /// Viewport the workbench frames (resolved targets, else a `layout:<top>` hint).
    bbox_dbu: Option<[i64; 4]>,
    /// Whether `hint.bbox_units` was used as DBU (only for `layout:<top>` hints).
    layout_hint_applied: bool,
}

fn focus_report(
    db: &LayoutDb,
    top_cell: rustlayout_gds::CellId,
    top_name: &str,
    payload: FocusPayload,
) -> FocusReport {
    match payload {
        FocusPayload::Semantic(msg) => {
            let res = resolve_focus(db, top_cell, &msg);
            let hint = layout_hint_rect(&msg, top_name);
            let frame = res.bbox.or(hint);
            FocusReport {
                schema: msg.schema.clone(),
                origin: Some(msg.origin.clone()),
                seq: Some(msg.seq),
                top_cell: top_name.to_owned(),
                layout_hint_applied: res.bbox.is_none() && hint.is_some(),
                found: res.found,
                missing: res.missing,
                highlights: res.highlights,
                bbox_dbu: frame.map(|r| [r.min_x, r.min_y, r.max_x, r.max_y]),
            }
        }
        FocusPayload::Legacy(focus) => FocusReport {
            schema: rustlayout_app::focus::LEGACY_FOCUS_SCHEMA.to_owned(),
            origin: None,
            seq: None,
            top_cell: top_name.to_owned(),
            found: focus.message.into_iter().collect(),
            missing: Vec::new(),
            highlights: focus.highlights,
            bbox_dbu: focus.bbox_dbu,
            layout_hint_applied: false,
        },
    }
}

fn run(cli: Cli) -> Result<ExitCode, Box<dyn std::error::Error>> {
    if cli.threads > 0 {
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(cli.threads)
            .build_global();
    }
    let device_choice: DeviceChoice = cli.device.into();
    let global_json = matches!(cli.format, OutputFormat::Json);
    let quiet = cli.quiet;
    let verbose = cli.verbose;
    let threads = cli.threads;

    match cli.command {
        Command::Info {
            file,
            top,
            json,
            strict_limits,
        } => {
            let limits = if strict_limits {
                ResourceLimits::strict_hostile()
            } else {
                ResourceLimits::standard()
            };
            let layout = open_parsed_layout(&file, &limits)?;

            let selected_top = if let Some(ref name) = top {
                let id = layout
                    .cell_id(name)
                    .ok_or_else(|| LayoutError::CellNotFound(name.clone()))?;
                Some(&layout.cells[id.index()])
            } else {
                layout.primary_top_cell()
            };

            let mut layers_map: BTreeMap<String, LayerSummary> = BTreeMap::new();
            let mut sref_count = 0u64;
            let mut aref_count = 0u64;

            for cell in &layout.cells {
                sref_count += cell.srefs.len() as u64;
                aref_count += cell.arefs.len() as u64;
                for (&lk, ls) in &cell.layers {
                    if ls.total_shapes() == 0 && ls.node_count == 0 {
                        continue;
                    }
                    let entry = layers_map.entry(lk.to_string()).or_insert(LayerSummary {
                        layer: lk.layer,
                        datatype: lk.datatype,
                        total_shapes: 0,
                        rects: 0,
                        polygons: 0,
                        paths: 0,
                        texts: 0,
                        nodes: 0,
                    });
                    entry.total_shapes += ls.total_shapes();
                    entry.rects += ls.rects.len() as u64;
                    entry.polygons += ls.polys.len() as u64;
                    entry.paths += ls.paths.len() as u64;
                    entry.texts += ls.texts.len() as u64;
                    entry.nodes += ls.node_count;
                }
            }
            layers_map.retain(|_, v| v.total_shapes > 0);

            let mut top_names: Vec<String> = layout
                .top_cells
                .iter()
                .map(|id| layout.cells[id.index()].name.clone())
                .collect();
            top_names.sort();

            let report = InfoReport {
                schema: "rusteda.v1",
                file: file.display().to_string(),
                lib_name: layout.lib_name.clone(),
                file_bytes: layout.source_bytes,
                dbu_um: layout.units.micrometers_per_dbu(),
                cell_count: layout.cells.len(),
                top_cells: top_names,
                primary_top_cell: selected_top.map(|c| c.name.clone()),
                top_bbox_dbu: selected_top.and_then(|c| c.bbox.to_array()),
                sref_count,
                aref_count,
                layers: layers_map,
                estimated_memory_bytes: layout.estimated_memory_bytes(),
                timings: layout.timings,
            };

            if json || global_json {
                let text = serde_json::to_string_pretty(&report)?;
                #[expect(clippy::print_stdout, reason = "CLI stdout JSON output")]
                {
                    println!("{text}");
                }
            } else if !quiet {
                #[expect(clippy::print_stdout, reason = "CLI human summary output")]
                {
                    println!(
                        "Library: {} ({:.2} MiB) | Cells: {} | Layers: {} | SREFs: {} | AREFs: {}",
                        report.lib_name,
                        report.file_bytes as f64 / (1024.0 * 1024.0),
                        report.cell_count,
                        report.layers.len(),
                        report.sref_count,
                        report.aref_count,
                    );
                    if let Some(ref top_name) = report.primary_top_cell {
                        println!(
                            "Top cell: {top_name} | BBox (DBU): {:?} | DBU: {} um",
                            report.top_bbox_dbu, report.dbu_um
                        );
                    }
                    println!(
                        "Load: {:.1} ms (scan {:.1} ms, decode {:.1} ms, hier {:.1} ms, {} chunks) | Est RAM: {:.1} MiB",
                        report.timings.total_ms,
                        report.timings.scan_ms,
                        report.timings.decode_ms,
                        report.timings.hierarchy_ms,
                        report.timings.chunks_processed,
                        report.estimated_memory_bytes as f64 / (1024.0 * 1024.0),
                    );
                }
            }
        }
        Command::Query {
            file,
            bbox,
            layers,
            top,
            width,
            height,
            lod_px,
            max_hits,
            json,
        } => {
            let db = open_layout_db(&file, &ResourceLimits::standard())?;
            let top_cell = if let Some(ref name) = top {
                let id = db
                    .cell_id(name)
                    .ok_or_else(|| LayoutError::CellNotFound(name.clone()))?;
                &db.cells[id.index()]
            } else {
                db.primary_top_cell()
                    .ok_or_else(|| LayoutError::CellNotFound("<no top cell>".to_owned()))?
            };
            let query_rect = match bbox {
                Some(ref s) => parse_bbox_str(s)?,
                None => top_cell.bbox,
            };
            let layer_filter = match layers {
                Some(ref s) => Some(parse_layer_filter(s)?),
                None => None,
            };
            let cam = CameraState::fit_rect(query_rect, width, height, 0.0);

            let t_q = Instant::now();
            let (stats, hits) = if lod_px > 0.0 {
                let cfg = QueryConfig {
                    root_cell: top_cell.id,
                    viewport: query_rect,
                    dbu_per_pixel: cam.dbu_per_pixel,
                    lod_threshold_px: lod_px,
                    max_depth: usize::MAX,
                    visible_layers: layer_filter,
                    budget: QueryBudget::default(),
                };
                let stats = query_viewport(&db, &cfg, |_| {});
                (stats, Vec::new())
            } else {
                let hits = pick_box(
                    &db,
                    top_cell.id,
                    query_rect,
                    usize::MAX,
                    layer_filter.as_ref(),
                    max_hits,
                );
                let cfg = QueryConfig {
                    root_cell: top_cell.id,
                    viewport: query_rect,
                    dbu_per_pixel: 0.0,
                    lod_threshold_px: 0.0,
                    max_depth: usize::MAX,
                    visible_layers: layer_filter,
                    budget: QueryBudget::default(),
                };
                let stats = query_viewport(&db, &cfg, |_| {});
                (stats, hits)
            };
            let query_ms = t_q.elapsed().as_secs_f64() * 1000.0;

            let report = QueryReport {
                schema: "rusteda.v1",
                file: file.display().to_string(),
                top_cell: top_cell.name.clone(),
                bbox_dbu: query_rect.to_array().unwrap_or([0, 0, 0, 0]),
                lod_px,
                load_timings: db.timings,
                query_ms,
                traversal_stats: stats,
                hits,
            };

            if json || global_json {
                let text = serde_json::to_string_pretty(&report)?;
                #[expect(clippy::print_stdout, reason = "CLI stdout JSON output")]
                {
                    println!("{text}");
                }
            } else if !quiet {
                #[expect(clippy::print_stdout, reason = "CLI human summary output")]
                {
                    println!(
                        "Query {} ({}) in {:.3} ms | items={} (rect_slices={}, lod_quads={}, bvh_nodes={}) | hits={}",
                        report.file,
                        report.top_cell,
                        report.query_ms,
                        report.traversal_stats.total_items(),
                        report.traversal_stats.rect_slices_emitted,
                        report.traversal_stats.lod_quads_emitted,
                        report.traversal_stats.bvh_nodes_visited,
                        report.hits.len(),
                    );
                }
            }
        }
        Command::Cache { action } => match action {
            CacheAction::Build { input, out, json } => {
                let db = open_layout_db(&input, &ResourceLimits::standard())?;
                let t_w = Instant::now();
                let cache_bytes = db.save_rlay(&out)?;
                let write_ms = t_w.elapsed().as_secs_f64() * 1000.0;
                let report = CacheBuildReport {
                    schema: "rusteda.v1",
                    input: input.display().to_string(),
                    output: out.display().to_string(),
                    input_bytes: db.source_bytes,
                    cache_bytes,
                    cell_count: db.cells.len(),
                    total_rects: db.total_rects(),
                    total_bvh_nodes: db.total_bvh_nodes(),
                    build_timings: db.timings,
                    write_ms,
                };
                if json || global_json {
                    let text = serde_json::to_string_pretty(&report)?;
                    #[expect(clippy::print_stdout, reason = "CLI stdout JSON output")]
                    {
                        println!("{text}");
                    }
                } else if !quiet {
                    #[expect(clippy::print_stdout, reason = "CLI human summary output")]
                    {
                        println!(
                            "Built {} ({:.1} MiB) in {:.1} ms | rects={} bvh_nodes={}",
                            report.output,
                            report.cache_bytes as f64 / (1024.0 * 1024.0),
                            report.build_timings.total_ms + report.write_ms,
                            report.total_rects,
                            report.total_bvh_nodes,
                        );
                    }
                }
            }
            CacheAction::Open {
                input,
                lod_px,
                json,
            } => {
                let db = LayoutDb::open_rlay(&input, &ResourceLimits::standard())?;
                let top = db
                    .primary_top_cell()
                    .ok_or_else(|| LayoutError::CellNotFound("<no top cell>".to_owned()))?;
                let cam = CameraState::fit_rect(top.bbox, 3024, 1964, 0.0);
                let cfg = QueryConfig {
                    root_cell: top.id,
                    viewport: top.bbox,
                    dbu_per_pixel: cam.dbu_per_pixel,
                    lod_threshold_px: lod_px,
                    max_depth: usize::MAX,
                    visible_layers: None,
                    budget: QueryBudget::default(),
                };
                let t_q = Instant::now();
                let stats = query_viewport(&db, &cfg, |_| {});
                let query_ms = t_q.elapsed().as_secs_f64() * 1000.0;

                let report = CacheOpenReport {
                    schema: "rusteda.v1",
                    input: input.display().to_string(),
                    open_ms: db.timings.total_ms,
                    cell_count: db.cells.len(),
                    total_rects: db.total_rects(),
                    total_bvh_nodes: db.total_bvh_nodes(),
                    full_die_query_ms: query_ms,
                    full_die_stats: stats,
                };
                if json || global_json {
                    let text = serde_json::to_string_pretty(&report)?;
                    #[expect(clippy::print_stdout, reason = "CLI stdout JSON output")]
                    {
                        println!("{text}");
                    }
                } else if !quiet {
                    #[expect(clippy::print_stdout, reason = "CLI human summary output")]
                    {
                        println!(
                            "Opened {} via mmap in {:.2} ms | full-die HLOD query: {:.3} ms ({} items)",
                            report.input,
                            report.open_ms,
                            report.full_die_query_ms,
                            report.full_die_stats.total_items(),
                        );
                    }
                }
            }
        },
        Command::Render {
            file,
            out,
            overlay,
            lyp,
            preset,
            top,
            bbox,
            margin,
            width,
            height,
            lod_px,
            layers,
            solid,
            no_borders,
            max_vram_mib,
            json,
        } => {
            let t_all = Instant::now();
            let overlays = LayoutOverlay::load_files(&overlay, &OverlayLimits::default())?;
            let db = open_layout_db(&file, &ResourceLimits::standard())?;
            let top_cell = if let Some(ref name) = top {
                let id = db
                    .cell_id(name)
                    .ok_or_else(|| LayoutError::CellNotFound(name.clone()))?;
                &db.cells[id.index()]
            } else {
                db.primary_top_cell()
                    .ok_or_else(|| LayoutError::CellNotFound("<no top cell>".to_owned()))?
            };
            let view_box = match bbox {
                Some(ref s) => parse_bbox_str(s)?,
                None => top_cell.bbox,
            };
            let computed_h = height.unwrap_or_else(|| {
                let rw = (view_box.width() as f64).max(1.0);
                let rh = (view_box.height() as f64).max(1.0);
                ((f64::from(width) * rh / rw).round() as u32).clamp(64, 8192)
            });
            let eff_margin = if bbox.is_some() { 0.0 } else { margin };
            let cam = CameraState::fit_rect(view_box, width, computed_h, eff_margin);

            let mut styles = load_styles(lyp.as_deref(), preset.into(), &db)?;
            styles.background = Rgba8::BLACK;
            if let Some(ref lspec) = layers {
                let keep = parse_layer_filter(lspec)?;
                for l in &mut styles.layers {
                    l.visible = keep.contains(&l.layer);
                }
            }
            if solid {
                styles.set_all_solid();
            }

            let mut decision = choose_render_device(
                device_choice,
                TaskKind::LayoutRender,
                width,
                computed_h,
                db.total_rects(),
                1,
                threads,
                verbose,
            )?;
            let opts = RenderOptions {
                lod_threshold_px: lod_px,
                draw_stipples: !solid,
                draw_borders: !no_borders,
                enable_layer_cache: false,
                ..RenderOptions::exact_headless()
            };
            let gpu_ctx = if decision.uses_gpu() {
                match GpuContext::new_headless() {
                    Ok(ctx) => Some(ctx),
                    Err(_) if device_choice.allows_cpu_fallback() => {
                        decision.selected = rusteda_compute::BackendKind::Cpu;
                        decision.reason = "gpu_adapter_unavailable_fallback_to_cpu".into();
                        None
                    }
                    Err(err) => return Err(err.into()),
                }
            } else {
                None
            };
            let (adapter, backend, render_stats, overlay_stats) = if let Some(ctx) = gpu_ctx {
                let adapter = ctx.capabilities.adapter_name.clone();
                let backend = ctx.capabilities.backend.clone();
                let mut renderer = LayoutRenderer::new(ctx, max_vram_mib);
                let (render_stats, overlay_stats) = renderer.render_to_png_with_overlay(
                    &db,
                    top_cell.id,
                    &cam,
                    &styles,
                    opts,
                    &overlays,
                    &out,
                )?;
                (adapter, backend, render_stats, overlay_stats)
            } else {
                let (render_stats, overlay_stats) = render_to_png_with_overlay_cpu(
                    &db,
                    top_cell.id,
                    &cam,
                    &styles,
                    opts,
                    &overlays,
                    &out,
                )?;
                (
                    format!("CPU ({} threads)", rayon::current_num_threads()),
                    "cpu-rayon".to_owned(),
                    render_stats,
                    overlay_stats,
                )
            };

            let report = RenderReport {
                schema: "rusteda.v1",
                file: file.display().to_string(),
                out: out.display().to_string(),
                device_requested: device_choice.name().to_owned(),
                device_selected: decision.selected.name().to_owned(),
                adapter,
                backend,
                width,
                height: computed_h,
                bbox_dbu: view_box.to_array().unwrap_or([0, 0, 0, 0]),
                load_ms: db.timings.total_ms,
                render_stats,
                overlay: (!overlays.is_empty()).then_some(overlay_stats),
                total_ms: t_all.elapsed().as_secs_f64() * 1000.0,
            };
            if json || global_json {
                let text = serde_json::to_string_pretty(&report)?;
                #[expect(clippy::print_stdout, reason = "CLI stdout JSON output")]
                {
                    println!("{text}");
                }
            } else if !quiet {
                #[expect(clippy::print_stdout, reason = "CLI human summary output")]
                {
                    println!(
                        "Rendered {}x{} -> {} on {} ({}) in {:.1} ms (load {:.1} ms, render {:.1} ms)",
                        report.width,
                        report.height,
                        report.out,
                        report.adapter,
                        report.backend,
                        report.total_ms,
                        report.load_ms,
                        report.render_stats.timings.total_ms,
                    );
                }
            }
        }
        Command::Diff {
            a,
            b,
            out,
            exact_dbu,
            fail_on_diff,
            layers,
            top_a,
            top_b,
            lyp,
            bbox,
            width,
            height,
            json,
        } => {
            let db_a = open_layout_db(&a, &ResourceLimits::standard())?;
            let db_b = open_layout_db(&b, &ResourceLimits::standard())?;
            let top_a = select_diff_top(&db_a, top_a.as_deref())?;
            let top_b = select_diff_top(&db_b, top_b.as_deref())?;
            let config = XorConfig {
                top_a: top_a.map(|cell| cell.id),
                top_b: top_b.map(|cell| cell.id),
                layers: layers.as_deref().map(parse_layer_filter).transpose()?,
            };
            let mut report = DiffReport {
                schema: "rusteda.v1",
                a: a.display().to_string(),
                b: b.display().to_string(),
                visual: None,
                exact_dbu: None,
                exact_elapsed_ms: None,
                render_error: None,
            };
            let mut status = ExitCode::SUCCESS;
            if exact_dbu || fail_on_diff {
                let result = exact_xor(&db_a, &db_b, &config, &XorLimits::default());
                report.exact_dbu = Some(match result {
                    Ok(exact) => {
                        if fail_on_diff && !exact.identical {
                            status = ExitCode::from(1);
                        }
                        report.exact_elapsed_ms = Some(exact.elapsed_ms);
                        ExactDiffOutcome::Verified { report: exact }
                    }
                    Err(error) => {
                        status = ExitCode::from(2);
                        ExactDiffOutcome::Unverified {
                            message: error.to_string(),
                            error,
                        }
                    }
                });
            }
            if let Some(out) = out {
                match render_diff_png(
                    &db_a,
                    top_a,
                    &db_b,
                    top_b,
                    lyp.as_deref(),
                    bbox.as_deref(),
                    width,
                    height,
                    config.layers.as_ref(),
                    &out,
                    device_choice,
                    threads,
                    verbose,
                ) {
                    Ok(visual) => report.visual = Some(visual),
                    Err(error) => {
                        report.render_error = Some(error.to_string());
                        status = ExitCode::from(2);
                    }
                }
            }
            if json || global_json {
                let text = serde_json::to_string_pretty(&report)?;
                #[expect(clippy::print_stdout, reason = "CLI stdout JSON output")]
                {
                    println!("{text}");
                }
            } else if !quiet {
                print_diff_summary(&report);
            }
            return Ok(status);
        }
        Command::Bench {
            file,
            diff,
            lyp,
            frames,
            toggle_frames,
            width,
            height,
            max_vram_mib,
            lod_px,
            json,
        } => {
            let db = open_layout_db(&file, &ResourceLimits::standard())?;
            let diff_db = match diff.as_deref() {
                Some(p) => Some(open_layout_db(p, &ResourceLimits::standard())?),
                None => None,
            };
            let top = db
                .primary_top_cell()
                .ok_or_else(|| LayoutError::CellNotFound("<no top cell>".to_owned()))?;
            let diff_top = diff_db
                .as_ref()
                .and_then(|d| d.primary_top_cell().map(|c| c.id));
            let mut styles = load_styles(lyp.as_deref(), PdkPreset::Sky130A, &db)?;
            if let Some(ref ddb) = diff_db {
                styles.ensure_layers(&ddb.layers);
            }
            styles.background = Rgba8::SIGNAL_FORGE_INK;

            let bench_task = if diff_db.is_some() {
                TaskKind::LayoutXorDiff
            } else {
                TaskKind::LayoutRender
            };
            let bench_shapes = db.total_rects() + diff_db.as_ref().map_or(0, LayoutDb::total_rects);
            let mut decision = choose_render_device(
                device_choice,
                bench_task,
                width,
                height,
                bench_shapes,
                frames.saturating_add(toggle_frames).max(1),
                threads,
                verbose,
            )?;

            let opts = RenderOptions {
                lod_threshold_px: lod_px,
                ..RenderOptions::interactive_fast()
            };

            let base_cam = CameraState::fit_rect(top.bbox, width, height, 0.02);
            let (cx0, cy0) = top.bbox.center_f64();
            let span_x = (top.bbox.width() as f64).max(1000.0);
            let span_y = (top.bbox.height() as f64).max(1000.0);

            let mut frame_times = Vec::with_capacity(frames as usize);
            let mut samples = Vec::with_capacity(frames as usize);
            let mut toggle_times = Vec::with_capacity(toggle_frames as usize);
            let mut peak_vram_bytes = 0u64;
            let mut last_evictions = 0u64;

            let gpu_ctx = if decision.uses_gpu() {
                match GpuContext::new_headless() {
                    Ok(ctx) => Some(ctx),
                    Err(_) if device_choice.allows_cpu_fallback() => {
                        decision.selected = rusteda_compute::BackendKind::Cpu;
                        decision.reason = "gpu_adapter_unavailable_fallback_to_cpu".into();
                        None
                    }
                    Err(err) => return Err(err.into()),
                }
            } else {
                None
            };
            let (adapter, backend) = if let Some(ctx) = gpu_ctx {
                let adapter = ctx.capabilities.adapter_name.clone();
                let backend = ctx.capabilities.backend.clone();
                let target_fmt = wgpu::TextureFormat::Rgba8Unorm;
                let target_tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("bench-target"),
                    size: wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: target_fmt,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &[],
                });
                let target_view = target_tex.create_view(&wgpu::TextureViewDescriptor::default());

                let mut renderer = LayoutRenderer::new(ctx, max_vram_mib);

                // Warmup frame (compiles GPU pipelines & warms shader caches)
                let _ = renderer.render_to_view(
                    &db,
                    top.id,
                    &base_cam,
                    &styles,
                    opts,
                    &target_view,
                    target_fmt,
                    true,
                )?;

                for f in 0..frames {
                    let t = f64::from(f) / f64::from(frames.max(1));
                    let phase = (t * std::f64::consts::TAU).sin();
                    let zoom_exp = (t * std::f64::consts::PI).sin().powi(2);
                    let min_dpp = 0.2f64;
                    let dpp =
                        base_cam.dbu_per_pixel * (min_dpp / base_cam.dbu_per_pixel).powf(zoom_exp);
                    let cx = cx0
                        + 0.18
                            * span_x
                            * (t * 4.0 * std::f64::consts::PI).cos()
                            * (1.0 - 0.8 * zoom_exp);
                    let cy = cy0 + 0.18 * span_y * phase * (1.0 - 0.8 * zoom_exp);
                    let cam = CameraState::new(cx, cy, dpp, width, height);

                    let st = if let (Some(ddb), Some(dtop)) = (diff_db.as_ref(), diff_top) {
                        renderer.render_xor_diff_to_view(
                            &db,
                            top.id,
                            ddb,
                            dtop,
                            &cam,
                            &styles,
                            opts,
                            &target_view,
                            target_fmt,
                            true,
                        )?
                    } else {
                        renderer.render_to_view(
                            &db,
                            top.id,
                            &cam,
                            &styles,
                            opts,
                            &target_view,
                            target_fmt,
                            true,
                        )?
                    };
                    frame_times.push(st.timings.total_ms);
                    samples.push(FrameSample {
                        frame: f,
                        dbu_per_pixel: dpp,
                        cull_ms: st.timings.cull_ms,
                        upload_ms: st.timings.upload_ms,
                        raster_ms: st.timings.raster_ms,
                        composite_ms: st.timings.composite_ms,
                        total_ms: st.timings.total_ms,
                        draw_calls: st.draw_calls,
                        rects_drawn: st.rects_drawn,
                        lod_quads_drawn: st.lod_quads_drawn,
                        upload_bytes: st.vram.last_frame_upload_bytes,
                        deferred_chunks: st.vram.last_frame_deferred_chunks,
                    });
                    peak_vram_bytes = peak_vram_bytes.max(st.vram.resident_bytes);
                    last_evictions = st.vram.evictions;
                }

                let _ = renderer.render_to_view(
                    &db,
                    top.id,
                    &base_cam,
                    &styles,
                    opts,
                    &target_view,
                    target_fmt,
                    true,
                )?;
                for t in 0..toggle_frames {
                    if !styles.layers.is_empty() {
                        let idx = (t as usize) % styles.layers.len();
                        styles.layers[idx].visible = !styles.layers[idx].visible;
                    }
                    let st = renderer.render_to_view(
                        &db,
                        top.id,
                        &base_cam,
                        &styles,
                        opts,
                        &target_view,
                        target_fmt,
                        true,
                    )?;
                    toggle_times.push(st.timings.total_ms);
                }
                (adapter, backend)
            } else {
                for f in 0..frames {
                    let t = f64::from(f) / f64::from(frames.max(1));
                    let phase = (t * std::f64::consts::TAU).sin();
                    let zoom_exp = (t * std::f64::consts::PI).sin().powi(2);
                    let min_dpp = 0.2f64;
                    let dpp =
                        base_cam.dbu_per_pixel * (min_dpp / base_cam.dbu_per_pixel).powf(zoom_exp);
                    let cx = cx0
                        + 0.18
                            * span_x
                            * (t * 4.0 * std::f64::consts::PI).cos()
                            * (1.0 - 0.8 * zoom_exp);
                    let cy = cy0 + 0.18 * span_y * phase * (1.0 - 0.8 * zoom_exp);
                    let cam = CameraState::new(cx, cy, dpp, width, height);

                    let st = if let (Some(ddb), Some(dtop)) = (diff_db.as_ref(), diff_top) {
                        let (_, _, st) = render_xor_diff_to_rgba_cpu(
                            &db, top.id, ddb, dtop, &cam, &styles, opts,
                        )?;
                        st
                    } else {
                        let (_, st) = render_to_rgba_cpu(&db, top.id, &cam, &styles, opts)?;
                        st
                    };
                    frame_times.push(st.timings.total_ms);
                    samples.push(FrameSample {
                        frame: f,
                        dbu_per_pixel: dpp,
                        cull_ms: st.timings.cull_ms,
                        upload_ms: 0.0,
                        raster_ms: st.timings.raster_ms,
                        composite_ms: st.timings.composite_ms,
                        total_ms: st.timings.total_ms,
                        draw_calls: st.draw_calls,
                        rects_drawn: st.rects_drawn,
                        lod_quads_drawn: st.lod_quads_drawn,
                        upload_bytes: 0,
                        deferred_chunks: 0,
                    });
                }

                for t in 0..toggle_frames {
                    if !styles.layers.is_empty() {
                        let idx = (t as usize) % styles.layers.len();
                        styles.layers[idx].visible = !styles.layers[idx].visible;
                    }
                    let (_, st) = render_to_rgba_cpu(&db, top.id, &base_cam, &styles, opts)?;
                    toggle_times.push(st.timings.total_ms);
                }
                (
                    format!("CPU ({} threads)", rayon::current_num_threads()),
                    "cpu-rayon".to_owned(),
                )
            };

            frame_times.sort_by(f64::total_cmp);
            toggle_times.sort_by(f64::total_cmp);
            samples.sort_by(|a, b| b.total_ms.total_cmp(&a.total_ms));
            samples.truncate(5);
            let avg_ms = frame_times.iter().sum::<f64>() / (frame_times.len().max(1) as f64);

            let report = BenchReport {
                schema: "rusteda.v1",
                file: file.display().to_string(),
                device_requested: device_choice.name().to_owned(),
                device_selected: decision.selected.name().to_owned(),
                adapter,
                backend,
                width,
                height,
                frames,
                toggle_frames,
                max_vram_mib,
                load_timings: db.timings,
                p50_frame_ms: percentile(&frame_times, 0.50),
                p95_frame_ms: percentile(&frame_times, 0.95),
                p99_frame_ms: percentile(&frame_times, 0.99),
                max_frame_ms: *frame_times.last().unwrap_or(&0.0),
                avg_frame_ms: avg_ms,
                p50_toggle_ms: percentile(&toggle_times, 0.50),
                p95_toggle_ms: percentile(&toggle_times, 0.95),
                peak_vram_mib: peak_vram_bytes as f64 / (1024.0 * 1024.0),
                vram_evictions: last_evictions,
                worst_frames: samples,
            };
            if json || global_json {
                let text = serde_json::to_string_pretty(&report)?;
                #[expect(clippy::print_stdout, reason = "CLI stdout JSON output")]
                {
                    println!("{text}");
                }
            } else if !quiet {
                #[expect(clippy::print_stdout, reason = "CLI human summary output")]
                {
                    println!(
                        "Bench {} ({}x{}, {} frames) on {} | P50={:.2} ms P95={:.2} ms Max={:.2} ms | Toggle P50={:.2} ms | Peak VRAM={:.1}/{max_vram_mib} MiB (evictions={})",
                        report.file,
                        width,
                        height,
                        frames,
                        report.adapter,
                        report.p50_frame_ms,
                        report.p95_frame_ms,
                        report.max_frame_ms,
                        report.p50_toggle_ms,
                        report.peak_vram_mib,
                        report.vram_evictions,
                    );
                }
            }
        }
        Command::PngIou { a, b, json } => {
            let (wa, ha, pa) = read_png_rgba(&a)?;
            let (wb, hb, pb) = read_png_rgba(&b)?;
            if wa != wb || ha != hb {
                return Err(
                    format!("PNG dimension mismatch: {}x{} vs {}x{}", wa, ha, wb, hb).into(),
                );
            }
            let mut fg_a = 0u64;
            let mut fg_b = 0u64;
            let mut inter = 0u64;
            let mut union = 0u64;
            let mut exact = 0u64;
            for (ca, cb) in pa.as_chunks::<4>().0.iter().zip(pb.as_chunks::<4>().0) {
                let on_a = ca[0] > 8 || ca[1] > 8 || ca[2] > 8;
                let on_b = cb[0] > 8 || cb[1] > 8 || cb[2] > 8;
                if on_a {
                    fg_a += 1;
                }
                if on_b {
                    fg_b += 1;
                }
                if on_a && on_b {
                    inter += 1;
                }
                if on_a || on_b {
                    union += 1;
                }
                if on_a == on_b {
                    exact += 1;
                }
            }
            let total = u64::from(wa) * u64::from(ha);
            let iou = if union == 0 {
                1.0
            } else {
                inter as f64 / union as f64
            };
            let report = PngIouReport {
                width: wa,
                height: ha,
                fg_a,
                fg_b,
                intersection: inter,
                union,
                iou,
                exact_pixel_match_ratio: exact as f64 / total.max(1) as f64,
            };
            if json || global_json {
                let text = serde_json::to_string_pretty(&report)?;
                #[expect(clippy::print_stdout, reason = "CLI stdout JSON output")]
                {
                    println!("{text}");
                }
            } else if !quiet {
                #[expect(clippy::print_stdout, reason = "CLI human summary output")]
                {
                    println!(
                        "PNG IoU: {:.4}% (inter={} union={} fg_a={} fg_b={})",
                        report.iou * 100.0,
                        report.intersection,
                        report.union,
                        report.fg_a,
                        report.fg_b,
                    );
                }
            }
        }
        Command::Pex {
            file,
            top,
            pdk,
            corner,
            engine,
            mode,
            reduce,
            ticer_tau_ps,
            bbox,
            substrate,
            out_spice,
            require_ports,
            ports,
            out_spef,
            out_overlay,
            json,
        } => {
            let corner_val = Corner::parse(&corner)
                .ok_or_else(|| format!("unknown corner '{corner}' (expected min, nom, max)"))?;
            let engine_val = SolverEngine::parse(&engine).ok_or_else(|| {
                format!("unknown engine '{engine}' (expected 2.5d, 3d-fd, 3d-bem, hybrid)")
            })?;
            let mode_val = ExtractionMode::parse(&mode)
                .ok_or_else(|| format!("unknown mode '{mode}' (expected c, cc, r, rc, rcc)"))?;
            let reduce_val = match reduce.to_ascii_lowercase().as_str() {
                "none" => ReduceMode::None,
                "floating" => ReduceMode::Floating,
                "ticer" => ReduceMode::Ticer {
                    tau_s: ticer_tau_ps * 1.0e-12,
                },
                _ => {
                    return Err(format!(
                        "unknown reduction '{reduce}' (expected none, floating, ticer)"
                    )
                    .into());
                }
            };
            let region_dbu = bbox.as_deref().map(parse_bbox_str).transpose()?;
            let db = open_layout_db(&file, &ResourceLimits::standard())?;
            let top_cell = if let Some(ref name) = top {
                *db.cell_by_name
                    .get(name)
                    .ok_or_else(|| format!("cell '{name}' not found in {}", file.display()))?
            } else {
                db.top_cells
                    .first()
                    .copied()
                    .ok_or_else(|| format!("no cells found in {}", file.display()))?
            };
            let cfg = PexRunConfig {
                pdk,
                corner: corner_val,
                engine: engine_val,
                mode: mode_val,
                reduction: reduce_val,
                region_dbu,
                substrate_net: substrate.clone(),
                preset_hint: PdkPreset::Auto,
            };
            let out = run_layout_pex(&db, top_cell, &cfg)?;
            if let Some(ref p) = out_spice {
                let policy = if require_ports {
                    SpicePortPolicy::RequireLabeledPorts
                } else {
                    SpicePortPolicy::AllowPortlessFallback
                };
                let netlist =
                    pex_spice_subckt(&out.extraction, &substrate, policy, ports.as_deref())?;
                if let Some(ref warning) = netlist.portless_fallback_warning {
                    eprintln!("warning: {warning}");
                }
                let mut f = File::create(p)?;
                write_spice_subckt(&netlist.subckt, &mut f)?;
            }
            if let Some(ref p) = out_spef {
                let mut f = File::create(p)?;
                out.extraction.write_spef(&mut f)?;
            }
            if let Some(ref p) = out_overlay {
                let text = serde_json::to_string_pretty(&out.overlay)?;
                std::fs::write(p, text)?;
            }
            if json || global_json {
                let text = serde_json::to_string_pretty(&out.overlay)?;
                #[expect(clippy::print_stdout, reason = "CLI stdout JSON output")]
                {
                    println!("{text}");
                }
            } else if !quiet {
                let ov = &out.overlay;
                #[expect(clippy::print_stdout, reason = "CLI human summary output")]
                {
                    println!(
                        "PEX {} ({}, {}, {}) | nets={} devices={} C_gnd={:.3} fF C_cc={:.3} fF R={:.2} Ohm | {:.2} ms",
                        ov.cell,
                        ov.pdk,
                        ov.corner,
                        ov.engine,
                        ov.nets.len(),
                        ov.device_count,
                        ov.total_ground_ff,
                        ov.total_coupling_ff,
                        ov.total_resistance_ohm,
                        out.elapsed_ms,
                    );
                }
            }
        }
        Command::Focus {
            file,
            message,
            top,
            fail_on_missing,
            json,
        } => {
            let db = open_layout_db(&file, &ResourceLimits::standard())?;
            let top_cell = if let Some(ref name) = top {
                *db.cell_by_name
                    .get(name)
                    .ok_or_else(|| format!("cell '{name}' not found in {}", file.display()))?
            } else {
                db.primary_top_cell()
                    .map(|c| c.id)
                    .ok_or_else(|| format!("no cells found in {}", file.display()))?
            };
            let top_name = db.cells[top_cell.index()].name.clone();
            let payload = read_focus_payload(&message)?;
            let report = focus_report(&db, top_cell, &top_name, payload);
            if json || global_json {
                let text = serde_json::to_string_pretty(&report)?;
                #[expect(clippy::print_stdout, reason = "CLI stdout JSON output")]
                {
                    println!("{text}");
                }
            } else if !quiet {
                #[expect(clippy::print_stdout, reason = "CLI human summary output")]
                {
                    println!(
                        "focus {} {} #{} on {top_name}: found [{}] missing [{}] highlights={}{}",
                        report.schema,
                        report.origin.as_deref().unwrap_or("-"),
                        report.seq.unwrap_or(0),
                        report.found.join("; "),
                        report.missing.join(", "),
                        report.highlights.len(),
                        report
                            .bbox_dbu
                            .map(|b| format!(" bbox_dbu={b:?}"))
                            .unwrap_or_default(),
                    );
                }
            }
            if fail_on_missing && !report.missing.is_empty() {
                return Ok(ExitCode::from(1));
            }
        }
        Command::New {
            file,
            top,
            pdk,
            dbu_per_um,
            force,
        } => {
            let out = edit_cmd::Output {
                json: global_json,
                quiet,
            };
            return Ok(edit_cmd::run_new(out, &file, &top, pdk, dbu_per_um, force));
        }
        Command::Em { action } => {
            let out = edit_cmd::Output {
                json: global_json,
                quiet,
            };
            return Ok(em_cmd::run(out, action));
        }
        Command::Edit {
            file,
            ops,
            base_rev,
            dry_run,
        } => {
            let out = edit_cmd::Output {
                json: global_json,
                quiet,
            };
            return Ok(edit_cmd::run_edit(
                out,
                &file,
                &ops,
                base_rev.as_deref(),
                dry_run,
            ));
        }
        Command::Sdl {
            action:
                SdlAction::Sync {
                    file,
                    from,
                    top,
                    cell,
                    contract,
                    ledger,
                    region,
                    dry_run: _,
                    apply,
                    base_rev,
                    out_ops,
                    route,
                    out_overlay,
                },
        } => {
            let out = edit_cmd::Output {
                json: global_json,
                quiet,
            };
            let region = region.as_deref().map(sdl_cmd::region_arg).transpose()?;
            let args = sdl_cmd::SyncArgs {
                file,
                from,
                top,
                cell,
                contract,
                ledger,
                region,
                apply,
                base_rev,
                out_ops,
                route,
                out_overlay,
            };
            return Ok(sdl_cmd::run_sync(out, &args));
        }
        Command::Check {
            file,
            pdk,
            drc,
            lvs,
            schematic,
            schematic_top,
            pex,
            expected_ports,
            out_spice,
            out_spef,
            work_dir,
        } => {
            let out = edit_cmd::Output {
                json: global_json,
                quiet,
            };
            let args = sdl_cmd::CheckArgs {
                file,
                pdk,
                drc,
                lvs,
                schematic,
                schematic_top,
                pex,
                expected_ports,
                out_spice,
                out_spef,
                work_dir,
            };
            return Ok(sdl_cmd::run_check(out, &args));
        }
        Command::AbstractExport {
            file,
            contract,
            out_lef,
            out_gds,
            out_abstract,
        } => {
            let out = edit_cmd::Output {
                json: global_json,
                quiet,
            };
            let args = sdl_cmd::ExportArgs {
                file,
                contract,
                out_lef,
                out_gds,
                out_abstract,
            };
            return Ok(sdl_cmd::run_abstract_export(out, &args));
        }
        Command::Backannotate {
            file,
            to_schem,
            cell,
            base_rev,
            out_ops,
            out_ops_v1,
        } => {
            let out = edit_cmd::Output {
                json: global_json,
                quiet,
            };
            let args = sdl_cmd::BackArgs {
                file,
                to_schem,
                cell,
                base_rev,
                out_ops,
                out_ops_v1,
            };
            return Ok(sdl_cmd::run_backannotate(out, &args));
        }
        Command::ExportGds { file, out: gds } => {
            let out = edit_cmd::Output {
                json: global_json,
                quiet,
            };
            return Ok(edit_cmd::run_export_gds(out, &file, &gds));
        }
        Command::View {
            file,
            overlay,
            lyp,
            preset,
            top,
            diff,
            watch_focus,
            max_vram_mib,
            lod_px,
        } => {
            let cfg = LaunchConfig {
                file,
                overlays: LayoutOverlay::load_files(&overlay, &OverlayLimits::default())?,
                lyp,
                preset: preset.into(),
                top_cell: top,
                diff_file: diff,
                watch_focus,
                max_vram_mib,
                lod_px,
                ..LaunchConfig::default()
            };
            run_viewer(cfg)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}
