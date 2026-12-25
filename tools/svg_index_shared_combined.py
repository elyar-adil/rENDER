"""Actual combined in-pass reuse and immutable SVG RGBA, in one or two preparations."""
import argparse
import base64
import io
import hashlib
import json
import os
import re
import shutil
import statistics
import subprocess
import time
from pathlib import Path

from PIL import Image
from playwright.sync_api import sync_playwright

WIDTH, HEIGHT = 220, 220
N = 16
MARK = '<rect x="0" y="0" width="640" height="640" fill="currentColor"/><rect x="160" y="160" width="320" height="320" fill="#f6dbad"/>'
COLORS = [(28, 93, 175, 255), (27, 141, 90, 255)]
CENTER = (246, 219, 173, 255)


def fixture(unique, two):
    parts = ['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';script-src \'none\'"><style>html,body{margin:0;background:white}section{position:absolute;width:36px;height:36px}svg{display:block;width:32px;height:32px}</style>']
    for i in range(N):
        x, y = 10 + (i % 4) * 52, 10 + (i // 4) * 52
        color = "#1c5daf" if i < N // 2 else "#1b8d5a"
        # Rect, not a path: deliberately outside the existing used-size fast path.
        attr = f' id="svg-{i}"' if unique else ""
        parts.append(f'<section id="owner-{i}" style="left:{x}px;top:{y}px;color:{color}"><svg{attr} viewBox="0 0 640 640">{MARK}</svg></section>')
    if two:
        buf = io.BytesIO()
        Image.new("RGBA", (2, 2), COLORS[1]).save(buf, format="PNG")
        data = base64.b64encode(buf.getvalue()).decode()
        parts[0] = parts[0].replace("script-src", "img-src data:;script-src")
        parts.append(f'<img src="data:image/png;base64,{data}" style="position:absolute;left:0;top:0;width:2px;height:2px">')
    return "\n".join(parts)


def rects(health):
    rows = [tuple(item[k] for k in ("x", "y", "width", "height"))
            for item in health["geometry"] if item["tag"] == "svg"]
    return sorted(rows, key=lambda x: (x[1], x[0]))


def expected_rects():
    return [(10 + (i % 4) * 52, 10 + (i // 4) * 52, 32, 32) for i in range(N)]


def check_pixels(path, scale, two):
    with Image.open(path) as im:
        image = im.convert("RGBA")
        assert image.size == (WIDTH * scale, HEIGHT * scale)
        assert image.getpixel((0, 0)) == (COLORS[1] if two else (255, 255, 255, 255))
        for i, (x, y, _, _) in enumerate(expected_rects()):
            assert image.getpixel(((x + 3) * scale, (y + 3) * scale)) == COLORS[i // (N // 2)]
            assert image.getpixel(((x + 16) * scale, (y + 16) * scale)) == CENTER
            assert image.getpixel(((x + 34) * scale, (y + 34) * scale)) == (255, 255, 255, 255)
        return hashlib.sha256(image.tobytes()).hexdigest()


def duration_ns(raw):
    m = re.fullmatch(r"([0-9.]+)(ns|µs|μs|ms|s)", raw)
    assert m, raw
    return float(m[1]) * {"ns": 1, "µs": 1_000, "μs": 1_000, "ms": 1_000_000, "s": 1_000_000_000}[m[2]]


def capture(binary, html_file, output, scale, candidate, unique, two):
    env = dict(os.environ, RENDER_STAGE_TIMING="1")
    env.pop("RENDER_RASTER_PROFILE", None)
    image = output.with_suffix(".png")
    rss = output.with_suffix(".rss")
    command = ["/usr/bin/time", "-f", "%M", "-o", str(rss), str(binary), "--url", html_file.as_uri(),
               "--proxy", "http://127.0.0.1:1", "--width", str(WIDTH), "--height", str(HEIGHT), "--dpr", str(scale),
               "--wait-ms", "8000", "--out", str(image), "--print-health"]
    before = os.getloadavg()
    started = time.monotonic_ns()
    result = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env, timeout=25)
    wall_ms = (time.monotonic_ns() - started) / 1e6
    output.with_suffix(".log").write_text(result.stdout + result.stderr)
    assert result.returncode == 0
    health = json.loads(next(line for line in reversed(result.stdout.splitlines()) if line.startswith("{")))
    assert health["ready_state"] == "complete" and not health["timed_out"]
    assert health["scripts_executed"] == health["scripts_queued"] == health["page_fetches"] == 0
    assert health["css_errors"] == health["images_failed"] == 0
    assert health["images_loaded"] == int(two)
    assert not re.search(r"FAIL GET https?://", result.stderr)
    geometry = rects(health)
    assert geometry == expected_rects(), geometry
    stages = [duration_ns(x) / 1e6 for x in re.findall(r"^stage inline-svg: (\S+)$", result.stderr, re.M)]
    plans = re.findall(r"^stage inline-svg-plan: roots=(\d+) eligible=(\d+) legacy_rasters=(\d+) legacy_diagnostics=(\d+) rejected=.*$", result.stderr, re.M)
    assert len(stages) == len(plans) == (2 if two else 1)
    assert set(plans) == {(str(N), "0", str(N), "0")}, plans
    reuse = re.findall(r"^stage inline-svg-reuse: successful=(\d+) hits=(\d+) index_entries=(\d+)$", result.stderr, re.M)
    if candidate:
        expected = (str(N), "0", str(N)) if unique else (str(N), str(N - 2), "2")
        assert len(reuse) == len(stages) and set(reuse) == {expected}, reuse
    else:
        assert not reuse, reuse
    return {"wall_ms": wall_ms, "stage_ms": sum(stages), "stages_ms": stages, "rss_kib": int(rss.read_text().strip()),
            "load_before": before, "rgba_sha256": check_pixels(image, scale, two), "geometry": geometry,
            "plans": plans, "reuse": reuse, "health": {k: v for k, v in health.items() if isinstance(v, (int, bool))}}


def chromium_reference(browser, html, out, scale, two):
    ctx = browser.new_context(viewport={"width": WIDTH, "height": HEIGHT}, device_scale_factor=scale, service_workers="block")
    ctx.route("**/*", lambda route: route.abort())
    page = ctx.new_page()
    page.set_content(html)
    geometry = page.locator("svg").evaluate_all("nodes => nodes.map(n=>{const r=n.getBoundingClientRect();return [r.x,r.y,r.width,r.height]})")
    assert geometry == [list(r) for r in expected_rects()]
    page.screenshot(path=str(out))
    ctx.close()
    return check_pixels(out, scale, two)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    binaries = {"base": args.base.resolve(), "candidate": args.candidate.resolve()}
    digests = {}
    for name, path in binaries.items():
        with path.open("rb") as fp:
            digests[name] = hashlib.file_digest(fp, "sha256").hexdigest()
    assert binaries["base"] != binaries["candidate"] and digests["base"] != digests["candidate"]
    (out / "binary-sha256.json").write_text(json.dumps(digests, indent=2))
    chrome = shutil.which("google-chrome") or shutil.which("chromium")
    assert chrome
    summary = {}
    # Separate actual one- and two-preparation groups; the latter is triggered
    # by one self-contained data PNG decoded after the first render, no network.
    for two in (False, True):
        for unique in (False, True):
            name = ("unique" if unique else "duplicates") + ("-two" if two else "-one")
            f = out / f"{name}.html"
            html = fixture(unique, two)
            f.write_text(html)
            for scale in (1, 2):
                rows = []
                for i, arm in enumerate(("base", "candidate", "candidate", "base")):
                    row = capture(binaries[arm], f, out / f"{name}-d{scale}-{i}-{arm}",
                                  scale, arm == "candidate", unique, two)
                    rows.append(dict(arm=arm, **row))
                assert len({row["rgba_sha256"] for row in rows}) == 1, rows
                assert all(row["geometry"] == rows[0]["geometry"] for row in rows)
                result = {"rows": rows}
                for metric in ("stage_ms", "wall_ms", "rss_kib"):
                    result[metric] = {arm: statistics.median(row[metric] for row in rows if row["arm"] == arm) for arm in binaries}
                summary[f"{name}-d{scale}"] = result
    # Chromium independently validates the final rendered geometry and solids
    # after timed samples. No active browser competing for benchmark CPU.
    with sync_playwright() as p:
        browser = p.chromium.launch(executable_path=chrome, headless=True)
        for two in (False, True):
            for unique in (False, True):
                name = ("unique" if unique else "duplicates") + ("-two" if two else "-one")
                for scale in (1, 2):
                    ref = chromium_reference(browser, fixture(unique, two), out / f"{name}-d{scale}-chromium.png", scale, two)
                    result = summary[f"{name}-d{scale}"]
                    result["chromium_rgba"] = ref
                    result["chrome_full_exact"] = ref == result["rows"][0]["rgba_sha256"]
        browser.close()
    (out / "summary.json").write_text(json.dumps(summary, indent=2))
    for name, result in summary.items():
        print(name, {k: v for k, v in result.items() if k != "rows"})
        # Activation is proved above; require improvement in the actual SVG
        # stage while not pretending this focused synthetic benchmark is site speed.
        if name.startswith("duplicates"):
            assert result["stage_ms"]["candidate"] < result["stage_ms"]["base"], result
        else:
            assert result["stage_ms"]["candidate"] <= 1.25 * result["stage_ms"]["base"], result
        if name.endswith("-d2"):
            assert result["rss_kib"]["candidate"] < result["rss_kib"]["base"], result


if __name__ == "__main__":
    main()
