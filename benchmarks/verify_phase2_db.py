#!/usr/bin/env python3
"""Phase 2 exit-gate verification: cold index speed/RSS, HLOD traversal budget, and .rlay warm open."""
from __future__ import annotations

import json
import os
import platform
import subprocess
import time
from pathlib import Path

from klayout_oracle import parse_max_rss_bytes


def run_timed(cmd: list[str]) -> tuple[dict, float, int | None]:
    wrapped = []
    if platform.system() == "Darwin":
        wrapped.extend(["/usr/bin/time", "-l"])
    elif os.path.isfile("/usr/bin/time"):
        wrapped.extend(["/usr/bin/time", "-v"])
    wrapped.extend(cmd)
    t0 = time.perf_counter()
    proc = subprocess.run(wrapped, capture_output=True, text=True, check=False)
    wall = time.perf_counter() - t0
    if proc.returncode != 0:
        raise RuntimeError(f"Command failed: {' '.join(cmd)}\nSTDERR:\n{proc.stderr}")
    return json.loads(proc.stdout), wall, parse_max_rss_bytes(proc.stderr)


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    bin_path = root / "target/release/rustlayout"
    gds_2gb = root / "bench-artifacts/flat_fill_2gb.gds"
    rlay_2gb = root / "bench-artifacts/flat_fill_2gb.rlay"
    gds_100mb = root / "bench-artifacts/soc_100mb.gds"
    rlay_100mb = root / "bench-artifacts/soc_100mb.rlay"

    results = {}

    for label, gds, rlay in [("soc_100mb", gds_100mb, rlay_100mb), ("flat_fill_2gb", gds_2gb, rlay_2gb)]:
        file_bytes = gds.stat().st_size
        # 1. Cold load + Hilbert BVH + HLOD build + write .rlay
        build_data, build_wall, build_rss = run_timed([
            str(bin_path), "cache", "build", str(gds), "--out", str(rlay), "--json"
        ])
        # 2. Warm mmap reopen + full-die HLOD traversal at 3024x1964, tau_lod=2.0 px
        open_data, open_wall, open_rss = run_timed([
            str(bin_path), "cache", "open", str(rlay), "--lod-px", "2.0", "--json"
        ])
        results[label] = {
            "file_mib": round(file_bytes / (1024 * 1024), 2),
            "cache_mib": round(build_data["cache_bytes"] / (1024 * 1024), 2),
            "cold_index_ms": round(build_data["build_timings"]["total_ms"], 2),
            "parse_ms": round(build_data["build_timings"]["parse"]["total_ms"], 2),
            "hilbert_ms": round(build_data["build_timings"]["hilbert_ms"], 2),
            "bvh_ms": round(build_data["build_timings"]["bvh_ms"], 2),
            "pack_ms": round(build_data["build_timings"]["pack_ms"], 2),
            "write_rlay_ms": round(build_data["write_ms"], 2),
            "cold_build_rss_mib": round(build_rss / (1024 * 1024), 2) if build_rss else None,
            "cold_build_rss_ratio": round(build_rss / file_bytes, 3) if build_rss else None,
            "warm_open_ms": round(open_data["open_ms"], 3),
            "warm_open_wall_ms": round(open_wall * 1000.0, 2),
            "warm_open_rss_mib": round(open_rss / (1024 * 1024), 2) if open_rss else None,
            "full_die_hlod_query_ms": round(open_data["full_die_query_ms"], 3),
            "full_die_items": open_data["full_die_stats"]["lod_quads_emitted"]
                + open_data["full_die_stats"]["rect_slices_emitted"]
                + open_data["full_die_stats"]["polys_emitted"]
                + open_data["full_die_stats"]["paths_emitted"],
            "full_die_stats": open_data["full_die_stats"],
        }

    # Check hard Phase 2 gates on flat_fill_2gb
    g2 = results["flat_fill_2gb"]
    gate_failures = []
    if g2["cold_index_ms"] >= 3000.0:
        gate_failures.append(f"cold_index_ms {g2['cold_index_ms']} >= 3000 ms")
    if g2["cold_build_rss_ratio"] is not None and g2["cold_build_rss_ratio"] > 1.5:
        gate_failures.append(f"cold_build_rss_ratio {g2['cold_build_rss_ratio']} > 1.5x")
    if g2["full_die_hlod_query_ms"] >= 2.0:
        gate_failures.append(f"full_die_hlod_query_ms {g2['full_die_hlod_query_ms']} >= 2.0 ms")
    if g2["full_die_items"] >= 300_000:
        gate_failures.append(f"full_die_items {g2['full_die_items']} >= 300,000")
    if g2["warm_open_ms"] >= 50.0:
        gate_failures.append(f"warm_open_ms {g2['warm_open_ms']} >= 50 ms")

    out = {"ok": len(gate_failures) == 0, "gate_failures": gate_failures, "results": results}
    out_path = root / ".work/phase2_db_receipt.json"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(out, indent=2))
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
