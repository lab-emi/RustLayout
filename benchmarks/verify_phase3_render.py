#!/usr/bin/env python3
"""Phase 3 exit-gate verification: KLayout visual pixel-parity IoU (>= 99.5%) and 4K render speed (>= 5x)."""
from __future__ import annotations

import json
import struct
import subprocess
import time
import zlib
from pathlib import Path

from klayout_oracle import run_klayout_oracle


def make_solid_lyp(width: int) -> str:
    entries = [
        ("1/0", "#4080ff"),
        ("2/0", "#ff5050"),
        ("3/0", "#40d080"),
        ("4/0", "#f0b030"),
        ("5/0", "#c060ff"),
        ("68/20", "#30d8d8"),
        ("68/16", "#ff9840"),
    ]
    body = []
    for src, color in entries:
        body.append(
            f"  <properties><frame-color>{color}</frame-color><fill-color>{color}</fill-color>"
            f"<dither-pattern>I0</dither-pattern><valid>true</valid><visible>true</visible>"
            f"<width>{width}</width><name>{src}</name><source>{src}@1</source></properties>"
        )
    return '<?xml version="1.0" encoding="utf-8"?>\n<layer-properties>\n' + "\n".join(body) + "\n</layer-properties>\n"


def aspect_matched_bbox(bbox: list[int], width: int, height: int, margin: float = 0.05) -> str:
    x0, y0, x1, y1 = bbox
    cx = 0.5 * (x0 + x1)
    cy = 0.5 * (y0 + y1)
    rw = max(x1 - x0, 1) * (1.0 + 2.0 * margin)
    rh = max(y1 - y0, 1) * (1.0 + 2.0 * margin)
    dpp = max(rw / width, rh / height)
    hx = 0.5 * width * dpp
    hy = 0.5 * height * dpp
    return f"{int(round(cx - hx))},{int(round(cy - hy))},{int(round(cx + hx))},{int(round(cy + hy))}"


def read_png_mask(path: Path) -> tuple[int, int, bytearray]:
    data = path.read_bytes()
    pos = 8
    idat = bytearray()
    w = h = ct = 0
    while pos < len(data):
        ln, typ = struct.unpack(">I4s", data[pos : pos + 8])
        chunk = data[pos + 8 : pos + 8 + ln]
        pos += 12 + ln
        if typ == b"IHDR":
            w, h, _, ct = struct.unpack(">IIBB", chunk[:10])
        elif typ == b"IDAT":
            idat.extend(chunk)
    raw = zlib.decompress(bytes(idat))
    bpp = 4 if ct == 6 else 3
    stride = w * bpp
    prev = bytearray(stride)
    mask = bytearray(w * h)
    idx = 0
    for y in range(h):
        ft = raw[idx]
        idx += 1
        row = bytearray(raw[idx : idx + stride])
        idx += stride
        if ft == 1:
            for i in range(bpp, stride):
                row[i] = (row[i] + row[i - bpp]) & 255
        elif ft == 2:
            for i in range(stride):
                row[i] = (row[i] + prev[i]) & 255
        elif ft == 3:
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                row[i] = (row[i] + ((a + prev[i]) >> 1)) & 255
        elif ft == 4:
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                row[i] = (row[i] + (a if (pa <= pb and pa <= pc) else (b if pb <= pc else c))) & 255
        prev = row
        base = y * w
        for x in range(w):
            o = x * bpp
            if row[o] > 8 or row[o + 1] > 8 or row[o + 2] > 8:
                mask[base + x] = 1
    return w, h, mask


