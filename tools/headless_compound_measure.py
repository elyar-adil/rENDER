"""Independent neutral localhost headless whole-page A/B; no live/private page."""
import argparse
import functools
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import statistics
import threading
import time

from PIL import Image
from svg_stroke_differential import cpu_stat, quiet, run_wait4

BASE = "9fa5d84214b9d5d4022d3bbfe069cbb47b434aff"
CANDIDATE = "9204b3a1ae9594793e2f813a3af0c226233b524d"
SCENES = ("ordinary", "compound", "dashboard")
WIDTH, HEIGHT = 1180, 684
STYLE = """html,body{margin:0;background:white;font:16px/22px sans-serif}
main{padding:12px}.title{box-sizing:border-box;height:40px;padding:8px;background:#248;color:white}
.rows{display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:8px}
.row{height:28px;background:#eef;color:#234;box-sizing:border-box;border:1px solid #adc}
.row.active{background:#9db}"""
SCRIPT = """var root=document.getElementById('rows');var check=0;
for(var i=0;i<160;i++){var e=document.createElement('div');e.className='row topic-'+i;e.textContent='Item '+i;root.appendChild(e);}
for(var i=0;i<8;i++){var e=root.children[i];e.className='row active topic-'+i;check+=e.getBoundingClientRect().height;}
if(check!==224)throw Error('geometry '+check);
document.getElementById('title').textContent='Ready '+check;
document.getElementById('title').addEventListener('click',function(){document.getElementById('title').textContent='Clicked';});"""

def digest(data):
    return hashlib.sha256(data).hexdigest()

def write_fixtures(root):
    shared = STYLE + "\n" + "".join(
        f".topic-{i}{{border-left-color:rgb({i%200},70,120)}}" for i in range(1000)
    )
    compound = STYLE + "\n" + "".join(
        f".row.topic-{i}{{border-left-color:rgb({i%200},70,120)}}" if i % 2 == 0
        else f".topic-{i}.row{{border-left-color:rgb({i%200},70,120)}}"
        for i in range(1000)
    )
    for scene, css in (("ordinary", shared), ("compound", compound)):
        rows = "".join(f"<div class='row topic-{i}'>Item {i}</div>" for i in range(400))
        (root/f"{scene}.html").write_text(
            f"<!doctype html><meta charset=utf-8><style>{css}</style><main>"
            f"<div class=title id=title>Sample catalogue</div><div class=rows id=rows>{rows}</div></main>"
        )
    (root/"dashboard.html").write_text(
        '<!doctype html><meta charset=utf-8><link rel=stylesheet href=dashboard.css>'
        '<main><div id=title class=title>Loading</div><div id=rows class=rows></div></main>'
        '<script src=dashboard.js></script>'
    )
    (root/"dashboard.css").write_text(compound)
    (root/"dashboard.js").write_text(SCRIPT)

class Handler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

def post_steal(before, after):
    fractions = []
    for core, start in before.items():
        diff = [y-x for x,y in zip(start,after[core])]
        assert all(x >= 0 for x in diff), (core,diff)
        total = sum(diff)
        if total:
            fractions.append(diff[7]/total)
    return max(fractions, default=1.0)

def observe(binary, url, folder, scene, dpr, trace):
    folder.mkdir(parents=True,exist_ok=False)
    env = {k:v for k,v in os.environ.items() if k not in (
        "HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","NO_PROXY","http_proxy","https_proxy",
        "all_proxy","no_proxy","RENDER_DEBUG_CSS_INDEX","RENDER_STAGE_TIMING")}
    env["RENDER_PROFILE_DIR"] = str(folder/"profile")
    if trace:
        env["RENDER_DEBUG_CSS_INDEX"]="1"
        env["RENDER_STAGE_TIMING"]="1"
    # Correctness/operation-count observations are still useful even if quiet
    # later refuses a timing arm. Instrumented traces are never timed evidence.
    q = None if trace else quiet(folder/"quiet.json")
    assigned = set(os.sched_getaffinity(0))
    before = cpu_stat(assigned)
    usage = run_wait4([
        "/usr/bin/prlimit","--as=2147483648","--cpu=25","--",str(binary),
        "--url",url,"--proxy","direct","--width",str(WIDTH),"--height",str(HEIGHT),
        "--dpr",str(dpr),"--wait-ms","20000","--out",str(folder/"out.png"),
        "--dump-dom",str(folder/"dom.html"),"--print-health"
    ],env,folder/"stdout",folder/"stderr",30)
    after = cpu_stat(assigned)
    assert usage["returncode"]==0 and not usage["timed_out"],usage
    so=(folder/"stdout").read_text()
    se=(folder/"stderr").read_text()
    health=json.loads(next(l for l in reversed(so.splitlines()) if l.startswith("{")))
    assert health["ready_state"]=="complete" and not health["timed_out"],health
    assert all(health[k]==0 for k in ("css_errors","scripts_failed","scripts_threw","images_failed","font_failures","navigations")),health
    dom=(folder/"dom.html").read_text()
    expected_rows=160 if scene=="dashboard" else 400
    assert dom.count('class="row ') == expected_rows,(scene,dom.count('class="row '))
    if scene=="dashboard":
        assert "Ready 224" in dom and health["stylesheets_loaded"]==1 and health["scripts_queued"]==1,health
        # Both builds must complete the script, with a genuine DOM checksum
        # and script task count. Never ignore a missed completion diagnostic.
        assert health["scripts_executed"]==1,health
    else:
        assert "Sample catalogue" in dom and health["scripts_queued"]==health["scripts_executed"]==0,health
    with Image.open(folder/"out.png") as im:
        raw=im.convert("RGBA")
        assert raw.size==(WIDTH*dpr,HEIGHT*dpr)
        assert any(a!=b for a,b in raw.convert("RGB").getextrema())
        rgba=digest(raw.tobytes())
    counts=[list(map(int,m)) for m in re.findall(
        r"render-css rule index rules=(\d+) keyed=(\d+) universal=(\d+) .*? elements=(\d+) candidates=(\d+) selectors=(\d+) matched=(\d+)",se)]
    if trace:
        assert counts
    elapsed=health.pop("elapsed_ms")
    row=dict(health=health,dom_sha=digest(dom.encode()),rgba_sha=rgba,counts=counts,
        ready_elapsed_ms=elapsed,usage=usage,pre_quiet=q,post_max_core_steal=post_steal(before,after))
    (folder/"result.json").write_text(json.dumps(row,indent=2))
    return row

