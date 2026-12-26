"""Exact historical/latest native click profiling, neutral loopback fixtures only."""
from __future__ import annotations
import argparse
import hashlib
import http.server
import json
import os
import subprocess
import tempfile
import time
from PIL import Image
from html.parser import HTMLParser
from pathlib import Path
import threading
from fixtures import pages,png_thumb
from controls import controls,EXTERNAL_CSS
from observations import control_pass,OBSERVER
from native import native_pass,emit,require,distribution,NATIVE_STARTS,DIAGNOSTIC_STARTS,CLICKS,WHEEL_STEPS

EXPECTED_PAGES={
"generated_feed":"66bc8a7ab3e5ff5f98fae073616944679018560d80aa17f3c96559a3509df0a4",
"longform":"22bd5f415f936586dd88e7074da84704bbb9c505a3d25958ae245b95c900d120",
"mixed_news":"c0b00ed52a9f4547c4d680e85010c16f5c09af0625179d819e0851d95e00a2a1",
"mixed_dashboard":"58ff2fcc163b34737fb4a509723d1ae038f52de4097109753c2b51e4dbb6da98"}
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

EXPECTED_POSITIVE={
  "held_positive": "dab424621858b3359adb085108c958ca322e614d47bc361e92c182c9ae59d3a3",
  "scoped_positive": "0afeab9ff04cc893643498ae4546ffa793297551488b666b6636cbf9e26bd1a8",
  "dynamic_insert_remove": "0831bb937001a3aadc9badb0bb2012474d553c041030a58f75dab8bb2b244a35",
  "dynamic_external": "7ce7451ce081215a4137d92851f25290ae203f346614f746642390c889d84c56",
  "shadow_uncertain": "e4b13e5c663e3ddb0dd6ef82a8648d37373fa815a33afc8bc5752b7d46b92a8a",
  "hover_focus": "0b9ee4926e31a5dc53c303baef48caf6019207a4917ad14be9ab555b1e3b101d",
  "cancel": "6a5707c7437f1f3182065b5ceccdd2bf1675026b9986a9948eaa06c995d380ef",
  "drag": "6ce0852169f442bce6909569e85f2ccdbfb2baca572b14fe1eba074aa5314883"
}
EXPECTED_EXTERNAL='c702c2fb0af9b58823ca2f83dbdd2e276e2258c12cab8f0bd85a5cc2ca1487d7'

def sha(b):return hashlib.sha256(b).hexdigest()



class Markers(HTMLParser):
    def __init__(self):
        super().__init__();self.attrs={}
    def handle_starttag(self,tag,attrs):
        d=dict(attrs)
        if d.get("id") in ("action","status","cards"):
            require(d["id"] not in self.attrs,"duplicate marker")
            self.attrs[d["id"]]=d


def headless_control(binary,url,out,name,dpr,arm):
    p=out/f"{name}-{dpr}-{arm}-headless.png"
    dom=p.with_suffix(".dom.html")
    with tempfile.TemporaryDirectory(prefix="headless-",dir=out) as home:
        env=dict(os.environ)
        for key in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy",
                    "RENDER_STAGE_TIMING","RENDER_CLICK_GENERATION_TRACE","RENDER_DEBUG_FRAME","RENDER_RASTER_PROFILE"):
            env.pop(key,None)
        env.update(HOME=home,XDG_CONFIG_HOME=home,XDG_CACHE_HOME=home,RENDER_PROFILE_DIR=home,NO_PROXY="127.0.0.1,localhost")
        r=subprocess.run([str(binary),"--url",url,"--out",str(p),"--width","1180","--height","684",
                          "--dpr",str(dpr),"--wait-ms","30000","--print-health","--dump-dom",str(dom)],
                         env=env,capture_output=True,timeout=120,check=False)
    p.with_suffix(".stderr").write_bytes(r.stderr)
    require(r.returncode==0,"headless control failed")
    health=json.loads(r.stdout)
    p.with_suffix(".json").write_text(json.dumps(health,separators=(",",":")))
    require(health["ready_state"]=="complete" and not health["timed_out"] and
            health["scripts_queued"]==1 and health["scripts_executed"]==0 and
            health["scripts_failed"]==health["scripts_threw"]==health["images_failed"]==health["css_errors"]==0 and
            health["images_loaded"]==(160 if name=="mixed_news" else 180),"headless health")
    marker=Markers();marker.feed(dom.read_text());marker.close()
    require(marker.attrs["action"]["data-state"]=="collapsed" and marker.attrs["cards"]["class"]=="cards" and
            marker.attrs["action"]["style"]=="background:#1279d3" and marker.attrs["status"]["style"]=="background:#1279d3","serialized JS marker")
    with Image.open(p) as image:
        require(image.mode=="RGBA" and image.size==(1180*dpr,684*dpr),"headless surface")
        require(image.getpixel((56*dpr,40*dpr))==(18,121,211,255) and image.getpixel((108*dpr,40*dpr))==(18,121,211,255),"headless JS pixels")
        raw=sha(image.tobytes())
    stable=dict(health);stable.pop("elapsed_ms")
    return stable,[1180*dpr,684*dpr,raw],sha(dom.read_bytes())


