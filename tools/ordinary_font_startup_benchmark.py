"""Real actual browser differential for bounded exact installed-font startup metadata reads.

The responsive media fixture is deliberately a repeated feed/table UI, not
a reproduction of a particular site. Plain control has comparable structure
without @media blocks. This is not a live site or Chrome speed claim.
"""
import argparse
import base64
import io
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import time

from PIL import Image
from svg_stroke_differential import quiet, run_wait4

BASE = "ec45b858af2655b82911d1e50f7313e9a1a27293"
BASE_TREE = "b216af17dcc5c198d2a810ae52bd64f540b03989"
ORDER = "ABBABAAB"
CASES = (
    ("news-wide", "news", True, 1180, 780, 1),
    ("news-narrow", "news", True, 720, 780, 1),
    ("dashboard-wide", "dashboard", True, 1180, 780, 1),
    ("dashboard-dpr2", "dashboard", True, 1180, 780, 2),
    ("plain-control", "news", False, 1180, 780, 1),
    ("single-face-control", "news", False, 1180, 780, 1),
    ("warm-settled-control", "dashboard", True, 1180, 780, 1),
    ("multilingual-control", "news", True, 1180, 780, 1),
    ("late-cjk-control", "dashboard", True, 1180, 780, 1),
)
COMMON = """
html,body{margin:0;background:#f8fafc;color:#24374c;font:14px/22px sans-serif}
#media-probe{display:block;width:24px;height:18px;background-color:rgb(12,95,180)}
header{height:51px;display:flex;align-items:center;padding:0 22px;gap:24px;background:#fff;border-bottom:1px solid #e1e5eb}
.logo{font-size:21px;font-weight:bold;color:#1c4b71}.nav{display:flex;gap:20px;color:#64788b}
main{margin:0 auto;max-width:1120px;padding:16px 24px}h1{font-size:24px;line-height:31px;margin:0 0 12px}
.intro{color:#566e88;margin:0 0 12px}
.shell{display:flex;gap:16px}.feed{flex:1;min-width:0;background:#fff}.side{width:215px;background:#fff;padding:12px}
.row{display:flex;align-items:center;gap:12px;padding:7px 10px;border-bottom:1px solid #e1e7ef}
.category{width:90px;color:#297c8c;font-size:13px}.headline{flex:1;font-weight:650;color:#274362;text-decoration:none}
.details{width:35%;margin:0;font-size:13px;color:#566b80}.time{width:48px;color:#7a8b9a;font-size:12px}
.featured::before{content:'• ';color:#275e98}
.metrics{display:flex;gap:12px;margin-bottom:12px}.metric{flex:1;padding:10px;background:#fff;border:1px solid #dce6ef;border-radius:7px}
.number{font-size:22px;line-height:28px;font-weight:bold;color:#1d577e}
.name{font-weight:600;flex:1}.owner{width:118px;color:#50667b}.state{width:100px;color:#287555}
.side h2{font-size:16px;margin:0 0 8px}.side p{margin:0;padding:7px 2px;border-bottom:1px solid #e4eaf1}
"""
TOPICS = ("Science", "Community", "Travel", "Technology", "Culture", "Business")
HEADLINES = ("A new public library opens", "A field guide to coastal trails", "Weekly community update",
             "Planning better public spaces", "New research from local teams", "Working with clear priorities")
DETAILS = ("A short report from the weekend.", "Read the notes and recent highlights.",
           "A closer look at the next milestone.", "Updates and practical information.")


