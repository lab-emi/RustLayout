#!/usr/bin/env python3
"""Phase 7 quiet-host head-to-head benchmark campaign: RustLayout vs. KLayout 0.30.x.

Produces a compact, reproducible receipt at `docs/benchmarks/receipt.json` covering:
  - Real open-PDK standard-cell libraries (SKY130A, IHP SG13G2, GF180MCU D, RustROAD combined)
  - Synthetic GB-scale stress suite (soc_100mb, curvilinear_500mb, hier_sram_1gb, flat_fill_2gb, mega_5gb)
  - Cold parse & peak RSS vs KLayout (/usr/bin/time -l)
  - Cold Hilbert BVH index build & warm zero-copy .rlay mmap reopen
  - Headless 4K (3840x2160) PNG render speed vs KLayout
  - 600-frame Retina (3024x1964) GPU flythrough P50/P95/P99/Max + layer-toggle P50 + VRAM cap
  - Real-time Retina GPU Visual XOR Diff + Phase 3 pixel parity + Phase 6 OASIS/.gds.gz parity
"""
from __future__ import annotations

import datetime
import json
import platform
import re
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CLI = ROOT / "target/release/rustlayout"
BENCHGEN = ROOT / "target/release/rustlayout-benchgen"
ORACLE = ROOT / "benchmarks/klayout_oracle.py"
ART = ROOT / "bench-artifacts"
WORK = ROOT / ".work"


def parse_max_rss_bytes(stderr: str) -> int | None:
    m = re.search(r"^\s*(\d+)\s+maximum resident set size", stderr, re.MULTILINE)
    if m:
        return int(m.group(1))
    m = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", stderr)
    if m:
        return int(m.group(1)) * 1024
    return None


def run_timed_rss(cmd: list[str]) -> tuple[str, float, int | None]:
    time_flag = "-l" if platform.system() == "Darwin" else "-v"
    t0 = time.perf_counter()
    proc = subprocess.run(["/usr/bin/time", time_flag, *cmd], check=True, capture_output=True, text=True)
    wall_s = time.perf_counter() - t0
    return proc.stdout, wall_s, parse_max_rss_bytes(proc.stderr)