def stable(row):
    return row["health"], row["dom_sha"], row["rgba_sha"]

def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("--old",type=Path,required=True)
    parser.add_argument("--new",type=Path,required=True)
    parser.add_argument("--out",type=Path,required=True)
    a=parser.parse_args()
    a.out.mkdir(parents=True,exist_ok=False)
    binaries={"A":a.old.resolve(strict=True),"B":a.new.resolve(strict=True)}
    fixture_root=a.out/"fixtures";fixture_root.mkdir()
    write_fixtures(fixture_root)
    server=http.server.ThreadingHTTPServer(("127.0.0.1",0),functools.partial(Handler,directory=fixture_root))
    threading.Thread(target=server.serve_forever,daemon=True).start()
    summary={"scope":"neutral synthetic local HTTP, headless settled final frame only, not native first visible, no external live sites","sources":{"A":BASE,"B":CANDIDATE},"binaries":{k:digest(p.read_bytes()) for k,p in binaries.items()},"groups":[]}
    assert summary["binaries"]["A"]!=summary["binaries"]["B"]
    def save(): (a.out/"summary.json").write_text(json.dumps(summary,indent=2))
    try:
        for scene in SCENES:
            for dpr in (1,2):
                url=f"http://127.0.0.1:{server.server_port}/{scene}.html"
                prefix=a.out/scene/f"dpr{dpr}"
                trace={arm:observe(binaries[arm],url,prefix/f"trace-{arm}",scene,dpr,True) for arm in "AB"}
                assert stable(trace["A"])==stable(trace["B"]),(scene,dpr,"trace exact")
                assert len(trace["A"]["counts"])==len(trace["B"]["counts"])
                for old,new in zip(trace["A"]["counts"],trace["B"]["counts"]):
                    assert (old[0],old[3],old[6])==(new[0],new[3],new[6]),(old,new)
                group={"scene":scene,"dpr":dpr,"trace":trace,"arms":{"A":[],"B":[]},"raw_exact":True,"timing_valid":False}
                summary["groups"].append(group);save()
        # All six correctness/counter controls finish before the quiet
        # timing gate, so noisy runner evidence cannot hide correctness.
        for group in summary["groups"]:
            scene,dpr=group["scene"],group["dpr"]
            url=f"http://127.0.0.1:{server.server_port}/{scene}.html"
            prefix=a.out/scene/f"dpr{dpr}"
            for i,arm in enumerate("ABBABAAB"):
                row=observe(binaries[arm],url,prefix/f"{i}-{arm}",scene,dpr,False)
                assert stable(row)==stable(group["trace"]["A"]),(scene,dpr,i,arm,"exact")
                group["arms"][arm].append(row);save()
                if row["post_max_core_steal"] > .05:
                    raise RuntimeError("timing arm exceeded post-run core steal guard; exact trace evidence retained")
            group["timing_valid"]=all(row["pre_quiet"]["quiet"] and row["post_max_core_steal"]<=.05 for rows in group["arms"].values() for row in rows)
            group["medians"]={arm:{
                "wall_ms":statistics.median(row["usage"]["wall_ms"] for row in rows),
                "cpu_ms":statistics.median(row["usage"]["user_cpu_ms"]+row["usage"]["system_cpu_ms"] for row in rows),
                "ready_ms":statistics.median(row["ready_elapsed_ms"] for row in rows),
                "peak_rss_kib":statistics.median(row["usage"]["peak_rss_kib"] for row in rows),
            } for arm,rows in group["arms"].items()}
            save();print(scene,dpr,group["timing_valid"],group["medians"],flush=True)
    finally:
        save()
        server.shutdown()
    assert len(summary["groups"])==6 and all(g["raw_exact"] and len(g["arms"]["A"])==len(g["arms"]["B"])==4 for g in summary["groups"])

if __name__=="__main__": main()