def fixture(kind, responsive):
    css = COMMON
    if responsive:
        css += """
@media (min-width:900px){#media-probe{width:44px;background-color:rgb(30,140,60)}.feed{border:1px solid #d9e3ed}}
@media (max-width:899px){main{padding:12px}.side{display:none}.details{display:none}.row{gap:7px}.category{width:70px}}
@media (prefers-reduced-motion:reduce){.featured::before{content:'Update '}}
@media (min-width:900px){ @media (prefers-color-scheme:dark){.row{color:#e3e5ea;background:#203247}} }
"""
    for i in range(60):
        rule = f".variant-{i} .headline,.variant-{i} .name{{color:rgb({38+i%45},{55+i%28},{90+i%40});padding:1px 2px}}"
        if responsive:
            css += "@media (min-width:900px) and (max-width:1600px) {" + rule + "}"
            css += "@media (max-width:899px) {" + f".variant-{i} .category,.variant-{i} .state{{color:rgb(35,{95+i%42},115)}}" + "}"
        else:
            css += rule
    html = ["<!doctype html><meta charset='utf-8'><meta http-equiv='Content-Security-Policy' content=\"default-src 'none';style-src 'unsafe-inline';script-src 'none'\"><title>Local reading workspace</title><style>"+css+"</style>",
            "<div id='media-probe'></div><header id='header'><span class='logo'>North Studio</span><nav class='nav'><span>Overview</span><span>Reports</span><span>Library</span></nav></header>",
            "<main id='main'><h1>Workspace overview</h1><p class='intro'>A sample workspace with recent activity and illustrative data.</p>"]
    if kind == "dashboard":
        html.append("<section class='metrics' id='metrics'>")
        for label, value in (("Projects",24),("Active",38),("Completed",112),("Updates",16)):
            html.append(f"<article class='metric'><span>{label}</span><div class='number'>{value}</div></article>")
        html.append("</section>")
    html.append("<div class='shell'><section class='feed' id='feed'>")
    rows = 280 if kind == "news" else 240
    for i in range(rows):
        featured = " featured" if i % 11 == 0 else ""
        html.append(f"<article id='row{i}' class='row variant-{i%60}'>")
        if kind == "news":
            html.append(f"<span class='category'>{TOPICS[i%len(TOPICS)]}</span><a class='headline{featured}'>{HEADLINES[i%len(HEADLINES)]} {i+1}</a><p class='details'>{DETAILS[i%len(DETAILS)]}</p><time class='time'>09:{i%60:02}</time>")
        else:
            html.append(f"<span class='name{featured}'>Task {i+1}: {HEADLINES[i%len(HEADLINES)]}</span><span class='owner'>Team {i%8+1}</span><span class='state'>{('Ready','Review','In progress')[i%3]}</span><time class='time'>09:{i%60:02}</time>")
        html.append("</article>")
    html.append("</section><aside id='sidebar' class='side'><h2>Recent activity</h2>")
    html.extend(f"<p>{text}</p>" for text in ("Notes updated","Review completed","New milestone","Document shared","Task assigned","Draft saved"))
    html.append("</aside></div></main>")
    return "".join(html), rows



def case_fixture(case):
    name,kind,responsive,*_=case
    html,rows=fixture(kind,responsive)
    if name=="single-face-control":
        html=html.replace("</style>","html,body,*{font-family:sans-serif!important;font-weight:400!important}</style>",1)
    elif name=="warm-settled-control":
        # Decode a tiny local image on a later resource pass, requiring an
        # actual second layout in the same process with resident fonts.
        b=io.BytesIO(); Image.new("RGBA",(8,8),(39,97,152,255)).save(b,format="PNG")
        uri="data:image/png;base64,"+base64.b64encode(b.getvalue()).decode()
        html=html.replace("style-src 'unsafe-inline';script-src 'none'","style-src 'unsafe-inline';img-src data:;script-src 'none'",1)
        html=html.replace("<header id='header'>",f"<header id='header'><img id='warm-image' width='12' height='12' src='{uri}' alt=''>",1)
    elif name=="multilingual-control":
        html=html.replace("North Studio","North Studio · Café · Ελλάδα · 中文 · العربية",1)
        html=html.replace("Workspace overview","Workspace overview · Καλημέρα · Привет · 中文 · العربية",1)
        html=html.replace("A sample workspace with recent activity and illustrative data.","An original multilingual test: café, ñ, Straße, λ, Δ, кириллица, עברית, 中文, 日本語, 한국어.",1)
    elif name=="late-cjk-control":
        html=html.replace("script-src 'none'","script-src 'unsafe-inline'",1)
        html=html.replace("<p class='intro'>","<p class='intro' id='late-content'>",1)
        html+="<script>setTimeout(function(){document.getElementById('late-content').textContent='Late language update: 中文、日本語、한국어。';},250);</script>"
    return html,rows

def sha(file):
    return hashlib.sha256(file.read_bytes()).hexdigest()


def commit(repo, rev):
    return subprocess.check_output(["git","-C",str(repo),"rev-parse",rev],text=True).strip()


def checked_binaries(args):
    facts = {}
    for arm, source, tree, repo, binary in (
        ("A", BASE, BASE_TREE, args.base_dir, args.old),
        ("B", args.candidate, args.candidate_tree, args.candidate_dir, args.new),
    ):
        assert commit(repo,"HEAD")==source and commit(repo,"HEAD^{tree}")==tree
        subprocess.run(["git","-C",str(repo),"diff","--exit-code","HEAD","--","crates","Cargo.toml","Cargo.lock","vendor/fontdue-0.9.3"],check=True)
        facts[arm] = {"source":source,"tree":tree,"binary":str(binary.resolve()),"sha256":sha(binary)}
    assert facts["A"]["sha256"]!=facts["B"]["sha256"]
    return facts


