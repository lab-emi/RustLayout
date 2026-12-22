<p align="center">
  <img src="docs/assets/rustlayout-wordmark.svg" alt="RustLayout — GPU-accelerated GDSII/OASIS viewer" width="360">
</p>

<p align="center">
  <strong>Clean-room, 100% pure-Rust, GPU-accelerated GDSII / OASIS IC layout viewer, editable custom analog/RF layout workbench (3-PDK PCells, live DRC, SDL/ECO, A* router &amp; Tier 2 LEF export), exact-DBU geometric XOR verifier &amp; signoff heatmap overlay engine.</strong><br>
  272–289 FPS Retina GPU (1–2 GiB) · 1.34×–11.95× parse · 4.75×–14.0× exact / 6.07×–50.9× merged 4K PNG vs KLayout · 3-PDK + RF PCells &amp; EM ports · 0-DBU XOR GDS export · 20/20 KLayout XOR · 0.10 ms <code>.rlay</code> cache<br><br>
  <a href="https://lab-emi.github.io/RustEDA/modules/rustlayout/">Documentation</a> ·
  <a href="https://github.com/lab-emi/RustEDA">RustEDA Suite</a> ·
  <a href="docs/benchmarks.md">Benchmarks</a> ·
  <a href="docs/architecture.md">Architecture</a> ·
  <a href="LICENSE">Apache-2.0</a>
</p>

<p align="center">
  <img src="docs/assets/rustlayout-ui-showcase.png" alt="RustLayout Signal Forge v2 desktop workbench rendering a real IHP SG13G2 128-Kbit SRAM + BIST GDSII macro at 532 FPS (1.88 ms/frame) with 32x32 GPU stipples, expanded cell hierarchy, layer properties, inspector, minimap, magnetic ruler, and desktop menu bar" width="1200">
  <br>
  <em>Real silicon IHP SG13G2 128-Kbit SRAM + BIST macro (<code>RM_IHPSG13_1P_2048x64_c2_bm_bist.gds</code>) rendered in RustLayout on Apple Metal — live 532 FPS (1.88 ms/frame), 32×32 GPU stipple patterns, expanded cell hierarchy, shape inspector, minimap, and magnetic ruler.</em>
</p>

## Why RustLayout

Legacy IC layout viewers stall for seconds on multi-gigabyte tapeout files, drop frames on Retina displays, treat laptop trackpads like scroll-wheel mice, and carry heavy C++/Qt/Python stacks. **RustLayout** is built from scratch in **100% pure Rust** (`#![deny(unsafe_code)]`, zero C/C++ FFI) around modern `wgpu` GPU rendering and human-first desktop ergonomics:

