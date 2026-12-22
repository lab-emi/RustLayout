---
title: RustLayout — Pure-Rust GPU GDSII/OASIS Layout Viewer, Custom Analog Editor, 3-PDK PCells & Exact-DBU XOR
description: Clean-room pure-Rust wgpu GDSII/OASIS IC layout viewer and custom analog/RF layout editor: 272-289 FPS Retina GPU rendering, 3-PDK DRC-0/RCX-verified PCells, SDL/ECO, A* router, Tier 2 LEF export, 0.099 ms .rlay cache, and 20/20 KLayout-parity exact-DBU XOR.
---

# RustLayout

Clean-room, 100% pure-Rust, GPU-accelerated **GDSII / `.gds.gz` / SEMI P39 OASIS** IC layout viewer, **editable custom analog/RF layout workbench** (`.rlayout` IR, clean-room 3-PDK PCells, two-tier live DRC, non-destructive SDL/ECO, multi-layer A* routing, deterministic GDSII streamout, and Tier 2 LEF `abstract-export`), zero-copy `.rlay` spatial cache, **exact-DBU geometric XOR verifier** (`20/20` KLayout mutants), **headless 4K CPU renderer**, and **`rustlayout.overlay.v1` / `rusteda.focus.v1`** signoff & cross-probing engine.

