"""Compare a fixed local HTML fixture in Chrome and rENDER. Requires Pillow."""

import argparse
import hashlib
import html
import json
import os
import re
import subprocess
import tempfile
from pathlib import Path

from PIL import Image, ImageChops

ROOT: Path
CHROME = Path(
    os.environ.get("CHROME", r"C:\Program Files\Google\Chrome\Application\chrome.exe")
)
RENDER: Path
W, H = 1180, 684
PAGE = """<!doctype html><html lang="zh-CN"><meta charset="utf-8"><style>
*{box-sizing:border-box}
html,body{margin:0;padding:0;background:white;font:16px/22px "Microsoft YaHei",Arial,sans-serif}
section{position:absolute;left:30px;width:1120px}
#float{top:22px;height:130px;background:#f1f5ff}
#f-left{float:left;width:220px;height:84px;margin-right:20px;background:#3982db}
#f-right{float:right;width:260px;height:60px;margin-left:16px;background:#28766b}
#f-main{overflow:hidden;height:50px;background:#dfaa33}
#f-clear{clear:both;height:28px;background:#7466ba}
#flex{top:174px;display:flex;align-items:center;height:96px;gap:16px;padding:8px 12px;background:#e9f0f2}
#x-logo{flex:0 0 148px;height:56px;background:#2b58bd}
#x-search{flex:1 1 auto;min-width:0;height:42px;border:2px solid #5189ce;background:#fff}
#x-tools{display:flex;gap:12px;align-items:center;width:180px;height:70px;background:#d7e2ee}
#x-tools div{background:#9d3669;width:48px;height:28px}
#x-tools #x-b{height:48px;background:#8d9b27}
#headlines{top:300px;background:#fafafa}
.row{display:-webkit-box;overflow:hidden;-webkit-line-clamp:3;-webkit-box-orient:vertical;text-overflow:ellipsis;min-height:22px}
.row a{display:inline;vertical-align:middle;line-height:22px;font-size:16px;margin:0 .5px}
#t-large{min-height:38px}
#t-large a{font-size:26px;line-height:38px;font-weight:600}
#t-small{margin-top:16px}
#t-inline{margin-top:20px;line-height:30px;background:#ecf3f8}
#t-inline span{vertical-align:middle;font-size:20px;line-height:26px}
#t-icon{display:inline-block;vertical-align:middle;background:#bd4417;width:15px;height:15px}
#t-wrap{margin-top:16px;font-size:16px;line-height:24px;width:424px;background:#f0f3f3}
#scheme{top:558px;height:92px;display:flex;gap:24px}
#scheme div{width:420px;height:68px;padding:15px;background-color:Canvas;font-size:20px;line-height:34px}
#s-light{color-scheme:light}
#s-dark{color-scheme:dark}
#scheme span{color:CanvasText}
#guard{position:absolute;left:0;top:0;width:8px;height:8px;background:#f00}
@media (width:1180px) and (height:684px){#guard{background:#00ff00}}
#cal{position:absolute;left:30px;top:644px;height:38px;visibility:hidden;white-space:nowrap}
#cal span{display:inline-block;font-size:26px;line-height:38px;font-weight:600}
/*BLANK*/
</style><body>
<div id="guard"></div>
<section id="float"><div id="f-left"></div><div id="f-right"></div><div id="f-main"></div><div id="f-clear"></div></section>
<section id="flex"><div id="x-logo"></div><div id="x-search"></div><div id="x-tools"><div id="x-a"></div><div id="x-b"></div><div id="x-c"></div></div></section>
<section id="headlines">
<div class="row" id="t-large"><a id="t-large-link">城市早报 2026 · 新闻与科技 Open Web</a></div>
<div class="row" id="t-small"><a id="t-small-link">本地新闻速览：公共交通服务升级，Metro 2 号线开通。</a></div>
<div id="t-inline">今日 <i id="t-icon"></i> <span>热点 News 24h</span> 更多资讯</div>
<div id="t-wrap">实地探访城市社区，阅读更多新闻报道。Local news update: 科技改变生活，城市交通迎来新变化。</div>
</section>
<section id="scheme"><div id="s-light">默认 Abc <span>CanvasText 字色</span></div><div id="s-dark">默认 Abc <span>CanvasText 字色</span></div></section>
<div id="cal"><span id="cjk">城市早报新闻与科技</span><span id="digits">2026</span><span id="latin">Open Web</span><span id="spaces"> · </span></div>
<script>
var boxes={};
document.querySelectorAll('[id]').forEach(function(e){
 var r=e.getBoundingClientRect();
 boxes[e.id]=[r.x,r.y,r.width,r.height];
});
document.body.setAttribute('data-info',JSON.stringify({viewport:[innerWidth,innerHeight,devicePixelRatio],boxes:boxes,ua:navigator.userAgent}));
</script></body></html>"""