def main():
    p=argparse.ArgumentParser()
    for key in ("baseline","candidate","trace","baseline-headless","candidate-headless","trace-headless","out"):p.add_argument("--"+key,type=Path,required=True)
    args=p.parse_args()
    for v in (args.baseline,args.candidate,args.trace,args.baseline_headless,args.candidate_headless,args.trace_headless,args.out):require(v.is_absolute() and v.exists(),f"missing input {v}")
    out=args.out
    bins={"baseline":args.baseline,"candidate":args.candidate,"trace":args.trace}
    headlesses={"baseline":args.baseline_headless,"candidate":args.candidate_headless,"trace":args.trace_headless}
    hashes={arm:hashlib.file_digest(binary.open("rb"),"sha256").hexdigest() for arm,binary in bins.items()}
    require(len(set(hashes.values()))==3,"duplicate native build")
    # Current exact source branches may have different release byte digests
    # from the historical 7d proof. Verify fresh per-worktree artifacts and
    # their pinned source identities, not an unrelated historical binary hash.
    expected_sources={
        "baseline":("39fa8fe491eba340fc192f0222035317c744b80c","b080ca339698cb5359f2f05f840d5840c0e844de"),
        "candidate":("8892e2617c27b2c48308169c6d5a54f310a86f65","02d549d6bd6e684c062adff67adbdcc8e4350bc4"),
        "trace":("e19babd353e942d633b0cf84fa14a150cee22b47","fe0bb5fcf64e845f57e630800a1c91b73c9748ed")}
    headless_hashes={arm:hashlib.file_digest(binary.open("rb"),"sha256").hexdigest() for arm,binary in headlesses.items()}
    build_targets=set();build_sources=set()
    for arm in bins:
        artifact=json.loads((out/f"{arm}-binary.json").read_text())
        require(artifact["arm"]==arm and (artifact["commit_sha"],artifact["tree_sha"])==expected_sources[arm],"build source identity")
        target=Path(artifact["target"]).resolve();source=Path(artifact["source"]).resolve()
        require(target not in build_targets and source not in build_sources,"shared source/target")
        build_targets.add(target);build_sources.add(source)
        for binary_name,actual,digest in (("render-browser",bins[arm],hashes[arm]),("render-headless",headlesses[arm],headless_hashes[arm])):
            metadata=artifact["binaries"][binary_name]
            require(Path(metadata["path"]).resolve()==actual.resolve() and actual.resolve().is_relative_to(target) and metadata["sha256"]==digest,"actual binary provenance mismatch")
    emit("UX_CURRENT_BUILD_PROVENANCE",source_identities=expected_sources,native_sha256=hashes,headless_sha256=headless_hashes,prior_b2_native_sha256="de37df5d2d2dcfcebe654b20a1aa62ad79465e9fb416044baa281c0b5beed927",scope="current fresh artifacts; prior b2 SHA context only")
    reference=Path(__file__).with_name("asset_reference.json")
    require(sha(reference.read_bytes())=="994e1506682d81e1a2d7d225ffd652a32f7311bf2994df21ad77d138fc25ab1a","asset reference hash")
    bodies=pages(out)
    require({n:sha(v) for n,v in bodies.items()}==EXPECTED_PAGES,"fixture hashes")
    require(all(b"http://" not in v and b"https://" not in v for v in bodies.values()),"fixture locality")
    assets={f"/thumb-{i}.png":png_thumb(i) for i in range(8)}
    require([sha(v) for v in assets.values()]==EXPECTED_IMAGES,"asset hashes")
    payloads={f"/{name}.html":("text/html; charset=utf-8",body) for name,body in bodies.items()}
    payloads.update({k:("image/png",v) for k,v in assets.items()})
    positive=controls()
    require({n:sha(v) for n,v in positive.items()}==EXPECTED_POSITIVE and sha(EXTERNAL_CSS)==EXPECTED_EXTERNAL,"positive fixture exact hashes")
    require(all(b"http://" not in v and b"https://" not in v for v in positive.values()),"positive locality")
    payloads.update({f"/{n}.html":("text/html; charset=utf-8",v+OBSERVER) for n,v in positive.items()})
    payloads["/active-control.css"]=("text/css",EXTERNAL_CSS)
    for n,v in positive.items():
        (out/(n+"-original.html")).write_bytes(v)
        (out/(n+".html")).write_bytes(v+OBSERVER)
    (out/"active-control.css").write_bytes(EXTERNAL_CSS)
    for n,v in bodies.items():(out/(n+".html")).write_bytes(v)
    counts={};lock=threading.Lock()
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            with lock:counts[self.path]=counts.get(self.path,0)+1
            if self.path=="/favicon.ico":self.send_response(204);self.end_headers();return
            if self.path not in payloads:self.send_error(404);return
            kind,body=payloads[self.path]
            if self.path=="/active-control.css":time.sleep(.12) # labeled delayed local stylesheet correctness fixture only
            self.send_response(200)
            self.send_header("Content-Type",kind);self.send_header("Content-Length",str(len(body)))
            self.end_headers();self.wfile.write(body)
        def log_message(self,*args):pass
    server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler);thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
    urls={n:f"http://127.0.0.1:{server.server_port}/{n}.html" for n in (*bodies,*positive)}
    canonical={};all_results={}
    try:
        emit("UX_GENERATION_PROVENANCE",binary_sha256=hashes,fixtures=EXPECTED_PAGES,assets=EXPECTED_IMAGES,visible_reference_sha256=sha(reference.read_bytes()),positive=EXPECTED_POSITIVE,external_css=EXPECTED_EXTERNAL,observer_sha256=sha(OBSERVER),observed_positive={n:sha(v+OBSERVER) for n,v in positive.items()})
        for name in ("mixed_news","mixed_dashboard"):
            for dpr in (1,2):
                expected=None
                for arm,binary in headlesses.items():
                    result=headless_control(binary,urls[name],out,name,dpr,arm)
                    if expected is None:expected=result
                    else:require(expected==result,f"exact headless health/geometry/DOM/pixels mismatch {name}/{dpr}")
                emit("UX_GENERATION_HEADLESS_EXACT",fixture=name,dpr=dpr,raw=expected[1],dom_sha256=expected[2],geometry_count=len(expected[0]["geometry"]))
        def record(arm,mode,name,i):
            diagnostic=mode=="trace"
            folder=out/mode/arm;folder.mkdir(parents=True,exist_ok=True)
            emit("UX_CLICK_ARM",arm=arm,mode=mode,fixture=name,sample=i,sha=hashes[arm])
            result=native_pass(bins[arm],urls[name],folder,name,i,diagnostic)
            identity=(result["initial"],result["first_expanded"],result["expanded_body"],result["final"],result["indices"])
            if name not in canonical:canonical[name]=identity
            require(identity==canonical[name],f"native exact baseline/candidate/trace/start mismatch {arm} {name} {i}")
            require(len(result["clicks"])==CLICKS and len(result["scrolls"])==WHEEL_STEPS,"input outcome sample count")
            if diagnostic:require(len(result["stages"])==CLICKS,"profile stage count")
            else:require(not result["stages"],"headline unexpectedly instrumented")
            return result
        def summarize(arm,mode,name,runs):
            summary={"arm":arm,"mode":mode,"fixture":name,"starts":len(runs),
                "js_marker":distribution([x["first"] for x in runs]),
                "first_observed_asset_after_js_marker":distribution([x["assets"]["first_observed_after_js_marker_ns"] for x in runs]),
                "all_visible_assets":distribution([x["assets"]["all_visible_assets_ns"] for x in runs]),
                "click":distribution([v for x in runs for v in x["clicks"]]),
                "wheel":distribution([v for x in runs for v in x["scrolls"]]),"exact":True}
            if mode=="trace":summary["full_frames_per_click"]=[len(b) for x in runs for b in x["stages"]]
            all_results[f"{arm}/{mode}/{name}"]=summary
            emit("UX_ACTIVE_DEPENDENCY_SUMMARY",**summary)
        # Uninstrumented paired headline: alternate exact original/candidate order
        # before any trace-enabled browser or synthetic positive hold test.
        for name in ("mixed_news","mixed_dashboard"):
            runs={arm:[] for arm in ("baseline","candidate")}
            for i in range(NATIVE_STARTS):
                for arm in (("baseline","candidate") if i%2==0 else ("candidate","baseline")):
                    runs[arm].append(record(arm,"headline",name,i))
            for arm,values in runs.items():summarize(arm,"headline",name,values)
        # Positive actual held/cancel/drag tests; strict full raw comparisons,
        # never measured as click latency, and no fixture-specific product code.
        for name in positive:
            before=control_pass(bins["baseline"],urls[name],out/"controls"/"baseline",name)
            after=control_pass(bins["candidate"],urls[name],out/"controls"/"candidate",name)
            require(before==after,f"held/dynamic/cancel/drag exact raw mismatch {name}")
            emit("UX_ACTIVE_CONTROL_EXACT",fixture=name,exact=True)
            if name=="shadow_uncertain":
                shadow=control_pass(bins["trace"],urls[name],out/"controls"/"trace",name,trace=True)
                require(shadow==before,"shadow trace changed raw or semantic control state")
        require(counts.get("/active-control.css",0)==2,"actual delayed stylesheet did not load exactly per arm")
        # Temporary trace-only candidate, no headline timing inference.
        for name in ("mixed_news","mixed_dashboard"):
            runs=[record("trace","trace",name,i) for i in range(DIAGNOSTIC_STARTS)]
            summarize("trace","trace",name,runs)
        require(len(all_results)==6,"summary count")
        (out/"summaries.json").write_text(json.dumps(all_results,indent=2))
        checks=[]
        for name in ("mixed_news","mixed_dashboard"):
            old=all_results[f"baseline/headline/{name}"]
            new=all_results[f"candidate/headline/{name}"]
            for statistic in ("median_ms","p95_ms"):
                a=old["click"][statistic];b=new["click"][statistic]
                checks.append((f"{name}-click-{statistic}",a,b,b<=a*.80))
            a=old["wheel"]["p95_ms"];b=new["wheel"]["p95_ms"]
            checks.append((f"{name}-wheel-p95",a,b,b<=max(a*1.10,a+2.0)))
            a=old["all_visible_assets"]["median_ms"];b=new["all_visible_assets"]["median_ms"]
            checks.append((f"{name}-all-visible-assets-median",a,b,b<=max(a*1.10,a+50.0)))
        for name,a,b,passed in checks:emit("UX_ACTIVE_PERF_GATE",metric=name,baseline_ms=a,candidate_ms=b,passed=passed)
        require(all(x[3] for x in checks),"native performance threshold failed")
        emit("UX_ACTIVE_DEPENDENCY_COMPLETE",headlines=4,traces=2,raw_correctness_exact=True,controls=len(positive),performance_gates=len(checks),explicit_baseline_gaps=["stale-computed-style-at-click","matches-active-false","shadow-host-active-not-painted"],shadow_conservative_fallback=True)
    finally:
        server.shutdown();server.server_close();thread.join()
        (out/"loopback-requests.json").write_text(json.dumps(counts,sort_keys=True))
        emit("UX_LOOPBACK_REQUESTS",counts=counts)
if __name__=="__main__":main()
