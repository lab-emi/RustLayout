#!/usr/bin/env python3
"""RustLayout and KLayout side by side on one host.

Sections (`--sections`, default all):

  parse    load time and peak memory of both tools on PDK libraries and generated layouts
  index    RustLayout index build, `.rlay` cache size and reopening
  render   3840x2160 PNG of the same view from both tools
  gpu      RustLayout camera flight at 3024x1964 on the GPU
  parity   pixels of RustLayout's GPU and CPU renderers against KLayout on the canonical fixtures
  formats  OASIS and gzip parity, and the GPU XOR view

How the comparison is made:

  - Each tool gets one untimed run per layout and then `--blocks` timed ones, in alternating
    order. The receipt holds medians and all files are in the page cache.
  - KLayout reads each file once per run, into a read-only layout, and draws with one thread
    per core. Load times are those the tools report for reading the file; KLayout's reader
    uses one thread, RustLayout's all cores.
  - RustLayout renders twice: exactly, as KLayout does, and with shapes below 2 pixels merged,
    which is faster but not the same picture. It renders both from the GDS file and from a
    `.rlay` cache built before. KLayout has no such cache and always starts from the GDS file.
  - KLayout needs more than half a second and 340 MiB just to start. `klayout_startup` measures
    that, and `speedup_without_startup_x` leaves it out for KLayout but not for RustLayout.

Everything in the receipt is measured in this run. It goes to a scratch file unless `--out`
names another, so to refresh the published numbers pass `--out docs/benchmarks/receipt.json`.
All layouts together need about 12 GiB; harness.py lists where programs and PDKs are searched.
"""
from __future__ import annotations

import argparse
import datetime
import sys
from pathlib import Path
from typing import Any, Callable

import harness
import klayout_oracle
import verify_phase3_render
import verify_phase6_formats_and_xor
from harness import median
from verify_phase2_db import index_and_cache
from verify_phase4_scale import FLIGHTS, camera_flight

SECTIONS = {
    "parse": harness.LAYOUTS,
    "index": ["soc_100mb", "hier_sram_1gb", "flat_fill_2gb", "mega_5gb"],
    "render": ["soc_100mb", "flat_fill_2gb"],
    "gpu": list(FLIGHTS),
    "parity": [],
    "formats": [],
}


def compare_loading(name: str, blocks: int) -> dict[str, Any]:
    gds = harness.layout_file(name)
    harness.warm_page_cache(gds)

    def rustlayout() -> dict:
        run = harness.measure([str(harness.rustlayout()), "info", str(gds), "--json"])
        info = run.json()
        return {"cells": info["cell_count"], "load_ms": info["timings"]["total_ms"], "rss": run.peak_rss_mib}

    def klayout() -> dict:
        run = klayout_oracle.load_only(gds)
        return {"cells": run["cell_count"], "load_ms": run["load_secs"] * 1000.0, "rss": run["peak_rss_mib"]}

    runs = harness.alternate({"rustlayout": rustlayout, "klayout": klayout}, blocks)
    ours, theirs = runs["rustlayout"], runs["klayout"]
    if ours[0]["cells"] != theirs[0]["cells"]:
        raise harness.HarnessError(f"{name}: {ours[0]['cells']} cells in RustLayout, {theirs[0]['cells']} in KLayout")
    size = gds.stat().st_size
    return {
        "name": name,
        "file_mib": round(size / harness.MIB, 2),
        "sha256": harness.sha256_file(gds),
        "cell_count": ours[0]["cells"],
        "rustlayout_parse_ms": median(ours, "load_ms", 2),
        "klayout_load_ms": median(theirs, "load_ms", 2),
        "speedup_x": round(median(theirs, "load_ms", 6) / median(ours, "load_ms", 6), 2),
        "rustlayout_rss_mib": median(ours, "rss", 1),
        "klayout_rss_mib": median(theirs, "rss", 1),
        "rss_ratio_to_file": round(median(ours, "rss", 6) * harness.MIB / size, 3),
    }


def flight_summary(name: str) -> dict[str, Any]:
    r = camera_flight(name)
    times = ("p50_frame_ms", "p95_frame_ms", "p99_frame_ms", "max_frame_ms", "p50_toggle_ms")
    return {
        "name": name,
        "adapter": r["adapter"],
        "backend": r["backend"],
        "resolution": f"{r['width']}x{r['height']}",
        "frames": r["frames"],
        **{key: round(r[key], 2) for key in times},
        "peak_vram_mib": round(r["peak_vram_mib"], 1),
        "max_vram_mib": r["max_vram_mib"],
        "vram_evictions": r["vram_evictions"],
    }


