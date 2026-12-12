<p align="center">
  <img src="docs/assets/rustlayout-wordmark.svg" alt="RustLayout — GPU-accelerated GDSII/OASIS viewer" width="360">
</p>

<p align="center">
  <strong>Clean-room, 100% pure-Rust, GPU-accelerated GDSII / OASIS IC layout viewer, editable custom analog/RF layout workbench (3-PDK PCells, live DRC, SDL/ECO, A* router &amp; Tier 2 LEF export), exact-DBU geometric XOR verifier &amp; signoff heatmap overlay engine.</strong><br>
  120–400+ FPS Retina GPU rendering · 55 ms 4K headless render · 3-PDK DRC-0/RCX-verified PCells · 0-DBU XOR GDS export &amp; 512-step undo · 20/20 KLayout-verified XOR · 0.048 ms <code>.rlay</code> cache · Zero C/C++ FFI<br><br>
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

- **Ultra-High-Performance GPU Rendering (120–400+ FPS) + Pure-Rust Rayon CPU Rasterizer & `--device auto`**: Vertex-pulled `16 B/rect` storage slabs, 32-bit Hilbert spatial sorting, 128-byte 4-wide `BvhNode4` with non-inflating density HLOD, native GPU `SREF`/`AREF` instancing, per-layer `RG8Unorm` mask caching, and cached BindGroups / `XorDiffCache` deliver **2.50–2.82 ms P50 (354–400 FPS)** at Retina `3024×1964` on 1–2 GiB layouts (**4.68×** frame render and **11.1×** layer toggle vs 12T CPU on `aes128` 3K), **`< 1.7 ms` instant layer toggles**, GPU pan tile-shift, and hard-capped LRU VRAM streaming (`≤ 512 MiB` even on 5 GiB reticles). For single-frame headless CLI `render` and GPU-less CI hosts, a built-in **Rayon multi-threaded CPU rasterizer** (`cpu_raster.rs`, **98.87% IoU** vs Metal) finishes in **`69.2 ms`** vs `231.8 ms` cold GPU (**3.2× faster** by avoiding GPU cold-init); `--device auto` (default, honoring `$RUSTEDA_DEVICE`) automatically picks CPU for single-frame `render` and Metal/Vulkan GPU for multi-frame `bench`/`view`, falling back safely to CPU whenever no GPU adapter is present.
- **Native Multi-Touch Trackpad & Modern CAD Ergonomics**: Built directly on `winit` + `wgpu` + `egui_dock` with **cursor-anchored macOS trackpad pinch-to-zoom**, buttery smooth two-finger pan/scroll with exponential camera damping, crisp HiDPI/Retina scaling, **0% idle CPU/GPU (`ControlFlow::Wait`)**, a full desktop menu bar (`File`, `Edit`, `View`, `Layers`, `Tools`, `Diff`, `Window`, `Help`) with native OS file/export dialogs, recent files, magnetic corner/midpoint/edge-snapping rulers, and familiar KLayout hotkeys (`F`, `G`, `R`, `S`, `Z`, `0..9`, `*`, `[`/`]`, `Cmd/Ctrl+K`).
- **5–13× Faster Multi-Format Parsing & `0.048 ms` Zero-Copy Reopen**: Two-phase parallel `pread` GDSII ingestion (keeping peak RAM at **0.49×–0.61× file size**), pure-Rust `.gds.gz` decompression, and a clean-room **SEMI P39 OASIS (`.oas`)** parser with parallel `CBLOCK` inflation and unexpanded `AREF` mapping. Save once to a 64-byte-aligned `.rlay` cache to reopen a **2 GiB chip in `0.048 ms`** and a **5 GiB chip in `0.184 ms`**.
- **Exact-DBU Geometric XOR (`--exact-dbu`) & `66.9 FPS` GPU Visual Diff**: Exact scanline geometric XOR catches **20 / 20** KLayout-verified mutants with exact `DBU²` area parity (`0.246 s` on `100 MiB` perturbed SoC), complementing live GPU visual diff (`A \ B` Copper, `B \ A` Mint) at **66.9 FPS** on Retina 3K with `1.00000` IoU at `100 nm` zoom across `±500 mm` wafers (`±10⁹` DBU).
- **Signoff Heatmap, Violation Overlay Compositing (`rustlayout.overlay.v1`) & Bi-Directional Semantic Cross-Probing (`rusteda.focus.v1`)**: Renders headless 4K chip PNGs in **55.1 ms**, composites DRC markers (`RustDRC`), LVS mismatch coordinates (`RustLVS`), IR-drop/EM heatmaps (`RustROAD`), and parasitic hotspots (`RustRCX`) directly onto GDSII/OASIS layouts, and exchanges semantic `rusteda.focus.v1` focus targets (`Instance`, `Net`, `Pin`, `DrcMarker`, `LvsMismatch`) bi-directionally with `RustSchem` and `RustEDA Studio`.
- **Editable Custom Analog/RF Layout (`.rlayout`), Clean-Room 3-PDK PCells, Live DRC, SDL/ECO & Tier 2 LEF Export**: Features a deterministic editable IR (`rustlayout-edit`) with 512-step undo/redo, exact `0`-DBU XOR GDSII streamout (`rustlayout-gds::GdsWriter`), and **byte-identical GUI == CLI op-journal replay** (`rustlayout edit --ops --base-rev`). Clean-room 3-PDK PCell grids (`rustlayout-pcell` for **IHP SG13G2**, **SKY130A**, and **GF180MCU D** — MOSFETs, MIM/MOM caps, poly resistors, guard rings, via arrays, and IHP `npn13G2` HBTs) pass **100% real `RustDRC` (0 violations) and `RustRCX` recovery** across every grid point. Includes two-tier live DRC (`rustlayout-tech` local checks + full `RustDRC`), non-destructive schematic-driven layout ECO (`rustlayout-sdl`, leaving `68/68` unrelated records byte-identical on resize+add ECO), multi-layer A* routing (`rustlayout-route`), and `rustlayout abstract-export` (`rustlayout-lef`) verifying `conforming` vs `deviation` against Tier 1 pin contracts (verified end-to-end on the 47-device IHP `sar_analog` macro: `0` DRC, `91/91` `RustLVS`, and strict-15-port `RustRCX` PEX).
- **Full KLayout `.lyp` Fidelity, `RustDRC` Shared Foundation & Safety by Construction**: Parses and exports KLayout `.lyp` XML with 32×32 screen-space stipple bitmasks plus built-in open-PDK presets (`SKY130A`, `IHP SG13G2`, `GF180MCU D`). Its `rustlayout-core` and `rustlayout-gds` crates also power `RustDRC`'s exact-DBU layout ingestion. Verified **100% geometric parity vs. KLayout 0.30.13** with zero panics across 800+ mutated GDS/OASIS fuzz cases.

