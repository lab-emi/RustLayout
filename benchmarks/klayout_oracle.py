#!/usr/bin/env python3
"""Black-box KLayout reference for the RustLayout benchmarks.

Runs the installed `klayout` in batch mode (`-b`). Each run does one of three jobs and reads
the layout file exactly once, into a read-only layout as KLayout's own viewer does:

  inspect  cells, shapes, instances and the exact bounding box, to check RustLayout's reader
  load     nothing but reading the file, to compare load time and memory
  render   what a viewer does: load, then draw one image, to compare 4K rendering

Timed jobs collect no statistics. `wall_secs` and `peak_rss_mib` belong to the whole process,
of which starting KLayout is a large part for small files; `--startup` measures that alone.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import tempfile
from pathlib import Path
from typing import Any

import harness

KLAYOUT_SCRIPT = r"""
import json
import time
import pya

job = globals()["job"]
path = globals().get("path", "")
top = globals().get("top", "")


def load():
    # `pya.Layout()` would be editable, which loads more slowly than the viewer does.
    layout = pya.Layout(False)
    start = time.perf_counter()
    layout.read(path)
    return layout, time.perf_counter() - start


def inspect():
    layout, load_secs = load()
    tops = [c.name for c in layout.top_cells()]
    primary = top if top and layout.has_cell(top) else (tops[0] if tops else None)
    layers = {}
    for li in layout.layer_indices():
        info = layout.get_info(li)
        entry = {
            "layer": info.layer,
            "datatype": info.datatype,
            "total_shapes": sum(cell.shapes(li).size() for cell in layout.each_cell()),
        }
        if entry["total_shapes"] <= 200000:
            kinds = {"boxes": 0, "polygons": 0, "paths": 0, "texts": 0}
            for cell in layout.each_cell():
                for shape in cell.shapes(li).each():
                    if shape.is_box():
                        kinds["boxes"] += 1
                    elif shape.is_polygon():
                        kinds["polygons"] += 1
                    elif shape.is_path():
                        kinds["paths"] += 1
                    elif shape.is_text():
                        kinds["texts"] += 1
            entry.update(kinds)
        layers["%d/%d" % (info.layer, info.datatype)] = entry
    arrays = singles = 0
    for cell in layout.each_cell():
        for inst in cell.each_inst():
            if inst.is_regular_array():
                arrays += 1
            else:
                singles += 1
    box = layout.cell(primary).bbox() if primary else pya.Box()
    return {
        "dbu_um": layout.dbu,
        "cell_count": layout.cells(),
        "top_cells": sorted(tops),
        "primary_top_cell": primary,
        "top_bbox_dbu": None if box.empty() else [box.left, box.bottom, box.right, box.top],
        "sref_count": singles,
        "aref_count": arrays,
        "layers": dict(sorted(layers.items())),
        "load_secs": load_secs,
    }


def load_only():
    layout, load_secs = load()
    return {"cell_count": layout.cells(), "load_secs": load_secs}


def render():
    settings = {
        "background-color": "#000000",
        "grid-visible": "false",
        "text-visible": "false",
        "cell-box-visible": "false",
        "bitmap-oversampling": "1",
        "default-font-size": "0",
        "drawing-workers": globals()["threads"],
    }
    start = time.perf_counter()
    view = pya.LayoutView()
    view.load_layout(path, True)
    load_secs = time.perf_counter() - start
    start = time.perf_counter()
    if globals().get("lyp"):
        view.load_layer_props(globals()["lyp"])
    cellview = view.active_cellview()
    layout = cellview.layout()
    if top and layout.has_cell(top):
        cellview.cell_name = top
    view.max_hier()
    for name, value in settings.items():
        view.set_config(name, value)
    if globals().get("bbox"):
        box = pya.DBox(*[float(v) * layout.dbu for v in globals()["bbox"].split(",")])
    else:
        box = view.active_cellview().cell.dbbox()
        box = pya.DBox(-1, -1, 1, 1) if box.empty() else box.enlarged(box.width() * 0.02, box.height() * 0.02)
    size = int(globals()["width"]), int(globals()["height"])
    view.save_image_with_options(globals()["image"], size[0], size[1], 1, 1, 0.0, box, False)
    return {
        "cell_count": layout.cells(),
        "drawing_threads": int(view.get_config("drawing-workers")),
        "load_secs": load_secs,
        "draw_secs": time.perf_counter() - start,
    }


