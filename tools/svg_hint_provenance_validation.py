"""Neutral actual physical size hint provenance no-visual-change differential."""
import argparse
import hashlib
import json
import shutil
from pathlib import Path

from PIL import Image
from playwright.sync_api import sync_playwright

import svg_ratio_only_natural_diagnostic as neutral

ADDITIONAL = [
    ("logical_size_unsupported", "display:block;inline-size:90px;block-size:60px", "", "", "0 0 75 50"),
    ("author_same_size", "display:block;width:75px;height:50px", "", "", "0 0 75 50"),
    ("author_auto_width", "display:block;width:auto;height:50px", "", "", "0 0 75 50"),
    ("container_query", "display:block", "", "container-type:size;width:180px;height:148px", "0 0 75 50"),
    ("animation_final", "display:block;animation:provenance 1s linear -2s forwards", "", "", "0 0 75 50"),
    ("transition_static", "display:block;width:66px;height:44px;transition:width 1s linear", "", "", "0 0 75 50"),
    ("author_auto_height", "display:block;width:75px;height:auto", "", "", "0 0 75 50"),
]

def fixture():
    assert len(neutral.CASES) == 30
    neutral.CASES.extend(ADDITIONAL)
    neutral.VIEWPORT["height"] = 2250
    generated = neutral.fixture()
    extra = "@container (width > 100px) { #container_query { width:84px;height:56px } } @keyframes provenance { from { width:30px } to { width:72px } }"
    return generated.replace("</style>", extra + "</style>", 1)

def health(log):
    lines = log.read_text().splitlines()
    h = json.loads(next(line for line in reversed(lines) if line.startswith("{")))
    # Exclude nondeterministic runtime/node identifiers, timing and URL.
    counters = {k:v for k,v in h.items() if isinstance(v,(int,bool)) and k != "elapsed_ms"}
    geometry = [tuple(item.get(k) for k in ("tag","id","class","x","y","width","height")) for item in h["geometry"]]
    diagnoses = [line for line in lines if line.startswith(("stage inline-svg-plan:", "stage inline-svg-plan-result:", "stage inline-svg-used-size:"))]
    return {"counters": counters, "geometry": geometry, "svg_plans": diagnoses}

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
            assert ars["base"]["container_query"][2:] == [84,56]
            assert ars["base"]["author_same_size"][2:] == [75,50]
            assert ars["base"]["author_auto_height"][2:] == [75,50]
            assert ars["base"]["logical_size_unsupported"][2:] == [75,50]
            assert ars["base"]["animation_final"][2:] == [72,50]
            assert ars["base"]["transition_static"][2:] == [66,44]
            reference = neutral.capture_reference(browser, html, dirname, scale)
            rows = [{"case":name,"same_reference":neutral.comparable(ars["base"][name], reference[name]),
                     "actual":ars["base"][name],"reference":reference[name]} for name,*_ in neutral.CASES]
            results[str(scale)] = {"rgba":hashes,"chrome_rgba":rgba(dirname/"chromium.png"),
                                  "actual_geometry_entries":len(oh["base"]["geometry"]),
                                  "svg_plans":oh["base"]["svg_plans"],
                                  "counters":oh["base"]["counters"],"cases":rows}
        browser.close()
    (out/"comparison.json").write_text(json.dumps(results,indent=2))
    for scale in ("1","2"):
        print("exact-neutral",scale,"cases",len(results[scale]["cases"]),
              "geometry",results[scale]["actual_geometry_entries"],
              "same-reference",sum(r["same_reference"] for r in results[scale]["cases"]),
              "raw-equal",results[scale]["rgba"]["base"]==results[scale]["rgba"]["candidate"])

if __name__ == "__main__":
    main()
