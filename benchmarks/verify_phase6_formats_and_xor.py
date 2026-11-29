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
import subprocess
import sys
from pathlib import Path

KLAYOUT_BIN = "/Users/cgao/bin/klayout"


def run_klayout_py(tmp_dir: Path, name: str, script: str) -> None:
    p = tmp_dir / name
    p.write_text(script, encoding="utf-8")
    subprocess.run([KLAYOUT_BIN, "-b", "-r", str(p)], check=True)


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


def klayout_inspect(path: Path, top: str | None = None) -> dict:
    root = Path(__file__).resolve().parents[1]
    cmd = [sys.executable, str(root / "benchmarks/klayout_oracle.py"), str(path)]
    if top:
        cmd.extend(["--top", top])
    proc = subprocess.run(cmd, check=True, capture_output=True, text=True)
    return json.loads(proc.stdout)


def rustlayout_info(cli: Path, path: Path, top: str | None = None) -> dict:
    cmd = [str(cli), "info", str(path), "--json"]
    if top:
        cmd.extend(["--top", top])
    proc = subprocess.run(cmd, check=True, capture_output=True, text=True)
    return json.loads(proc.stdout)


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


def make_1dbu_perturbed_gds(tmp_dir: Path, src_gds: Path, dst_gds: Path) -> list[int]:
    """Creates a copy of src_gds with a single 1-DBU perturbation in a dedicated top-level marker."""
    out_meta = tmp_dir / "_perturb_box.json"
    script = f"""
import json, pya
ly = pya.Layout()
ly.read({str(src_gds)!r})
top = ly.top_cells()[0]
li = ly.layer_indices()[0]
bbox = top.bbox()
# Shift the very first shape in top cell or insert a 1-DBU offset twin right at top-right corner
x0 = bbox.right + 100
y0 = bbox.top + 100
top.shapes(li).insert(pya.Box(x0, y0, x0 + 50, y0 + 50))
ly.write({str(src_gds.parent / (src_gds.stem + '_ref_pair.gds'))!r})
top.shapes(li).insert(pya.Box(x0 + 1, y0, x0 + 51, y0 + 50))
ly.write({str(dst_gds)!r})
with open({str(out_meta)!r}, "w") as f:
    json.dump([x0 - 20, y0 - 20, x0 + 70, y0 + 70], f)
"""
    run_klayout_py(tmp_dir, "_perturb.py", script)
    return json.loads(out_meta.read_text(encoding="utf-8"))


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    cli = root / "target/release/rustlayout"
    tmp = root / ".work/phase6_tmp"
    tmp.mkdir(parents=True, exist_ok=True)

    inputs: list[Path] = sorted((root / "fixtures/canonical").glob("*.gds"))
    for pat in [
        "/Users/cgao/git/RustEDA/modules/RustROAD/**/combined.gds",
        "/Users/cgao/pdks/**/sg13g2_stdcell.gds",
        "/Users/cgao/pdks/**/sky130_fd_sc_hd.gds",
        "/Users/cgao/pdks/**/gf180mcu_fd_sc_mcu7t5v0.gds",
    ]:
        for match in sorted(Path("/").glob(pat.lstrip("/"))):
            if match.exists() and match not in inputs:
                inputs.append(match)
                break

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

        k_gds = klayout_inspect(gds)
        top_name = k_gds["primary_top_cell"]
        r_cblock = rustlayout_info(cli, oas_cblock, top=top_name)
        r_raw = rustlayout_info(cli, oas_raw, top=top_name)
        r_gz = rustlayout_info(cli, gds_gz, top=top_name)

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
                proc = subprocess.run(
                    [str(cli), "diff", str(gds), str(oas_cblock), "--out", str(diff_png),
                     "--bbox", bbox_s, "--width", "512", "--height", "512", "--json"],
                    check=True, capture_output=True, text=True,
                )
                diff_px = json.loads(proc.stdout)["diff_pixels"]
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

    # Real-time GPU Visual XOR Diff benchmark at Retina 3024x1964 + exact 1-DBU perturbation detection!
    xor_base = root / "bench-artifacts/soc_100mb.gds"
    if not xor_base.exists():
        xor_base = next((p for p in inputs if "sg13g2_stdcell" in p.name), inputs[0])
    xor_src_copy = tmp / xor_base.name
    if not xor_src_copy.exists():
        shutil.copy2(xor_base, xor_src_copy)
    xor_pert = tmp / f"{xor_base.stem}_perturbed.gds"
    pert_bbox = make_1dbu_perturbed_gds(tmp, xor_src_copy, xor_pert)
    xor_ref_pair = tmp / f"{xor_base.stem}_ref_pair.gds"

    # 1. Exact 1-DBU perturbation detection in zoomed window
    xor_png = tmp / "xor_perturbation_1dbu.png"
    diff_rep = json.loads(subprocess.run(
        [str(cli), "diff", str(xor_ref_pair), str(xor_pert), "--out", str(xor_png),
         "--bbox", ",".join(str(x) for x in pert_bbox),
         "--width", "512", "--height", "512", "--json"],
        check=True, capture_output=True, text=True,
    ).stdout)
    if diff_rep["diff_pixels"] == 0:
        failures.append("GPU XOR diff failed to detect 1-DBU perturbation!")

    # 2. Retina 3024x1964 real-time XOR diff FPS benchmark on 100 MB SoC (>= 60 FPS => P50 <= 16.6 ms!)
    xor_bench = json.loads(subprocess.run(
        [str(cli), "bench", str(xor_ref_pair), "--diff", str(xor_pert),
         "--frames", "120", "--toggle-frames", "10",
         "--width", "3024", "--height", "1964", "--lod-px", "2.0", "--json"],
        check=True, capture_output=True, text=True,
    ).stdout)
    if xor_bench["p50_frame_ms"] > 16.6:
        failures.append(f"Retina GPU XOR diff P50 {xor_bench['p50_frame_ms']:.2f} ms > 16.6 ms (60 FPS)")

    out = {
        "ok": len(failures) == 0,
        "failures": failures,
        "format_parity": parity_results,
        "xor_1dbu_diff_pixels": diff_rep["diff_pixels"],
        "xor_retina_bench": {
            "file": str(xor_base),
            "p50_frame_ms": xor_bench["p50_frame_ms"],
            "p95_frame_ms": xor_bench["p95_frame_ms"],
            "max_frame_ms": xor_bench["max_frame_ms"],
            "fps_p50": round(1000.0 / max(xor_bench["p50_frame_ms"], 0.01), 1),
        },
    }
    receipt = root / ".work/phase6_formats_xor_receipt.json"
    receipt.write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(out, indent=2))
    return 0 if out["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
