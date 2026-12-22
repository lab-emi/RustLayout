---
title: RustLayout
description: "Explore GDSII and OASIS, edit layouts and compare geometry."
---

# RustLayout

Explore GDSII and OASIS, edit layouts and compare geometry. Check mask geometry separately from image rendering. Rendering tests allow a one-pixel tolerance.

## Scope

<!-- facts:RustLayout -->
The rendering test used 6 fixtures on 2 backends for 12 comparisons with a one-pixel tolerance. The lowest raw intersection over union was 0.75389. Compare the exported integer geometry separately.
<!-- /facts:RustLayout -->

## Read the guides

- [Architecture](architecture.md)
- [Benchmarks](benchmarks.md)

## Acknowledgments

KLayout is an external reference for rendering and geometry. The database uses a Hilbert ordering for spatial indexing.
