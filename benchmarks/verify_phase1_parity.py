#!/usr/bin/env python3
"""Phase 1 check: RustLayout reads every layout exactly as KLayout does, and how fast."""
from __future__ import annotations

import json

import harness
import klayout_oracle

EXACT = ["cell_count", "top_cells", "top_bbox_dbu", "sref_count", "aref_count"]


def check_parity(rl: dict, kl: dict, label: str) -> list[str]:
    errs = [f"{label}: {key} mismatch rl={rl[key]} vs kl={kl[key]}" for key in EXACT if rl[key] != kl[key]]
    if abs(rl["dbu_um"] - kl["dbu_um"]) > 1e-9:
        errs.append(f"{label}: dbu_um mismatch rl={rl['dbu_um']} vs kl={kl['dbu_um']}")
    rl_layers = {k: v["total_shapes"] for k, v in rl["layers"].items()}
    kl_layers = {k: v["total_shapes"] for k, v in kl["layers"].items()}
    if rl_layers != kl_layers:
        errs.append(f"{label}: layer shape counts mismatch rl={rl_layers} vs kl={kl_layers}")
    return errs


def main() -> int:
    cli = str(harness.rustlayout())
    files = sorted((harness.ROOT / "fixtures/canonical").glob("*.gds"))
    found, skipped = harness.existing(["rustroad_combined", "ihp_sg13g2_stdcell", "soc_100mb", "flat_fill_2gb"])
    files += [path for _, path in found]

    all_errors: list[str] = []
    receipts = []
    for gds in files:
        kl = klayout_oracle.inspect(gds)
        # A run without the statistics above, so that they do not count as KLayout's memory.
        load = klayout_oracle.load_only(gds)
        run = harness.measure([cli, "info", str(gds), "--json", "--top", kl["primary_top_cell"]])
        rl = run.json()
        errs = check_parity(rl, kl, gds.name)
        all_errors.extend(errs)
        file_mib = gds.stat().st_size / harness.MIB
        receipts.append({
            "file": gds.name,
            "file_mib": round(file_mib, 2),
            "parity_ok": not errs,
            "rustlayout_parse_ms": round(rl["timings"]["total_ms"], 2),
            "rustlayout_scan_ms": round(rl["timings"]["scan_ms"], 2),
            "rustlayout_decode_ms": round(rl["timings"]["decode_ms"], 2),
            "rustlayout_wall_ms": round(run.wall_s * 1000.0, 2),
            "rustlayout_rss_mib": round(run.peak_rss_mib, 2),
            "rustlayout_rss_ratio": round(run.peak_rss_mib / file_mib, 3),
            "klayout_load_ms": round(load["load_secs"] * 1000.0, 2),
            "klayout_wall_ms": round(load["wall_secs"] * 1000.0, 2),
            "klayout_rss_mib": load["peak_rss_mib"],
            "speedup_vs_klayout_load": round(load["load_secs"] * 1000.0 / max(rl["timings"]["total_ms"], 0.01), 2),
        })

    out = {"ok": not all_errors, "errors": all_errors, "skipped": skipped, "receipts": receipts}
    harness.write_json(out, harness.WORK / "phase1_parity_receipt.json")
    print(json.dumps(out, indent=2))
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    harness.run_script(main)
