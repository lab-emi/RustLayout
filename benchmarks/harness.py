"""Shared parts of the RustLayout benchmark and verification scripts.

Everything is found when a script runs, in this order:

  rustlayout           $RUSTLAYOUT_BIN, $CARGO_TARGET_DIR, the suite's .work/target/RustLayout, target
  rustlayout-benchgen  $RUSTLAYOUT_BENCHGEN_BIN, then the same build folders
  klayout              $KLAYOUT_BIN, PATH, ~/bin, /Applications
  PDK libraries        $RUSTEDA_SKY130_ROOT, $RUSTEDA_IHP_ROOT, $RUSTEDA_GF180_ROOT (one PDK each),
                       $PDK_ROOT/<pdk>, ~/pdks
  generated layouts    $RUSTLAYOUT_BENCH_ARTIFACTS, bench-artifacts; missing ones are generated

A value that was not measured is `null` or an error here, never a remembered number.
"""
from __future__ import annotations

import datetime
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Callable, NamedTuple

ROOT = Path(__file__).resolve().parents[1]
# Build outputs live next to the suite when RustLayout is its submodule.
SUITE = ROOT.parents[1] if (ROOT.parents[1] / "modules" / ROOT.name).is_dir() else None
WORK = ROOT / ".work"
RUNS = (SUITE or ROOT) / ".work/bench-runs"
ARTIFACTS = Path(os.environ.get("RUSTLAYOUT_BENCH_ARTIFACTS") or ROOT / "bench-artifacts").expanduser()
MIB = 1024 * 1024


class HarnessError(RuntimeError):
    """A missing input or a failed run. The script stops with exit code 2 and no receipt."""


def run_script(main: Callable[[], int]) -> None:
    try:
        sys.exit(main())
    except HarnessError as err:
        print(f"error: {err}", file=sys.stderr)
        sys.exit(2)


# --------------------------------------------------------------- programs


def _program(name: str, env: str, places: list[Path], hint: str) -> Path:
    if os.environ.get(env):
        places = [Path(os.environ[env]).expanduser()]
    for place in places:
        if place.is_file() and os.access(place, os.X_OK):
            return place.absolute()
    raise HarnessError(f"no `{name}` at {' or '.join(map(str, places))}; {hint} or set ${env}")


def _built(name: str, env: str) -> Path:
    targets = [os.environ.get("CARGO_TARGET_DIR"), SUITE and SUITE / ".work/target/RustLayout", ROOT / "target"]
    places = [Path(t) / "release" / name for t in targets if t]
    return _program(name, env, places, "run `cargo build --release -p rustlayout-cli -p rustlayout-benchgen`")


def rustlayout() -> Path:
    return _built("rustlayout", "RUSTLAYOUT_BIN")


def klayout() -> Path:
    on_path = shutil.which("klayout")
    places = [Path(on_path)] if on_path else []
    places += [Path.home() / "bin/klayout", Path("/Applications/klayout.app/Contents/MacOS/klayout")]
    return _program("klayout", "KLAYOUT_BIN", places, "install KLayout")


def version_of(cmd: list[str]) -> str | None:
    """First line of a version output, or `None` if the program does not run."""
    if shutil.which(cmd[0]) is None:
        return None
    res = subprocess.run(cmd, capture_output=True, text=True, check=False)
    text = (res.stdout or res.stderr).strip()
    return text.splitlines()[0] if res.returncode == 0 and text else None


# ---------------------------------------------------------------- layouts


class Pdk(NamedTuple):
    env: str
    # The copy the published numbers used, and any other copy, below the home directory.
    pinned: str
    others: str


PDKS = {
    "sky130A": Pdk(
        "RUSTEDA_SKY130_ROOT",
        "pdks/sky130/3f30905e77ada11356a5098441448049bb2084ef83d9dcb23642006b5acd1ec2"
        "/root/ciel/sky130/versions/e7a6777d157a9d94c7ac757457b9e4309e9e9000/sky130A",
        "pdks/sky130/*/root/ciel/sky130/versions/*/sky130A",
    ),
    "ihp-sg13g2": Pdk(
        "RUSTEDA_IHP_ROOT",
        "pdks/ihp-open-pdk/0fb193056ce47b8dcc2d6634037123ff14fc49e5e65948bd024a630380e08842/root/ihp-sg13g2",
        "pdks/ihp-open-pdk/*/root/ihp-sg13g2",
    ),
    "gf180mcuD": Pdk(
        "RUSTEDA_GF180_ROOT",
        "pdks/gf180mcu/ed7228f6a47790ce8d9f717d59513a0ae86a2c4e5d35bf605875e4b799dc0c09/root/share/pdk/gf180mcuD",
        "pdks/gf180mcu/*/root/share/pdk/gf180mcuD",
    ),
}

