---
title: RustLayout
description: "Explore GDSII and OASIS, edit layouts and compare geometry."
---

# RustLayout

Explore GDSII and OASIS, edit layouts and compare geometry. Check mask geometry separately from image rendering. Rendering tests allow a one-pixel tolerance.

## Scope

Six canonical fixtures rendered on two backends produced twelve comparisons. The image test allowed one pixel of tolerance. The lowest raw intersection over union was 0.75389. An XOR on the exported integer geometry answers a separate question.

## Read the guides

- [Architecture](architecture.md)
- [Benchmarks](benchmarks.md)

## Acknowledgments

KLayout is an external reference for rendering and geometry. The database uses a Hilbert ordering for spatial indexing.