- **Ultra-High-Performance GPU Rendering (272–289 FPS on 1–2 GiB) + Pure-Rust Rayon CPU Rasterizer &amp; `--device auto`**: Vertex-pulled `16 B/rect` storage slabs, 32-bit Hilbert spatial sorting, 128-byte 4-wide `BvhNode4` with non-inflating density HLOD, native GPU `SREF`/`AREF` instancing, per-layer `RG8Unorm` mask caching, and cached BindGroups / `XorDiffCache` deliver **3.46–3.68 ms P50 (272–289 FPS)** at Retina `3024×1964` on 1–2 GiB layouts, **`1.43–1.57 ms` layer toggles**, GPU pan tile-shift, and hard-capped LRU VRAM streaming. For single-frame headless CLI `render` and GPU-less CI hosts, a built-in **Rayon multi-threaded CPU rasterizer** (`cpu_raster.rs`) avoids GPU cold-init; `--device auto` (default, honoring `$RUSTEDA_DEVICE`) automatically picks CPU for single-frame `render` and Metal/Vulkan GPU for multi-frame `bench`/`view`, falling back safely to CPU whenever no GPU adapter is present.
- **Native Multi-Touch Trackpad &amp; Modern CAD Ergonomics**: Built directly on `winit` + `wgpu` + `egui_dock` with **cursor-anchored macOS trackpad pinch-to-zoom**, buttery smooth two-finger pan/scroll with exponential camera damping, crisp HiDPI/Retina scaling, **0% idle CPU/GPU (`ControlFlow::Wait`)**, a full desktop menu bar (`File`, `Edit`, `View`, `Layers`, `Tools`, `Diff`, `Window`, `Help`) with native OS file/export dialogs, recent files, magnetic corner/midpoint/edge-snapping rulers, and familiar KLayout hotkeys (`F`, `G`, `R`, `S`, `Z`, `0..9`, `*`, `[`/`]`, `Cmd/Ctrl+K`).
- **1.34×–11.95× Faster Multi-Format Parsing Across All 9 Benchmarks &amp; `0.10 ms` Zero-Copy Reopen**: Two-phase parallel `pread` GDSII ingestion (keeping peak RAM at **0.57×–0.61× file size** on `1–5 GiB` files), pure-Rust `.gds.gz` decompression, and a clean-room **SEMI P39 OASIS (`.oas`)** parser with parallel `CBLOCK` inflation and unexpanded `AREF` mapping. Save once to a 64-byte-aligned `.rlay` cache to reopen a **2 GiB chip in `0.099 ms`** and a **5 GiB chip in `0.186 ms`**.
- **Exact-DBU Geometric XOR (`--exact-dbu`) &amp; `111.1 FPS` GPU Visual Diff**: Exact scanline geometric XOR catches **20 / 20** KLayout-verified mutants with exact `DBU²` area parity, complementing live GPU visual diff (`A \ B` Copper, `B \ A` Mint) at **111.1 FPS (`9.00 ms` P50)** on Retina 3K (`soc_100mb.gds`) with `1.00000` IoU at `100 nm` zoom across `±500 mm` wafers (`±10⁹` DBU).
- **Signoff Heatmap, Violation Overlay Compositing (`rustlayout.overlay.v1`) &amp; Bi-Directional Semantic Cross-Probing (`rusteda.focus.v1`)**: Composites DRC markers (`RustDRC`), LVS mismatch coordinates (`RustLVS`), IR-drop/EM heatmaps (`RustROAD`), and parasitic hotspots (`RustRCX`) directly onto GDSII/OASIS layouts, and exchanges semantic `rusteda.focus.v1` focus targets (`Instance`, `Net`, `Pin`, `DrcMarker`, `LvsMismatch`) bi-directionally with `RustSchem` and `RustEDA Studio`.
- **Editable Custom Analog/RF Layout (`.rlayout`), Clean-Room 3-PDK + RF PCells, EM Ports, RF Router, Live DRC, SDL/ECO &amp; Tier 2 LEF Export**: Features a deterministic editable IR (`rustlayout-edit`) with 512-step undo/redo, exact `0`-DBU XOR GDSII streamout (`rustlayout-gds::GdsWriter`), and **byte-identical GUI == CLI op-journal replay** (`rustlayout edit --ops --base-rev`). Clean-room 3-PDK + RF PCell grids (`rustlayout-pcell` for **IHP SG13G2**, **SKY130A**, and **GF180MCU D** — MOSFETs, dual-gate/guard-ring RF MOS, MIM/MOM caps, varactors, poly resistors, guard rings, via arrays, spiral inductors/transformers/stubs, and IHP `npn13G2`/`npn13G2l`/`npn13G2v` HBTs) pass **100% real `RustDRC` (0 violations) and `RustRCX` recovery**, with native EM port export (`export-ports`, `export-coupled-gds`) and RF routing (`rustlayout-route`) feeding `RustEMS` and `rusteda flow rf-extract`. Includes two-tier live DRC, non-destructive SDL/ECO, and `rustlayout abstract-export` (`rustlayout-lef`) Tier 2 LEF conformance.
- **Full KLayout `.lyp` Fidelity, `RustDRC` Shared Foundation & Safety by Construction**: Parses and exports KLayout `.lyp` XML with 32×32 screen-space stipple bitmasks plus built-in open-PDK presets (`SKY130A`, `IHP SG13G2`, `GF180MCU D`). Its `rustlayout-core` and `rustlayout-gds` crates also power `RustDRC`'s exact-DBU layout ingestion. Verified **100% geometric parity vs. KLayout 0.30.13** with zero panics across 800+ mutated GDS/OASIS fuzz cases.

---

## Verified Performance vs. KLayout 0.30.13