LIBRARIES = {
    "sky130_fd_sc_hd": ("sky130A", "libs.ref/sky130_fd_sc_hd/gds/sky130_fd_sc_hd.gds"),
    "ihp_sg13g2_stdcell": ("ihp-sg13g2", "libs.ref/sg13g2_stdcell/gds/sg13g2_stdcell.gds"),
    "gf180mcu_fd_sc_mcu7t5v0": ("gf180mcuD", "libs.ref/gf180mcu_fd_sc_mcu7t5v0/gds/gf180mcu_fd_sc_mcu7t5v0.gds"),
}
# A placed and routed block from the tests of the sibling module RustROAD.
COMBINED = "RustROAD/crates/rustroad-flow/tests/fixtures/steps/physical/expected/combined.gds"


class Stress(NamedTuple):
    profile: str
    gds_mib: int
    # Size of the `.rlay` cache, rounded up.
    cache_mib: int


STRESS = {
    "soc_100mb": Stress("soc-block", 100, 30),
    "curvilinear_500mb": Stress("curvilinear", 512, 720),
    "hier_sram_1gb": Stress("hier-sram", 1024, 280),
    "flat_fill_2gb": Stress("flat-fill", 2048, 560),
    "mega_5gb": Stress("mega-reticle", 5120, 1390),
}
LAYOUTS = [*LIBRARIES, "rustroad_combined", *STRESS]


def _library(name: str) -> Path:
    kind, below = LIBRARIES[name]
    pdk = PDKS[kind]
    if os.environ.get(pdk.env):
        roots = [Path(os.environ[pdk.env]).expanduser()]
    else:
        shared = os.environ.get("PDK_ROOT")
        roots = [Path(shared).expanduser() / kind] if shared else []
        roots += [Path.home() / pdk.pinned, *sorted(Path.home().glob(pdk.others))]
    for root in roots:
        if (root / below).is_file():
            return root / below
    raise HarnessError(f"no {kind} PDK with {below}; set ${pdk.env} or $PDK_ROOT")


def layout_file(name: str) -> Path:
    """The GDS file of one of `LAYOUTS`."""
    if name in STRESS:
        path = ARTIFACTS / f"{name}.gds"
    elif name == "rustroad_combined":
        path = ROOT.parent / COMBINED
    else:
        return _library(name)
    if not path.is_file():
        raise HarnessError(f"{name}: {path} does not exist")
    return path


def existing(names: list[str]) -> tuple[list[tuple[str, Path]], dict[str, str]]:
    """The layouts present on this host, and why each of the others is not used."""
    found, missing = [], {}
    for name in names:
        try:
            found.append((name, layout_file(name)))
        except HarnessError as err:
            missing[name] = str(err)
    return found, missing


def cache_file(name: str) -> Path:
    return ARTIFACTS / f"{name}.rlay"


def generate(names: list[str], caches: bool = True) -> None:
    """Create missing stress layouts and their `.rlay` caches.

    Files appear under their final name only when complete, so an interrupted run leaves
    nothing behind that a later one would mistake for a layout.
    """
    names = [n for n in names if n in STRESS]
    todo = {ARTIFACTS / f"{n}.gds": STRESS[n].gds_mib for n in names}
    todo.update({cache_file(n): STRESS[n].cache_mib for n in names if caches})
    todo = {path: mib for path, mib in todo.items() if not path.is_file()}
    if not todo:
        return
    ARTIFACTS.mkdir(parents=True, exist_ok=True)
    free = shutil.disk_usage(ARTIFACTS).free // MIB
    if free < sum(todo.values()) + 1024:
        raise HarnessError(
            f"the missing layouts need {sum(todo.values())} MiB and 1 GiB to spare, "
            f"but {ARTIFACTS} has {free} MiB; choose fewer layouts or set $RUSTLAYOUT_BENCH_ARTIFACTS"
        )
    for path in todo:
        name, partial = path.stem, path.with_name(f"partial-{path.name}")
        print(f"generating {path.name}", file=sys.stderr, flush=True)
        if path.suffix == ".gds":
            benchgen = _built("rustlayout-benchgen", "RUSTLAYOUT_BENCHGEN_BIN")
            measure([str(benchgen), "stress", "--profile", STRESS[name].profile, "--out", str(partial)])
        else:
            measure([str(rustlayout()), "cache", "build", str(path.with_suffix(".gds")), "--out", str(partial), "--json"])
        partial.replace(path)


