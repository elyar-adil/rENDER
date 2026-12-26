"""Neutral actual fixed-size rejection diagnostic no-behavior-change differential."""
import argparse
import hashlib
import json
import shutil
import re
import os
import subprocess
from pathlib import Path

from PIL import Image
from playwright.sync_api import sync_playwright

import svg_ratio_only_natural_diagnostic as neutral

ADDITIONAL = [
    ("axis_both_auto", "display:block;width:auto;height:auto", "", "", "0 0 240 160"),
    ("axis_percent", "display:block;width:50%;height:auto", "", "", "0 0 240 160"),
    ("axis_font", "display:block;width:2em;height:auto", "", "", "0 0 240 160"),
    ("axis_viewport", "display:block;width:3vw;height:auto", "", "", "0 0 240 160"),
    ("axis_container", "display:block;width:20cqw;height:auto", "", "container-type:size;width:180px;height:148px", "0 0 240 160"),
    ("axis_calc", "display:block;width:calc(2em + 4px);height:auto", "", "", "0 0 240 160"),
    ("axis_intrinsic", "display:block;width:min-content;height:auto", "", "", "0 0 240 160"),
    ("axis_zero", "display:block;width:0;height:auto", "", "", "0 0 240 160"),
    ("axis_physical", "display:block;width:2cm;height:auto", "", "", "0 0 240 160"),
    ("axis_author_px_auto", "display:block;width:36px;height:auto", "", "", "0 0 240 160"),
    ("axis_height_hint", "display:block;width:auto", "", "", "0 0 96 64"),
    ("axis_no_box", "display:none;width:auto;height:auto", "", "", "0 0 96 64"),
]

def fixture():
    assert len(neutral.CASES) == 30
    neutral.CASES.extend(ADDITIONAL)
    neutral.VIEWPORT["height"] = 2428
    return neutral.fixture()

def observed_aggregates(log, plans):
    lines=log.read_text().splitlines()
    types=[line for line in lines if line.startswith("stage inline-svg-fixed-size-types:")]
    content=[line for line in lines if line.startswith("stage inline-svg-fixed-size-content:")]
    assert len(types)==len(content)==len(plans) and types
    output=[]
    for typ,geo,plan in zip(types,content,plans):
        fixed=re.search(r'"fixed_size": (\d+)',plan)
        expected=int(fixed.group(1)) if fixed else 0
        total=int(re.search(r'total=(\d+)',typ).group(1))
        sampled=int(re.search(r'sampled=(\d+)',geo).group(1))
        omitted=int(re.search(r'omitted=(\d+)',geo).group(1))
        assert expected==total==sampled+omitted and sampled<=256
        assert sum(map(int,re.findall(r'}: (\d+)',typ)))==total
        assert sum(map(int,re.findall(r'}\): (\d+)',geo)))==sampled
        for name,*_ in neutral.CASES:
            assert name not in typ and name not in geo
        assert not any(marker in typ+geo for marker in ("http://","https://","file://","NodeId(", "viewBox=", "style="))
        output.append({"total":total,"sampled":sampled,"omitted":omitted,"types":typ,"content":geo})
    assert sum(row["total"] for row in output)>=12
    assert any("Percentage" in row["types"] and "Auto" in row["types"] for row in output)
    assert any("NoReachableBox" in row["content"] and "Positive" in row["content"] for row in output)
    return output

def health(log):
    lines = log.read_text().splitlines()
    h = json.loads(next(line for line in reversed(lines) if line.startswith("{")))
    # Exclude nondeterministic runtime/node identifiers, timing and URL.
    counters = {k:v for k,v in h.items() if k not in ("url","final_url","elapsed_ms","geometry")}
    geometry = [tuple(item.get(k) for k in ("tag","id","class","x","y","width","height")) for item in h["geometry"]]
    diagnoses = [line for line in lines if line.startswith(("stage inline-svg-plan:", "stage inline-svg-plan-result:", "stage inline-svg-used-size:", "stage inline-svg-reuse:"))]
    return {"counters": counters, "geometry": geometry, "svg_plans": diagnoses}

