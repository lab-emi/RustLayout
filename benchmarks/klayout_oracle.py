#!/usr/bin/env python3
"""Black-box KLayout 0.30.x oracle & benchmark harness for RustLayout.

Runs local `klayout` in batch mode (`-b`) to extract:
  1. Ground-truth cell count, top cells, per-layer shape counts, SREF/AREF counts, and exact DBU bbox.
  2. Cold load wall-clock time and peak RSS via `/usr/bin/time -l` (macOS) or `/usr/bin/time -v` (Linux).
  3. Optional headless PNG render (`save_image`) at exact DBU bbox and resolution for pixel-parity IoU checks.
"""
from __future__ import annotations

import argparse
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

KLAYOUT_INFO_SCRIPT = r"""
import json
import time
import pya

gds_path = globals()["gds"]
out_json = globals()["out_json"]
render_out = globals().get("render_out", "")
lyp_path = globals().get("lyp", "")
width = int(globals().get("width", "1024"))
height = int(globals().get("height", "1024"))
bbox_str = globals().get("bbox", "")
top_override = globals().get("top", "")

t0 = time.perf_counter()
layout = pya.Layout()
layout.read(gds_path)
load_s = time.perf_counter() - t0

top_cells = [c.name for c in layout.top_cells()]
if top_override and layout.has_cell(top_override):
    top_cell = layout.cell(top_override)
elif top_cells:
    top_cell = layout.cell(top_cells[0])
else:
    top_cell = None

layer_stats = {}
for li in layout.layer_indices():
    info = layout.get_info(li)
    key = f"{info.layer}/{info.datatype}"
    total_shapes = 0
    for cell in layout.each_cell():
        total_shapes += cell.shapes(li).size()
    entry = {
        "layer": info.layer,
        "datatype": info.datatype,
        "total_shapes": total_shapes,
    }
    if total_shapes <= 200_000:
        boxes = 0
        polys = 0
        paths = 0
        texts = 0
        for cell in layout.each_cell():
            for sh in cell.shapes(li).each():
                if sh.is_box():
                    boxes += 1
                elif sh.is_polygon():
                    polys += 1
                elif sh.is_path():
                    paths += 1
                elif sh.is_text():
                    texts += 1
        entry.update({"boxes": boxes, "polygons": polys, "paths": paths, "texts": texts})
    layer_stats[key] = entry

sref_count = 0
aref_count = 0
for cell in layout.each_cell():
    for inst in cell.each_inst():
        if inst.is_regular_array():
            aref_count += 1
        else:
            sref_count += 1

top_bbox_dbu = None
if top_cell is not None:
    b = top_cell.bbox()
    if not b.empty():
        top_bbox_dbu = [int(b.left), int(b.bottom), int(b.right), int(b.top)]

render_s = None
if render_out:
    tr0 = time.perf_counter()
    view = pya.LayoutView()
    view.load_layout(gds_path, True)
    if lyp_path:
        view.load_layer_props(lyp_path)
    if top_override and layout.has_cell(top_override):
        cv = view.active_cellview()
        cv.cell_name = top_override
    view.max_hier()
    for k, v in (
        ("background-color", "#000000"),
        ("grid-visible", "false"),
        ("text-visible", "false"),
        ("cell-box-visible", "false"),
        ("bitmap-oversampling", "1"),
        ("default-font-size", "0"),
    ):
        view.set_config(k, v)
    if bbox_str:
        x0, y0, x1, y1 = [float(v) * layout.dbu for v in bbox_str.split(",")]
        target_box = pya.DBox(x0, y0, x1, y1)
    else:
        cv = view.active_cellview()
        box = cv.cell.dbbox()
        target_box = box.enlarged(box.width() * 0.02, box.height() * 0.02) if not box.empty() else pya.DBox(-1, -1, 1, 1)
    view.save_image_with_options(render_out, width, height, 1, 1, 0.0, target_box, False)
    render_s = time.perf_counter() - tr0

result = {
    "gds": gds_path,
    "dbu_um": layout.dbu,
    "cell_count": layout.cells(),
    "top_cells": sorted(top_cells),
    "primary_top_cell": top_cell.name if top_cell is not None else None,
    "top_bbox_dbu": top_bbox_dbu,
    "sref_count": sref_count,
    "aref_count": aref_count,
    "layers": dict(sorted(layer_stats.items())),
    "klayout_internal_load_secs": load_s,
    "klayout_render_secs": render_s,
}
with open(out_json, "w", encoding="utf-8") as f:
    json.dump(result, f, indent=2)
"""