def aspect_matched_bbox(bbox: list[int], width: int, height: int, margin: float = 0.05) -> str:
    """`bbox` with a margin, widened to the aspect ratio of the image, as `x0,y0,x1,y1`."""
    x0, y0, x1, y1 = bbox
    cx, cy = 0.5 * (x0 + x1), 0.5 * (y0 + y1)
    rw = max(x1 - x0, 1) * (1.0 + 2.0 * margin)
    rh = max(y1 - y0, 1) * (1.0 + 2.0 * margin)
    dpp = max(rw / width, rh / height)
    hx, hy = 0.5 * width * dpp, 0.5 * height * dpp
    return ",".join(str(int(round(v))) for v in (cx - hx, cy - hy, cx + hx, cy + hy))


# ----------------------------------------------------------------- runs


class Run(NamedTuple):
    stdout: str
    wall_s: float
    peak_rss_mib: float

    def json(self) -> dict[str, Any]:
        return json.loads(self.stdout)


def measure(cmd: list[str]) -> Run:
    """Run one program to its end and take its wall time and peak memory."""
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        start = time.perf_counter()
        proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        _, status, usage = os.wait4(proc.pid, 0)
        wall_s = time.perf_counter() - start
        proc.returncode = os.waitstatus_to_exitcode(status)
        out.seek(0)
        err.seek(0)
        stdout, stderr = (f.read().decode(errors="replace") for f in (out, err))
    if proc.returncode != 0:
        raise HarnessError(f"exit {proc.returncode}: {' '.join(cmd)}\n{(stderr or stdout).strip()[-2000:]}")
    # Peak memory is in bytes on macOS and in KiB on Linux.
    return Run(stdout, wall_s, usage.ru_maxrss / (MIB if sys.platform == "darwin" else 1024))


def warm_page_cache(path: Path) -> None:
    """Read a file once, so that no timed run pays for the disk."""
    with path.open("rb") as f:
        while f.read(8 * MIB):
            pass


def alternate(tools: dict[str, Callable[[], dict]], blocks: int) -> dict[str, list[dict]]:
    """One untimed run of each tool, then `blocks` rounds in alternating order."""
    runs: dict[str, list[dict]] = {name: [] for name in tools}
    for block in range(blocks + 1):
        for name in list(tools)[:: 1 if block % 2 else -1]:
            result = tools[name]()
            if block > 0:
                runs[name].append(result)
    return runs


def median(runs: list[dict], key: str, digits: int = 3) -> float:
    return round(statistics.median(r[key] for r in runs), digits)


# ------------------------------------------------------------- receipts


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(MIB), b""):
            digest.update(block)
    return digest.hexdigest()


def host() -> dict[str, Any]:
    memory = version_of(["sysctl", "-n", "hw.memsize"])
    now = datetime.datetime.now(datetime.timezone.utc)
    return {
        "timestamp_utc": now.isoformat(timespec="seconds"),
        "os": f"{platform.system()} {platform.release()} ({platform.machine()})",
        "cpu": version_of(["sysctl", "-n", "machdep.cpu.brand_string"]) or platform.processor() or None,
        "logical_cores": os.cpu_count(),
        "ram_gib": round(int(memory) / 1024**3, 1) if memory else None,
        "load_average_1min": round(os.getloadavg()[0], 2),
        "rustc": version_of(["rustc", "--version"]),
        "git_sha": version_of(["git", "-C", str(ROOT), "rev-parse", "--short", "HEAD"]),
    }


def write_json(value: Any, *paths: Path) -> None:
    text = json.dumps(value, indent=2) + "\n"
    for path in paths:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        print(f"wrote {path}", file=sys.stderr, flush=True)
