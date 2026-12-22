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

## Scope

<!-- facts:RustLayout -->
The rendering test used 6 fixtures on 2 backends for 12 comparisons with a one-pixel tolerance. The lowest raw intersection over union was 0.75389. Compare the exported integer geometry separately.
<!-- /facts:RustLayout -->

Check mask geometry separately from image rendering. Rendering tests allow a one-pixel tolerance.

## Quick start

Build the command-line tool from a recursive checkout and inspect its
supported options before selecting a backend or process.

```sh
cargo build --locked --release --bin rustlayout
target/release/rustlayout --help
```

## Documentation

- [Architecture](docs/architecture.md)
- [Benchmarks](docs/benchmarks.md)

## Acknowledgments

KLayout is an external reference for rendering and geometry. The database uses a Hilbert ordering for spatial indexing.

## License

See the [Apache license](LICENSE), [project notice](NOTICE) and
[third-party notices](THIRD_PARTY_NOTICES.md).