---

## Verified Performance vs. KLayout 0.30.13

All measurements come from paired quiet-host same-host runs on Apple M6 (12 cores, 32 GiB RAM, Metal) committed in [docs/benchmarks/receipt.json](docs/benchmarks/receipt.json) — see [Benchmark Report](docs/benchmarks.md) for full methodology and tables. **GPU note**: GDSII/OASIS parsing, `.rlay` reopen, exact-DBU geometric XOR, and cold single-frame CLI `render` run **100% CPU (`0% GPU`)**; interactive `view`, multi-frame Retina `bench`, headless GPU 4K rendering, and live Visual XOR Diff use **Apple M6 Metal GPU (`wgpu`)**:

| Benchmark (paired quiet-host receipts) | Compute / GPU | Size | RustLayout | KLayout 0.30.13 | RustLayout delta |
| --- | --- | --- | ---: | ---: | --- |
| **`sky130_fd_sc_hd.gds`** cold parse & RSS | **CPU (0% GPU)** | 4.0 MiB | **2.23 ms** / **24.0 MiB** | 7.26 ms / 348.3 MiB | **3.26× faster**, **14.5× less RAM** |
| **`soc_100mb.gds`** cold parse | **CPU (0% GPU)** | 100 MiB | **17.49 ms** | 104.30 ms | **5.96× faster** |
| **`curvilinear_500mb.gds`** cold parse | **CPU (0% GPU)** | 512 MiB | **148.83 ms** | 1,888.86 ms | **12.69× faster** |
| **`hier_sram_1gb.gds`** cold parse & RSS | **CPU (0% GPU)** | 1.0 GiB | **143.26 ms** / **604.5 MiB** (`0.59×`) | 1,137.39 ms / 933.8 MiB | **7.94× faster**, **35% less RAM** |
| **`flat_fill_2gb.gds`** cold parse & RSS | **CPU (0% GPU)** | 2.0 GiB | **276.25 ms** / **1,247.9 MiB** (`0.61×`) | 2,438.02 ms / 1,558.5 MiB | **8.83× faster**, **20% less RAM** |
| **`mega_5gb.gds`** cold parse & RSS | **CPU (0% GPU)** | 5.0 GiB | **1,414.19 ms** / **2,497.0 MiB** (`0.49×`) | 6,523.98 ms / 3,580.9 MiB | **4.61× faster**, **30% less RAM** |
| **`flat_fill_2gb`** warm `.rlay` mmap reopen | **CPU (0% GPU)** | 555 MiB | **0.048 ms** | — | **Instant zero-copy reopen** |
| **`flat_fill_2gb`** headless 4K (`3840×2160`) PNG | **Apple M6 Metal GPU** | 2.0 GiB | **0.814 s** cold / **0.073 s** warm | 7.355 s | **9.03× cold** / **101.2× warm** |
| **`flat_fill_2gb`** 600-frame Retina (`3024×1964`) | **Apple M6 Metal GPU** | 2.0 GiB | **2.82 ms** P50 (**354 FPS**) / **8.37 ms** P95 | — | **1.53 ms** layer toggle · 137 MiB VRAM |
| **`hier_sram_1gb`** 600-frame Retina (`3024×1964`) | **Apple M6 Metal GPU** | 1.0 GiB | **2.50 ms** P50 (**400 FPS**) / **8.56 ms** P95 | — | **1.64 ms** layer toggle · 73 MiB VRAM |
| **`mega_5gb`** 1,000-frame Retina (`512 MiB` cap) | **Apple M6 Metal GPU** | 5.0 GiB | **1.25 ms** P50 (**800 FPS**) / **1.93 ms** P95 | — | Strictly **≤ 512 MiB** VRAM |
| **`soc_100mb` / `rv32` Retina GPU Visual XOR Diff** | **Apple M6 Metal GPU** | 100 MiB / rv32 | **14.95 ms** (`soc_100mb`) / **5.83 ms** (`rv32` cached) | — | **1.92× P50 & 3.77× max tail reduction** via `XorDiffCache`; **1-DBU exact** |
| **Headless Single-Frame `render` (`--device auto`)** | **CPU (0% GPU)** | Real PDK GDS | **69.2 ms** (12T Rayon CPU) vs `231.8 ms` cold GPU | `98.87%` IoU vs Metal | **3.2× faster** cold single-frame; auto-switches to Metal on multi-frame `bench` |
| **Exact-DBU Geometric XOR (`--exact-dbu`)** | **CPU (0% GPU)** | 20 mutants + 100 MiB | **20 / 20 caught** (`0.246 s` 100 MiB) | KLayout 0.30.13 XOR | **Exact `DBU²` area parity** (`--fail-on-diff` CI exit code) |
| **Headless 4K Render + `rustlayout.overlay.v1`** | **Apple M6 Metal GPU** | Real PDK GDS | **55.1 ms** 4K + overlay composite | KLayout render | **DRC / LVS / IR-drop heatmaps** |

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
- **Dense curvilinear polygon streaming**: On the 512 MiB `curvilinear_500mb` stress test (all 32-vertex curves), chunked lazy triangulation holds peak VRAM within the 1,024 MiB cap (`892 MiB`) at `16.22 ms` P50 (`62 FPS`), slower than rectangular metal/SRAM workloads (`2.50–2.82 ms` P50) while triangulation warms up.
- **Benchmark host scope**: Headline GPU and parse timings in [docs/benchmarks/receipt.json](docs/benchmarks/receipt.json) were measured on a single Apple M6 (Metal) quiet host; Linux Vulkan/DX12 throughput scales with adapter bandwidth and driver support.

## License

Apache-2.0 — see [LICENSE](LICENSE). External reference tools (KLayout) and open PDK layouts retain their own licenses and are used strictly as black-box verification inputs.