def visual_parity() -> dict[str, Any]:
    fixtures, failures = verify_phase3_render.visual_parity()
    return {
        "ok": not failures,
        "failures": failures,
        "fixtures": [{
            "fixture": f["fixture"],
            "device": f["device"],
            "raw_iou": f["raw_iou_w0"],
            "boundary_1px_iou": f["boundary_1px_iou_w0"],
            "interior_diff_gt1px": f["interior_diff_gt1px_w0"],
        } for f in fixtures],
    }


def format_parity() -> dict[str, Any]:
    report = verify_phase6_formats_and_xor.verify()
    return {
        "ok": report["ok"],
        "failures": report["failures"],
        "skipped": report["skipped"],
        "formats_tested": len(report["format_parity"]),
        "xor_1dbu_diff_pixels": report["xor_1dbu_diff_pixels"],
        "xor_retina_bench": report["xor_retina_bench"],
    }


def names(text: str, known: list[str], parser: argparse.ArgumentParser) -> list[str]:
    chosen = [n.strip() for n in text.split(",") if n.strip()]
    unknown = sorted(set(chosen) - set(known))
    if unknown or not chosen:
        parser.error(f"unknown or missing name: {', '.join(unknown) or 'none given'}; known: {', '.join(known)}")
    return [n for n in known if n in chosen]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--sections", default=",".join(SECTIONS), metavar="LIST", help="sections to run (default: all)")
    parser.add_argument("--layouts", default=",".join(harness.LAYOUTS), metavar="LIST",
                        help="layouts to use (default: all): " + ", ".join(harness.LAYOUTS))
    parser.add_argument("--blocks", type=int, default=3, help="timed runs per tool and layout (default: %(default)s)")
    parser.add_argument("--out", type=Path, action="append", metavar="PATH",
                        help="receipt file, repeatable (default: a scratch file)")
    args = parser.parse_args()
    if args.blocks < 1:
        parser.error("--blocks must be at least 1")
    sections = names(args.sections, list(SECTIONS), parser)
    layouts = names(args.layouts, harness.LAYOUTS, parser)

    # Everything the sections need is found or generated before the first measurement.
    binary, klayout = harness.rustlayout(), harness.klayout()
    chosen = {s: [n for n in SECTIONS[s] if n in layouts] for s in sections}
    harness.generate([n for n in layouts if any(n in chosen[s] for s in chosen)],
                     caches=any(chosen.get(s) for s in ("index", "render", "gpu")))
    for name in {n for s in chosen for n in chosen[s]}:
        harness.layout_file(name)

    def each(section: str, measure: Callable[[str], dict]) -> list[dict] | None:
        if section not in chosen:
            return None
        rows = []
        for name in chosen[section]:
            print(f"{section}: {name}", file=sys.stderr, flush=True)
            rows.append(measure(name))
        return rows

    starts = harness.alternate({"klayout": klayout_oracle.startup}, args.blocks)["klayout"]
    receipt = {
        "schema": "rusteda.v1",
        "campaign": "rustlayout-vs-klayout-head-to-head",
        "host": {**harness.host(), "klayout": harness.version_of([str(klayout), "-v"])},
        "rustlayout": {"version": harness.version_of([str(binary), "--version"]), "sha256": harness.sha256_file(binary)},
        "method": {
            "timed_runs": args.blocks,
            "untimed_runs": 1,
            "value": "median",
            "page_cache": "warm",
            "klayout_layout": "read-only, one load per run",
            "render_view": "the same database-unit window for both tools",
        },
        "klayout_startup": {
            "wall_secs": median(starts, "wall_secs"), "peak_rss_mib": median(starts, "peak_rss_mib", 1)},
        "parse_and_memory": each("parse", lambda n: compare_loading(n, args.blocks)),
        "index_and_warm_cache": each("index", lambda n: index_and_cache(n, args.blocks)),
        "headless_4k_render": each("render", lambda n: verify_phase3_render.compare_rendering(n, args.blocks)),
        "gpu_retina_flythrough": each("gpu", flight_summary),
        "visual_parity_summary": visual_parity() if "parity" in chosen else None,
        "formats_and_xor_summary": format_parity() if "formats" in chosen else None,
    }
    today = datetime.date.today().isoformat()
    harness.write_json(receipt, *(args.out or [harness.RUNS / f"rustlayout-vs-klayout-{today}.json"]))
    checks = [receipt[key] for key in ("visual_parity_summary", "formats_and_xor_summary") if receipt[key]]
    return 0 if all(c["ok"] for c in checks) else 1


if __name__ == "__main__":
    harness.run_script(main)