All measurements come from paired alternating same-host runs on Apple M6 (12 cores, 32 GiB RAM, macOS 27.3, Metal, 2026-12-22) committed in [docs/benchmarks/receipt.json](docs/benchmarks/receipt.json) — where KLayout 0.30.13 reads each file once into a read-only layout and draws with 12 threads, and both exact and sub-2px-merged RustLayout renders are shown alongside KLayout's `0.55 s` startup cost. See [Benchmark Report](docs/benchmarks.md) for all 9 parse rows and full tables:

| Benchmark (paired same-host 2026-12-22 receipt) | Compute / GPU | Size | RustLayout | KLayout 0.30.13 (read-only, 12T) | RustLayout delta |
| --- | --- | --- | ---: | ---: | --- |
| **`sky130_fd_sc_hd.gds`** parse &amp; RSS | **CPU (0% GPU)** | 4.0 MiB | **2.37 ms** / **22.4 MiB** | 6.94 ms / 343.2 MiB | **2.93× faster**, **15.3× less RAM** |
| **`ihp_sg13g2_stdcell.gds` / `gf180mcu`** parse | **CPU (0% GPU)** | 0.6 / 1.4 MiB | **0.41 / 0.95 ms** | 1.15 / 2.43 ms | **2.83× / 2.55× faster** |
| **`soc_100mb.gds`** parse | **CPU (0% GPU)** | 100 MiB | **18.23 ms** | 97.55 ms | **5.35× faster** |
| **`curvilinear_500mb.gds`** parse | **CPU (0% GPU)** | 512 MiB | **149.47 ms** | 1,786.20 ms | **11.95× faster** (`1,242` vs `896 MiB` RSS) |
| **`hier_sram_1gb.gds`** parse &amp; RSS | **CPU (0% GPU)** | 1.0 GiB | **138.37 ms** / **607.2 MiB** (`0.59×`) | 1,001.11 ms / 927.5 MiB | **7.24× faster**, **35% less RAM** |
| **`flat_fill_2gb.gds`** parse &amp; RSS | **CPU (0% GPU)** | 2.0 GiB | **278.27 ms** / **1,247.5 MiB** (`0.61×`) | 2,171.33 ms / 1,555.1 MiB | **7.80× faster**, **20% less RAM** |
| **`mega_5gb.gds`** parse &amp; RSS | **CPU (0% GPU)** | 5.0 GiB | **725.54 ms** / **2,893.1 MiB** (`0.57×`) | 5,600.20 ms / 3,607.4 MiB | **7.72× faster**, **20% less RAM** |
| **`flat_fill_2gb` / `mega_5gb`** `.rlay` mmap reopen | **CPU (0% GPU)** | 555 / 1,387 MiB | **0.099 ms** / **0.186 ms** | — | **Instant zero-copy reopen** |
| **`soc_100mb`** headless 4K (`3840×2160`) PNG | **CPU (`auto`)** | 100 MiB | **0.201 s** exact / **0.117 s** merged (**0.161 / 0.076 s** `.rlay`) | 1.422 s (`0.55 s` startup) | **7.08×–8.81×** exact · **12.1×–18.8×** merged (`4.38×–11.6×` excl. startup) |
| **`flat_fill_2gb`** headless 4K (`3840×2160`) PNG | **CPU (`auto`)** | 2.0 GiB | **0.856 s** exact / **0.671 s** merged (**0.291 / 0.080 s** `.rlay`) | 4.068 s (`0.55 s` startup) | **4.75×–14.0×** exact · **6.07×–50.9×** merged (`4.09×–43.9×` excl. startup) |
| **`flat_fill_2gb`** 600-frame Retina (`3024×1964`) | **Apple M6 Metal GPU** | 2.0 GiB | **3.46 ms** P50 (**289 FPS**) / **7.94 ms** P95 | — | **1.43 ms** layer toggle · 136 MiB VRAM |
| **`hier_sram_1gb`** 600-frame Retina (`3024×1964`) | **Apple M6 Metal GPU** | 1.0 GiB | **3.68 ms** P50 (**272 FPS**) / **9.50 ms** P95 | — | **1.57 ms** layer toggle · 72 MiB VRAM |
| **`mega_5gb`** 1,000-frame Retina (`512 MiB` cap) | **Apple M6 Metal GPU** | 5.0 GiB | **1.22 ms** P50 (**820 FPS**) / **2.22 ms** P95 | — | HLOD full-die view (`7` items, `1 MiB` VRAM — does not stress VRAM eviction) |
| **`soc_100mb`** Retina GPU Visual XOR Diff | **Apple M6 Metal GPU** | 100 MiB | **9.00 ms** P50 (**111.1 FPS**) / **19.31 ms** P95 | — | **1-DBU exact** (`1,430` diff pixels caught) |
| **Exact-DBU Geometric XOR (`--exact-dbu`)** | **CPU (0% GPU)** | 20 mutants | **20 / 20 caught** | KLayout 0.30.13 XOR | **Exact `DBU²` area parity** (`--fail-on-diff` CI exit code) |

