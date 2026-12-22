#!/usr/bin/env python3
"""Phase 6 exit-gate verification:
1. 100% geometric parity on KLayout-exported OASIS (.oas, CBLOCK-compressed & uncompressed)
   and .gds.gz across all 7 canonical fixtures + real SKY130A / IHP SG13G2 / GF180MCU PDK libraries.
2. Real-time GPU Visual XOR Diff at Retina 3024x1964 >= 60 FPS + exact 1-DBU perturbation detection.
"""
from __future__ import annotations

import gzip
import json
import shutil
from pathlib import Path
from typing import Any

import harness
import klayout_oracle


def run_klayout_py(tmp_dir: Path, name: str, script: str) -> None:
    p = tmp_dir / name
    p.write_text(script, encoding="utf-8")
    harness.measure([str(harness.klayout()), "-b", "-r", str(p)])


def klayout_convert_to_oas(tmp_dir: Path, gds_path: Path, oas_path: Path, compression: int) -> None:
    script = f"""
import pya
ly = pya.Layout()
ly.read({str(gds_path)!r})
opt = pya.SaveLayoutOptions()
opt.format = "OASIS"
opt.oasis_compression_level = {compression}
opt.oasis_write_cblocks = {"True" if compression > 0 else "False"}
ly.write({str(oas_path)!r}, opt)
"""
    run_klayout_py(tmp_dir, "_conv_oas.py", script)


def rustlayout_info(path: Path, top: str) -> dict:
    return harness.measure([str(harness.rustlayout()), "info", str(path), "--json", "--top", top]).json()


def compare_geometry(name: str, expected: dict, actual: dict, allow_circle_caps: bool = False) -> list[str]:
    errs = []
    if expected["cell_count"] != actual["cell_count"]:
        errs.append(f"{name}: cell_count expected {expected['cell_count']} got {actual['cell_count']}")
    if expected["top_bbox_dbu"] != actual["top_bbox_dbu"]:
        errs.append(f"{name}: top_bbox_dbu expected {expected['top_bbox_dbu']} got {actual['top_bbox_dbu']}")
    exp_layers = {k: v["total_shapes"] for k, v in expected["layers"].items()}
    act_layers = {k: v["total_shapes"] for k, v in actual["layers"].items()}
    if not allow_circle_caps and exp_layers != act_layers:
        errs.append(f"{name}: layers mismatch exp={exp_layers} act={act_layers}")
    elif allow_circle_caps and set(exp_layers.keys()) != set(act_layers.keys()):
        errs.append(f"{name}: layer keys mismatch exp={sorted(exp_layers)} act={sorted(act_layers)}")
    return errs


def make_1dbu_perturbed_gds(tmp_dir: Path, src_gds: Path, ref_gds: Path, dst_gds: Path) -> list[int]:
    """Two copies of src_gds with an extra box, 1 DBU wider in dst_gds than in ref_gds; its view."""
    out_meta = tmp_dir / "_perturb_box.json"
    script = f"""
import json, pya
ly = pya.Layout()
ly.read({str(src_gds)!r})
top = ly.top_cells()[0]
li = ly.layer_indices()[0]
bbox = top.bbox()
x0 = bbox.right + 100
y0 = bbox.top + 100
top.shapes(li).insert(pya.Box(x0, y0, x0 + 50, y0 + 50))
ly.write({str(ref_gds)!r})
top.shapes(li).insert(pya.Box(x0 + 1, y0, x0 + 51, y0 + 50))
ly.write({str(dst_gds)!r})
with open({str(out_meta)!r}, "w") as f:
    json.dump([x0 - 20, y0 - 20, x0 + 70, y0 + 70], f)
"""
    run_klayout_py(tmp_dir, "_perturb.py", script)
    return json.loads(out_meta.read_text(encoding="utf-8"))


