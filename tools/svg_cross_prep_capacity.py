"""Generic actual headless two-preparation cache capacity measurement.

The same release test binary executes the identical HeadlessSession path at
0/16/32/64 MiB explicit test budgets. No runtime production override.
"""
import argparse
import base64
import hashlib
import io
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

WIDTH = HEIGHT = 320
SIZES = [128, 256, 512, 768, 1024]
ROOT_SIZES = [n for n in SIZES for _ in range(4)] + [1536]
COUNT = len(ROOT_SIZES)
DISTINCT_SIZES = len(set(ROOT_SIZES))
COLORS = [(24, 82, 166, 255), (28, 136, 87, 255)]
CENTER = (246, 219, 173, 255)
IMAGE_PIXEL = (83, 95, 122, 255)
CAPACITIES = [16, 32, 64]
TEST_NAME = "headless::svg_cache_tests::actual_headless_svg_cache_capacity_fixture"


def fixture(unique):
    parts = ['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';img-src data:;style-src \'unsafe-inline\';script-src \'none\'"><style>html,body{margin:0;background:white}section{position:absolute;width:36px;height:36px}svg{display:block;width:32px;height:32px}</style>']
    for i in range(COUNT):
        n = ROOT_SIZES[i]
        x, y = 10 + (i % 5) * 52, 10 + (i // 5) * 52
        c = "#1852a6" if (i // 4) % 2 == 0 else "#1c8857"
        attr = f' id="svg-{i}"' if unique else ""
        parts.append(f'<section style="left:{x}px;top:{y}px;color:{c}"><svg{attr} viewBox="0 0 {n} {n}"><rect width="{n}" height="{n}" fill="currentColor"/><rect x="{n//4}" y="{n//4}" width="{n//2}" height="{n//2}" fill="#f6dbad"/></svg></section>')
    # Image read/installation after the first page preparation triggers the
    # second actual render; data URI avoids any network or external resource.
    buf = io.BytesIO()
    Image.new("RGBA", (2, 2), IMAGE_PIXEL).save(buf, format="PNG")
    uri = base64.b64encode(buf.getvalue()).decode()
    parts.append(f'<img src="data:image/png;base64,{uri}" style="position:absolute;left:0;top:0;width:2px;height:2px">')
    return "\n".join(parts)


def expected_rects():
    return [(10 + (i % 5) * 52, 10 + (i // 5) * 52, 32, 32) for i in range(COUNT)]


def rects(health):
    rows = [tuple(item[k] for k in ("x", "y", "width", "height")) for item in health["geometry"] if item["tag"] == "svg"]
    return sorted(rows, key=lambda x: (x[1], x[0]))


def check_pixels(path, scale):
    with Image.open(path) as im:
        image = im.convert("RGBA")
        assert image.size == (WIDTH * scale, HEIGHT * scale)
        assert image.getpixel((0, 0)) == IMAGE_PIXEL
        for i, (x, y, _, _) in enumerate(expected_rects()):
            assert image.getpixel(((x + 3) * scale, (y + 3) * scale)) == COLORS[(i // 4) % 2]
            assert image.getpixel(((x + 16) * scale, (y + 16) * scale)) == CENTER
            assert image.getpixel(((x + 34) * scale, (y + 34) * scale)) == (255,255,255,255)
        return hashlib.sha256(image.tobytes()).hexdigest()


def duration_ms(raw):
    m = re.fullmatch(r"([0-9.]+)(ns|µs|μs|ms|s)", raw)
    assert m, raw
    return float(m[1]) * {"ns": 0.000001, "µs": 0.001, "μs": 0.001, "ms": 1, "s": 1000}[m[2]]


def measure(binary, html_file, output, scale, budget, unique):
    png = output.with_suffix(".png")
    rss = output.with_suffix(".rss")
    env = dict(os.environ, RENDER_STAGE_TIMING="1",
               RENDER_SVG_CACHE_TEST_FILE=str(html_file),
               RENDER_SVG_CACHE_TEST_OUTPUT=str(png),
               RENDER_SVG_CACHE_TEST_MIB=str(budget),
               RENDER_SVG_CACHE_TEST_DPR=str(scale))
    env.pop("RENDER_RASTER_PROFILE", None)
    args = ["/usr/bin/time", "-f", "%M", "-o", str(rss), str(binary),
            "--ignored", "--exact", TEST_NAME, "--nocapture", "--test-threads=1"]
    load = os.getloadavg()
    started = time.monotonic_ns()
    r = subprocess.run(args, text=True, capture_output=True, timeout=40, env=env)
    wall = (time.monotonic_ns() - started) / 1e6
    log = r.stdout + r.stderr
    output.with_suffix(".log").write_text(log)
    assert r.returncode == 0 and "1 passed; 0 failed" in r.stdout, log[-2000:]
    prefix = "svg_cache_capacity_health: "
    health = json.loads(next(line.split(prefix, 1)[1] for line in r.stdout.splitlines() if prefix in line))
    assert health["ready_state"] == "complete" and not health["timed_out"]
    assert health["images_loaded"] == 1 and health["images_failed"] == 0
    assert health["scripts_executed"] == health["scripts_queued"] == health["page_fetches"] == 0
    assert rects(health) == expected_rects()
    assert not re.search(r"FAIL GET https?://", log)
    stages = [duration_ms(x) for x in re.findall(r"^stage inline-svg: (\S+)$", r.stderr, re.M)]
    plans = re.findall(r"^stage inline-svg-plan: roots=(\d+) eligible=(\d+) legacy_rasters=(\d+) legacy_diagnostics=(\d+) rejected=.*$", r.stderr, re.M)
    previous = [tuple(map(int, v)) for v in re.findall(r"^stage inline-svg-previous: hits=(\d+) entries=(\d+) retained_bytes=(\d+) budget_bytes=(\d+)$", r.stderr, re.M)]
    commits = [tuple(map(int, v)) for v in re.findall(r"^stage inline-svg-cache-commit: entries=(\d+) retained_bytes=(\d+) budget_bytes=(\d+)$", r.stderr, re.M)]
    in_pass = [tuple(map(int,v)) for v in re.findall(r"^stage inline-svg-reuse: successful=(\d+) hits=(\d+) index_entries=(\d+)$",r.stderr,re.M)]
    misses = [tuple(map(int,v)) for v in re.findall(r"^stage inline-svg-previous-misses: empty=(\d+) scale=(\d+) source_limit=(\d+) identity=(\d+) failures=(\d+) in_pass=(\d+)$",r.stderr,re.M)]
    admission = [tuple(map(int,v)) for v in re.findall(r"^stage inline-svg-cache-admission: duplicates=(\d+) source_limit=(\d+) entry_limit=(\d+) budget_limit=(\d+)$",r.stderr,re.M)]
    publication = re.findall(r"^stage inline-svg-cache-publication: committed=(true|false)$",r.stderr,re.M)
    assert len(stages) == len(plans) == len(previous) == len(commits) == len(in_pass) == len(misses) == len(admission) == 2, (stages, plans, previous, commits)
    assert publication == ["true","true"], publication
    for old, miss in zip(previous, misses):
        assert sum(miss) + old[0] == COUNT and miss[4] == 0, (old, miss)
    assert set(plans) == {(str(COUNT), "0", str(COUNT), "0")}, plans
    budget_bytes = budget * 1024 * 1024
    assert previous[0] == (0, 0, 0, budget_bytes)
    assert all(row[3] == budget_bytes for row in previous)
    assert all(row[2] == budget_bytes and row[1] <= budget_bytes // 2 for row in commits)
    assert previous[1][1:3] == commits[0][:2], (previous, commits)
    assert sum(row[1] for row in commits) <= budget_bytes
    if budget:
        assert 0 < previous[1][0] <= previous[1][1] <= COUNT
        assert previous[1][2] > 0
        # One 1536x1536 user-space raster at D2 alone exceeds every
        # variant's per-snapshot half budget, so it must be excluded.
        if scale == 2:
            assert all(row[3] > 0 for row in admission), admission
    else:
        assert previous[1] == (0, 0, 0, 0) and commits == [(0,0,0),(0,0,0)]
    expected = (COUNT, 0, COUNT) if unique else (COUNT, COUNT - DISTINCT_SIZES, DISTINCT_SIZES)
    assert in_pass == [expected, expected], in_pass
    return {"wall_ms": wall, "first_svg_ms": stages[0], "second_svg_ms": stages[1],
            "total_svg_ms": sum(stages), "peak_rss_kib": int(rss.read_text().strip()), "load_before": load,
            "previous": previous, "commits": commits, "misses": misses, "admission": admission, "in_pass": in_pass, "rgba": check_pixels(png, scale),
            "geometry": rects(health)}


def production_default(binary, fixture_path, output, scale, candidate):
    env = dict(os.environ, RENDER_STAGE_TIMING="1")
    env.pop("RENDER_RASTER_PROFILE", None)
    png = output.with_suffix(".png")
    args = [str(binary), "--url", fixture_path.as_uri(), "--proxy", "http://127.0.0.1:1",
            "--width", str(WIDTH), "--height", str(HEIGHT), "--dpr", str(scale), "--wait-ms", "10000",
            "--out", str(png), "--print-health"]
    r = subprocess.run(args, text=True, capture_output=True, timeout=30, env=env)
    output.with_suffix(".log").write_text(r.stdout+r.stderr)
    assert r.returncode == 0
    h = json.loads(next(line for line in reversed(r.stdout.splitlines()) if line.startswith("{")))
    assert h["ready_state"] == "complete" and not h["timed_out"]
    assert h["scripts_queued"] == h["scripts_executed"] == h["page_fetches"] == h["images_failed"] == 0
    assert h["images_loaded"] == 1 and rects(h) == expected_rects()
    assert not re.search(r"FAIL GET https?://",r.stderr)
    plans = re.findall(r"^stage inline-svg-plan: roots=(\d+) eligible=(\d+) legacy_rasters=(\d+) legacy_diagnostics=(\d+) rejected=.*$",r.stderr,re.M)
    assert len(plans)==2 and set(plans)=={(str(COUNT),"0",str(COUNT),"0")}
    previous = re.findall(r"^stage inline-svg-previous: hits=(\d+) entries=(\d+) retained_bytes=(\d+) budget_bytes=(\d+)$",r.stderr,re.M)
    assert previous == ([("0","0","0","0")]*2 if candidate else [])
    geometry = [tuple(row.get(k) for k in ("tag","id","class","x","y","width","height")) for row in h["geometry"]]
    counters = {k:v for k,v in h.items() if isinstance(v,(int,bool)) and k!="elapsed_ms"}
    return {"rgba":check_pixels(png,scale),"geometry":geometry,"health":counters}


def chromium_reference(browser, html, out, scale):
    context = browser.new_context(viewport={"width":WIDTH,"height":HEIGHT},device_scale_factor=scale,service_workers="block")
    context.route("**/*", lambda route: route.abort())
    page = context.new_page()
    page.set_content(html)
    geometry = page.locator("svg").evaluate_all("nodes => nodes.map(n=>{const r=n.getBoundingClientRect();return [r.x,r.y,r.width,r.height]})")
    assert geometry == [list(r) for r in expected_rects()]
    page.screenshot(path=str(out))
    context.close()
    return check_pixels(out, scale)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--test-binary", type=Path, required=True)
    ap.add_argument("--baseline-headless", type=Path, required=True)
    ap.add_argument("--candidate-headless", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    a = ap.parse_args()
    out = a.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    binary = a.test_binary.resolve()
    with binary.open("rb") as fp:
        binary_sha = hashlib.file_digest(fp,"sha256").hexdigest()
    binaries = {"base":a.baseline_headless.resolve(), "candidate":a.candidate_headless.resolve()}
    digests = {}
    for name,path in binaries.items():
        with path.open("rb") as fp:
            digests[name] = hashlib.file_digest(fp,"sha256").hexdigest()
    assert binaries["base"]!=binaries["candidate"] and digests["base"]!=digests["candidate"]
    results = {"test_binary_sha256":binary_sha,"release_sha256":digests}
    for unique in (False, True):
        name = "unique" if unique else "repeated"
        html = fixture(unique)
        f = out/f"{name}.html"
        f.write_text(html)
        for scale in (1,2):
            key = f"{name}-d{scale}"
            production = {arm:production_default(path,f,out/f"{key}-production-{arm}",scale,arm=="candidate") for arm,path in binaries.items()}
            assert production["base"]==production["candidate"]
            expected = production["base"]["rgba"]
            arms = {}
            for cap in CAPACITIES:
                rows = []
                for i, budget in enumerate((0,cap,cap,0)):
                    row = measure(binary, f, out/f"{key}-{cap}-{i}-b{budget}", scale, budget, unique)
                    expected = row["rgba"] if expected is None else expected
                    assert row["rgba"] == expected
                    rows.append(dict(budget_mib=budget, **row))
                stats = {}
                for metric in ("wall_ms", "first_svg_ms", "second_svg_ms", "total_svg_ms", "peak_rss_kib"):
                    stats[metric] = {str(budget):statistics.median(row[metric] for row in rows if row["budget_mib"]==budget) for budget in (0,cap)}
                arms[str(cap)] = {"rows":rows,"summary":stats}
                print(key, "cap", cap, stats, "second_hits", [r["previous"][1][0] for r in rows])
            results[key] = {"rgba":expected,"production_default_zero":production,"arms":arms}
    chrome = shutil.which("google-chrome") or shutil.which("chromium")
    assert chrome
    with sync_playwright() as p:
        browser = p.chromium.launch(executable_path=chrome,headless=True)
        for unique in (False,True):
            name = "unique" if unique else "repeated"
            for d in (1,2):
                ref = chromium_reference(browser,fixture(unique),out/f"{name}-d{d}-chromium.png",d)
                results[f"{name}-d{d}"]["chrome_rgba"] = ref
        browser.close()
    (out/"summary.json").write_text(json.dumps(results,indent=2))
    # No capacity wins by assumption: select a default only after review of
    # actual gain, total RSS, hit distribution, and first-prep overhead.

if __name__=="__main__":
    main()
