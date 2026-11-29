//! Deterministic multi-GB synthetic GDSII stress layout generator.

use std::fs::{self, File};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::ValueEnum;
use rustlayout_core::{LayoutUnits, PointI32, RectI32};
use serde::{Deserialize, Serialize};

use crate::writer::GdsWriter;

/// Stress profile matching the development plan's benchmark tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StressProfile {
    /// Realistic hierarchical SoC block with stdcells, SRAM AREFs, routing, and fill (~100 MiB default).
    SocBlock,
    /// Deep hierarchical SoC with giant SRAM AREF banks + 200k stdcell SREFs (~1 GiB default).
    HierSram,
    /// Semi-flat routed chip + tens of millions of metal dummy fill rects in one giant top cell (~2 GiB default).
    FlatFill,
    /// Curvilinear / photonics layout with millions of 32-vertex polygons & angled paths (~500 MiB default).
    Curvilinear,
    /// Extreme 5 GiB mixed reticle stress layout (~5 GiB default).
    MegaReticle,
}

impl StressProfile {
    /// Default target file size in MiB when `--size-mib` is not overridden.
    #[must_use]
    pub const fn default_size_mib(self) -> u64 {
        match self {
            Self::SocBlock => 100,
            Self::HierSram => 1024,
            Self::FlatFill => 2048,
            Self::Curvilinear => 512,
            Self::MegaReticle => 5120,
        }
    }

    /// Canonical filename for this profile.
    #[must_use]
    pub const fn default_filename(self) -> &'static str {
        match self {
            Self::SocBlock => "soc_100mb.gds",
            Self::HierSram => "hier_sram_1gb.gds",
            Self::FlatFill => "flat_fill_2gb.gds",
            Self::Curvilinear => "curvilinear_500mb.gds",
            Self::MegaReticle => "mega_5gb.gds",
        }
    }
}

/// Receipt returned after generating a stress GDSII file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StressReceipt {
    /// Profile used.
    pub profile: StressProfile,
    /// Output GDSII path.
    pub path: PathBuf,
    /// Emitted bytes on disk.
    pub bytes: u64,
    /// Wall-clock generation time in seconds.
    pub elapsed_secs: f64,
    /// Number of GDSII structures written.
    pub cell_count: u64,
    /// Number of rectangle `BOUNDARY` shapes written.
    pub rect_count: u64,
    /// Number of general polygon `BOUNDARY` shapes written.
    pub poly_count: u64,
    /// Number of `PATH` elements written.
    pub path_count: u64,
    /// Number of `SREF` elements written.
    pub sref_count: u64,
    /// Number of `AREF` elements written.
    pub aref_count: u64,
}

/// Fast deterministic SplitMix64 PRNG (zero external RNG dependency).
struct FastRng(u64);

impl FastRng {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    #[inline]
    fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
        let span = (hi as i64 - lo as i64).max(1) as u64;
        lo + (self.next_u64() % span) as i32
    }
}

/// 16 realistic SKY130-like layers `(layer, datatype)` for multi-layer metal/via/active stress.
const STRESS_LAYERS: [(u16, u16); 16] = [
    (64, 20), // nwell
    (65, 20), // diff
    (66, 20), // poly
    (67, 20), // li1
    (68, 20), // met1
    (68, 44), // via1
    (69, 20), // met2
    (69, 44), // via2
    (70, 20), // met3
    (70, 44), // via3
    (71, 20), // met4
    (71, 44), // via4
    (72, 20), // met5
    (1, 0),   // aux1
    (2, 0),   // aux2
    (3, 0),   // aux3
];

/// Generates a deterministic synthetic stress GDSII file at `out_path`.
///
/// # Errors
/// Propagates any filesystem I/O error.
pub fn generate_stress_gds(
    profile: StressProfile,
    out_path: &Path,
    size_mib: Option<u64>,
    seed: u64,
) -> io::Result<StressReceipt> {
    let start = Instant::now();
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let target_bytes = size_mib.unwrap_or_else(|| profile.default_size_mib()) * 1024 * 1024;
    let file = File::create(out_path)?;
    let mut w = GdsWriter::new(BufWriter::with_capacity(4 * 1024 * 1024, file));
    let mut rng = FastRng::new(seed ^ (profile as u64).wrapping_mul(0x517C_C1B7_2722_0A95));

    let mut stats = Counts::default();
    w.begin_library("RUSTLAYOUT_STRESS", LayoutUnits::NANOMETER)?;

    match profile {
        StressProfile::SocBlock => write_soc_block(&mut w, &mut rng, target_bytes, &mut stats)?,
        StressProfile::HierSram => write_hier_sram(&mut w, &mut rng, target_bytes, &mut stats)?,
        StressProfile::FlatFill => write_flat_fill(&mut w, &mut rng, target_bytes, &mut stats)?,
        StressProfile::Curvilinear => {
            write_curvilinear(&mut w, &mut rng, target_bytes, &mut stats)?;
        }
        StressProfile::MegaReticle => {
            write_mega_reticle(&mut w, &mut rng, target_bytes, &mut stats)?;
        }
    }

    w.end_library()?;
    let bytes = w.bytes_written();
    let _ = w.into_inner()?;

    Ok(StressReceipt {
        profile,
        path: out_path.to_owned(),
        bytes,
        elapsed_secs: start.elapsed().as_secs_f64(),
        cell_count: stats.cells,
        rect_count: stats.rects,
        poly_count: stats.polys,
        path_count: stats.paths,
        sref_count: stats.srefs,
        aref_count: stats.arefs,
    })
}