def find_klayout() -> str:
    for candidate in (shutil.which("klayout"), "/Users/cgao/bin/klayout", "/Applications/klayout.app/Contents/MacOS/klayout"):
        if candidate and os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
    raise FileNotFoundError("klayout binary not found in PATH or /Users/cgao/bin/klayout")


def parse_max_rss_bytes(stderr_text: str) -> int | None:
    if platform.system() == "Darwin":
        # macOS `/usr/bin/time -l`: `<bytes>  maximum resident set size`
        m = re.search(r"(\d+)\s+maximum resident set size", stderr_text)
        if m:
            return int(m.group(1))
    else:
        # GNU time `-v`: `Maximum resident set size (kbytes): <kb>`
        m = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", stderr_text)
        if m:
            return int(m.group(1)) * 1024
    return None


def run_klayout_oracle(
    gds_path: Path,
    lyp_path: Path | None = None,
    render_out: Path | None = None,
    width: int = 1024,
    height: int = 1024,
    bbox: str | None = None,
    top: str | None = None,
) -> dict[str, Any]:
    klayout = find_klayout()
    ver = subprocess.run([klayout, "-v"], capture_output=True, text=True, check=False).stdout.strip()

    with tempfile.TemporaryDirectory(prefix="rustlayout_klayout_") as tmpdir:
        tmp = Path(tmpdir)
        script_path = tmp / "oracle.py"
        out_json = tmp / "out.json"
        script_path.write_text(KLAYOUT_INFO_SCRIPT, encoding="utf-8")

        cmd = []
        if platform.system() == "Darwin":
            cmd.extend(["/usr/bin/time", "-l"])
        elif os.path.isfile("/usr/bin/time"):
            cmd.extend(["/usr/bin/time", "-v"])

        cmd.extend([
            klayout,
            "-b",
            "-r",
            str(script_path),
            "-rd",
            f"gds={gds_path.resolve()}",
            "-rd",
            f"out_json={out_json}",
        ])
        if render_out is not None:
            render_out.parent.mkdir(parents=True, exist_ok=True)
            cmd.extend([
                "-rd",
                f"render_out={render_out.resolve()}",
                "-rd",
                f"width={width}",
                "-rd",
                f"height={height}",
            ])
        if lyp_path is not None:
            cmd.extend(["-rd", f"lyp={lyp_path.resolve()}"])
        if bbox:
            cmd.extend(["-rd", f"bbox={bbox}"])
        if top:
            cmd.extend(["-rd", f"top={top}"])

        t0 = time.perf_counter()
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
        wall_s = time.perf_counter() - t0
        if proc.returncode != 0 or not out_json.exists():
            raise RuntimeError(
                f"KLayout oracle failed (rc={proc.returncode}) on {gds_path}:\n"
                f"STDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
            )

        data = json.loads(out_json.read_text(encoding="utf-8"))
        rss_bytes = parse_max_rss_bytes(proc.stderr)
        file_bytes = gds_path.stat().st_size
        data["klayout_version"] = ver
        data["file_bytes"] = file_bytes
        data["wall_secs"] = round(wall_s, 4)
        data["peak_rss_bytes"] = rss_bytes
        data["peak_rss_mib"] = round(rss_bytes / (1024 * 1024), 2) if rss_bytes is not None else None
        data["rss_to_file_ratio"] = (
            round(rss_bytes / file_bytes, 3) if (rss_bytes is not None and file_bytes > 0) else None
        )
        return data


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gds", type=Path, nargs="+", help="One or more GDSII input files")
    parser.add_argument("--lyp", type=Path, default=None, help="Optional KLayout .lyp file")
    parser.add_argument("--render-out", type=Path, default=None, help="Optional output PNG (single GDS)")
    parser.add_argument("--width", type=int, default=1024)
    parser.add_argument("--height", type=int, default=1024)
    parser.add_argument("--bbox", type=str, default=None, help="Optional DBU bbox x0,y0,x1,y1")
    parser.add_argument("--top", type=str, default=None, help="Optional top cell name")
    parser.add_argument("--out", type=Path, default=None, help="Write JSON report to path")
    args = parser.parse_args()

    results = []
    for path in args.gds:
        res = run_klayout_oracle(
            path,
            lyp_path=args.lyp,
            render_out=args.render_out if len(args.gds) == 1 else None,
            width=args.width,
            height=args.height,
            bbox=args.bbox,
            top=args.top,
        )
        results.append(res)

    payload: Any = results[0] if len(results) == 1 else {"runs": results}
    text = json.dumps(payload, indent=2)
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(text + "\n", encoding="utf-8")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
