"""Independent, generated inline SVG CSS used-size diagnostic.
Only synthetic markup, localhost-denying proxy and no site/auth/media data.
Outputs measured discrepancies; mismatches are not normalized or suppressed.
"""
from collections import Counter
from pathlib import Path
import argparse
import json
import re
import shutil
import subprocess

from PIL import Image, ImageChops
from playwright.sync_api import sync_playwright

VIEWPORT = {"width": 760, "height": 1260}
CASES = [
    ("fixed_block", "display:block;width:32px;height:24px", "", "", "0 0 96 72"),
    ("fixed_inline_block", "display:inline-block;width:32px;height:24px;vertical-align:top", "", "", "0 0 96 72"),
    ("fixed_inline", "display:inline;width:32px;height:24px;vertical-align:top", "", "", "0 0 96 72"),
    ("default_display", "width:32px;height:24px;vertical-align:top", "", "", "0 0 96 72"),
    ("percent_width_auto_height", "display:block;width:50%;height:auto", "", "", "0 0 120 90"),
    ("auto_width_fixed_height", "display:block;width:auto;height:30px", "", "", "0 0 120 60"),
    ("em_width_auto_height", "display:inline-block;width:3em;height:auto;vertical-align:top", "", "", "0 0 120 60"),
    ("auto_width_em_height", "display:inline-block;width:auto;height:2em;vertical-align:top", "", "", "0 0 120 60"),
    ("ratio_only_inline", "display:inline;vertical-align:top", "", "", "0 0 96 48"),
    ("ratio_only_block", "display:block", "", "", "0 0 96 48"),
    ("percent_attrs", "display:block", 'width="50%" height="50%"', "", "0 0 96 48"),
    ("absolute_attrs", "display:block", 'width="36" height="24"', "", "0 0 96 64"),
    ("zero_width", "display:block;width:0;height:24px", "", "", "0 0 96 72"),
    ("auto_both_attrs", "display:block;width:auto;height:auto", 'width="36" height="24"', "", "0 0 96 64"),
    ("max_width_auto_height", "display:block;width:320px;max-width:100%;height:auto", "", "", "0 0 96 48"),
    ("padding_border_box", "display:block;width:40px;height:32px;padding:4px;border:2px solid black;box-sizing:border-box", "", "", "0 0 96 72"),
    ("flex_item", "width:32px;height:24px;flex:none", "", "display:flex", "0 0 96 72"),
    ("grid_item", "width:32px;height:24px", "", "display:grid;grid-template-columns:1fr;align-items:start", "0 0 96 72"),
    ("display_none", "display:none;width:32px;height:24px", "", "", "0 0 96 72"),
    ("display_contents", "display:contents;width:32px;height:24px", "", "", "0 0 96 72"),
    ("aspect_mismatch", "display:block;width:48px;height:24px", "", "", "0 0 96 72"),
    ("fractional_alignment", "display:block;position:absolute;left:1.25px;width:32px;height:24px", "", "", "0 0 96 72"),
    ("transform_guard", "display:block;width:32px;height:24px;transform:scale(1.5);transform-origin:top left", "", "", "0 0 96 72"),
    ("nested_viewport", "display:block;width:32px;height:24px", "", "", "0 0 96 72"),
    # B-only independently authored controls; keep the original 24 separate.
    ("auto_both_attrs_px", "display:block;width:auto;height:auto", 'width="36px" height="24px"', "", "0 0 96 64"),
    ("auto_both_attrs_upper_px", "display:block;width:auto;height:auto", 'width="36PX" height="24Px"', "", "0 0 96 64"),
    ("attrs_fixed_css_override", "display:block;width:20px;height:16px", 'width="36" height="24"', "", "0 0 96 64"),
    ("attrs_one_auto", "display:block;width:auto;height:18px", 'width="36" height="24"', "", "0 0 96 64"),
    ("attrs_percentage_css", "display:block;width:50%;height:auto", 'width="36" height="24"', "", "0 0 96 64"),
    ("attrs_percentage_auto", "display:block;width:auto;height:auto", 'width="50%" height="50%"', "", "0 0 96 64"),
    ("attrs_fractional_auto", "display:block;width:auto;height:auto", 'width="36.5" height="24.5"', "", "0 0 96 64"),
]
def fixture() -> str:
    parts = ['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';script-src \'none\'"><style>html,body{margin:0;background:white}section{position:absolute;width:160px;height:118px;overflow:hidden;font-size:12px;line-height:16px;background:#eef0f4}svg{color:#1646ad}</style>']
    for i, (case, style, attr, parent_css, viewbox) in enumerate(CASES):
        x, y = 12 + (i % 4) * 185, 12 + (i // 4) * 154
        # A stable solid geometric path. The fixture is independent of any site.
        path = '<path d="M0 0H120V90H0Z" fill="currentColor"/>'
        if case == "nested_viewport":
            path = '<svg id="nested_inner" x="4" y="4" width="24" height="18" viewBox="0 0 24 18"><path d="M0 0H24V18H0Z" fill="currentColor"/></svg>'
        parts.append(f'<section id="parent_{case}" style="left:{x}px;top:{y}px;{parent_css}"><svg id="{case}" viewBox="{viewbox}" style="{style}" {attr}>{path}</svg></section>')
    return "\n".join(parts)

def rects(reported):
    wanted = {item[0] for item in CASES} | {f"parent_{item[0]}" for item in CASES} | {"nested_inner"}
    found = {}
    for item in reported["geometry"]:
        name = item.get("id")
        if name in wanted:
            assert name not in found, f"multiple geometry entries: {name}"
            found[name] = [item[k] for k in ("x", "y", "width", "height")]
    return {k: found.get(k) for k in sorted(wanted)}

def comparable(a, b):
    if a is None or b is None:
        return a is b
    return all(abs(x-y)<0.05 for x,y in zip(a,b))

def capture_actual(binary: Path, f: Path, out: Path, scale: int):
    # file URL, explicit proxy to a closed loopback port, no downloadable URLs.
    args = [str(binary), "--url", f.as_uri(), "--proxy", "http://127.0.0.1:1", "--out", str(out/"actual.png"), "--width", str(VIEWPORT["width"]), "--height", str(VIEWPORT["height"]), "--dpr", str(scale), "--wait-ms", "5000", "--print-health"]
    import os
    rendered = subprocess.run(args, env=dict(os.environ, RENDER_STAGE_TIMING="1"), capture_output=True, text=True, timeout=20)
    (out/"actual.log").write_text(rendered.stdout+rendered.stderr)
    assert rendered.returncode == 0, rendered.returncode
    health = json.loads(next(line for line in reversed(rendered.stdout.splitlines()) if line.startswith("{")))
    assert health["ready_state"]=="complete" and not health["timed_out"]
    assert health["scripts_executed"]==0 and health["scripts_queued"]==0
    assert health["page_fetches"]==0
    assert not re.search(r"FAIL GET https?://", rendered.stderr)
    return rects(health)

def capture_reference(browser, html, out, scale):
    context = browser.new_context(viewport=VIEWPORT, device_scale_factor=scale, service_workers="block")
    context.route("**/*", lambda route: route.abort())
    page = context.new_page()
    page.set_content(html)
    result = page.locator("svg[id],section[id]").evaluate_all("""nodes => Object.fromEntries(nodes.map(n => {
        const r=n.getBoundingClientRect();
        return [n.id,n.getClientRects().length ? [r.x,r.y,r.width,r.height] : null];
    }))""")
    page.screenshot(path=str(out/"chromium.png"))
    context.close()
    return result

def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("--binary",type=Path,required=True)
    parser.add_argument("--out",type=Path,required=True)
    a=parser.parse_args(); a.out.mkdir(parents=True,exist_ok=False)
    f=(a.out/"fixture.html").resolve(); html=fixture(); f.write_text(html)
    chrome=shutil.which("google-chrome") or shutil.which("chromium")
    assert chrome, "runner must provide Chromium"
    result={}
    with sync_playwright() as p:
        browser=p.chromium.launch(executable_path=chrome,headless=True)
        for scale in (1,2):
            out=a.out/f"d{scale}";out.mkdir()
            actual=capture_actual(a.binary.resolve(),f,out,scale)
            reference=capture_reference(browser,html,out,scale)
            for name in ("fixed_block","fixed_inline_block","fixed_inline","default_display"):
                assert reference[name][2:]==[32,24], (name,reference[name])
            rows=[]
            for name, *_ in CASES:
                ar, rr = actual[name],reference[name]
                rows.append({"case":name,"actual":ar,"reference":rr,"same":comparable(ar,rr),"parent_same":comparable(actual["parent_"+name],reference["parent_"+name])})
            result[str(scale)]={"cases":rows,"nested_inner":{"actual":actual["nested_inner"],"reference":reference["nested_inner"]}}
            with Image.open(out/"actual.png") as ai,Image.open(out/"chromium.png") as ci:
                assert ai.size==ci.size==(VIEWPORT["width"]*scale,VIEWPORT["height"]*scale)
                different=ImageChops.difference(ai.convert("RGB"),ci.convert("RGB"))
                mask=ImageChops.lighter(ImageChops.lighter(different.getchannel(0),different.getchannel(1)),different.getchannel(2))
                result[str(scale)]["pixels"]={"different":ai.width*ai.height-mask.histogram()[0],"total":ai.width*ai.height}
        browser.close()
    result["actual_dpr_changes"]=[x["case"] for x,y in zip(result["1"]["cases"],result["2"]["cases"]) if not comparable(x["actual"],y["actual"])]
    result["reference_dpr_changes"]=[x["case"] for x,y in zip(result["1"]["cases"],result["2"]["cases"]) if not comparable(x["reference"],y["reference"])]
    result["matched_reference"]={d:sum(row["same"] for row in result[d]["cases"]) for d in ("1","2")}
    (a.out/"comparison.json").write_text(json.dumps(result,indent=2))
    print(json.dumps(result,indent=2))
if __name__=="__main__":main()
