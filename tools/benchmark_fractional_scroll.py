#!/usr/bin/env python3
"""Measure cached scroll in the actual browser headless navigation pipeline.

Pass one or more release-built render-headless binaries to compare them.
The HTML fixture is deliberately offline; no external assets are fetched.
"""
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile


def make_fixture(path: Path) -> None:
    path.write_text(
        """<!DOCTYPE html><meta charset=utf-8><title>Scroll fixture</title>
<style>body {margin:0;background:#eef1f6;color:#18202b;font:16px sans-serif}
header{position:sticky;top:0;background:#163b70;color:white;padding:12px;font-weight:bold}
main{padding:24px}article{background:white;border:1px solid #bcc9da;margin:12px 0;padding:12px}
h2{font-size:20px;margin:0 0 8px}p{margin:4px 0;color:#34455a}
aside{position:fixed;right:12px;bottom:12px;background:#2058ae;color:white;padding:12px}
</style><header>rENDER · A local long-form page</header><main>"""
        + "".join(
            f"<article><h2>Browser article {i}</h2>"
            "<p>The browser preserves a layered page while scrolling. "
            "This is a local deterministic text fixture.</p>"
            "<p>Visual consistency matters when a scroll frame is generated "
            "from cached pixels.</p></article>"
            for i in range(160)
        ) + "</main><aside>Top</aside>",
        encoding="utf-8",
    )


def measure(binary: Path, fixture: Path, dpr: str) -> None:
    env = dict(os.environ, RENDER_DEBUG_COMPOSITOR="1", RENDER_DEBUG_COMPOSITOR_SCROLL="1")
    result = subprocess.run(
        [str(binary), "--url", str(fixture), "--out", str(fixture.with_suffix(".png")),
         "--width", "1180", "--height", "780", "--dpr", dpr, "--wait-ms", "30000"],
        env=env, capture_output=True, text=True, check=True, timeout=120,
    )
    match = re.search(r"compositor scroll16 median_us=(\d+) p95_us=(\d+) max_us=(\d+)", result.stderr)
    if not match:
        raise RuntimeError(f"No retained-scroll measurement for {binary}:\n{result.stderr}")
    median, p95, worst = (int(value) / 1000 for value in match.groups())
    print(f"{binary.name:30s} DPR={dpr:8s} median={median:8.3f}ms "
          f"p95={p95:8.3f}ms max={worst:8.3f}ms")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs="+", type=Path)
    parser.add_argument("--runs", type=int, default=3)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    with tempfile.TemporaryDirectory(prefix="render-fractional-scroll-") as folder:
        fixture = Path(folder) / "page.html"
        make_fixture(fixture)
        for _ in range(args.runs):
            for binary in args.binaries:
                # A 16-CSS-pixel step is 32 physical pixels at DPR 2, and
                # 32.25 at DPR 2.015625. The latter reproduces the fractional
                # physical translations of touchpad scrolling.
                for dpr in ("2", "2.015625"):
                    measure(binary.resolve(), fixture, dpr)


if __name__ == "__main__":
    main()