---

## Architecture & Pipeline

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/rustlayout-banner.svg">
  <img src="docs/assets/rustlayout-banner.gif" alt="RustLayout pipeline: GDSII, gzipped GDSII, SEMI P39 OASIS and zero-copy RLAY inputs indexed into Hilbert 4-wide BVH trees and rendered by wgpu with HLOD, mask caching, and real-time GPU XOR diff" width="1200">
</picture>

| Crate | Responsibility |
| --- | --- |
| `rustlayout-core` | Exact `i32`/`i64` DBU geometry, D4/affine transforms, IBM excess-64 `real8`, camera decomposition, `ResourceLimits`, `LayoutError`. |
| `rustlayout-gds` | Parallel `pread`/`mmap` GDSII parser, `.gds.gz` decompression, deterministic `GdsWriter` streamout (0-DBU XOR round-trip), clean-room SEMI P39 OASIS parser (`CBLOCK` parallel inflate, unexpanded `AREF`s), cyclic DAG guard. |
| `rustlayout-db` | SoA geometry arenas, 32-bit Hilbert spatial sorting, 128-byte 4-wide `BvhNode4` HLOD, O(1) `AREF` frustum clamping, hierarchical picker, `.rlay` mmap cache. |
| `rustlayout-edit` | Deterministic editable `.rlayout` IR, 15 geometry/hierarchy edit operations, 512-step undo/redo, op-journal replay, and canonical SHA-256 revisions. |
| `rustlayout-tech` | Built-in 3-PDK design-rule tables (`IHP SG13G2`, `SKY130A`, `GF180MCU D`) and instant Tier-1 local live DRC checks. |
| `rustlayout-pcell` | Clean-room 3-PDK analog/RF PCell generators (MOSFETs, MIM/MOM caps, poly resistors, guard rings, via arrays, `npn13G2` HBTs) verified to `0` real `RustDRC` + `RustRCX` recovery. |
| `rustlayout-sdl` | Schematic-Driven Layout (SDL) sync, non-destructive ECO plans, and `backannotate` connectivity helpers. |
| `rustlayout-route` | Multi-layer grid A* analog/macro signal router with via insertion and keepout awareness. |
| `rustlayout-lef` | Tier 2 `CLASS BLOCK` LEF writer and Tier 1 pin-contract conformance verifier (`conforming` / `deviation`). |
| `rustlayout-style` | KLayout `.lyp` XML reader/writer, 32×32 GPU stipple catalog, Signal Forge v2 & open-PDK presets (`SKY130A`, `IHP SG13G2`, `GF180MCU D`). |
| `rustlayout-render` | GUI-agnostic `wgpu` engine (headless PNG & embeddable via `GpuContext::from_external`), 16-bit integer-split WGSL shaders, compute culler, LRU VRAM pool, per-layer mask & BindGroup cache, `XorDiffCache`, pan tile-shift, and Rayon multi-threaded CPU rasterizer (`cpu_raster.rs`). |
| `rustlayout-app` | `winit` + `wgpu` + `egui` + `egui_dock` Signal Forge v2 desktop workbench: menu bar, native file dialogs, trackpad pinch-zoom, 100k+ virtualized cell tree, interactive editing & undo/redo, magnetic rulers, bookmarks, bi-directional `rusteda.focus.v1` cross-probing. |
| `rustlayout-cli` | Unified `rustlayout` CLI (`view`, `info`, `query`, `cache`, `render`, `diff`, `bench`, `png-iou`, `pex`, `new`, `edit`, `export-gds`, `sdl`, `check`, `abstract-export`, `backannotate`, `focus`) with global `--device <auto|cpu|gpu|metal|cuda>` (default `auto`), `--threads 0`, `--format <text|json>`, and `rusteda.v1` JSON output. |
| `rustlayout-benchgen` | Deterministic canonical, hostile-fuzz, and multi-GB synthetic GDSII stress suite generator. |

