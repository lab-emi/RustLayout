<p align="center">
  <img src="docs/assets/rustlayout-wordmark.svg" alt="RustLayout" width="360">
</p>

# RustLayout

Layout inspection, implemented in Rust. Explore GDSII and OASIS, edit layouts and compare geometry.

[Documentation](docs/index.md) · [RustEDA](https://github.com/lab-emi/RustEDA) · [License](LICENSE)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/rustlayout-banner.svg">
  <img src="docs/assets/rustlayout-banner.gif" alt="RustLayout workflow for layout inspection" width="1200">
</picture>

## What it does

RustLayout is a workbench for inspecting and changing mask geometry. Open a layout,
find a cell or region of interest and review the shapes in context. Edits act on a
revision so you can relate a rendered view to the geometry that produced it. The
database uses Hilbert ordering for spatial indexing.

## Try it

This workspace needs RustRCX in the same parent directory. Use a recursive [RustEDA
checkout](https://github.com/lab-emi/RustEDA) for matching revisions and enter
`modules/RustLayout`. This command builds the CLI and shows the available inputs
without installing a PDK.

```console
$ cargo run --locked --release --bin rustlayout -- edit --help
```

Read the edit options before opening a design. Begin with a copy and record its
current revision. Inspect the hierarchy with `info`, choose a small region and
render it before making a change. This gives you a visual reference for the next
export.

## Use it with other tools

Exchange GDS with layout editors and downstream geometry tools. Preserve the
database unit, layer numbers, datatypes and top-cell selection. For automated edits,
bind the operation to a base revision and reload on conflict. Export the new layout
for RustDRC and RustLVS before deciding whether to keep it.

## How it is checked

Compare integer coordinates and instance transforms separately from the rendered
image. Use KLayout to view the same hierarchy and match the viewport and layer
palette. A pixel comparison can reveal rendering problems even when the underlying
polygons agree. Geometry differences require a separate diagnosis.

See the [Architecture](docs/architecture.md) for details.

## Results

<!-- facts:RustLayout -->
The rendering test used 6 fixtures on 2 backends for 12 comparisons with a one-pixel tolerance. The lowest raw intersection over union was 0.75389. Compare the exported integer geometry separately.
<!-- /facts:RustLayout -->

## Limits

A similar image can hide a narrow gap, a missing via or the wrong datatype.
Rendering depends on zoom, antialiasing and backend. Keep the original database and
check the exported shapes at full precision. Review extraction settings before using
a parasitic estimate.

## Acknowledgements

KLayout is an external reference for rendering and geometry.

## Contribute and license

For a rendering issue include the layer palette, viewport and actual backend. For a
geometry issue include a minimal cell and transform. Sign off contributions with
`git commit -s`. See the [Apache license](LICENSE), [project notice](NOTICE) and
[third-party notices](THIRD_PARTY_NOTICES.md).