#[derive(Default)]
struct Counts {
    cells: u64,
    rects: u64,
    polys: u64,
    paths: u64,
    srefs: u64,
    arefs: u64,
}

fn write_stdcell_library<W: io::Write>(
    w: &mut GdsWriter<W>,
    rng: &mut FastRng,
    count: usize,
    stats: &mut Counts,
) -> io::Result<()> {
    // SRAM bitcell
    w.begin_structure("SRAM_BITCELL")?;
    stats.cells += 1;
    for i in 0..12 {
        let (layer, dt) = STRESS_LAYERS[i % 8];
        let x0 = (i as i32 % 4) * 140;
        let y0 = (i as i32 / 4) * 280;
        w.write_rect(layer, dt, RectI32::new(x0, y0, x0 + 110, y0 + 220))?;
        stats.rects += 1;
    }
    w.end_structure()?;

    // Standard cells (varying width 4..16 tracks, 2720 DBU row height)
    for c in 0..count {
        let name = format!("STD_CELL_{c:03}");
        w.begin_structure(&name)?;
        stats.cells += 1;
        let cell_w = 460 * (3 + (c as i32 % 10));
        // Nwell + power rails
        w.write_rect(64, 20, RectI32::new(0, 1360, cell_w, 2720))?;
        w.write_rect(68, 20, RectI32::new(0, 0, cell_w, 240))?;
        w.write_rect(68, 20, RectI32::new(0, 2480, cell_w, 2720))?;
        stats.rects += 3;
        // Internal poly, diff, li1, met1 stripes
        let internal = 16 + (c % 12);
        for _ in 0..internal {
            let (layer, dt) = STRESS_LAYERS[1 + (rng.next_u64() as usize % 6)];
            let x0 = rng.range_i32(40, cell_w - 200);
            let y0 = rng.range_i32(260, 2200);
            let rw = rng.range_i32(80, 260);
            let rh = rng.range_i32(120, 480);
            w.write_rect(layer, dt, RectI32::new(x0, y0, x0 + rw, y0 + rh))?;
            stats.rects += 1;
        }
        w.end_structure()?;
    }
    Ok(())
}

fn write_soc_block<W: io::Write>(
    w: &mut GdsWriter<W>,
    rng: &mut FastRng,
    target_bytes: u64,
    stats: &mut Counts,
) -> io::Result<()> {
    const NUM_STDCELLS: usize = 32;
    write_stdcell_library(w, rng, NUM_STDCELLS, stats)?;

    // SRAM bank with 256x256 AREF
    w.begin_structure("SRAM_BANK_64K")?;
    stats.cells += 1;
    w.write_aref(
        "SRAM_BITCELL",
        256,
        256,
        PointI32::new(0, 0),
        PointI32::new(256 * 600, 0),
        PointI32::new(0, 256 * 900),
        false,
        None,
        None,
    )?;
    stats.arefs += 1;
    w.end_structure()?;

    w.begin_structure("SOC_TOP")?;
    stats.cells += 1;
    // Place 4 SRAM banks at corners
    for (bx, by) in [(0, 0), (800_000, 0), (0, 800_000), (800_000, 800_000)] {
        w.write_sref("SRAM_BANK_64K", PointI32::new(bx, by), false, None, None)?;
        stats.srefs += 1;
    }

    // Place 20,000 standard cell SREFs in rows
    for row in 0..200 {
        let reflect_x = (row & 1) == 1;
        let y = 250_000 + row * 2720 + if reflect_x { 2720 } else { 0 };
        for col in 0..100 {
            let cell_idx = (rng.next_u64() as usize) % NUM_STDCELLS;
            let name = format!("STD_CELL_{cell_idx:03}");
            let x = 200_000 + col * 5200;
            w.write_sref(&name, PointI32::new(x, y), reflect_x, None, None)?;
            stats.srefs += 1;
        }
    }

    // Fill remaining byte budget with multi-layer routing & dummy metal fill rects across 1mm x 1mm die
    let die_span = 1_000_000i32;
    write_metal_fill_until_target(w, rng, target_bytes, die_span, stats)?;
    w.end_structure()?;
    Ok(())
}