def chrome(page, *flags, w=W, h=H):
    with tempfile.TemporaryDirectory(dir=ROOT, ignore_cleanup_errors=True) as profile:
        p = subprocess.run(
            [
                str(CHROME),
                "--headless=new",
                "--disable-background-networking",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-extensions",
                "--disable-sync",
                "--disable-default-apps",
                "--disable-gpu",
                f"--window-size={w},{h}",
                "--force-device-scale-factor=1",
                "--hide-scrollbars",
                "--user-data-dir=" + profile,
                *flags,
                page.as_uri(),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=True,
            timeout=45,
        )
    return p.stdout.decode("utf8")


def chrome_geometry(page):
    w, h = W, H
    for _ in range(3):
        dom = chrome(page, "--dump-dom", w=w, h=h)
        data = json.loads(
            html.unescape(re.search(r'data-info="([^"]+)"', dom).group(1))
        )
        iw, ih, dpr = data["viewport"]
        if (iw, ih, dpr) == (W, H, 1):
            return data
        w += W - iw
        h += H - ih
    raise RuntimeError(data["viewport"])


def render(page, png):
    with tempfile.TemporaryDirectory(dir=ROOT, ignore_cleanup_errors=True) as profile:
        p = subprocess.run(
            [
                str(RENDER),
                "--url",
                page.as_uri(),
                "--width",
                str(W),
                "--height",
                str(H),
                "--dpr",
                "1",
                "--proxy",
                "direct",
                "--wait-ms",
                "10000",
                "--out",
                str(png),
                "--print-health",
            ],
            env={**os.environ, "RENDER_PROFILE_DIR": profile},
            capture_output=True,
            check=True,
            timeout=40,
        )
    data = json.loads(p.stdout)
    assert data["viewport"] == {"width": W, "height": H, "dpr": 1}
    assert (
        not data["timed_out"]
        and data["scripts_threw"] == 0
        and data["scripts_failed"] == 0
    )
    return {
        b["id"]: [b[k] for k in ["x", "y", "width", "height"]]
        for b in data["geometry"]
        if b["id"]
    }


def delta(a, b):
    r, g, blue = ImageChops.difference(a, b).split()
    return ImageChops.lighter(r, ImageChops.lighter(g, blue))


def count(mask):
    return mask.histogram()[255]


def mask(im, threshold=8):
    return im.point(lambda v: 255 if v > threshold else 0)


def check(img):
    assert img.size == (W, H), img.size
    assert img.getpixel((4, 4)) == (0, 255, 0), img.getpixel((4, 4))


def compare():
    screens = {}
    actual = {}
    for name, blank in [("normal", False), ("blank", True), ("root-dark", False)]:
        page = ROOT / f"{name}.html"
        style = "body *{color:transparent!important}" if blank else ""
        if name == "root-dark":
            style = ":root{color-scheme:dark}html,body{background-color:Canvas}#headlines{display:none}"
        page.write_text(PAGE.replace("/*BLANK*/", style), encoding="utf8")
        if name == "normal":
            baseline = chrome_geometry(page)
        for browser in ["chrome", "render"]:
            png = ROOT / f"{browser}-{name}.png"
            if browser == "chrome":
                chrome(page, "--screenshot=" + str(png))
            else:
                boxes = render(page, png)
                if blank:
                    assert boxes == actual, "blank changes layout"
                elif name == "normal":
                    actual = boxes
            img = Image.open(png).convert("RGB")
            check(img)
            screens[browser, name] = img

    report = {
        "viewport": baseline["viewport"],
        "chrome": baseline["ua"],
        "render_sha256": hashlib.sha256(RENDER.read_bytes()).hexdigest(),
        "geometry": {},
        "calibration": {},
        "pixels": {},
    }
    for key, ref in baseline["boxes"].items():
        if key == "guard":
            continue
        got = actual.get(key)
        if key in ("cal", "cjk", "digits", "latin", "spaces"):
            report["calibration"][key] = [ref[2], got[2] if got else None]
            continue
        report["geometry"][key] = {
            "chrome": ref,
            "render": got,
            "max_error": round(max(abs(x - y) for x, y in zip(ref, got)), 4)
            if got
            else None,
        }
    c, r = screens["chrome", "normal"], screens["render", "normal"]
    cb, rb = screens["chrome", "blank"], screens["render", "blank"]
    rect_diff = mask(delta(cb, rb))
    rect_exact = mask(delta(cb, rb), 0)
    rect_major = mask(delta(cb, rb), 24)
    rect_diff.save(ROOT / "rect-diff.png")
    text_c = mask(delta(c, cb))
    text_r = mask(delta(r, rb))
    union = ImageChops.lighter(text_c, text_r)
    text_xor = ImageChops.difference(text_c, text_r)
    text_xor.save(ROOT / "text-xor.png")
    all_diff = mask(delta(c, r))
    zones = {
        "all": (0, 0, W, H),
        "float": (0, 10, W, 168),
        "flex": (0, 168, W, 282),
        "large": (0, 294, W, 346),
        "small": (0, 346, W, 387),
        "inline": (0, 387, W, 435),
        "wrap": (0, 435, W, 544),
        "light": (30, 558, 450, 626),
        "dark": (474, 558, 894, 626),
    }
    for key, area in zones.items():

        def region(img, crop=area):
            return img.crop(crop)

        n = count(region(union))
        x = count(region(text_xor))
        report["pixels"][key] = {
            "area": area,
            "normal_diff": count(region(all_diff)),
            "rect_diff": count(region(rect_diff)),
            "chrome_text": count(region(text_c)),
            "render_text": count(region(text_r)),
            "text_union": n,
            "text_xor": x,
            "text_IoU": round((n - x) / n, 4) if n else None,
            "chrome_bounds": region(text_c).getbbox(),
            "render_bounds": region(text_r).getbbox(),
        }
    report["normal_exact_diff"] = count(mask(delta(c, r), 0))
    report["rect_exact_diff"] = count(rect_exact)
    report["rect_diff_gt24"] = count(rect_major)
    report["threshold"] = (
        "max absolute RGB channel difference > 8; text mask from own blank"
    )
    report["scheme"] = {}
    side = Image.new("RGB", (1180, 696))
    for i, browser in enumerate(["chrome", "render"]):
        side.paste(screens[browser, "normal"].crop((0, 292, 1180, 640)), (0, 348 * i))
        for variant in ["normal", "root-dark"]:
            img = screens[browser, variant]
            lo, hi = img.crop((484, 566, 573, 615)).getextrema()[1]
            report["scheme"][browser + "-" + variant] = {
                "root": img.getpixel((50, 5)),
                "dark_canvas": img.getpixel((476, 560)),
                "default_text_green_min_max": [lo, hi],
                "canvas_text_green_max": img.crop((586, 566, 733, 615)).getextrema()[1][
                    1
                ],
            }
    side.save(ROOT / "side.png")
    text = json.dumps(report, ensure_ascii=False, indent=2)
    (ROOT / "results.json").write_text(text, encoding="utf8")
    print("chrome", report["chrome"], "render", report["render_sha256"][:12])
    print("boxes:", len(report["geometry"]))
    for key, entry in report["geometry"].items():
        if entry["max_error"] is None or entry["max_error"] > 0.25:
            print(key, entry)
    for key, row in report["pixels"].items():
        print(key, " ".join(str(v) for v in list(row.values())[1:]))
    print(
        "scheme",
        report["scheme"],
        "calibration",
        report["calibration"],
        "exact",
        report["rect_exact_diff"],
        "major",
        report["rect_diff_gt24"],
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--render", type=Path, required=True, help="Path to render-headless"
    )
    parser.add_argument("--chrome", type=Path, default=CHROME)
    parser.add_argument(
        "--output",
        type=Path,
        required=True,
        help="New directory for screenshots and JSON",
    )
    args = parser.parse_args()
    RENDER = args.render.resolve(strict=True)
    CHROME = args.chrome.resolve(strict=True)
    ROOT = args.output.resolve()
    ROOT.mkdir(parents=True, exist_ok=False)
    compare()