def observe(fact, case, source, expected_rows, folder, wrapper, diagnostic=False):
    name, _, responsive, width, height, dpr = case
    folder.mkdir()
    load = quiet(folder/"quiet.json")
    binary = Path(fact["binary"])
    assert sha(binary) == fact["sha256"]
    env = dict(os.environ)
    for key in list(env):
        if key.lower() in ("http_proxy","https_proxy","all_proxy","no_proxy") or key.startswith("RENDER_"):
            env.pop(key,None)
    env["RENDER_STAGE_TIMING"]="1"
    env["RENDER_ANIMATION_TIME_MS"]="0"
    if diagnostic: env["RENDER_DEBUG_FONTS"]="1";env["RENDER_FONT_STATS"]="1"
    out, dom = folder/"actual.png", folder/"dom.html"
    cmd=["/usr/bin/prlimit","--as=1073741824","--cpu=15","--",str(binary),"--url",source.as_uri(),"--proxy","http://127.0.0.1:1","--width",str(width),"--height",str(height),"--dpr",str(dpr),"--wait-ms","10000","--out",str(out),"--dump-dom",str(dom),"--print-health"]
    # The independent tiny process is exec'd first; its own child wait4
    # excludes the Python/PIL parent's inherited pre-exec RSS floor. Retain
    # outer metrics for audit without using them as browser memory.
    outer=run_wait4([str(wrapper),str(folder/"child-usage.json"),"25",*cmd],env,folder/"stdout",folder/"stderr",30)
    assert outer["returncode"]==0 and not outer["timed_out"],outer
    usage=json.loads((folder/"child-usage.json").read_text())
    assert usage["returncode"]==0 and not usage["timed_out"] and usage["peak_rss_kib"]<=256*1024,usage
    stdout,stderr=(folder/"stdout").read_text(),(folder/"stderr").read_text()
    assert "FAIL GET http" not in stdout+stderr
    health=json.loads(next(line for line in reversed(stdout.splitlines()) if line.startswith("{")))
    assert health["ready_state"]=="complete" and not health["timed_out"] and health["display_items"]>20
    assert health["dom_elements"]>=expected_rows*4
    for key in ("stylesheets_loaded","css_errors","scripts_failed","scripts_threw","page_fetches","navigations","images_failed"):
        assert health[key]==0,(name,key,health[key])
    if name=="late-cjk-control":
        # The baseline headless inline timer is queued but does not
        # increment the external-classic-script executed counter. The
        # mutated DOM plus later actual font decode are the real oracle.
        assert health["scripts_queued"]==1 and health["scripts_executed"] in (0,1),health
        assert "Late language update:" in dom.read_text(),name
    else:
        assert health["scripts_executed"]==0 and health["scripts_queued"]==0,health
    geometry=health["geometry"]
    ids={r["id"]:r for r in geometry if r.get("id")}
    assert {"header","main","feed","media-probe","row0",f"row{expected_rows-1}"}<=ids.keys()
    probe=ids["media-probe"]
    wide=responsive and width>=900
    expect_width,expect_color=(44,(30,140,60,255)) if wide else (24,(12,95,180,255))
    assert probe["width"]==expect_width and probe["height"]==18,(name,probe)
    with Image.open(out) as image:
        im=image.convert("RGBA")
        assert im.size==(width*dpr,height*dpr)
        assert any(a!=b for a,b in im.convert("RGB").getextrema())
        assert im.getpixel((round((probe["x"]+4)*dpr),round((probe["y"]+4)*dpr)))==expect_color
        rgba=hashlib.sha256(im.tobytes()).hexdigest()
    stages={}
    units={"ns":1e-6,"µs":1e-3,"us":1e-3,"ms":1,"s":1000}
    for line in stderr.splitlines():
        m=re.fullmatch(r"stage ([a-z-]+): ([0-9.]+)(ns|µs|us|ms|s)",line)
        if m: stages.setdefault(m[1],[]).append(float(m[2])*units[m[3]])
    assert {"cascade-match","layout","display","raster"}<=stages.keys(),stages.keys()
    if name=="warm-settled-control":
        assert health["images_loaded"]>=1 and len(stages["layout"])>=2,(health["images_loaded"],stages["layout"])
    if name=="late-cjk-control":
        assert len(stages["layout"])>=2,stages["layout"]
    row={"usage":usage,"outer_usage":outer,"load":load,"stages":stages,"style_ms":sum(stages["cascade-match"]),
         "cpu_ms":usage["user_cpu_ms"]+usage["system_cpu_ms"],"wall_ms":usage["wall_ms"],"layout_ms":sum(stages["layout"]),"settled_layout_ms":stages["layout"][-1],"preparations":len(stages["layout"]),
         "rss_kib":usage["peak_rss_kib"],"ready_ms":health["elapsed_ms"],"rgba":rgba,
         "dom_sha256":sha(dom),"geometry":geometry,
         "health":{k:v for k,v in health.items() if k not in ("url","final_url","elapsed_ms","geometry")}}
    if diagnostic:
        decodes=[]; demand={}; installed_scan=[]; startup=[]; decode_after_layout=[]; layouts_seen=0
        for line in stderr.splitlines():
            if line.startswith("stage layout:"): layouts_seen+=1
            m=re.search(r"font-backend decoded (.*?) index=(\d+) ok=(true|false) decode_us=(\d+)",line)
            if m:
                assert m[3]=="true",line
                decodes.append((Path(m[1]).name,int(m[2])))
                decode_after_layout.append([Path(m[1]).name,int(m[2]),layouts_seen])
            m=re.search(r"font-stats demand-outlines (.*?) index=(\d+) resident=(\d+) mapped=(\d+)",line)
            if m:
                key=Path(m[1]).name+":"+m[2]
                resident,mapped=int(m[3]),int(m[4])
                if key in demand:
                    assert demand[key][1]==mapped
                    resident=max(resident,demand[key][0])
                demand[key]=[resident,mapped]
            m=re.search(r"font-backend installed_faces=(\d+) eager=(\d+) lazy=(\d+) load_us=(\d+)",line)
            if m: installed_scan.append([int(x) for x in m.groups()])
            m=re.search(r"font-backend installed-snapshot fast=(\d+) fast_bytes_read=(\d+) retained_cmap_bytes=(\d+) fallback=(\d+) fallback_full_bytes=(\d+)",line)
            if m: startup.append([int(x) for x in m.groups()])
        row["font"]={"decodes":decodes,"demand":demand,"installed_scan":installed_scan,"startup":startup,"decode_after_layout":decode_after_layout}
    (folder/"row.json").write_text(json.dumps(row))
    return row