def capture_uninstrumented(binary, fixture_file, folder, scale):
    folder.mkdir()
    args=[str(binary),"--url",fixture_file.as_uri(),"--proxy","http://127.0.0.1:1",
          "--out",str(folder/"actual.png"),"--width",str(neutral.VIEWPORT["width"]),
          "--height",str(neutral.VIEWPORT["height"]),"--dpr",str(scale),
          "--wait-ms","5000","--print-health"]
    env=dict(os.environ)
    env.pop("RENDER_STAGE_TIMING",None)
    rendered=subprocess.run(args,env=env,capture_output=True,text=True,timeout=20)
    (folder/"actual.log").write_text(rendered.stdout+rendered.stderr)
    assert rendered.returncode==0
    assert "stage inline-svg-fixed-size-" not in rendered.stderr
    return health(folder/"actual.log")

def rgba(path):
    with Image.open(path) as im:
        return hashlib.sha256(im.convert("RGBA").tobytes()).hexdigest()

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--base", type=Path, required=True)
    ap.add_argument("--candidate", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    html = fixture()
    f = out / "fixture.html"
    f.write_text(html)
    binaries = {"base":args.base.resolve(),"candidate":args.candidate.resolve()}
    digests = {}
    for name,path in binaries.items():
        with path.open("rb") as fp:
            digests[name] = hashlib.file_digest(fp,"sha256").hexdigest()
    assert binaries["base"] != binaries["candidate"] and digests["base"] != digests["candidate"], digests
    chrome = shutil.which("google-chrome") or shutil.which("chromium")
    assert chrome
    results = {"binary_sha256":digests,"cases":len(neutral.CASES)}
    with sync_playwright() as p:
        browser = p.chromium.launch(executable_path=chrome,headless=True)
        for scale in (1,2):
            ars = {}
            oh = {}
            hashes = {}
            dirname = out / f"d{scale}"
            dirname.mkdir()
            for name, binary in binaries.items():
                folder = dirname / name
                folder.mkdir()
                ars[name] = neutral.capture_actual(binary, f, folder, scale)
                oh[name] = health(folder/"actual.log")
                hashes[name] = rgba(folder/"actual.png")
            assert ars["base"] == ars["candidate"]
            assert oh["base"] == oh["candidate"]
            assert hashes["base"] == hashes["candidate"]
            assert ars["base"]["both_resolved_control"][2:] == [36,24]
            assert ars["base"]["both_auto_absolute_attrs"][2:] == [36,24]
            assert ars["base"]["axis_no_box"] is None
            assert "stage inline-svg-fixed-size-" not in (dirname/"base"/"actual.log").read_text()
            plans=[line for line in oh["candidate"]["svg_plans"] if line.startswith("stage inline-svg-plan:")]
            aggregates=observed_aggregates(dirname/"candidate"/"actual.log",plans)
            off=capture_uninstrumented(binaries["candidate"],f,dirname/"candidate-off",scale)
            assert not off["svg_plans"]
            assert off["counters"]==oh["candidate"]["counters"] and off["geometry"]==oh["candidate"]["geometry"]
            assert rgba(dirname/"candidate-off"/"actual.png")==hashes["candidate"]
            reference = neutral.capture_reference(browser, html, dirname, scale)
            rows = [{"case":name,"same_reference":neutral.comparable(ars["base"][name], reference[name]),
                     "actual":ars["base"][name],"reference":reference[name]} for name,*_ in neutral.CASES]
            results[str(scale)] = {"rgba":hashes,"chrome_rgba":rgba(dirname/"chromium.png"),
                                  "actual_geometry_entries":len(oh["base"]["geometry"]),
                                  "svg_plans":oh["base"]["svg_plans"],
                                  "counters":oh["base"]["counters"],"cases":rows,"aggregate":aggregates}
        browser.close()
    (out/"comparison.json").write_text(json.dumps(results,indent=2))
    for scale in ("1","2"):
        print("exact-neutral",scale,"cases",len(results[scale]["cases"]),
              "geometry",results[scale]["actual_geometry_entries"],
              "same-reference",sum(r["same_reference"] for r in results[scale]["cases"]),
              "raw-equal",results[scale]["rgba"]["base"]==results[scale]["rgba"]["candidate"])

if __name__ == "__main__":
    main()