fn write_hier_sram<W: io::Write>(
    w: &mut GdsWriter<W>,
    rng: &mut FastRng,
    target_bytes: u64,
    stats: &mut Counts,
) -> io::Result<()> {
    const NUM_STDCELLS: usize = 64;
    write_stdcell_library(w, rng, NUM_STDCELLS, stats)?;

    // 4 sub-macros with dense SRAM AREFs
    for b in 0..4 {
        let name = format!("SRAM_MACRO_{b}");
        w.begin_structure(&name)?;
        stats.cells += 1;
        for sub_x in 0..4 {
            for sub_y in 0..2 {
                let ox = sub_x * 600_000;
                let oy = sub_y * 900_000;
                w.write_aref(
                    "SRAM_BITCELL",
                    512,
                    512,
                    PointI32::new(ox, oy),
                    PointI32::new(ox + 512 * 600, oy),
                    PointI32::new(ox, oy + 512 * 900),
                    false,
                    None,
                    None,
                )?;
                stats.arefs += 1;
            }
        }
        w.end_structure()?;
    }

    // Standard-cell cluster block reused hierarchically
    w.begin_structure("LOGIC_CLUSTER")?;
    stats.cells += 1;
    for row in 0..50 {
        let reflect = (row & 1) == 1;
        let y = row * 2720 + if reflect { 2720 } else { 0 };
        for col in 0..80 {
            let cid = (rng.next_u64() as usize) % NUM_STDCELLS;
            let name = format!("STD_CELL_{cid:03}");
            w.write_sref(&name, PointI32::new(col * 5000, y), reflect, None, None)?;
            stats.srefs += 1;
        }
    }
    w.end_structure()?;

    w.begin_structure("HIER_SOC_TOP")?;
    stats.cells += 1;
    for b in 0..4 {
        let name = format!("SRAM_MACRO_{b}");
        let ox = (b % 2) * 3_500_000;
        let oy = (b / 2) * 2_500_000;
        w.write_sref(&name, PointI32::new(ox, oy), false, None, None)?;
        stats.srefs += 1;
    }
    // 50 clusters => 200,000 hierarchical stdcell instances!
    for cy in 0..10 {
        for cx in 0..5 {
            w.write_sref(
                "LOGIC_CLUSTER",
                PointI32::new(500_000 + cx * 450_000, 500_000 + cy * 160_000),
                false,
                None,
                None,
            )?;
            stats.srefs += 1;
        }
    }
    // Top-level routing & power grid fill until target_bytes
    write_metal_fill_until_target(w, rng, target_bytes, 6_000_000, stats)?;
    w.end_structure()?;
    Ok(())
}

fn write_flat_fill<W: io::Write>(
    w: &mut GdsWriter<W>,
    rng: &mut FastRng,
    target_bytes: u64,
    stats: &mut Counts,
) -> io::Result<()> {
    // Single giant top cell filled with routed metal tracks + tens of millions of dummy fill rects
    // across 16 layers (specifically engineered to exercise intra-cell parallel chunking!).
    w.begin_structure("FLAT_CHIP_TOP")?;
    stats.cells += 1;

    // Power grid straps first (long horizontal/vertical rails)
    let die = 10_000_000i32; // 10 mm x 10 mm at 1 nm DBU
    for i in 0..200 {
        let coord = i * (die / 200);
        w.write_rect(71, 20, RectI32::new(0, coord, die, coord + 4000))?;
        w.write_rect(72, 20, RectI32::new(coord, 0, coord + 4000, die))?;
        stats.rects += 2;
    }

    write_metal_fill_until_target(w, rng, target_bytes, die, stats)?;
    w.end_structure()?;
    Ok(())
}

