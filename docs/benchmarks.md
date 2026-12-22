# RustLayout Benchmark Report

All figures in this report are recorded directly from reproducible same-host runs on this Apple M6 machine (2026-12-22) and committed in [docs/benchmarks/receipt.json](benchmarks/receipt.json).

## Environment &amp; Fair-Comparison Method

- **Host**: Apple M6 (`arm64`, 12 logical cores, 32.0 GiB unified RAM), `Darwin 27.3.0`
- **GPU Backend**: Apple M6 (`Metal` via `wgpu 30.0.2`)
- **Compiler**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` (`--release`, thin LTO, `codegen-units = 1`)
- **Black-Box Oracle**: `KLayout 0.30.13` (`klayout -b`, read-only layout, single file load per run, 12 drawing threads)
- **Methodology**: One untimed warm-up plus 3 alternating timed blocks (`RustLayout` / `KLayout`) via `benchmarks/run_campaign.py` on warm page cache; peak process RSS measured externally via `/usr/bin/time -l`. KLayout's standalone startup overhead (`0.55 s`, `339.1 MiB` RSS) is measured separately so 4K render speedups are reported both including and excluding KLayout startup.

## 1. Parse Speed &amp; Peak Memory vs. KLayout 0.30.13 (`CPU, 0% GPU`)

*Note:* KLayout's GDSII reader is single-threaded while `RustLayout`'s two-phase `pread` parser uses all cores.

| Layout | Size | Cells | RustLayout Parse | KLayout Load | Speedup | RustLayout RSS | KLayout RSS | RSS / File |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `sky130_fd_sc_hd` (SKY130A) | 4.00 MiB | 446 | **2.37 ms** | 6.94 ms | **2.93×** | **22.4 MiB** | 343.2 MiB | — |
| `ihp_sg13g2_stdcell` (IHP SG13G2) | 0.60 MiB | 84 | **0.41 ms** | 1.15 ms | **2.83×** | **8.9 MiB** | 339.5 MiB | — |
| `gf180mcu_fd_sc_mcu7t5v0` (GF180MCU) | 1.38 MiB | 229 | **0.95 ms** | 2.43 ms | **2.55×** | **13.6 MiB** | 340.6 MiB | — |
| `rustroad_combined` | < 0.01 MiB | 5 | **0.11 ms** | 0.15 ms | **1.34×** | **7.2 MiB** | 338.9 MiB | — |
| `soc_100mb` (hierarchical SoC) | 100 MiB | 35 | **18.23 ms** | 97.55 ms | **5.35×** | **164.9 MiB** | 373.4 MiB | 1.65× |
| `curvilinear_500mb` (32-vtx curves) | 512 MiB | 1 | **149.47 ms** | 1,786.20 ms | **11.95×** | 1,242.0 MiB | **896.1 MiB** | 2.43× |
| `hier_sram_1gb` (SRAM AREFs + 200k SREFs) | 1.0 GiB | 71 | **138.37 ms** | 1,001.11 ms | **7.24×** | **607.2 MiB** | 927.5 MiB | **0.59×** |
| `flat_fill_2gb` (33.55M fill rects) | 2.0 GiB | 1 | **278.27 ms** | 2,171.33 ms | **7.80×** | **1,247.5 MiB** | 1,555.1 MiB | **0.61×** |
| `mega_5gb` (5 GiB mixed reticle) | 5.0 GiB | 34 | **725.54 ms** | 5,600.20 ms | **7.72×** | **2,893.1 MiB** | 3,607.4 MiB | **0.57×** |

## 2. Cold Hilbert 4-Wide BVH + HLOD Indexing &amp; Zero-Copy `.rlay` Warm Cache (`CPU, 0% GPU`)

| Layout | GDS Size | `.rlay` Size | Cold Load + Index | Index Peak RSS | Warm `.rlay` Open | Full-Die HLOD Query |
| --- | --- | --- | --- | --- | --- | --- |
| `soc_100mb` | 100 MiB | 28.5 MiB | **43.37 ms** | 193.3 MiB | **2.162 ms** | 0.635 ms (47.3k items) |
| `hier_sram_1gb` | 1.0 GiB | 277.8 MiB | **290.46 ms** | 961.4 MiB (`0.94×`) | **0.816 ms** | 3.531 ms (232.5k items) |
| `flat_fill_2gb` | 2.0 GiB | 554.7 MiB | **560.42 ms** | 1,945.2 MiB (`0.95×`) | **0.099 ms** | **0.479 ms** (25.5k items) |
| `mega_5gb` | 5.0 GiB | 1,386.8 MiB | **1,443.15 ms** | 4,804.4 MiB (`0.94×`) | **0.186 ms** | **0.001 ms** (7 items) |

## 3. Headless 4K (`3840×2160`) PNG Render vs. KLayout 0.30.13 (`CPU, 0% GPU`)

Both tools render the exact same database-unit window. `RustLayout` runs `--device auto` (selecting its 12T Rayon CPU rasterizer) in two modes: **exact** (same geometry detail as KLayout) and **merged-2px** (merging sub-2-pixel shapes, faster but visually simplified), both from GDS and from a prebuilt `.rlay` cache (KLayout has no `.rlay` cache and always starts from GDS). Parenthesized ratios exclude KLayout's `0.55 s` process startup overhead (but not RustLayout's):

| Layout | KLayout Wall (Load + Draw, 12T) | RustLayout Exact (GDS / `.rlay`) | RustLayout Merged-2px (GDS / `.rlay`) | Exact Speedup (excl. KL startup) | Merged-2px Speedup (excl. KL startup) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `soc_100mb` | `1.422 s` (`0.10 + 0.78 s`) | **0.201 s** / **0.161 s** | **0.117 s** / **0.076 s** | **7.08×** (`4.38×`) / **8.81×** (`5.45×`) | **12.1×** (`7.48×`) / **18.8×** (`11.6×`) |
| `flat_fill_2gb` | `4.068 s` (`2.22 + 1.28 s`) | **0.856 s** / **0.291 s** | **0.671 s** / **0.080 s** | **4.75×** (`4.09×`) / **14.0×** (`12.1×`) | **6.07×** (`5.23×`) / **50.9×** (`43.9×`) |

## 4. Retina (`3024×1964`) Interactive GPU Flythrough &amp; Layer-Toggle Latency (`Apple M6 Metal GPU`)

Scripted full-die pan + continuous logarithmic zoom down to 100 nm + rapid layer visibility toggling (`--lod-px 2.0`):

| Layout | Frames | P50 Frame | P95 Frame | P99 Frame | Max Frame | Toggle P50 | Peak / Cap VRAM |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `flat_fill_2gb` (2 GiB) | 600 | **3.46 ms** (289 FPS) | **7.94 ms** (126 FPS) | 8.49 ms | **9.93 ms** | **1.43 ms** | 136 / 1,024 MiB |
| `hier_sram_1gb` (1 GiB) | 600 | **3.68 ms** (272 FPS) | **9.50 ms** (105 FPS) | 13.73 ms | **21.27 ms** | **1.57 ms** | 72 / 1,024 MiB |
| `curvilinear_500mb` (512 MiB) | 300 | **14.40 ms** (69 FPS) | 67.29 ms | 78.26 ms | 82.60 ms | **0.54 ms** | 883 / 1,024 MiB |
| `mega_5gb` (5 GiB, 512 MiB cap)¹ | 1,000 | **1.22 ms** (820 FPS) | **2.22 ms** | 2.53 ms | **2.95 ms** | **0.35 ms** | **1.0 / 512 MiB** |

¹ *Scope note:* In `mega_5gb`'s full-die HLOD overview, density merging collapses the hierarchy to `7` draw items (`1.0 MiB` VRAM), so that flythrough demonstrates HLOD responsiveness rather than VRAM eviction pressure.

## 5. Visual Pixel Parity, Format Parity &amp; Real-Time GPU XOR Diff

- **KLayout Visual Pixel Parity (`benchmarks/verify_phase3_render.py`)**: All 6 canonical fixtures (`01`–`06`) pass for BOTH GPU and CPU renderers (`12/12` checks) with **`interior_diff_gt1px = 0`** and **`boundary_1px_iou = 1.00000`** (`06_extreme_100mm_zoom` achieves `raw_iou = 1.00000` on GPU at `(100_000_000, 100_000_000)` DBU).
- **Multi-Format Parity (`benchmarks/verify_phase6_formats_and_xor.py`)**: 100% geometric parity across all 11 layouts (`7` canonical fixtures + `combined` + `SKY130A`, `IHP SG13G2`, `GF180MCU D`) for `.oas` and `.gds.gz`.
- **Real-Time Retina GPU Visual XOR Diff**: **`9.00 ms` P50 (`111.1 FPS`)** / `19.31 ms` P95 at `3024×1964` on `soc_100mb.gds`, accurately isolating an injected 1-DBU perturbation (`1,430` diff pixels).

## Reproducing

```bash
cargo build --release -p rustlayout-cli -p rustlayout-benchgen
# Writes a scratch receipt; --sections and --layouts select parts of the campaign
python3 benchmarks/run_campaign.py
# Refreshes the receipt behind this page
python3 benchmarks/run_campaign.py --out docs/benchmarks/receipt.json
```

The script finds `klayout` through `$KLAYOUT_BIN`, `PATH` or `~/bin`, and the PDKs through `$RUSTEDA_SKY130_ROOT`, `$RUSTEDA_IHP_ROOT`, `$RUSTEDA_GF180_ROOT`, `$PDK_ROOT` or `~/pdks`. The generated layouts need about 12 GiB in `bench-artifacts/`.
