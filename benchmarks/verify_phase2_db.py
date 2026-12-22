#!/usr/bin/env python3
"""Phase 2 exit-gate verification: cold index speed/RSS, HLOD traversal budget, and .rlay warm open."""
from __future__ import annotations

import json
from typing import Any

import harness
from harness import median


def index_and_cache(name: str, blocks: int) -> dict[str, Any]:
    """Load a layout, build its index and write the `.rlay` cache; then reopen the cache."""
    gds, cache = harness.layout_file(name), harness.cache_file(name)
    partial = cache.with_name(f"partial-{cache.name}")
    harness.warm_page_cache(gds)
    cli = str(harness.rustlayout())

    def build() -> dict:
        run = harness.measure([cli, "cache", "build", str(gds), "--out", str(partial), "--json"])
        report = run.json()
        t = report["build_timings"]
        return {"index": t["total_ms"], "parse": t["parse"]["total_ms"], "hilbert": t["hilbert_ms"],
                "bvh": t["bvh_ms"], "pack": t["pack_ms"], "write": report["write_ms"], "rss": run.peak_rss_mib}

    def reopen() -> dict:
        run = harness.measure([cli, "cache", "open", str(cache), "--lod-px", "2.0", "--json"])
        report = run.json()
        kinds = ("lod_quads_emitted", "rect_slices_emitted", "polys_emitted", "paths_emitted")
        return {"open": report["open_ms"], "query": report["full_die_query_ms"], "rss": run.peak_rss_mib,
                "items": sum(report["full_die_stats"][k] for k in kinds)}

    built = harness.alternate({"build": build}, blocks)["build"]
    partial.replace(cache)
    opened = harness.alternate({"open": reopen}, blocks)["open"]
    gds_mib = gds.stat().st_size / harness.MIB
    return {
        "name": name,
        "gds_mib": round(gds_mib, 2),
        "rlay_mib": round(cache.stat().st_size / harness.MIB, 2),
        "cold_index_ms": median(built, "index", 2),
        "parse_ms": median(built, "parse", 2),
        "hilbert_ms": median(built, "hilbert", 2),
        "bvh_ms": median(built, "bvh", 2),
        "pack_ms": median(built, "pack", 2),
        "write_rlay_ms": median(built, "write", 2),
        "index_peak_rss_mib": median(built, "rss", 1),
        "index_rss_ratio": round(median(built, "rss", 6) / gds_mib, 3),
        "warm_mmap_open_ms": median(opened, "open"),
        "warm_open_rss_mib": median(opened, "rss", 1),
        "full_die_hlod_query_ms": median(opened, "query"),
        "full_die_hlod_items": opened[-1]["items"],
    }


def main() -> int:
    names = ["soc_100mb", "flat_fill_2gb"]
    harness.generate(names)
    results = {name: index_and_cache(name, blocks=1) for name in names}

    # The Phase 2 gates, all on flat_fill_2gb.
    g2 = results["flat_fill_2gb"]
    gates = [
        ("cold_index_ms", g2["cold_index_ms"] < 3000.0, "3000 ms"),
        ("index_rss_ratio", g2["index_rss_ratio"] <= 1.5, "1.5x"),
        ("full_die_hlod_query_ms", g2["full_die_hlod_query_ms"] < 2.0, "2.0 ms"),
        ("full_die_hlod_items", g2["full_die_hlod_items"] < 300_000, "300,000"),
        ("warm_mmap_open_ms", g2["warm_mmap_open_ms"] < 50.0, "50 ms"),
    ]
    gate_failures = [f"{key} {g2[key]} exceeds {limit}" for key, met, limit in gates if not met]
    out = {"ok": not gate_failures, "gate_failures": gate_failures, "results": results}
    harness.write_json(out, harness.WORK / "phase2_db_receipt.json")
    print(json.dumps(out, indent=2))
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    harness.run_script(main)
