"""Run exact production binaries on neutral feed/dashboard UX baselines.

Headline portions use uninstrumented production binaries. Diagnostic stage
and compositor profiles are separate. Native Xvfb timings observe actual
window content pixels after XTest events, not physical display latency.
"""
from __future__ import annotations

import argparse
import hashlib
import http.server
from html.parser import HTMLParser
import json
import math
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import tempfile
import threading
import time

from PIL import Image
from fixtures import pages, png_thumb, script_controls

EXPECTED_PAGES = {
    "generated_feed": "66bc8a7ab3e5ff5f98fae073616944679018560d80aa17f3c96559a3509df0a4",
    "longform": "22bd5f415f936586dd88e7074da84704bbb9c505a3d25958ae245b95c900d120",
    "mixed_news": "c0b00ed52a9f4547c4d680e85010c16f5c09af0625179d819e0851d95e00a2a1",
    "mixed_dashboard": "58ff2fcc163b34737fb4a509723d1ae038f52de4097109753c2b51e4dbb6da98",
}
EXPECTED_IMAGES = [
    "adf18ac3e54b4a5721c0b2ef3b5d564481157f51c72a52f3055e270b70914d99",
    "7f228c3c6c0a87922e7a1c50dff96ca547a189faa785f2bbcba161830dbba967",
    "784fad84c7f984ac3f670ff352fb5c6e681f44661e13d7084eff6e7167ad60b9",
    "78a291234e9a8a06f29773beba54b8448c0612b4c86b1e4aea8ec7d5d8529c04",
    "fb82347f9311edfaa66044302530771a78b638eff2d323e09b90622390253a85",
    "30289e47acac8199509a0598402e142d94d269e4623277d59afc540ec5345585",
    "1430a04018d32608cee9ae8d125f3b802e20e15ae40b516a0a80af9591ac1197",
    "5bfca07b25ce7260a73cb742a680e394fed544fbbd906e73d9386717afc31800",
]
EXPECTED_SCRIPT_CONTROLS = {
    "probe_inline": "196a3357587a24a50d16a0f5aac68f789735142a34b04a24f6b9e4277fbe99ae",
    "probe_external": "0267b9a20c8b253cfdaf97173ee3eb7a2bd542e9ccadf955cf2920a14f50c046",
}
EXPECTED_EXTERNAL_SCRIPT = "21a3a0e0dd1c39005dd2e60fb8e5c723446c95422c756741a903f079e658210f"
WIDTH, HEIGHT = 1180, 780
COLD_REPEATS = 7


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def emit(label, **values):
    print(label, json.dumps(values, separators=(",", ":")), flush=True)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def dist(values):
    ordered = sorted(values)
    return {"n": len(ordered), "median": statistics.median(ordered),
            "p95": ordered[math.ceil(.95*len(ordered))-1], "max": ordered[-1]}


def env_for(home, diagnostic=False):
    env = dict(os.environ)
    for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy",
                "all_proxy", "RENDER_STAGE_TIMING", "RENDER_RASTER_PROFILE",
                "RENDER_DEBUG_COMPOSITOR", "RENDER_DEBUG_COMPOSITOR_SCROLL"):
        env.pop(key, None)
    env.update(HOME=home, XDG_CONFIG_HOME=home, XDG_CACHE_HOME=home,
               RENDER_PROFILE_DIR=str(Path(home)/"profile"), NO_PROXY="127.0.0.1,localhost")
    if diagnostic:
        env.update(RENDER_STAGE_TIMING="1", RENDER_RASTER_PROFILE="1",
                   RENDER_DEBUG_COMPOSITOR="1", RENDER_DEBUG_COMPOSITOR_SCROLL="1")
    return env


def raw_png(path):
    with Image.open(path) as image:
        require(image.mode=="RGBA", "expected production RGBA8 screenshot")
        return image.width, image.height, digest(image.tobytes())