def median(vals: list[float]) -> float:
    s = sorted(vals)
    return s[len(s) // 2]


def host_metadata() -> dict:
    def cmd_out(args: list[str]) -> str:
        try:
            return subprocess.check_output(args, text=True, stderr=subprocess.DEVNULL).strip()
        except Exception:
            return "unknown"

    cpu = cmd_out(["sysctl", "-n", "machdep.cpu.brand_string"]) if platform.system() == "Darwin" else platform.processor()
    mem_bytes = cmd_out(["sysctl", "-n", "hw.memsize"]) if platform.system() == "Darwin" else "0"
    cores = cmd_out(["sysctl", "-n", "hw.logicalcpu"]) if platform.system() == "Darwin" else "unknown"
    return {
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "os": f"{platform.system()} {platform.release()} ({platform.machine()})",
        "cpu": cpu,
        "logical_cores": int(cores) if cores.isdigit() else cores,
        "ram_gib": round(int(mem_bytes) / (1024**3), 1) if mem_bytes.isdigit() else None,
        "rustc": cmd_out(["rustc", "--version"]),
        "klayout": cmd_out(["/Users/cgao/bin/klayout", "-v"]),
        "git_sha": cmd_out(["git", "-C", str(ROOT), "rev-parse", "--short", "HEAD"]),
    }


def ensure_stress(profile: str, gds: Path, rlay: Path) -> None:
    ART.mkdir(parents=True, exist_ok=True)
    if not gds.exists():
        subprocess.run([str(BENCHGEN), "stress", "--profile", profile, "--out", str(gds)], check=True)
    if not rlay.exists():
        subprocess.run([str(CLI), "cache", "build", str(gds), "--out", str(rlay), "--json"], check=True)


def paired_parse_comparison(label: str, gds: Path, blocks: int = 3) -> dict:
    rl_ms, rl_rss = [], []
    kl_ms, kl_rss = [], []
    cell_count = 0
    file_bytes = gds.stat().st_size

    for b in range(blocks):
        # Alternate execution order to avoid thermal/cache ordering bias
        order = ("rl", "kl") if (b % 2 == 0) else ("kl", "rl")
        for tool in order:
            if tool == "rl":
                out, _, rss = run_timed_rss([str(CLI), "info", str(gds), "--json"])
                rep = json.loads(out)
                rl_ms.append(rep["timings"]["total_ms"])
                cell_count = rep["cell_count"]
                if rss is not None:
                    rl_rss.append(rss / (1024 * 1024))
            else:
                out = subprocess.check_output([sys.executable, str(ORACLE), str(gds)], text=True)
                rep = json.loads(out)
                kl_ms.append(rep["klayout_internal_load_secs"] * 1000.0)
                if rep.get("peak_rss_mib") is not None:
                    kl_rss.append(rep["peak_rss_mib"])

    rl_p50 = median(rl_ms)
    kl_p50 = median(kl_ms)
    rl_rss_p50 = median(rl_rss) if rl_rss else None
    kl_rss_p50 = median(kl_rss) if kl_rss else None
    return {
        "name": label,
        "file_mib": round(file_bytes / (1024 * 1024), 2),
        "cell_count": cell_count,
        "rustlayout_parse_ms": round(rl_p50, 2),
        "klayout_load_ms": round(kl_p50, 2),
        "speedup_x": round(kl_p50 / max(rl_p50, 0.01), 2),
        "rustlayout_rss_mib": round(rl_rss_p50, 1) if rl_rss_p50 is not None else None,
        "klayout_rss_mib": round(kl_rss_p50, 1) if kl_rss_p50 is not None else None,
        "rss_ratio_to_file": round((rl_rss_p50 * 1024 * 1024) / max(file_bytes, 1), 3) if rl_rss_p50 else None,
    }


def paired_4k_render_comparison(label: str, gds: Path, rlay: Path) -> dict:
    tmp_dir = WORK / "campaign_4k"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    rl_cold_png = tmp_dir / f"{label}_rl_cold.png"
    rl_warm_png = tmp_dir / f"{label}_rl_warm.png"
    kl_png = tmp_dir / f"{label}_kl.png"

    out_cold, wall_cold, _ = run_timed_rss([
        str(CLI), "render", str(gds), "--out", str(rl_cold_png),
        "--preset", "sky130a", "--width", "3840", "--height", "2160", "--lod-px", "2.0", "--json",
    ])
    rep_cold = json.loads(out_cold)

    out_warm, wall_warm, _ = run_timed_rss([
        str(CLI), "render", str(rlay), "--out", str(rl_warm_png),
        "--preset", "sky130a", "--width", "3840", "--height", "2160", "--lod-px", "2.0", "--json",
    ])
    rep_warm = json.loads(out_warm)

    kl_out = subprocess.check_output([
        sys.executable, str(ORACLE), str(gds),
        "--render-out", str(kl_png), "--width", "3840", "--height", "2160",
    ], text=True)
    kl_rep = json.loads(kl_out)
    kl_wall = kl_rep["wall_secs"]

    return {
        "name": label,
        "resolution": "3840x2160",
        "rustlayout_cold_secs": round(wall_cold, 3),
        "rustlayout_warm_rlay_secs": round(wall_warm, 3),
        "rustlayout_gpu_render_ms": round(rep_warm["render_stats"]["timings"]["total_ms"], 2),
        "klayout_wall_secs": round(kl_wall, 3),
        "cold_speedup_x": round(kl_wall / max(wall_cold, 0.001), 2),
        "warm_speedup_x": round(kl_wall / max(wall_warm, 0.001), 2),
    }


def cache_index_metrics(label: str, gds: Path, rlay: Path) -> dict:
    out_build, _, rss_build = run_timed_rss([
        str(CLI), "cache", "build", str(gds), "--out", str(rlay), "--json",
    ])
    rep_b = json.loads(out_build)
    out_open = subprocess.check_output([str(CLI), "cache", "open", str(rlay), "--json"], text=True)
    rep_o = json.loads(out_open)
    file_bytes = gds.stat().st_size
    return {
        "name": label,
        "gds_mib": round(file_bytes / (1024 * 1024), 2),
        "rlay_mib": round(rlay.stat().st_size / (1024 * 1024), 2),
        "cold_index_ms": round(rep_b["build_timings"]["total_ms"], 2),
        "write_rlay_ms": round(rep_b["write_ms"], 2),
        "warm_mmap_open_ms": round(rep_o["open_ms"], 3),
        "full_die_hlod_query_ms": round(rep_o["full_die_query_ms"], 3),
        "full_die_hlod_items": rep_o["full_die_stats"]["lod_quads_emitted"] + rep_o["full_die_stats"]["rect_slices_emitted"],
        "index_peak_rss_mib": round(rss_build / (1024 * 1024), 1) if rss_build else None,
        "index_rss_ratio": round(rss_build / max(file_bytes, 1), 3) if rss_build else None,
    }


def main() -> int:
    ensure_stress("soc-block", ART / "soc_100mb.gds", ART / "soc_100mb.rlay")
    ensure_stress("curvilinear", ART / "curvilinear_500mb.gds", ART / "curvilinear_500mb.rlay")
    ensure_stress("hier-sram", ART / "hier_sram_1gb.gds", ART / "hier_sram_1gb.rlay")
    ensure_stress("flat-fill", ART / "flat_fill_2gb.gds", ART / "flat_fill_2gb.rlay")
    ensure_stress("mega-reticle", ART / "mega_5gb.gds", ART / "mega_5gb.rlay")

    # 1. Real open-PDK layouts
    pdk_targets: list[tuple[str, Path]] = []
    for label, pat in [
        ("sky130_fd_sc_hd", "/Users/cgao/pdks/**/sky130_fd_sc_hd.gds"),
        ("ihp_sg13g2_stdcell", "/Users/cgao/pdks/**/sg13g2_stdcell.gds"),
        ("gf180mcu_fd_sc_mcu7t5v0", "/Users/cgao/pdks/**/gf180mcu_fd_sc_mcu7t5v0.gds"),
        ("rustroad_combined", "/Users/cgao/git/RustEDA/modules/RustROAD/**/combined.gds"),
    ]:
        matches = sorted(Path("/").glob(pat.lstrip("/")))
        if matches:
            pdk_targets.append((label, matches[0]))

    parse_results = []
    for label, path in pdk_targets:
        parse_results.append(paired_parse_comparison(label, path, blocks=3))

    # 2. Synthetic GB-scale stress layouts (3 blocks for <= 2 GiB, 1 block for 5 GiB to keep runtime tidy)
    for label, fname, blocks in [
        ("soc_100mb", "soc_100mb.gds", 3),
        ("curvilinear_500mb", "curvilinear_500mb.gds", 3),
        ("hier_sram_1gb", "hier_sram_1gb.gds", 3),
        ("flat_fill_2gb", "flat_fill_2gb.gds", 3),
        ("mega_5gb", "mega_5gb.gds", 1),
    ]:
        parse_results.append(paired_parse_comparison(label, ART / fname, blocks=blocks))

    # 3. Cold Hilbert BVH + HLOD index build & warm .rlay mmap reopen
    index_results = [
        cache_index_metrics("soc_100mb", ART / "soc_100mb.gds", ART / "soc_100mb.rlay"),
        cache_index_metrics("hier_sram_1gb", ART / "hier_sram_1gb.gds", ART / "hier_sram_1gb.rlay"),
        cache_index_metrics("flat_fill_2gb", ART / "flat_fill_2gb.gds", ART / "flat_fill_2gb.rlay"),
        cache_index_metrics("mega_5gb", ART / "mega_5gb.gds", ART / "mega_5gb.rlay"),
    ]

    # 4. Headless 4K (3840x2160) PNG render speed vs KLayout
    render_4k_results = [
        paired_4k_render_comparison("soc_100mb", ART / "soc_100mb.gds", ART / "soc_100mb.rlay"),
        paired_4k_render_comparison("flat_fill_2gb", ART / "flat_fill_2gb.gds", ART / "flat_fill_2gb.rlay"),
    ]

    # 5. Interactive Retina (3024x1964) GPU flythrough (Phase 4 receipt + curvilinear 500 MB)
    def run_gpu_bench(rlay: Path, frames: int, toggle: int, vram: int) -> dict:
        out = subprocess.check_output([
            str(CLI), "bench", str(rlay),
            "--frames", str(frames), "--toggle-frames", str(toggle),
            "--width", "3024", "--height", "1964",
            "--max-vram-mib", str(vram), "--lod-px", "2.0", "--json",
        ], text=True)
        r = json.loads(out)
        return {
            "name": rlay.stem,
            "adapter": r["adapter"],
            "backend": r["backend"],
            "resolution": f"{r['width']}x{r['height']}",
            "frames": r["frames"],
            "p50_frame_ms": round(r["p50_frame_ms"], 2),
            "p95_frame_ms": round(r["p95_frame_ms"], 2),
            "p99_frame_ms": round(r["p99_frame_ms"], 2),
            "max_frame_ms": round(r["max_frame_ms"], 2),
            "p50_toggle_ms": round(r["p50_toggle_ms"], 2),
            "peak_vram_mib": round(r["peak_vram_mib"], 1),
            "max_vram_mib": r["max_vram_mib"],
            "vram_evictions": r["vram_evictions"],
        }

    gpu_flythrough = [
        run_gpu_bench(ART / "flat_fill_2gb.rlay", 600, 40, 1024),
        run_gpu_bench(ART / "hier_sram_1gb.rlay", 600, 40, 1024),
        run_gpu_bench(ART / "curvilinear_500mb.rlay", 300, 20, 1024),
        run_gpu_bench(ART / "mega_5gb.rlay", 1000, 20, 512),
    ]

    # Attach verified Phase 3 & Phase 6 receipts when present
    phase3 = json.loads((WORK / "phase3_render_receipt.json").read_text()) if (WORK / "phase3_render_receipt.json").exists() else None
    phase6 = json.loads((WORK / "phase6_formats_xor_receipt.json").read_text()) if (WORK / "phase6_formats_xor_receipt.json").exists() else None

    receipt = {
        "schema": "rusteda.v1",
        "campaign": "rustlayout-vs-klayout-head-to-head",
        "host": host_metadata(),
        "parse_and_memory": parse_results,
        "index_and_warm_cache": index_results,
        "headless_4k_render": render_4k_results,
        "gpu_retina_flythrough": gpu_flythrough,
        "visual_parity_summary": {
            "ok": phase3["ok"],
            "fixtures": [
                {
                    "fixture": f["fixture"],
                    "raw_iou": f["raw_iou_w0"],
                    "boundary_1px_iou": f["boundary_1px_iou_w0"],
                    "interior_diff_gt1px": f["interior_diff_gt1px_w0"],
                }
                for f in phase3["parity"]
            ],
        } if phase3 else None,
        "formats_and_xor_summary": {
            "ok": phase6["ok"],
            "formats_tested": len(phase6["format_parity"]),
            "xor_1dbu_diff_pixels": phase6["xor_1dbu_diff_pixels"],
            "xor_retina_bench": phase6["xor_retina_bench"],
        } if phase6 else None,
    }

    out_path = ROOT / "docs/benchmarks/receipt.json"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote benchmark receipt -> {out_path}")
    print(json.dumps(receipt, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
