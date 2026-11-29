#!/usr/bin/env python3
"""Phase 4 exit-gate verification: 600-frame 3024x1964 flythrough on 2 GB & 1 GB + 1000-frame 512 MiB VRAM cap on 5 GB."""
from __future__ import annotations

import json
import subprocess
from pathlib import Path


def ensure_stress(benchgen: Path, cli: Path, profile: str, gds: Path, rlay: Path) -> None:
    if not gds.exists():
        subprocess.run([str(benchgen), "stress", "--profile", profile, "--out", str(gds)], check=True)
    if not rlay.exists():
        subprocess.run([str(cli), "cache", "build", str(gds), "--out", str(rlay), "--json"], check=True)


def run_bench(cli: Path, path: Path, frames: int, toggle_frames: int, max_vram_mib: int) -> dict:
    proc = subprocess.run(
        [
            str(cli), "bench", str(path),
            "--frames", str(frames),
            "--toggle-frames", str(toggle_frames),
            "--width", "3024", "--height", "1964",
            "--max-vram-mib", str(max_vram_mib),
            "--lod-px", "2.0", "--json",
        ],
        check=True, capture_output=True, text=True,
    )
    return json.loads(proc.stdout)


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    benchgen = root / "target/release/rustlayout-benchgen"
    cli = root / "target/release/rustlayout"
    art = root / "bench-artifacts"
    art.mkdir(parents=True, exist_ok=True)

    ensure_stress(benchgen, cli, "flat-fill", art / "flat_fill_2gb.gds", art / "flat_fill_2gb.rlay")
    ensure_stress(benchgen, cli, "hier-sram", art / "hier_sram_1gb.gds", art / "hier_sram_1gb.rlay")
    ensure_stress(benchgen, cli, "curvilinear", art / "curvilinear_500mb.gds", art / "curvilinear_500mb.rlay")
    ensure_stress(benchgen, cli, "mega-reticle", art / "mega_5gb.gds", art / "mega_5gb.rlay")

    flat_2gb = run_bench(cli, art / "flat_fill_2gb.rlay", frames=600, toggle_frames=40, max_vram_mib=1024)
    hier_1gb = run_bench(cli, art / "hier_sram_1gb.rlay", frames=600, toggle_frames=40, max_vram_mib=1024)
    mega_5gb = run_bench(cli, art / "mega_5gb.rlay", frames=1000, toggle_frames=20, max_vram_mib=512)

    failures = []
    for name, res in [("flat_fill_2gb", flat_2gb), ("hier_sram_1gb", hier_1gb)]:
        if res["p50_frame_ms"] > 8.3:
            failures.append(f"{name}: P50 {res['p50_frame_ms']:.2f} ms > 8.3 ms")
        if res["p95_frame_ms"] > 16.6:
            failures.append(f"{name}: P95 {res['p95_frame_ms']:.2f} ms > 16.6 ms")
        if res["max_frame_ms"] > 33.3:
            failures.append(f"{name}: Max {res['max_frame_ms']:.2f} ms > 33.3 ms")
        if res["p50_toggle_ms"] > 2.0:
            failures.append(f"{name}: Toggle P50 {res['p50_toggle_ms']:.2f} ms > 2.0 ms")

    if mega_5gb["peak_vram_mib"] > 512.0:
        failures.append(f"mega_5gb: peak VRAM {mega_5gb['peak_vram_mib']:.1f} MiB > 512 MiB")

    out = {
        "ok": len(failures) == 0,
        "failures": failures,
        "flat_fill_2gb_600f": flat_2gb,
        "hier_sram_1gb_600f": hier_1gb,
        "mega_5gb_1000f_512mib": mega_5gb,
    }
    receipt = root / ".work/phase4_scale_receipt.json"
    receipt.parent.mkdir(parents=True, exist_ok=True)
    receipt.write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(out, indent=2))
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