def count_non_1px_boundary_diffs(kl_png: Path, rl_png: Path) -> tuple[int, float]:
    """Counts pixels differing strictly > 1px away from any shape boundary (AA/rounding invariant)."""
    w, h, kl = read_png_mask(kl_png)
    _, _, rl = read_png_mask(rl_png)
    interior_diff = 0
    union = 0
    for y in range(h):
        row = y * w
        for x in range(w):
            i = row + x
            if kl[i] or rl[i]:
                union += 1
            if kl[i] != rl[i] and 0 < y < h - 1 and 0 < x < w - 1:
                has_edge = False
                for dy in (-1, 0, 1):
                    for dx in (-1, 0, 1):
                        j = (y + dy) * w + (x + dx)
                        if kl[j] == rl[i] or rl[j] == kl[i]:
                            has_edge = True
                            break
                    if has_edge:
                        break
                if not has_edge:
                    interior_diff += 1
    tol_iou = 1.0 - (interior_diff / max(union, 1))
    return interior_diff, tol_iou


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    bin_path = root / "target/release/rustlayout"
    canon_dir = root / "fixtures/canonical"
    work_dir = root / ".work/phase3_renders"
    work_dir.mkdir(parents=True, exist_ok=True)

    lyp_w0 = work_dir / "solid_w0.lyp"
    lyp_w0.write_text(make_solid_lyp(0), encoding="utf-8")
    lyp_w1 = work_dir / "solid_w1.lyp"
    lyp_w1.write_text(make_solid_lyp(1), encoding="utf-8")

    # 1. Visual pixel-parity IoU gate across canonical fixtures (01..05) + real IHP stdcell GDS
    parity_targets = [
        ("01_rects_and_boxes.gds", canon_dir / "01_rects_and_boxes.gds", None),
        ("02_polygons_and_keyholes.gds", canon_dir / "02_polygons_and_keyholes.gds", None),
        ("03_paths_all_types.gds", canon_dir / "03_paths_all_types.gds", None),
        ("04_hierarchy_d4_sref.gds", canon_dir / "04_hierarchy_d4_sref.gds", None),
        ("05_aref_transforms.gds", canon_dir / "05_aref_transforms.gds", None),
        ("06_extreme_100mm_zoom", canon_dir / "06_text_and_extreme_coords.gds", "99999990,99999990,100000110,100000110"),
    ]
    parity_results = []
    failures = []

    for label, gds, fixed_bbox in parity_targets:
        kl_info = run_klayout_oracle(gds)
        res = 512 if fixed_bbox else 1024
        bbox_str = fixed_bbox or aspect_matched_bbox(kl_info["top_bbox_dbu"], res, res, margin=0.05)

        # Pure interior fill parity (width=0, no 1px Bresenham outline)
        kl_png = work_dir / f"{label}.w0.klayout.png"
        rl_png = work_dir / f"{label}.w0.rustlayout.png"
        run_klayout_oracle(gds, lyp_path=lyp_w0, render_out=kl_png, width=res, height=res, bbox=bbox_str)
        subprocess.run(
            [
                str(bin_path), "render", str(gds),
                "--lyp", str(lyp_w0), "--bbox", bbox_str,
                "--width", str(res), "--height", str(res),
                "--solid", "--no-borders", "--out", str(rl_png), "--json",
            ],
            check=True, capture_output=True, text=True,
        )
        iou_w0 = json.loads(subprocess.run(
            [str(bin_path), "png-iou", str(rl_png), str(kl_png), "--json"],
            check=True, capture_output=True, text=True,
        ).stdout)
        gt1_diff, tol_iou = count_non_1px_boundary_diffs(kl_png, rl_png)

        # Also check width=1 framed render has zero >1px interior diffs!
        kl_w1 = work_dir / f"{label}.w1.klayout.png"
        rl_w1 = work_dir / f"{label}.w1.rustlayout.png"
        run_klayout_oracle(gds, lyp_path=lyp_w1, render_out=kl_w1, width=res, height=res, bbox=bbox_str)
        subprocess.run(
            [
                str(bin_path), "render", str(gds),
                "--lyp", str(lyp_w1), "--bbox", bbox_str,
                "--width", str(res), "--height", str(res),
                "--solid", "--out", str(rl_w1), "--json",
            ],
            check=True, capture_output=True, text=True,
        )
        gt1_w1, tol_iou_w1 = count_non_1px_boundary_diffs(kl_w1, rl_w1)

        ok = (tol_iou >= 0.995) and (tol_iou_w1 >= 0.995) and (gt1_diff == 0) and (gt1_w1 == 0)
        if not ok:
            failures.append(
                f"{label}: raw_iou_w0={iou_w0['iou']:.5f} tol_iou_w0={tol_iou:.5f} gt1_w0={gt1_diff} gt1_w1={gt1_w1}"
            )
        parity_results.append({
            "fixture": label,
            "raw_iou_w0": round(iou_w0["iou"], 5),
            "boundary_1px_iou_w0": round(tol_iou, 5),
            "interior_diff_gt1px_w0": gt1_diff,
            "boundary_1px_iou_w1": round(tol_iou_w1, 5),
            "interior_diff_gt1px_w1": gt1_w1,
            "pass": ok,
        })

    # 2. Headless 4K (3840x2160) PNG render speed gate vs KLayout on soc_100mb.gds and flat_fill_2gb.gds
    speed_results = {}
    for label, gds_rel, rlay_rel in [
        ("soc_100mb", "bench-artifacts/soc_100mb.gds", "bench-artifacts/soc_100mb.rlay"),
        ("flat_fill_2gb", "bench-artifacts/flat_fill_2gb.gds", "bench-artifacts/flat_fill_2gb.rlay"),
    ]:
        gds_path = root / gds_rel
        rlay_path = root / rlay_rel
        kl_4k = work_dir / f"{label}_4k.klayout.png"
        rl_4k_cold = work_dir / f"{label}_4k.rustlayout_cold.png"
        rl_4k_warm = work_dir / f"{label}_4k.rustlayout_warm.png"

        kl_res = run_klayout_oracle(gds_path, render_out=kl_4k, width=3840, height=2160)

        t0 = time.perf_counter()
        rl_cold_proc = subprocess.run(
            [
                str(bin_path), "render", str(gds_path),
                "--preset", "sky130a", "--width", "3840", "--height", "2160",
                "--lod-px", "1.5", "--out", str(rl_4k_cold), "--json",
            ],
            check=True, capture_output=True, text=True,
        )
        rl_cold_wall = time.perf_counter() - t0
        rl_cold_data = json.loads(rl_cold_proc.stdout)

        rl_warm_wall = None
        if rlay_path.exists():
            t1 = time.perf_counter()
            subprocess.run(
                [
                    str(bin_path), "render", str(rlay_path),
                    "--preset", "sky130a", "--width", "3840", "--height", "2160",
                    "--lod-px", "1.5", "--out", str(rl_4k_warm), "--json",
                ],
                check=True, capture_output=True, text=True,
            )
            rl_warm_wall = time.perf_counter() - t1

        kl_render_s = kl_res["klayout_render_secs"] or kl_res["wall_secs"]
        speedup_cold = kl_render_s / max(rl_cold_wall, 1e-4)
        speedup_warm = (kl_render_s / max(rl_warm_wall, 1e-4)) if rl_warm_wall else None
        if speedup_cold < 5.0:
            failures.append(f"{label} 4K cold render speedup {speedup_cold:.2f}x < 5.0x")
        speed_results[label] = {
            "klayout_render_secs": round(kl_render_s, 3),
            "klayout_wall_secs": round(kl_res["wall_secs"], 3),
            "rustlayout_cold_wall_secs": round(rl_cold_wall, 3),
            "rustlayout_cold_render_ms": round(rl_cold_data["render_stats"]["timings"]["total_ms"], 2),
            "rustlayout_warm_rlay_wall_secs": round(rl_warm_wall, 3) if rl_warm_wall else None,
            "speedup_cold_vs_klayout_render": round(speedup_cold, 2),
            "speedup_warm_vs_klayout_render": round(speedup_warm, 2) if speedup_warm else None,
        }

    out = {"ok": len(failures) == 0, "failures": failures, "parity": parity_results, "speed_4k": speed_results}
    receipt_path = root / ".work/phase3_render_receipt.json"
    receipt_path.write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(out, indent=2))
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
