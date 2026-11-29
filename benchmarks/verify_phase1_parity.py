#!/usr/bin/env python3
"""Phase 1 parity & performance verification against KLayout 0.30.13."""
from __future__ import annotations

import json
import os
import platform
import re
import subprocess
import sys
import time
from pathlib import Path

from klayout_oracle import parse_max_rss_bytes, run_klayout_oracle


def run_rustlayout_info(bin_path: Path, gds_path: Path, top: str | None = None) -> tuple[dict, float, int | None]:
    cmd = []
    if platform.system() == "Darwin":
        cmd.extend(["/usr/bin/time", "-l"])
    elif os.path.isfile("/usr/bin/time"):
        cmd.extend(["/usr/bin/time", "-v"])
    cmd.extend([str(bin_path), "info", str(gds_path), "--json"])
    if top:
        cmd.extend(["--top", top])
    t0 = time.perf_counter()
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    wall_s = time.perf_counter() - t0
    if proc.returncode != 0:
        raise RuntimeError(f"rustlayout info failed on {gds_path}:\n{proc.stderr}")
    data = json.loads(proc.stdout)
    rss = parse_max_rss_bytes(proc.stderr)
    return data, wall_s, rss


def check_parity(rl: dict, kl: dict, label: str) -> list[str]:
    errs = []
    if rl["cell_count"] != kl["cell_count"]:
        errs.append(f"{label}: cell_count mismatch rl={rl['cell_count']} vs kl={kl['cell_count']}")
    if rl["top_cells"] != kl["top_cells"]:
        errs.append(f"{label}: top_cells mismatch rl={rl['top_cells']} vs kl={kl['top_cells']}")
    if rl["top_bbox_dbu"] != kl["top_bbox_dbu"]:
        errs.append(f"{label}: top_bbox_dbu mismatch rl={rl['top_bbox_dbu']} vs kl={kl['top_bbox_dbu']}")
    if rl["sref_count"] != kl["sref_count"]:
        errs.append(f"{label}: sref_count mismatch rl={rl['sref_count']} vs kl={kl['sref_count']}")
    if rl["aref_count"] != kl["aref_count"]:
        errs.append(f"{label}: aref_count mismatch rl={rl['aref_count']} vs kl={kl['aref_count']}")
    if abs(rl["dbu_um"] - kl["dbu_um"]) > 1e-9:
        errs.append(f"{label}: dbu_um mismatch rl={rl['dbu_um']} vs kl={kl['dbu_um']}")

    rl_layers = {k: v["total_shapes"] for k, v in rl["layers"].items()}
    kl_layers = {k: v["total_shapes"] for k, v in kl["layers"].items()}
    if rl_layers != kl_layers:
        errs.append(f"{label}: layer shape counts mismatch rl={rl_layers} vs kl={kl_layers}")
    return errs


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    bin_path = root / "target/release/rustlayout"
    if not bin_path.exists():
        raise FileNotFoundError(f"Missing release binary {bin_path}")

    files: list[Path] = sorted((root / "fixtures/canonical").glob("*.gds"))
    # Include real RustROAD and IHP PDK GDS files when available
    candidates = [
        root.parent / "RustROAD/crates/rustroad-flow/tests/fixtures/steps/physical/expected/combined.gds",
        Path("/Users/cgao/pdks/ihp-open-pdk/9f202573b9dbcc8fca20a7a98c22342e60fdb030745dd81fdcd92466e2cd09f7/root/ihp-sg13g2/libs.ref/sg13g2_stdcell/gds/sg13g2_stdcell.gds"),
        root / "bench-artifacts/soc_100mb.gds",
        root / "bench-artifacts/flat_fill_2gb.gds",
    ]
    for p in candidates:
        if p.exists():
            files.append(p)

    all_errors: list[str] = []
    receipts = []
    for gds in files:
        kl = run_klayout_oracle(gds)
        top = kl["primary_top_cell"]
        rl, rl_wall, rl_rss = run_rustlayout_info(bin_path, gds, top=top)
        errs = check_parity(rl, kl, gds.name)
        all_errors.extend(errs)
        file_bytes = gds.stat().st_size
        receipts.append({
            "file": gds.name,
            "file_mib": round(file_bytes / (1024 * 1024), 2),
            "parity_ok": len(errs) == 0,
            "rustlayout_parse_ms": round(rl["timings"]["total_ms"], 2),
            "rustlayout_scan_ms": round(rl["timings"]["scan_ms"], 2),
            "rustlayout_decode_ms": round(rl["timings"]["decode_ms"], 2),
            "rustlayout_wall_ms": round(rl_wall * 1000.0, 2),
            "rustlayout_rss_mib": round(rl_rss / (1024 * 1024), 2) if rl_rss else None,
            "rustlayout_rss_ratio": round(rl_rss / file_bytes, 3) if (rl_rss and file_bytes) else None,
            "klayout_load_ms": round(kl["klayout_internal_load_secs"] * 1000.0, 2),
            "klayout_wall_ms": round(kl["wall_secs"] * 1000.0, 2),
            "klayout_rss_mib": kl["peak_rss_mib"],
            "speedup_vs_klayout_load": round((kl["klayout_internal_load_secs"] * 1000.0) / max(rl["timings"]["total_ms"], 0.01), 2),
        })

    out = {"ok": len(all_errors) == 0, "errors": all_errors, "receipts": receipts}
    out_path = root / ".work/phase1_parity_receipt.json"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(out, indent=2))
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