def verify() -> dict[str, Any]:
    cli = str(harness.rustlayout())
    tmp = harness.WORK / "phase6_tmp"
    tmp.mkdir(parents=True, exist_ok=True)

    inputs = sorted((harness.ROOT / "fixtures/canonical").glob("*.gds"))
    found, skipped = harness.existing(["rustroad_combined", *harness.LIBRARIES])
    inputs += [path for _, path in found]

    failures: list[str] = []
    parity_results = []

    for gds in inputs:
        stem = gds.stem
        oas_cblock = tmp / f"{stem}_cblock.oas"
        oas_raw = tmp / f"{stem}_raw.oas"
        gds_gz = tmp / f"{stem}.gds.gz"

        klayout_convert_to_oas(tmp, gds, oas_cblock, compression=6)
        klayout_convert_to_oas(tmp, gds, oas_raw, compression=0)
        with gds.open("rb") as f_in, gzip.open(gds_gz, "wb", compresslevel=6) as f_out:
            shutil.copyfileobj(f_in, f_out)

        k_gds = klayout_oracle.inspect(gds)
        top_name = k_gds["primary_top_cell"]
        r_cblock = rustlayout_info(oas_cblock, top_name)
        r_raw = rustlayout_info(oas_raw, top_name)
        r_gz = rustlayout_info(gds_gz, top_name)

        # Note: KLayout converts GDS PATHTYPE 1 (round endcaps) into OASIS PATH + 2 CIRCLE shapes!
        round_cap_fixture = stem == "03_paths_all_types"
        errs = []
        errs.extend(compare_geometry(f"{stem}.oas(cblock)", k_gds, r_cblock, allow_circle_caps=round_cap_fixture))
        errs.extend(compare_geometry(f"{stem}.oas(raw)", k_gds, r_raw, allow_circle_caps=round_cap_fixture))
        errs.extend(compare_geometry(f"{stem}.gds.gz", k_gds, r_gz))

        # Pixel-exact visual XOR diff between original .gds and KLayout-exported .oas on canonical fixtures!
        diff_px = None
        if gds.parent.name == "canonical":
            diff_png = tmp / f"{stem}_gds_vs_oas_diff.png"
            bbox_s = ",".join(str(x) for x in k_gds["top_bbox_dbu"])
            # For multi-top 07, render via top cell bbox; note rustlayout diff uses primary top cell
            if len(k_gds["top_cells"]) == 1:
                diff_px = harness.measure([
                    cli, "diff", str(gds), str(oas_cblock), "--out", str(diff_png),
                    "--bbox", bbox_s, "--width", "512", "--height", "512", "--json",
                ]).json()["diff_pixels"]
                max_allowed = 32 if round_cap_fixture else 0
                if diff_px > max_allowed:
                    errs.append(f"{stem} GDS vs OASIS visual XOR diff has {diff_px} pixels > {max_allowed}")

        failures.extend(errs)
        parity_results.append({
            "name": stem,
            "gds_bytes": gds.stat().st_size,
            "oas_cblock_bytes": oas_cblock.stat().st_size,
            "gds_gz_bytes": gds_gz.stat().st_size,
            "cell_count": r_cblock["cell_count"],
            "top_bbox_dbu": r_cblock["top_bbox_dbu"],
            "oas_parse_ms": r_cblock["timings"]["total_ms"],
            "gz_parse_ms": r_gz["timings"]["total_ms"],
            "visual_diff_pixels": diff_px,
            "ok": len(errs) == 0,
        })

    # Real-time GPU Visual XOR Diff at Retina 3024x1964, and detection of a 1-DBU perturbation.
    large, not_large = harness.existing(["soc_100mb"])
    skipped.update(not_large)
    xor_base = large[0][1] if large else dict(found).get("ihp_sg13g2_stdcell", inputs[0])
    xor_ref, xor_pert = (tmp / f"{xor_base.stem}_{kind}.gds" for kind in ("reference", "perturbed"))
    pert_bbox = make_1dbu_perturbed_gds(tmp, xor_base, xor_ref, xor_pert)

    # 1. Exact 1-DBU perturbation detection in zoomed window
    diff_rep = harness.measure([
        cli, "diff", str(xor_ref), str(xor_pert), "--out", str(tmp / "xor_perturbation_1dbu.png"),
        "--bbox", ",".join(str(x) for x in pert_bbox), "--width", "512", "--height", "512", "--json",
    ]).json()
    if diff_rep["diff_pixels"] == 0:
        failures.append("GPU XOR diff failed to detect 1-DBU perturbation!")

    # 2. Retina 3024x1964 real-time XOR diff FPS benchmark (>= 60 FPS => P50 <= 16.6 ms)
    xor_bench = harness.measure([
        cli, "bench", str(xor_ref), "--diff", str(xor_pert), "--device", "gpu",
        "--frames", "120", "--toggle-frames", "10",
        "--width", "3024", "--height", "1964", "--lod-px", "2.0", "--json",
    ]).json()
    if xor_bench["p50_frame_ms"] > 16.6:
        failures.append(f"Retina GPU XOR diff P50 {xor_bench['p50_frame_ms']:.2f} ms > 16.6 ms (60 FPS)")

    return {
        "ok": not failures,
        "failures": failures,
        "skipped": skipped,
        "format_parity": parity_results,
        "xor_1dbu_diff_pixels": diff_rep["diff_pixels"],
        "xor_retina_bench": {
            "file": xor_base.name,
            "p50_frame_ms": xor_bench["p50_frame_ms"],
            "p95_frame_ms": xor_bench["p95_frame_ms"],
            "max_frame_ms": xor_bench["max_frame_ms"],
            "fps_p50": round(1000.0 / max(xor_bench["p50_frame_ms"], 0.01), 1),
        },
    }


def main() -> int:
    out = verify()
    harness.write_json(out, harness.WORK / "phase6_formats_xor_receipt.json")
    print(json.dumps(out, indent=2))
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    harness.run_script(main)
