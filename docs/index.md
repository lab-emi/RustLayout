---
title: RustLayout — Pure-Rust GPU GDSII/OASIS Layout Viewer, Custom Analog Editor, 3-PDK PCells & Exact-DBU XOR
description: Clean-room pure-Rust wgpu GDSII/OASIS IC layout viewer and custom analog/RF layout editor: 120-400+ FPS Retina GPU rendering, 3-PDK DRC-0/RCX-verified PCells, SDL/ECO, A* router, Tier 2 LEF export, 0.048 ms .rlay cache, and 20/20 KLayout-parity exact-DBU XOR.
---

# RustLayout

Clean-room, 100% pure-Rust, GPU-accelerated **GDSII / `.gds.gz` / SEMI P39 OASIS** IC layout viewer, **editable custom analog/RF layout workbench** (`.rlayout` IR, clean-room 3-PDK PCells, two-tier live DRC, non-destructive SDL/ECO, multi-layer A* routing, deterministic GDSII streamout, and Tier 2 LEF `abstract-export`), zero-copy `.rlay` spatial cache, **exact-DBU geometric XOR verifier** (`20/20` KLayout mutants), **55 ms 4K renderer**, and **`rustlayout.overlay.v1` / `rusteda.focus.v1`** signoff & cross-probing engine.