class MarkerParser(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.markers = {}
    def handle_starttag(self, tag, attrs):
        values = dict(attrs)
        id_ = values.get("id")
        if id_ in {"probe", "action", "status", "cards"}:
            require(id_ not in self.markers, f"duplicate DOM marker {id_}")
            self.markers[id_] = values


def prove_script_semantics(name, health, png, dom, dpr):
    parser = MarkerParser()
    parser.feed(dom)
    parser.close()
    require(health["scripts_queued"] == 1 and health["scripts_failed"] == 0
            and health["scripts_threw"] == 0, f"script queue/error contract: {name}")
    # The existing exact production counter counts external script origins
    # only. Preserve that observed distinction, without mistaking inline
    # counter zero for nonexecution. Pixel and serialized DOM proof is stronger.
    external = name == "probe_external"
    require(health["scripts_executed"] == int(external),
            f"unexpected historical script telemetry: {name}")
    color = (167,75,214,255) if external else (18,121,211,255)
    css = "#a74bd6" if external else "#1279d3"
    if name.startswith("mixed_"):
        require(parser.markers.get("action",{}).get("data-state") == "collapsed",
                f"mixed action serialized JS state missing: {name}")
        require(parser.markers.get("cards",{}).get("class") == "cards",
                f"mixed collapsed body class missing: {name}")
        ids = (("action",56,40),("status",108,40))
    else:
        expected = "external-executed" if external else "inline-executed"
        require(parser.markers.get("probe",{}).get("data-state") == expected,
                f"minimal serialized JS state missing: {name}")
        ids = (("probe",56,40),)
    with Image.open(png) as image:
        for id_,x,y in ids:
            attrs=parser.markers.get(id_,{})
            require(css in attrs.get("style","").replace(" ","").lower(),
                    f"JS-only serialized style missing: {name}/{id_}")
            require(image.getpixel((x*dpr,y*dpr)) == color,
                    f"JS-only rendered marker missing: {name}/{id_}")
    emit("UX_MIXED_SCRIPT_SEMANTIC" if name.startswith("mixed_") else "UX_SCRIPT_MARKER",
         fixture=name,dpr=dpr,queued=health["scripts_queued"],
         external_only_executed_counter=health["scripts_executed"],
         serialized_markers=parser.markers,marker_rgba=color)

def headless(binary, url, path, dpr, diagnostic=False):
    rss_path = path.with_suffix(".rss")
    args = ["/usr/bin/time", "-f", "%M", "-o", str(rss_path), str(binary), "--url", url,
            "--out", str(path), "--width", str(WIDTH), "--height", str(HEIGHT),
            "--dpr", str(dpr),
            "--wait-ms", "30000", "--print-health"]
    name=path.stem.split("-dpr")[0]
    semantic=name.startswith(("mixed_","probe_"))
    dom_path=path.with_suffix(".dom.html")
    if semantic:
        args.extend(["--dump-dom",str(dom_path)])
    with tempfile.TemporaryDirectory(prefix="headless-profile-", dir=path.parent) as home:
        started = time.perf_counter_ns()
        result = subprocess.run(args, env=env_for(home, diagnostic), capture_output=True,
                                check=False, timeout=120)
        process_ns = time.perf_counter_ns()-started
    path.with_suffix(".stderr").write_bytes(result.stderr)
    require(result.returncode == 0, f"headless process failed {path.name}: {result.stderr[-2000:]!r}")
    health = json.loads(result.stdout)
    path.with_suffix(".json").write_text(json.dumps(health, separators=(",", ":")))
    require(health["ready_state"] == "complete" and not health["timed_out"], f"page failed readiness {path.name}")
    elapsed = health["elapsed_ms"]
    stable = dict(health)
    stable.pop("elapsed_ms")
    require(health["surface"] == {"width":WIDTH*health["viewport"]["dpr"],
                                  "height":HEIGHT*health["viewport"]["dpr"]},
            f"surface dimensions mismatch {path.name}")
    require(health["scripts_failed"] == 0 and health["scripts_threw"] == 0,
            f"script failure {path.name}")
    require(health["images_failed"] == 0, f"image failure {path.name}")
    pixels = raw_png(path)
    dom_digest=None
    if semantic:
        dom=dom_path.read_text(encoding="utf-8")
        prove_script_semantics(name,health,path,dom,dpr)
        dom_digest=digest(dom.encode("utf-8"))
    return stable,pixels,dom_digest,elapsed,process_ns,int(rss_path.read_text().strip()),result.stderr.decode(errors="replace")


def cold_suite(binary, urls, folder):
    for name,url in urls.items():
        for dpr in (1,2):
            reference = None
            elapsed,proc,rss = [],[],[]
            for sample in range(COLD_REPEATS):
                path=folder/f"{name}-dpr{dpr}-{sample}.png"
                health,pixels,dom_digest,ready,process_ns,memory,_=headless(binary,url,path,dpr)
                state = (health,pixels,dom_digest)
                if reference is None:
                    reference=state
                    require(health["dom_elements"]>0 and health["display_items"]>0,"empty page")
                    if name.startswith("mixed_"):
                        require(health["images_loaded"]>=8 and dom_digest is not None,
                                f"mixed page assets/serialized JS state not activated: {name}")
                else:
                    require(reference==state, f"raw pixels/health/geometry changed {path.name}")
                    path.unlink()
                elapsed.append(ready);proc.append(process_ns);rss.append(memory)
                emit("UX_COLD_SAMPLE", fixture=name,dpr=dpr,sample=sample,
                     ready_ms=ready,process_ns=process_ns,peak_rss_kib=memory,rgba_sha256=pixels[2],dom_sha256=dom_digest,
                     process_includes_dom_dump=dom_digest is not None)
            diagnostic=folder/f"{name}-dpr{dpr}-diagnostic.png"
            h,p,dom_digest,_,_,_,stderr=headless(binary,url,diagnostic,dpr,True)
            require((h,p,dom_digest)==reference, f"diagnostic behavior changed {name}/{dpr}")
            diagnostic.unlink()
            stages=[line for line in stderr.splitlines() if line.startswith("stage ")]
            require(stages and any("stage display:" in line for line in stages),
                    f"missing actual stage timing {name}/{dpr}")
            scroll=re.search(r"compositor scroll16 median_us=(\d+) p95_us=(\d+) max_us=(\d+)",stderr)
            fallback="compositor fallback" in stderr
            require(scroll is not None or fallback, f"missing retained compositor diagnostic {name}/{dpr}")
            emit("UX_DIAGNOSTIC",fixture=name,dpr=dpr,stage_lines=stages,
                 retained_compositor_scroll_us=list(map(int,scroll.groups())) if scroll else None,
                 retained_fallback=fallback)
            emit("UX_COLD_SUMMARY",fixture=name,dpr=dpr,ready_ms=dist(elapsed),
                 process_ns=dist(proc),rss_kib=dist(rss),decoded_pixels=reference[1],
                 raw_health_geometry_exact=True,serialized_dom_sha256=reference[2],
                 process_includes_dom_dump=reference[2] is not None,
                 health_counts={k:v for k,v in reference[0].items() if k!="geometry"},
                 geometry_count=len(reference[0]["geometry"]))



def script_control_suite(binary, urls, folder):
    # Two exact repeated renderings at each DPR for each minimal source.
    for name in ("probe_inline","probe_external"):
        for dpr in (1,2):
            reference=None
            for sample in range(2):
                path=folder/f"{name}-dpr{dpr}-{sample}.png"
                health,pixels,dom_digest,*_=headless(binary,urls[name],path,dpr)
                current=(health,pixels,dom_digest)
                require(reference is None or reference==current,
                        f"minimal script semantic control changed: {name}/{dpr}")
                reference=current
            emit("UX_SCRIPT_CONTROL_PASS",fixture=name,dpr=dpr,repeats=2,
                 script_queued=reference[0]["scripts_queued"],
                 historical_executed_counter=reference[0]["scripts_executed"],
                 raw_pixels=reference[1],serialized_dom_sha256=reference[2])
    emit("UX_INLINE_COUNTER_LIMITATION",actual="headless scripts_executed counts external origins only",
         original_mixed_failure_preserved=True,semantic_inline_execution_proven=True)

def warm_suite(binary, page_paths, folder):
    for name,page in page_paths.items():
        fixture="generated" if name=="generated_feed" else str(page)
        args=[str(binary),"--fixture",fixture,"--iterations","5","--warmup","2","--scroll-steps","32"]
        with tempfile.TemporaryDirectory(prefix="warm-profile-",dir=folder) as home:
            result=subprocess.run(args,env=env_for(home),capture_output=True,check=True,timeout=180)
        report=json.loads(result.stdout)
        require(report["iterations"]==5 and report["scroll_steps"]==32
                and len(report["results"])==1, "unexpected real render-perf result")
        if name=="generated_feed":
            require(report["results"][0]["source_bytes"]==182860,"stock generated fixture byte count")
        (folder/f"{name}-warm.json").write_text(json.dumps(report,separators=(",", ":")))
        (folder/f"{name}-warm.stderr").write_bytes(result.stderr)
        emit("UX_WARM_STATIC_DOCUMENT",fixture=name, scope="Document.render static local fixture; excludes browser script/network/native presentation",report=report)


def optional_perf(binary, folder):
    perf=shutil.which("perf")
    if not perf:
        emit("UX_PERF_ATTRIBUTION",status="unavailable",reason="perf utility not installed")
        return
    output=folder/"generated-feed.perf.data"
    # Never use sudo, setcap, sysctl, or alter runner security configuration.
    try:
        with tempfile.TemporaryDirectory(prefix="perf-profile-",dir=folder) as home:
            result=subprocess.run([perf,"record","-q","-F","199","-g","-o",str(output),"--",
                                   str(binary),"--fixture","generated","--iterations","7",
                                   "--warmup","1","--scroll-steps","1"],
                                  env=env_for(home),capture_output=True,timeout=180)
    except (OSError,subprocess.TimeoutExpired) as error:
        emit("UX_PERF_ATTRIBUTION",status="unavailable",reason=str(error))
        return
    (folder/"perf-record.stderr").write_bytes(result.stderr)
    if result.returncode:
        emit("UX_PERF_ATTRIBUTION",status="unavailable",returncode=result.returncode,
             reason=result.stderr.decode(errors="replace")[-1500:])
        return
    try:
        report=subprocess.run([perf,"report","--stdio","--no-children","--percent-limit","0.5",
                               "-i",str(output)],capture_output=True,timeout=60)
    except (OSError,subprocess.TimeoutExpired) as error:
        emit("UX_PERF_ATTRIBUTION",status="unavailable",reason=str(error))
        return
    (folder/"perf-report.txt").write_bytes(report.stdout+report.stderr)
    lines=[line for line in report.stdout.decode(errors="replace").splitlines()
           if "fixed_is_viewport" in line or "establishes_fixed_containing_block" in line]
    emit("UX_PERF_ATTRIBUTION",status="sampled" if report.returncode==0 else "unavailable",
         named_samples=lines,scope="non-root optional exact binary sampling; no named sample is not proof of zero cost")


def main():
    parser=argparse.ArgumentParser()
    for key in ("headless","perf","native","out"):
        parser.add_argument("--"+key,type=Path,required=True)
    parser.add_argument("--native-diagnostics-only",action="store_true")
    args=parser.parse_args()
    for p in (args.headless,args.perf,args.native,args.out):
        require(p.is_absolute() and p.exists(), f"missing absolute input {p}")
    output=args.out
    page_bodies=pages(output)
    require({name:digest(body) for name,body in page_bodies.items()}==EXPECTED_PAGES,"fixture hashes")
    require(all(b"http://" not in v and b"https://" not in v for v in page_bodies.values()),"fixture locality")
    assets={f"/thumb-{i}.png":png_thumb(i) for i in range(8)}
    require([digest(assets[f"/thumb-{i}.png"]) for i in range(8)]==EXPECTED_IMAGES,"asset hashes")
    page_paths={}
    payloads={}
    for name,body in page_bodies.items():
        target=output/f"{name}.html"
        target.write_bytes(body)
        page_paths[name]=target
        payloads[f"/{name}.html"]=("text/html; charset=utf-8",body)
    controls, external_script=script_controls()
    require({name:digest(body) for name,body in controls.items()}==EXPECTED_SCRIPT_CONTROLS,
            "minimal script fixture hashes")
    require(digest(external_script)==EXPECTED_EXTERNAL_SCRIPT,"external script hash")
    payloads.update({f"/{k}.html":("text/html; charset=utf-8",v) for k,v in controls.items()})
    payloads["/probe-external.js"]=("application/javascript; charset=utf-8",external_script)
    payloads.update({k:("image/png",v) for k,v in assets.items()})
    for name,body in controls.items():
        (output/f"{name}.html").write_bytes(body)
    (output/"probe-external.js").write_bytes(external_script)
    counts={}
    lock=threading.Lock()

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            with lock:
                counts[self.path]=counts.get(self.path,0)+1
            if self.path=="/favicon.ico":
                self.send_response(204)
                self.end_headers()
                return
            entry=payloads.get(self.path)
            if entry is None:
                self.send_error(404)
                return
            kind,body=entry
            self.send_response(200)
            self.send_header("Content-Type",kind)
            self.send_header("Content-Length",str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        def log_message(self,*args):
            pass

    server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
    thread=threading.Thread(target=server.serve_forever,daemon=True)
    thread.start()
    urls={name:f"http://127.0.0.1:{server.server_port}/{name}.html" for name in page_bodies}
    try:
        emit("UX_PROVENANCE",fixtures=EXPECTED_PAGES,assets=EXPECTED_IMAGES,
             binary_sha256={name:hashlib.file_digest(path.open("rb"),"sha256").hexdigest()
                            for name,path in (("headless",args.headless),("perf",args.perf),("native",args.native))})
        from native import run_native
        if args.native_diagnostics_only:
            emit("UX_NATIVE_DIAGNOSTIC_SCOPE",scope="focused same-state restoration diagnostic; no repeated headless timing")
            run_native(args.native,urls,output)
            emit("UX_NATIVE_DIAGNOSTIC_COMPLETE",native_pages=2,raw_native_exact=True)
        else:
            control_urls={name:f"http://127.0.0.1:{server.server_port}/{name}.html" for name in controls}
            script_control_suite(args.headless,control_urls,output)
            cold_suite(args.headless,urls,output)
            warm_suite(args.perf,page_paths,output)
            optional_perf(args.perf,output)
            run_native(args.native,urls,output)
            emit("UX_COMPLETE",cold_pages=4,dprs=[1,2],cold_repeats=COLD_REPEATS,
                 native_pages=2,raw_headless_and_native_exact=True)
    finally:
        server.shutdown()
        server.server_close()
        thread.join()
        (output/"loopback-requests.json").write_text(json.dumps(counts,sort_keys=True))
        emit("UX_LOOPBACK_REQUESTS",counts=counts)

if __name__=="__main__":
    main()