jobs = {"startup": dict, "inspect": inspect, "load": load_only, "render": render}
with open(globals()["result"], "w") as f:
    json.dump(jobs[job](), f)
"""


def _run(job: str, path: Path | None = None, **options: Any) -> dict[str, Any]:
    """One KLayout process. Its own numbers, and the wall time and memory of the process."""
    with tempfile.TemporaryDirectory(prefix="rustlayout_klayout_") as tmp:
        script, result = Path(tmp) / "job.py", Path(tmp) / "result.json"
        script.write_text(KLAYOUT_SCRIPT, encoding="utf-8")
        cmd = [str(harness.klayout()), "-b", "-r", str(script)]
        given = {"job": job, "result": result, "path": path and path.resolve(), **options}
        for name, value in given.items():
            if value is not None:
                cmd += ["-rd", f"{name}={value}"]
        run = harness.measure(cmd)
        if not result.is_file():
            raise harness.HarnessError(f"KLayout wrote no result for {path}:\n{run.stdout[-2000:]}")
        data = json.loads(result.read_text(encoding="utf-8"))
    data.update({"wall_secs": round(run.wall_s, 4), "peak_rss_mib": round(run.peak_rss_mib, 2)})
    return data


def startup() -> dict[str, Any]:
    """An empty script: what every other job pays before it touches a layout."""
    return _run("startup")


def inspect(path: Path, top: str | None = None) -> dict[str, Any]:
    return _run("inspect", path, top=top)


def load_only(path: Path) -> dict[str, Any]:
    return _run("load", path)


def render(
    path: Path,
    image: Path,
    width: int = 1024,
    height: int = 1024,
    bbox: str | None = None,
    lyp: Path | None = None,
    top: str | None = None,
) -> dict[str, Any]:
    """Load and draw with as many drawing threads as this host has, like RustLayout."""
    image.parent.mkdir(parents=True, exist_ok=True)
    out = _run(
        "render", path, image=image.resolve(), width=width, height=height, bbox=bbox,
        lyp=lyp and lyp.resolve(), top=top, threads=os.cpu_count() or 1,
    )
    if not image.is_file():
        raise harness.HarnessError(f"KLayout wrote no image for {path}")
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("layout", type=Path, nargs="*", help="GDSII or OASIS files")
    job = parser.add_mutually_exclusive_group()
    job.add_argument("--load-only", action="store_true", help="time the load instead of inspecting")
    job.add_argument("--render-out", type=Path, metavar="PNG", help="render one layout instead of inspecting")
    job.add_argument("--startup", action="store_true", help="time an empty script")
    parser.add_argument("--lyp", type=Path, help="KLayout layer properties for --render-out")
    parser.add_argument("--width", type=int, default=1024)
    parser.add_argument("--height", type=int, default=1024)
    parser.add_argument("--bbox", metavar="X0,Y0,X1,Y1",
                        help="view of --render-out in database units; write --bbox=-5,... if it starts with a minus")
    parser.add_argument("--top", help="top cell name")
    parser.add_argument("--out", type=Path, help="also write the JSON report to this file")
    args = parser.parse_args()
    if bool(args.layout) == args.startup or (args.render_out and len(args.layout) != 1):
        parser.error("give the layouts to read: one for --render-out, none for --startup")

    if args.startup:
        results = [startup()]
    elif args.render_out:
        results = [render(args.layout[0], args.render_out, args.width, args.height, args.bbox, args.lyp, args.top)]
    elif args.load_only:
        results = [load_only(path) for path in args.layout]
    else:
        results = [inspect(path, args.top) for path in args.layout]
    for path, result in zip(args.layout, results):
        result["file"], result["file_bytes"] = path.name, path.stat().st_size
    version = harness.version_of([str(harness.klayout()), "-v"])
    payload = {"klayout_version": version, **results[0]} if len(results) == 1 else {
        "klayout_version": version, "runs": results}
    if args.out is not None:
        harness.write_json(payload, args.out)
    print(json.dumps(payload, indent=2))
    return 0


if __name__ == "__main__":
    harness.run_script(main)