def main():
    p=argparse.ArgumentParser();p.add_argument("--old",type=Path,required=True);p.add_argument("--new",type=Path,required=True)
    p.add_argument("--base-dir",type=Path,required=True);p.add_argument("--candidate-dir",type=Path,required=True)
    p.add_argument("--wrapper",required=True,type=Path)
    p.add_argument("--candidate",required=True);p.add_argument("--candidate-tree",required=True);p.add_argument("--out",type=Path,required=True)
    args=p.parse_args();facts=checked_binaries(args);args.out.mkdir();groups=[];diagnostics=[];references={};deadline=time.monotonic()+480
    def save(): (args.out/"summary.json").write_text(json.dumps({"scope":"independently authored generic actual headless browser, not live site","binaries":facts,"groups":groups,"font_diagnostics":diagnostics},indent=2))
    try:
        for case in CASES:
            name,kind,responsive,*_=case;root=args.out/name;root.mkdir()
            html,n=case_fixture(case);source=(root/"fixture.html").resolve();source.write_text(html)
            result={"A":[],"B":[]};reference=None
            for i,arm in enumerate(ORDER):
                assert time.monotonic()<deadline,"quiet or browser limit exceeded"
                row=observe(facts[arm],case,source,n,root/f"{i+1}-{arm}",args.wrapper)
                same=(row["rgba"],row["dom_sha256"],row["geometry"],row["health"])
                if reference is None: reference=same
                assert same==reference,(name,arm,"exact full output differs")
                result[arm].append(row)
            references[name]=reference
            stats={arm:{key:statistics.median(r[key] for r in rows) for key in ("style_ms","layout_ms","settled_layout_ms","cpu_ms","wall_ms","rss_kib","ready_ms")} for arm,rows in result.items()}
            for arm,rows in result.items():
                stats[arm]["stage_medians_ms"]={stage:statistics.median(sum(row["stages"].get(stage,[])) for row in rows) for stage in sorted(set().union(*(row["stages"].keys() for row in rows)))}
                stats[arm]["preparations"]=[r["preparations"] for r in rows]
                stats[arm]["rss_max_kib"]=max(r["rss_kib"] for r in rows)
                stats[arm]["wall_range_ms"]=[min(r["wall_ms"] for r in rows),max(r["wall_ms"] for r in rows)]
            groups.append({"name":name,"responsive":responsive,"raw_exact":True,"stats":stats});save()
            print("ORDINARY_STARTUP",name,json.dumps(stats,sort_keys=True),flush=True)
        assert len(groups)==len(CASES) and all(g["raw_exact"] for g in groups)
        # Decoding diagnostics are separate from performance samples. Prove
        # exact same selected face slots, only once each, and no preparation
        # on a one-face control. The warm control has two actual layouts.
        for case in (CASES[0],CASES[2],CASES[5],CASES[6],CASES[7],CASES[8]):
            name=case[0];root=args.out/name;source=(root/"fixture.html").resolve();_,n=case_fixture(case)
            pair={}
            for arm in "AB":
                row=observe(facts[arm],case,source,n,root/f"font-{arm}",args.wrapper,diagnostic=True)
                assert (row["rgba"],row["dom_sha256"],row["geometry"],row["health"])==references[name]
                pair[arm]=row["font"]
            a,b=pair["A"],pair["B"]
            assert len(a["decodes"])==len(set(a["decodes"])) and len(b["decodes"])==len(set(b["decodes"]))
            assert Counter(a["decodes"])==Counter(b["decodes"]),"extra or different selected face"
            assert a["demand"]==b["demand"] and a["demand"],pair
            assert len(a["installed_scan"])==len(b["installed_scan"])==1,pair
            aa,bb=a["installed_scan"][0],b["installed_scan"][0]
            assert aa[:3]==bb[:3] and bb[3]<=.25*aa[3],(name,"startup scan did not shrink >=75%",aa,bb)
            assert not a["startup"] and len(b["startup"])==1,pair
            fast,nbytes,retained,fallback,full=b["startup"][0]
            assert fast==aa[0] and fallback==full==0 and nbytes<2*1024*1024 and retained<2*1024*1024,pair
            if name=="late-cjk-control":
                for report in (a,b):
                    late=[entry for entry in report["decode_after_layout"] if "NotoSansCJK" in entry[0]]
                    assert late and all(entry[2]>=1 for entry in late),("CJK not genuinely first-used after one initial layout",report)
            diagnostics.append({"group":name,"font":pair})
            print("ORDINARY_STARTUP_DECODE",name,json.dumps(pair,sort_keys=True),flush=True);save()
        cold=[g["stats"] for g in groups if g["name"] not in ("single-face-control","warm-settled-control","multilingual-control","late-cjk-control")]
        for name in ("warm-settled-control","late-cjk-control"):
            warm=next(g["stats"] for g in groups if g["name"]==name)
            assert warm["A"]["preparations"]==warm["B"]["preparations"] and all(n>=2 for n in warm["B"]["preparations"]),(name,"different preparation")
            assert warm["B"]["settled_layout_ms"]<=1.10*warm["A"]["settled_layout_ms"],(name,"warm layout regression")
        # Fixed pre-measurement thresholds: actual cold process wall/CPU/RSS,
        # post-start and late fallback controls; never drop a failed group.
        assert sum(s["B"]["wall_ms"]<=.88*s["A"]["wall_ms"] for s in cold)>=3,"no consistent cold whole-page benefit"
        assert sum(s["B"]["wall_ms"] for s in cold)<=.90*sum(s["A"]["wall_ms"] for s in cold),"no material combined cold wall benefit"
        assert sum(s["B"]["cpu_ms"] for s in cold)<=.90*sum(s["A"]["cpu_ms"] for s in cold),"no material combined cold CPU benefit"
        assert sum(s["A"]["rss_kib"]-s["B"]["rss_kib"] for s in cold)>=4096*len(cold),"no material combined peak memory benefit"
        for g in groups:
            s=g["stats"];a,b=s["A"],s["B"]
            assert b["wall_ms"]<=1.10*a["wall_ms"],(g["name"],"wall regression")
            assert b["ready_ms"]<=1.10*a["ready_ms"],(g["name"],"post-start first ready regression")
            assert b["cpu_ms"]<=1.10*a["cpu_ms"],(g["name"],"CPU regression")
            assert b["rss_max_kib"]<=a["rss_max_kib"]+max(8192,a["rss_max_kib"]*.10),(g["name"],"peak RSS regression")
        print("ORDINARY_STARTUP_COMPLETE exact outputs, breakpoint oracle, cold/warm/font/CPU/RSS gates pass")
    finally: save()

if __name__=="__main__": main()