[All RustEDA modules](https://lab-emi.github.io/RustEDA/) · [Benchmarks](benchmarks.md) · [Architecture](architecture.md) · [Repository](https://github.com/lab-emi/RustLayout)

![RustLayout desktop workbench displaying a real IHP SG13G2 128-Kbit SRAM + BIST macro at 532 FPS](assets/rustlayout-ui-showcase.png)

*Real silicon IHP SG13G2 128-Kbit SRAM + BIST macro (`RM_IHPSG13_1P_2048x64_c2_bm_bist.gds`) rendered in RustLayout on Apple Metal — live 532 FPS (1.88 ms/frame), 32×32 GPU stipple fills, expanded cell hierarchy, shape inspector, minimap, magnetic ruler, and desktop menu bar.*

## Key Capabilities

- **272–289 FPS Retina GPU rendering + Rayon CPU rasterizer (`--device auto`)**: Vertex-pulled `16 B/rect` storage buffers, Hilbert 4-wide `BvhNode4` HLOD, native GPU `SREF`/`AREF` instancing, `< 1.6 ms` per-layer cached visibility/color toggles, BindGroup & `XorDiffCache` reuse, GPU pan tile-shift, and hard-capped LRU VRAM streaming (`≤ 512 MiB` cap). A built-in pure-Rust Rayon CPU rasterizer (`12/12` KLayout pixel-parity checks passing) runs single-frame CLI `render` on CPU under `--device auto` (default) and guarantees headless CI execution on hosts with no GPU adapter.
- **Exact-DBU Geometric XOR (`--exact-dbu`) & `rustlayout.overlay.v1` Signoff Heatmaps**: Catches **20 / 20** KLayout-verified mutants with exact `DBU²` area parity, runs real-time Retina GPU XOR at **`111.1 FPS`** (`9.00 ms` P50), and composites DRC (`RustDRC`), LVS (`RustLVS`), IR-drop/EM (`RustROAD`), and parasitic (`RustRCX`) heatmaps directly onto GDSII/OASIS.
- **Native multi-touch trackpad & desktop CAD UX**: Cursor-anchored macOS trackpad pinch-to-zoom, smooth scroll/pan damping, crisp HiDPI rendering, 0% idle CPU/GPU (`ControlFlow::Wait`), full desktop menu bar (`File`, `Edit`, `View`, `Layers`, `Tools`, `Diff`, `Window`, `Help`), magnetic corner/midpoint/edge-snapping rulers, and KLayout hotkeys.
- **1.34×–11.95× faster multi-format ingestion & `0.099 ms` zero-copy reopen**: Parallel `pread` GDSII (`0.57×–0.61×` file size RAM on 1–5 GiB layouts), pure-Rust `.gds.gz`, clean-room SEMI P39 OASIS (`.oas`) with parallel `CBLOCK` inflation, and 64-byte-aligned `.rlay` mmap spatial caches.
- **Editable `.rlayout` IR, 3-PDK PCells, Live DRC, SDL/ECO & Tier 2 LEF Export**: Supports interactive and CLI-scriptable (`rustlayout edit --ops --base-rev`, byte-identical GUI == CLI) layout editing with 512-step undo/redo and `0`-DBU XOR GDSII export (`GdsWriter`). Clean-room 3-PDK PCell grids (`IHP SG13G2`, `SKY130A`, `GF180MCU D`) pass **100% real `RustDRC` (`0` violations) and `RustRCX` recovery**, paired with non-destructive SDL ECO (`68/68` unrelated records byte-identical), multi-layer A* routing, `rustlayout abstract-export` contract conformance, and bi-directional `rusteda.focus.v1` cross-probing with `RustSchem` and `RustEDA Studio`.
- **100% pure Rust, zero C/C++ FFI**: Workspace-wide `#![deny(unsafe_code)]`, explicit hostile-input resource caps, shared with `RustDRC`, verified 100% geometric parity vs. KLayout 0.30.13 (`11/11` format parity + `12/12` pixel parity), and zero panics across 800+ mutated GDS/OASIS fuzz cases.

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/rustlayout-banner.svg">
  <img src="assets/rustlayout-banner.gif" alt="RustLayout pipeline: GDSII, gzipped GDSII, SEMI P39 OASIS and zero-copy RLAY inputs indexed into Hilbert 4-wide BVH trees and rendered by wgpu with HLOD, mask caching, and real-time GPU XOR diff" width="1200">
</picture>

## Verified Performance Highlights

Fair same-host runs on Apple M6 (12 cores, 32 GiB RAM, macOS 27.3, Metal, 2026-12-22) against `KLayout 0.30.13` (`klayout -b`, 12 drawing threads) recorded in [receipt.json](benchmarks/receipt.json):

| Benchmark | Compute / GPU | Size | RustLayout | KLayout 0.30.13 | Delta |
| --- | --- | --- | ---: | ---: | --- |
| **`sky130_fd_sc_hd.gds`** cold parse & RSS | **CPU (0% GPU)** | 4.0 MiB | **2.37 ms** / **22.4 MiB** | 6.94 ms / 343.2 MiB | **2.93× faster**, **15.3× less RAM** |
| **`curvilinear_500mb.gds`** cold parse | **CPU (0% GPU)** | 512 MiB | **149.47 ms** | 1,786.20 ms | **11.95× faster** (`1,242` vs `896 MiB`) |
| **`hier_sram_1gb.gds`** cold parse & RSS | **CPU (0% GPU)** | 1.0 GiB | **138.37 ms** / **607.2 MiB** | 1,001.11 ms / 927.5 MiB | **7.24× faster**, **35% less RAM** |
| **`flat_fill_2gb.gds`** cold parse & RSS | **CPU (0% GPU)** | 2.0 GiB | **278.27 ms** / **1,247.5 MiB** | 2,171.33 ms / 1,555.1 MiB | **7.80× faster**, **20% less RAM** |
| **`mega_5gb.gds`** cold parse & RSS | **CPU (0% GPU)** | 5.0 GiB | **725.54 ms** / **2,893.1 MiB** | 5,600.20 ms / 3,607.4 MiB | **7.72× faster**, **20% less RAM** |
| **`flat_fill_2gb`** warm `.rlay` reopen | **CPU (0% GPU)** | 555 MiB | **0.099 ms** | — | Zero-copy mmap reopen |
| **`soc_100mb`** headless 4K PNG (`exact` / `merged-2px`) | **CPU (0% GPU)** | 100 MiB | **0.201 / 0.117 s** GDS (`0.161 / 0.076 s` `.rlay`) | 1.422 s (12T) | **7.08×–12.1×** GDS (`4.38×–7.48×` excl. KL startup) |
| **`flat_fill_2gb`** headless 4K PNG (`exact` / `merged-2px`) | **CPU (0% GPU)** | 2.0 GiB | **0.856 / 0.671 s** GDS (`0.291 / 0.080 s` `.rlay`) | 4.068 s (12T) | **4.75×–6.07×** GDS / **14.0×–50.9×** `.rlay` |
| **`flat_fill_2gb` / `hier_sram_1gb`** Retina 3K flythrough | **Apple M6 Metal GPU** | 2.0 / 1.0 GiB | **3.46 ms (`289 FPS`)** / **3.68 ms (`272 FPS`)** | — | **1.43 / 1.57 ms** layer toggle · 136 / 72 MiB VRAM |
| **`soc_100mb`** Retina GPU XOR Diff | **Apple M6 Metal GPU** | 100 MiB | **9.00 ms** P50 (**111.1 FPS**) | — | **1-DBU exact** perturbation detection |

## Documentation

- [Architecture](architecture.md) — Crate graph, two-phase parallel GDS/OASIS ingestion, Hilbert 4-wide BVH + HLOD, 16-bit integer-split WGSL rendering, and desktop workbench design.
- [Benchmark Report](benchmarks.md) — Full paired parse, indexing, fair 4K headless PNG (exact & merged-2px, with/without KLayout startup), 300–1,000 frame Retina flythrough, VRAM cap, and parity receipts.

## Known Limits

- RustLayout supports `.rlayout` editing, 3-PDK PCells, SDL/ECO, A* routing, deterministic GDSII streamout, and Tier 2 LEF export while orchestrating `RustDRC`, `RustLVS`, and `RustRCX` via `rustlayout check`; OASIS (`.oas`) remains read-only input, and official foundry tapeout signoff still uses the foundry's rule decks.
- Dense all-curvilinear workloads (`curvilinear_500mb`) warm up chunked polygon triangulation at `14.40 ms` P50 (`69 FPS`, `883 MiB` peak VRAM) and use more parse RAM (`1,242` vs `896 MiB`) than KLayout versus `3.46–3.68 ms` P50 on rectangular SRAM/metal layouts.
- Published timings reflect a single Apple M6 (Metal) host; Vulkan/DX12 throughput depends on platform GPU drivers.
