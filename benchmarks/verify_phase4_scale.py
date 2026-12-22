#!/usr/bin/env python3
"""Phase 4 exit-gate verification: 600-frame 3024x1964 flythrough on 2 GB & 1 GB + 1000-frame 512 MiB VRAM cap on 5 GB."""
from __future__ import annotations

import json
from typing import Any

import harness

# Frames, layer-toggle frames and VRAM limit in MiB of the camera flight.
FLIGHTS = {
    "flat_fill_2gb": (600, 40, 1024),
    "hier_sram_1gb": (600, 40, 1024),
    "curvilinear_500mb": (300, 20, 1024),
    "mega_5gb": (1000, 20, 512),
}


def camera_flight(name: str) -> dict[str, Any]:
    """The `rustlayout bench` report of a camera flight on the GPU."""
    frames, toggles, vram_mib = FLIGHTS[name]
    return harness.measure([
        str(harness.rustlayout()), "bench", str(harness.cache_file(name)), "--device", "gpu",
        "--frames", str(frames), "--toggle-frames", str(toggles), "--width", "3024", "--height", "1964",
        "--max-vram-mib", str(vram_mib), "--lod-px", "2.0", "--json",
    ]).json()


def main() -> int:
    names = ["flat_fill_2gb", "hier_sram_1gb", "mega_5gb"]
    harness.generate(names)
    flights = {name: camera_flight(name) for name in names}

    failures = []
    limits = {"p50_frame_ms": 8.3, "p95_frame_ms": 16.6, "max_frame_ms": 33.3, "p50_toggle_ms": 2.0}
    for name in ("flat_fill_2gb", "hier_sram_1gb"):
        for key, limit in limits.items():
            if flights[name][key] > limit:
                failures.append(f"{name}: {key} {flights[name][key]:.2f} ms > {limit} ms")
    if flights["mega_5gb"]["peak_vram_mib"] > 512.0:
        failures.append(f"mega_5gb: peak VRAM {flights['mega_5gb']['peak_vram_mib']:.1f} MiB > 512 MiB")

    out = {"ok": not failures, "failures": failures, "flights": flights}
    harness.write_json(out, harness.WORK / "phase4_scale_receipt.json")
    print(json.dumps(out, indent=2))
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    harness.run_script(main)
