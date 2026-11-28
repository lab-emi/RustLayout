# RustLayout

Clean-room, pure-Rust, GPU-accelerated GDSII/OASIS IC layout viewer for the [RustEDA](https://github.com/lab-emi/RustEDA) suite.

## Mission

**RustLayout** is engineered from the ground up in pure Rust to deliver silky-smooth interactive visualization, inspection, and verification of **gigabyte-scale (1 GB–10+ GB) IC layouts** — targeting faster cold load, lower memory footprint, and higher interactive frame rates than traditional CPU-rasterized viewers such as KLayout, while remaining natively embeddable into the RustEDA ecosystem.

## Planned Architecture

- **Zero-copy parallel ingestion (`rustlayout-gds`)**: Memory-mapped (`mmap`) streaming GDSII (and future OASIS) parser with parallel per-cell decoding, fast-path packed `RectI32` extraction, and unexpanded `AREF` arrays.
- **Compact hierarchical spatial database (`rustlayout-db`)**: Cache-aligned Structure-of-Arrays geometry arenas, bulk-loaded Hilbert-ordered flat BVH trees, per-node area-density LOD proxies, and exact integer DBU (`i32`/`i64`) coordinates.
- **Pure-Rust GPU rendering engine (`rustlayout-render`)**: Headless-capable `wgpu` renderer (Metal / Vulkan / DX12 / WebGPU) with vertex-pulled instanced rectangles, WGSL compute frustum/size culling, indirect draw dispatch, camera-relative precision, crisp screen-space stipple shaders, and real-time GPU layout XOR diff.
- **Interactive desktop workbench (`rustlayout-app`)**: Direct `winit` + `wgpu` viewport paired with `egui` / `egui_dock` inspector chrome (virtualized cell hierarchy browser, KLayout `.lyp` layer manager, magnetic snapping rulers, coordinate HUD, and command palette).
- **CLI & AI-agent bridge (`rustlayout-cli`)**: Headless high-DPI PNG rendering, structured `rusteda.v1` JSON queries, and cross-probing hooks for RustEDA workspaces.

## Status

Initial repository scaffolding and architecture planning phase. Crate implementation and head-to-head KLayout benchmarks are tracked in upcoming milestones.

## License

Apache-2.0 — see [LICENSE](LICENSE).
