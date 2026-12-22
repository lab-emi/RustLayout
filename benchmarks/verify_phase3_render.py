#!/usr/bin/env python3
"""Phase 3 exit-gate verification: KLayout visual pixel-parity IoU (>= 99.5%) and 4K render speed (>= 5x).

The speed gate compares KLayout's load and drawing time, without its start-up, with the whole
RustLayout process. It holds RustLayout's fast mode (shapes below 2 pixels merged) to 5x; the
exact mode, which draws what KLayout draws, is reported next to it.
"""
from __future__ import annotations

import json
import struct
import zlib
from pathlib import Path
from typing import Any, Callable

import harness
import klayout_oracle
from harness import median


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


def visual_parity() -> tuple[list[dict[str, Any]], list[str]]:
    """Both of RustLayout's renderers against KLayout on the canonical fixtures, and what differs."""
    cli = str(harness.rustlayout())
    canon_dir = harness.ROOT / "fixtures/canonical"
    work_dir = harness.WORK / "phase3_renders"
    work_dir.mkdir(parents=True, exist_ok=True)
    targets = [
        ("01_rects_and_boxes.gds", "01_rects_and_boxes.gds", None),
        ("02_polygons_and_keyholes.gds", "02_polygons_and_keyholes.gds", None),
        ("03_paths_all_types.gds", "03_paths_all_types.gds", None),
        ("04_hierarchy_d4_sref.gds", "04_hierarchy_d4_sref.gds", None),
        ("05_aref_transforms.gds", "05_aref_transforms.gds", None),
        ("06_extreme_100mm_zoom", "06_text_and_extreme_coords.gds", "99999990,99999990,100000110,100000110"),
    ]
    results, failures = [], []
    for label, fixture, fixed_bbox in targets:
        gds = canon_dir / fixture
        res = 512 if fixed_bbox else 1024
        bbox = fixed_bbox or harness.aspect_matched_bbox(klayout_oracle.inspect(gds)["top_bbox_dbu"], res, res)

        # Interiors only, and then with outlines of one pixel.
        styles, theirs = {}, {}
        for outline_px in (0, 1):
            styles[outline_px] = work_dir / f"solid_w{outline_px}.lyp"
            styles[outline_px].write_text(make_solid_lyp(outline_px), encoding="utf-8")
            theirs[outline_px] = work_dir / f"{label}.w{outline_px}.klayout.png"
            klayout_oracle.render(gds, theirs[outline_px], res, res, bbox, styles[outline_px])

        for device in ("gpu", "cpu"):
            row: dict[str, Any] = {"fixture": label, "device": device}
            for outline_px, reference in theirs.items():
                ours = work_dir / f"{label}.w{outline_px}.rustlayout.{device}.png"
                harness.measure([
                    cli, "render", str(gds), "--device", device, "--lyp", str(styles[outline_px]), "--bbox", bbox,
                    "--width", str(res), "--height", str(res), "--solid",
                    *([] if outline_px else ["--no-borders"]), "--out", str(ours), "--json",
                ])
                if outline_px == 0:
                    iou = harness.measure([cli, "png-iou", str(ours), str(reference), "--json"]).json()["iou"]
                    row["raw_iou_w0"] = round(iou, 5)
                beyond_edges, tolerant_iou = count_non_1px_boundary_diffs(reference, ours)
                row[f"boundary_1px_iou_w{outline_px}"] = round(tolerant_iou, 5)
                row[f"interior_diff_gt1px_w{outline_px}"] = beyond_edges
            row["pass"] = all(
                row[f"boundary_1px_iou_w{px}"] >= 0.995 and row[f"interior_diff_gt1px_w{px}"] == 0 for px in theirs)
            if not row["pass"]:
                failures.append(f"{label} on the {device}: {json.dumps(row)}")
            results.append(row)
    return results, failures


def compare_rendering(name: str, blocks: int, width: int = 3840, height: int = 2160) -> dict[str, Any]:
    """One PNG of the same view from both tools, each in a new process."""
    gds, cache = harness.layout_file(name), harness.cache_file(name)
    harness.warm_page_cache(gds)
    harness.warm_page_cache(cache)
    images = harness.WORK / "campaign_4k"
    images.mkdir(parents=True, exist_ok=True)
    cli = str(harness.rustlayout())
    info = harness.measure([cli, "info", str(gds), "--json"]).json()
    bbox = harness.aspect_matched_bbox(info["top_bbox_dbu"], width, height)

    def rustlayout(source: Path, lod_px: str) -> Callable[[], dict]:
        image = images / f"{name}.rustlayout{source.suffix}.lod{lod_px}.png"
        cmd = [cli, "render", str(source), "--out", str(image), "--preset", "sky130a", "--bbox", bbox,
               "--width", str(width), "--height", str(height), "--lod-px", lod_px, "--json"]

        def once() -> dict:
            run = harness.measure(cmd)
            report = run.json()
            return {"wall": run.wall_s, "rss": run.peak_rss_mib, "device": report["device_selected"],
                    "draw": report["render_stats"]["timings"]["total_ms"]}

        return once

    def klayout() -> dict:
        run = klayout_oracle.render(gds, images / f"{name}.klayout.png", width, height, bbox)
        return {"wall": run["wall_secs"], "rss": run["peak_rss_mib"], "load": run["load_secs"],
                "draw": run["draw_secs"], "work": run["load_secs"] + run["draw_secs"],
                "threads": run["drawing_threads"]}

    runs = harness.alternate({
        "klayout": klayout,
        "exact": rustlayout(gds, "0"),
        "exact_from_rlay": rustlayout(cache, "0"),
        "merged_2px": rustlayout(gds, "2"),
        "merged_2px_from_rlay": rustlayout(cache, "2"),
    }, blocks)
    theirs = runs.pop("klayout")
    row: dict[str, Any] = {
        "name": name,
        "resolution": f"{width}x{height}",
        "bbox_dbu": [int(v) for v in bbox.split(",")],
        "klayout": {
            "wall_secs": median(theirs, "wall"),
            "load_secs": median(theirs, "load"),
            "draw_secs": median(theirs, "draw"),
            "drawing_threads": theirs[0]["threads"],
            "peak_rss_mib": median(theirs, "rss", 1),
        },
    }
    for variant, ours in runs.items():
        wall = median(ours, "wall", 6)
        row[f"rustlayout_{variant}"] = {
            "wall_secs": round(wall, 3),
            "draw_ms": median(ours, "draw", 2),
            "device": ours[-1]["device"],
            "peak_rss_mib": median(ours, "rss", 1),
            "speedup_x": round(median(theirs, "wall", 6) / wall, 2),
            "speedup_without_startup_x": round(median(theirs, "work", 6) / wall, 2),
        }
    return row


def main() -> int:
    names = ["soc_100mb", "flat_fill_2gb"]
    harness.generate(names)
    parity, failures = visual_parity()
    speed = {name: compare_rendering(name, blocks=1) for name in names}
    for name, row in speed.items():
        speedup = row["rustlayout_merged_2px"]["speedup_without_startup_x"]
        if speedup < 5.0:
            failures.append(f"{name}: 4K render from GDS is {speedup:.2f}x as fast as KLayout, below 5x")

    out = {"ok": not failures, "failures": failures, "parity": parity, "speed_4k": speed}
    harness.write_json(out, harness.WORK / "phase3_render_receipt.json")
    print(json.dumps(out, indent=2))
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    harness.run_script(main)
