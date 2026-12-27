"""Measure offline CSS and rendering work on a deterministic news layout.

Each sample starts a fresh headless process. Report the last complete
render and keep the end-to-end process time separate. Use identical
viewports and compare the resulting images and element rectangles.
"""

import argparse
import hashlib
import json
import os
import re
import statistics
import subprocess
import tempfile
import time
from pathlib import Path


def document(rows):
    rules = """
    body {margin:auto; width:1120px; font:16px/24px sans-serif}
    *::before, *::after {box-sizing:border-box; margin:0}
    main > * {border-bottom:1px solid #eee}
    .row {display:flex; gap:15px; padding:3px}
    .row a {color:#222;flex:1}
    .topic {width:100px; color:#288}
    .hot::before {content:'• ';color:#b42}
    .more::after {content:' ›';color:#77c}
    """
    rules += "".join(f".topic-{i} a {{color:rgb({i},40,50)}}" for i in range(100))
    items = "".join(
        f'<section class="row topic-{i % 100}"><span class="topic">科技</span>'
        f'<a class="{"hot" if i % 7 == 0 else "regular"}">城市早报 {i}</a>'
        f'<a class="{"more" if i % 13 == 0 else "regular"}">Local news {i}</a>'
        f"<time>09:{i % 60:02}</time></section>"
        for i in range(rows)
    )
    return f'<!doctype html><meta charset="utf-8"><style>{rules}</style><main>{items}</main>'


def sample(exe, page):
    with tempfile.TemporaryDirectory() as tmp:
        png = Path(tmp) / "output.png"
        start = time.perf_counter()
        process = subprocess.run(
            [
                exe,
                "--url",
                page.as_uri(),
                "--width",
                "1180",
                "--height",
                "684",
                "--dpr",
                "1",
                "--proxy",
                "direct",
                "--out",
                png,
                "--print-health",
            ],
            env={
                **os.environ,
                "RENDER_PROFILE_DIR": tmp,
                "RENDER_STAGE_TIMING": "1",
                "RENDER_ANIMATION_TIME_MS": "0",
            },
            capture_output=True,
            check=True,
            timeout=60,
        )
        process_ms = (time.perf_counter() - start) * 1000
        health = json.loads(process.stdout)
        if (
            health["timed_out"]
            or health["scripts_failed"]
            or not health["display_items"]
        ):
            raise RuntimeError("Incomplete render")
        stages = {}
        units = {"ns": 0.000001, "µs": 0.001, "ms": 1, "s": 1000}
        for match in re.finditer(
            r"stage ([\w-]+): ([\d.]+)(ns|µs|ms|s)",
            process.stderr.decode("utf-8", "replace"),
        ):
            key, value, unit = match.groups()
            if key == "cascade-match":
                stages = {}
            stages[key] = float(value) * units[unit]
        if not {"cascade-match", "layout", "display", "raster"} <= stages.keys():
            raise RuntimeError("Missing stage timings")
        stages["process"] = process_ms
        from PIL import Image

        with Image.open(png) as image:
            pixels = hashlib.sha256(image.convert("RGBA").tobytes()).hexdigest()
        return stages, (pixels, health["geometry"], health["display_items"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--rows", type=int, default=400)
    args = parser.parse_args()
    if min(args.runs, args.rows) < 1:
        parser.error("Use positive runs and rows")
    engines = {
        "baseline": args.baseline.resolve(strict=True),
        "candidate": args.candidate.resolve(strict=True),
    }
    samples = {name: [] for name in engines}
    reference = None
    with tempfile.TemporaryDirectory() as tmp:
        page = Path(tmp) / "index.html"
        page.write_text(document(args.rows), encoding="utf-8")
        for run in range(args.runs):
            for name in reversed(engines) if run % 2 else engines:
                timing, output = sample(engines[name], page)
                if reference is None:
                    reference = output
                    print(
                        "RGBA SHA256",
                        output[0],
                        "boxes",
                        len(output[1]),
                        "items",
                        output[2],
                    )
                elif output != reference:
                    raise RuntimeError(
                        f"{name} differs in pixels, geometry or display item count"
                    )
                samples[name].append(timing)
        for name, rows in samples.items():
            print(
                name,
                "median ms",
                {
                    k: round(statistics.median(r[k] for r in rows), 3)
                    for k in ["cascade-match", "layout", "display", "raster", "process"]
                },
            )


if __name__ == "__main__":
    main()