See [Architecture](docs/architecture.md) for the full design breakdown.

---

## Quick Start

```sh
# Build optimized release binary (Rust 1.100+, Metal / Vulkan / DX12)
cargo build --release -p rustlayout-cli

# Launch the interactive Signal Forge v2 desktop workbench
./target/release/rustlayout view chip.gds --preset sky130a
./target/release/rustlayout view chip.oas --lyp sky130A.lyp --diff ref.oas --watch-focus focus.json

# Or open empty and use File > Open Layout (Cmd/Ctrl+O) or drag-and-drop
./target/release/rustlayout view
```

### Headless CLI & Agent Automation

```sh
# Inspect GDSII / .gds.gz / OASIS / .rlay metadata as rusteda.v1 JSON
./target/release/rustlayout info chip.gds --json

# Build a zero-copy .rlay spatial cache for < 1 ms subsequent opens
./target/release/rustlayout cache build chip.gds --out chip.rlay --json

# Headless 4K PNG export (--device auto picks fast Rayon CPU for single-frame render, or pass --device gpu)
./target/release/rustlayout render chip.gds --out chip_4k.png --width 3840 --height 2160 --preset sky130a --device auto

# Headless Visual & Exact-DBU XOR Diff (with CI --fail-on-diff exit code)
./target/release/rustlayout diff rev_a.gds rev_b.gds --exact-dbu --out xor.png --width 2048 --height 2048 --fail-on-diff --format json

# Scripted Retina 3024x1964 GPU flythrough & layer-toggle benchmark (--device auto selects Metal/Vulkan GPU)
./target/release/rustlayout bench chip.rlay --frames 600 --width 3024 --height 1964 --max-vram-mib 512 --device auto --format json

# Custom analog/RF layout editing, SDL/ECO, checks & Tier 2 LEF abstract conformance
./target/release/rustlayout new --top sar_analog --pdk ihp-sg13g2 --out sar_analog.rlayout --format json
./target/release/rustlayout edit sar_analog.rlayout --ops ops.json --base-rev <rev> --format json
./target/release/rustlayout export-gds sar_analog.rlayout --out sar_analog.gds --format json
./target/release/rustlayout sdl sync --rlayout sar_analog.rlayout --cdl sar_analog.cdl --pdk ihp-sg13g2 --apply --route --format json
./target/release/rustlayout check sar_analog.rlayout --pdk ihp-sg13g2 --cdl sar_analog.cdl --drc --lvs --pex --format json
./target/release/rustlayout abstract-export sar_analog.rlayout --pdk ihp-sg13g2 --contract contract.json --out-lef sar_analog.lef --format json
```

---

## Scope & Current Limits

- **Editable `.rlayout` & GDSII streamout scope**: RustLayout supports full interactive and scripted `.rlayout` editing, 3-PDK PCell instantiation, non-destructive SDL ECO, multi-layer A* routing, deterministic GDSII streamout (`export-gds`, verified to `0`-DBU XOR), and Tier 2 LEF export (`abstract-export`), while invoking `RustDRC`, `RustLVS`, and `RustRCX` for full verification (`rustlayout check`). OASIS (`.oas`) remains read-only input; official foundry tapeout signoff still uses the foundry's rule decks.
- **Dense curvilinear polygon streaming**: On the 512 MiB `curvilinear_500mb` stress test (all 32-vertex curves), chunked lazy triangulation holds peak VRAM within the 1,024 MiB cap (`883 MiB`) at `14.40 ms` P50 (`69 FPS`), slower than rectangular metal/SRAM workloads (`3.46–3.68 ms` P50) while triangulation warms up.
- **Benchmark host scope**: Headline GPU and parse timings in [docs/benchmarks/receipt.json](docs/benchmarks/receipt.json) were measured on a single Apple M6 (Metal) quiet host; Linux Vulkan/DX12 throughput scales with adapter bandwidth and driver support.

## License

Apache-2.0 — see [LICENSE](LICENSE). External reference tools (KLayout) and open PDK layouts retain their own licenses and are used strictly as black-box verification inputs.