fn write_curvilinear<W: io::Write>(
    w: &mut GdsWriter<W>,
    rng: &mut FastRng,
    target_bytes: u64,
    stats: &mut Counts,
) -> io::Result<()> {
    w.begin_structure("PHOTONICS_TOP")?;
    stats.cells += 1;

    // Precompute unit 32-gon template for fast curvilinear polygon emission
    const VERTS: usize = 32;
    let mut unit_cos = [0.0f64; VERTS];
    let mut unit_sin = [0.0f64; VERTS];
    for i in 0..VERTS {
        let theta = (i as f64) * std::f64::consts::TAU / (VERTS as f64);
        unit_cos[i] = theta.cos();
        unit_sin[i] = theta.sin();
    }

    let mut pts = [PointI32::new(0, 0); VERTS + 1];
    let die = 8_000_000i32;
    let mut idx = 0u64;
    while w.bytes_written() + 512 < target_bytes {
        let (layer, dt) = STRESS_LAYERS[(idx as usize) % STRESS_LAYERS.len()];
        let cx = rng.range_i32(5000, die - 5000);
        let cy = rng.range_i32(5000, die - 5000);
        if (idx & 3) == 0 {
            // Angled multi-segment waveguide path
            let dx = rng.range_i32(1000, 4000);
            let dy = rng.range_i32(-3000, 3000);
            w.write_path(
                layer,
                dt,
                2,
                320,
                None,
                None,
                &[
                    PointI32::new(cx, cy),
                    PointI32::new(cx + dx, cy + dy),
                    PointI32::new(cx + dx + 2000, cy + dy),
                ],
            )?;
            stats.paths += 1;
        } else {
            let rx = rng.range_i32(400, 2200) as f64;
            let ry = rng.range_i32(400, 2200) as f64;
            for i in 0..VERTS {
                pts[i] = PointI32::new(
                    cx + (rx * unit_cos[i]).round() as i32,
                    cy + (ry * unit_sin[i]).round() as i32,
                );
            }
            pts[VERTS] = pts[0];
            w.write_boundary(layer, dt, &pts, &[])?;
            stats.polys += 1;
        }
        idx += 1;
    }

    w.end_structure()?;
    Ok(())
}

fn write_mega_reticle<W: io::Write>(
    w: &mut GdsWriter<W>,
    rng: &mut FastRng,
    target_bytes: u64,
    stats: &mut Counts,
) -> io::Result<()> {
    // Combines giant hierarchical SRAM AREFs + multi-die flat metal fill up to 5 GiB+
    const NUM_STDCELLS: usize = 32;
    write_stdcell_library(w, rng, NUM_STDCELLS, stats)?;

    w.begin_structure("RETICLE_TOP")?;
    stats.cells += 1;
    for gx in 0..4 {
        for gy in 0..4 {
            let ox = gx * 5_000_000;
            let oy = gy * 5_000_000;
            w.write_aref(
                "SRAM_BITCELL",
                1024,
                1024,
                PointI32::new(ox, oy),
                PointI32::new(ox + 1024 * 600, oy),
                PointI32::new(ox, oy + 1024 * 900),
                false,
                None,
                None,
            )?;
            stats.arefs += 1;
        }
    }
    write_metal_fill_until_target(w, rng, target_bytes, 20_000_000, stats)?;
    w.end_structure()?;
    Ok(())
}

/// Emits tiled spatially-structured metal fill & routing stripes across 16 layers at ~1.5 GB/s.
fn write_metal_fill_until_target<W: io::Write>(
    w: &mut GdsWriter<W>,
    rng: &mut FastRng,
    target_bytes: u64,
    die_span: i32,
    stats: &mut Counts,
) -> io::Result<()> {
    // Emit in spatial tiles with realistic metal pitch so zoom-out density & zoom-in tracks look authentic.
    let tile_grid = 128i32;
    let tile_size = (die_span / tile_grid).max(2000);
    let mut seq = 0u64;

    while w.bytes_written() + 128 < target_bytes {
        let tile_idx = (seq / 64) % ((tile_grid as u64) * (tile_grid as u64));
        let tx = (tile_idx % tile_grid as u64) as i32;
        let ty = (tile_idx / tile_grid as u64) as i32;
        let base_x = tx * tile_size;
        let base_y = ty * tile_size;

        // Emit a batch of 64 rects per tile to keep inner loop branch-light
        for _ in 0..64 {
            if w.bytes_written() + 68 >= target_bytes {
                break;
            }
            let r = rng.next_u64();
            let (layer, dt) = STRESS_LAYERS[(r as usize) & 15];
            let lx = ((r >> 4) as i32).rem_euclid(tile_size - 600);
            let ly = ((r >> 22) as i32).rem_euclid(tile_size - 600);
            let horizontal = ((r >> 40) & 1) == 0;
            let (rw, rh) = if horizontal {
                (
                    200 + (((r >> 41) as i32) & 0x3FF),
                    120 + (((r >> 51) as i32) & 0xFF),
                )
            } else {
                (
                    120 + (((r >> 41) as i32) & 0xFF),
                    200 + (((r >> 51) as i32) & 0x3FF),
                )
            };
            let x0 = base_x + lx;
            let y0 = base_y + ly;
            w.write_rect(layer, dt, RectI32::new(x0, y0, x0 + rw, y0 + rh))?;
            stats.rects += 1;
            seq += 1;
        }
    }
    Ok(())
}