[All RustEDA modules](https://lab-emi.github.io/RustEDA/) · [Benchmarks](benchmarks.md) · [Architecture](architecture.md) · [Repository](https://github.com/lab-emi/RustLayout)

![RustLayout desktop workbench displaying a real IHP SG13G2 128-Kbit SRAM + BIST macro at 532 FPS](assets/rustlayout-ui-showcase.png)

*Real silicon IHP SG13G2 128-Kbit SRAM + BIST macro (`RM_IHPSG13_1P_2048x64_c2_bm_bist.gds`) rendered in RustLayout on Apple Metal — live 532 FPS (1.88 ms/frame), 32×32 GPU stipple fills, expanded cell hierarchy, shape inspector, minimap, magnetic ruler, and desktop menu bar.*

## Key Capabilities

- **120–400+ FPS Retina GPU rendering + Rayon CPU rasterizer (`--device auto`)**: Vertex-pulled `16 B/rect` storage buffers, Hilbert 4-wide `BvhNode4` HLOD, native GPU `SREF`/`AREF` instancing, `< 1.7 ms` per-layer cached visibility/color toggles, BindGroup & `XorDiffCache` reuse (**1.92× P50 / 3.77× max tail** reduction on XOR diff), GPU pan tile-shift, and hard-capped LRU VRAM streaming (`≤ 512 MiB` even on 5 GiB layouts). A built-in pure-Rust Rayon CPU rasterizer (`98.87%` IoU vs Metal) makes single-frame CLI `render` **3.2× faster** (`69.2 ms` vs `231.8 ms` cold GPU) and guarantees headless CI execution on hosts with no GPU adapter under `--device auto` (default).
- **Exact-DBU Geometric XOR (`--exact-dbu`) & `rustlayout.overlay.v1` Signoff Heatmaps**: Catches **20 / 20** KLayout-verified mutants with exact `DBU²` area parity (`0.246 s` on `100 MiB` perturbed SoC), renders headless 4K PNGs in **55.1 ms**, and composites DRC (`RustDRC`), LVS (`RustLVS`), IR-drop/EM (`RustROAD`), and parasitic (`RustRCX`) heatmaps directly onto GDSII/OASIS.
- **Native multi-touch trackpad & desktop CAD UX**: Cursor-anchored macOS trackpad pinch-to-zoom, smooth scroll/pan damping, crisp HiDPI rendering, 0% idle CPU/GPU (`ControlFlow::Wait`), full desktop menu bar (`File`, `Edit`, `View`, `Layers`, `Tools`, `Diff`, `Window`, `Help`), magnetic corner/midpoint/edge-snapping rulers, and KLayout hotkeys.
- **5–13× faster multi-format ingestion & `0.048 ms` zero-copy reopen**: Parallel `pread` GDSII (0.49×–0.61× RAM), pure-Rust `.gds.gz`, clean-room SEMI P39 OASIS (`.oas`) with parallel `CBLOCK` inflation, and 64-byte-aligned `.rlay` mmap spatial caches.
- **Editable `.rlayout` IR, 3-PDK PCells, Live DRC, SDL/ECO & Tier 2 LEF Export**: Supports interactive and CLI-scriptable (`rustlayout edit --ops --base-rev`, byte-identical GUI == CLI) layout editing with 512-step undo/redo and `0`-DBU XOR GDSII export (`GdsWriter`). Clean-room 3-PDK PCell grids (`IHP SG13G2`, `SKY130A`, `GF180MCU D`) pass **100% real `RustDRC` (`0` violations) and `RustRCX` recovery**, paired with non-destructive SDL ECO (`68/68` unrelated records byte-identical), multi-layer A* routing, `rustlayout abstract-export` contract conformance, and bi-directional `rusteda.focus.v1` cross-probing with `RustSchem` and `RustEDA Studio`.
- **100% pure Rust, zero C/C++ FFI**: Workspace-wide `#![deny(unsafe_code)]`, explicit hostile-input resource caps, shared with `RustDRC`, verified 100% geometric parity vs. KLayout 0.30.13, and zero panics across 800+ mutated GDS/OASIS fuzz cases.

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/rustlayout-banner.svg">
  <img src="assets/rustlayout-banner.gif" alt="RustLayout pipeline: GDSII, gzipped GDSII, SEMI P39 OASIS and zero-copy RLAY inputs indexed into Hilbert 4-wide BVH trees and rendered by wgpu with HLOD, mask caching, and real-time GPU XOR diff" width="1200">
</picture>

## Verified Performance Highlights

Paired quiet-host same-host runs on Apple M6 (12 cores, 32 GiB RAM, Metal) recorded in [receipt.json](benchmarks/receipt.json):

| Benchmark | Compute / GPU | Size | RustLayout | KLayout 0.30.13 | Delta |
| --- | --- | --- | ---: | ---: | --- |
| **`sky130_fd_sc_hd.gds`** cold parse & RSS | **CPU (0% GPU)** | 4.0 MiB | **2.23 ms** / **24.0 MiB** | 7.26 ms / 348.3 MiB | **3.26× faster**, **14.5× less RAM** |
| **`curvilinear_500mb.gds`** cold parse | **CPU (0% GPU)** | 512 MiB | **148.83 ms** | 1,888.86 ms | **12.69× faster** |
| **`hier_sram_1gb.gds`** cold parse & RSS | **CPU (0% GPU)** | 1.0 GiB | **143.26 ms** / **604.5 MiB** | 1,137.39 ms / 933.8 MiB | **7.94× faster**, **35% less RAM** |
| **`flat_fill_2gb.gds`** cold parse & RSS | **CPU (0% GPU)** | 2.0 GiB | **276.25 ms** / **1,247.9 MiB** | 2,438.02 ms / 1,558.5 MiB | **8.83× faster**, **20% less RAM** |
| **`mega_5gb.gds`** cold parse & RSS | **CPU (0% GPU)** | 5.0 GiB | **1,414.19 ms** / **2,497.0 MiB** | 6,523.98 ms / 3,580.9 MiB | **4.61× faster**, **30% less RAM** |
| **`flat_fill_2gb`** warm `.rlay` reopen | **CPU (0% GPU)** | 555 MiB | **0.048 ms** | — | Zero-copy mmap reopen |
| **`flat_fill_2gb`** headless 4K PNG | **Apple M6 Metal GPU** | 2.0 GiB | **0.814 s** cold / **0.073 s** warm | 7.355 s | **9.03× cold** / **101.2× warm** |
| **`hier_sram_1gb`** Retina 3K flythrough | **Apple M6 Metal GPU** | 1.0 GiB | **2.50 ms** P50 (**400 FPS**) | — | **1.64 ms** layer toggle · 73 MiB VRAM |
| **`soc_100mb`** Retina GPU XOR Diff | **Apple M6 Metal GPU** | 100 MiB | **14.95 ms** P50 (**66.9 FPS**) | — | **1-DBU exact** perturbation detection |

## Documentation

- [Architecture](architecture.md) — Crate graph, two-phase parallel GDS/OASIS ingestion, Hilbert 4-wide BVH + HLOD, 16-bit integer-split WGSL rendering, and desktop workbench design.
- [Benchmark Report](benchmarks.md) — Full paired parse, indexing, 4K headless PNG, 600–1,000 frame Retina flythrough, VRAM cap, and parity receipts.

## Known Limits

- RustLayout supports `.rlayout` editing, 3-PDK PCells, SDL/ECO, A* routing, deterministic GDSII streamout, and Tier 2 LEF export while orchestrating `RustDRC`, `RustLVS`, and `RustRCX` via `rustlayout check`; OASIS (`.oas`) remains read-only input, and official foundry tapeout signoff still uses the foundry's rule decks.
- Dense all-curvilinear workloads (`curvilinear_500mb`) warm up chunked polygon triangulation at `16.22 ms` P50 (`62 FPS`, `892 MiB` peak VRAM) versus `2.50–2.82 ms` P50 on rectangular SRAM/metal layouts.
- Published timings reflect a single Apple M6 (Metal) quiet host; Vulkan/DX12 throughput depends on platform GPU drivers.
