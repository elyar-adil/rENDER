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

VIEWPORT = {"width": 1060, "height": 2428}
# Attr-absent outer viewBox cases first; the later rows are independent
# regression boundaries, not proposed changes to percentage/min-max layout.
CASES = [
    ("default_block", "display:block", "", "", "0 0 75 50"),
    ("default_inline", "display:inline;vertical-align:top", "", "", "0 0 75 50"),
    ("default_ua", "vertical-align:top", "", "", "0 0 75 50"),
    ("auto_block", "display:block;width:auto;height:auto", "", "", "0 0 75 50"),
    ("auto_inline", "display:inline;width:auto;height:auto;vertical-align:top", "", "", "0 0 75 50"),
    ("width_only_author", "display:block;width:66px", "", "", "0 0 75 50"),
    ("height_only_author", "display:block;height:44px", "", "", "0 0 75 50"),
    ("width_explicit_auto", "display:block;width:66px;height:auto", "", "", "0 0 75 50"),
    ("height_explicit_auto", "display:block;width:auto;height:44px", "", "", "0 0 75 50"),
    ("percent_css_width", "display:block;width:50%;height:auto", "", "", "0 0 75 50"),
    ("narrow_parent", "display:block", "", "width:90px", "0 0 75 50"),
    ("wide_parent", "display:block", "", "width:270px", "0 0 75 50"),
    ("tiny_parent_big_viewbox", "display:block", "", "width:24px", "0 0 512 512"),
    ("nonzero_origin", "display:block", "", "", "10 5 75 50"),
    ("fractional_viewbox", "display:block", "", "", "0 0 7.5 5.5"),
    ("padding_border", "display:block;padding:5px;border:2px solid black", "", "", "0 0 75 50"),
    ("margins_borderbox", "display:block;margin:6px;padding:4px;border:1px solid black;box-sizing:border-box", "", "", "0 0 75 50"),
    ("flex_parent", "", "", "display:flex;align-items:start", "0 0 75 50"),
    ("grid_parent", "", "", "display:grid;grid-template-columns:1fr;align-items:start", "0 0 75 50"),
    ("abspos_root", "position:absolute;top:0;left:0;right:0", "", "position:absolute", "0 0 75 50"),
    ("hidden", "display:none", "", "", "0 0 75 50"),
    ("contents", "display:contents", "", "", "0 0 75 50"),
    ("nested_viewport", "display:block;width:66px;height:44px", "", "", "0 0 75 50"),
    ("invalid_ratio", "display:block", "", "", "0 0 0 50"),
    ("no_viewbox", "display:block", "", "", ""),
    ("author_aspect_ratio", "display:block;aspect-ratio:1 / 1", "", "", "0 0 75 50"),
    ("explicit_percentage_attrs", "display:block", 'width="50%" height="50%"', "", "0 0 75 50"),
    ("max_width_clamp", "display:block;width:300px;max-width:100%;height:auto", "", "", "0 0 75 50"),
    ("both_auto_absolute_attrs", "display:block;width:auto;height:auto", 'width="36" height="24"', "", "0 0 75 50"),
    ("both_resolved_control", "display:inline;width:36px;height:24px;vertical-align:top", "", "", "0 0 75 50"),
    # Independent extra 11: five positives, six explicit exclusion controls.
    ("extra_portrait", "display:block", "", "width:60px", "0 0 40 80"),
    ("extra_small_viewbox", "display:block;width:auto;height:auto", "", "width:45px", "0 0 5 10"),
    ("extra_author_width", "display:block;width:78px", "", "", "0 0 100 50"),
    ("extra_author_height", "display:block;height:32px", "", "", "0 0 100 50"),
    ("extra_negative_origin", "display:block", "", "width:144px", "-10 -20 60 30"),
    ("extra_child_width_inherit", "display:block", "", "", "0 0 75 50"),
    ("extra_child_height_inherit", "display:block", "", "", "0 0 75 50"),
    ("extra_logical_width", "display:block;inline-size:42px", "", "", "0 0 75 50"),
    ("extra_comma_viewbox", "display:block", "", "", "0,0,75,50"),
    ("extra_invisible", "display:block;visibility:hidden", "", "", "0 0 75 50"),
    ("extra_percentage_parent", "display:block", "", "width:20%", "0 0 75 50"),
]
POSITIVE = {
    "default_block": (180,120), "auto_block": (180,120),
    "width_only_author": (66,44), "height_only_author": (66,44),
    "width_explicit_auto": (66,44), "height_explicit_auto": (66,44),
    "narrow_parent": (90,60), "wide_parent": (270,180),
    "tiny_parent_big_viewbox": (24,24), "nonzero_origin": (180,120),
    "fractional_viewbox": (180,132), "extra_portrait": (60,120),
    "extra_small_viewbox": (45,90), "extra_author_width": (78,39),
    "extra_author_height": (64,32), "extra_negative_origin": (144,72),
}
def fixture() -> str:
    parts = ['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';script-src \'none\'"><style>html,body{margin:0;background:white}section{position:absolute;width:180px;height:148px;overflow:hidden;font-size:12px;line-height:16px;background:#eef0f4}svg{color:#146a58}</style>']
    for i,(case, style, attr, parent_css, viewbox) in enumerate(CASES):
        x,y=12+(i%3)*345,12+(i//3)*172
        # Neutral filled solid region, with no private or external assets.
        path='<path d="M-64 -64H640V640H-64Z" fill="currentColor"/>'
        if case=="nested_viewport":
            path='<svg id="nested_inner" viewBox="0 0 15 10"><path d="M0 0H15V10H0Z" fill="currentColor"/></svg>'
        if case in ("extra_child_width_inherit", "extra_child_height_inherit"):
            axis = "width" if "width" in case else "height"
            path=f'<path style="{axis}:inherit" d="M-64 -64H640V640H-64Z" fill="currentColor"/>'
        vb=f'viewBox="{viewbox}"' if viewbox else ""
        parts.append(f'<section id="parent_{case}" style="left:{x}px;top:{y}px;{parent_css}"><svg id="{case}" {vb} style="{style}" {attr}>{path}</svg></section>')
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
    assert health["stylesheets_loaded"]==0 and health["css_errors"]==0
    stable_health={k:v for k,v in health.items() if k not in ("url","final_url","elapsed_ms","geometry")}
    (out/"health.json").write_text(json.dumps(stable_health,sort_keys=True,indent=2))
    eligibility=[line for line in rendered.stderr.splitlines()
                 if line.startswith(("stage inline-svg-plan:", "stage inline-svg-plan-result:",
                                     "stage inline-svg-used-size:", "stage inline-svg-reuse:"))]
    assert eligibility and any("roots=42 eligible=0" in line for line in eligibility)
    (out/"eligibility.json").write_text(json.dumps(eligibility,indent=2))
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
            assert reference["both_resolved_control"][2:]==[36,24],reference["both_resolved_control"]
            assert reference["default_block"][2:]==[180,120],reference["default_block"]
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
def gate(base, candidate):
    old=json.loads((base/"comparison.json").read_text())
    new=json.loads((candidate/"comparison.json").read_text())
    assert not old["reference_dpr_changes"] and not new["reference_dpr_changes"]
    assert set(new["actual_dpr_changes"])==set(old["actual_dpr_changes"])-POSITIVE.keys()
    for d in (1,2):
        oldrows=old[str(d)]["cases"];newrows=new[str(d)]["cases"]
        assert len(oldrows)==len(newrows)==41
        assert [x["case"] for x in oldrows]==[x["case"] for x in newrows]
        assert old[str(d)]["nested_inner"]==new[str(d)]["nested_inner"]
        assert json.loads((base/f"d{d}/health.json").read_text())==json.loads((candidate/f"d{d}/health.json").read_text())
        assert (base/f"d{d}/eligibility.json").read_text()==(candidate/f"d{d}/eligibility.json").read_text()
        with Image.open(base/f"d{d}/actual.png") as ai, Image.open(candidate/f"d{d}/actual.png") as bi, Image.open(candidate/f"d{d}/chromium.png") as ci:
            a=ai.convert("RGBA");b=bi.convert("RGBA");c=ci.convert("RGBA")
            for i,(x,y) in enumerate(zip(oldrows,newrows)):
                name=x["case"]
                assert comparable(x["reference"],y["reference"]), (name,x["reference"],y["reference"])
                assert x["parent_same"]==y["parent_same"], (name,d,"parent")
                left=12+(i%3)*345;top=12+(i//3)*172
                crop=(left*d,top*d,(left+330)*d,(top+164)*d)
                if name in POSITIVE:
                    assert y["same"] and y["parent_same"], (name,d,y)
                    assert comparable(y["actual"][2:],POSITIVE[name]), (name,d,y)
                    width,height=POSITIVE[name]
                    for dx,dy in [(4,4),(min(width/2,100),min(height/2,60))]:
                        pos=(int((left+dx)*d),int((top+dy)*d))
                        assert b.getpixel(pos)==c.getpixel(pos)==(20,106,88,255), (name,d,pos,b.getpixel(pos),c.getpixel(pos))
                else:
                    assert comparable(x["actual"],y["actual"]), (name,d,x,y)
                    assert x["same"]==y["same"]
                    assert a.crop(crop).tobytes()==b.crop(crop).tobytes(), (name,d,"changed non-target pixels")
            a.close();b.close();c.close()
        for label, rows in [("original30",list(zip(oldrows[:30],newrows[:30]))),("extra11",list(zip(oldrows[30:],newrows[30:])))]:
            print("C neutral",label,"DPR",d,"base",sum(x["same"] for x,y in rows),"candidate",sum(y["same"] for x,y in rows))
        print("C neutral pixel difference DPR",d,"base",old[str(d)]["pixels"],"candidate",new[str(d)]["pixels"])
        assert new[str(d)]["pixels"]["different"]<=old[str(d)]["pixels"]["different"]
    print("C scope gate: 16 selected block cases exact Chromium D1/2 geometry and solid samples; every other case geometry and cropped RGBA unchanged")

if __name__=="__main__":
    import sys
    if len(sys.argv)>1 and sys.argv[1]=="compare":
        assert len(sys.argv)==4
        gate(Path(sys.argv[2]),Path(sys.argv[3]))
    else:
        main()
