"""Exact historical/latest native click profiling, neutral loopback fixtures only."""
from __future__ import annotations
import argparse
import hashlib
import http.server
import json
import os
import subprocess
import tempfile
from PIL import Image
from html.parser import HTMLParser
from pathlib import Path
import threading
from fixtures import pages,png_thumb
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
    for key in ("baseline","trace","baseline-headless","trace-headless","out"):p.add_argument("--"+key,type=Path,required=True)
    args=p.parse_args()
    for v in (args.baseline,args.trace,args.baseline_headless,args.trace_headless,args.out):require(v.is_absolute() and v.exists(),f"missing input {v}")
    out=args.out
    bins={"baseline":args.baseline,"trace":args.trace}
    headlesses={"baseline":args.baseline_headless,"trace":args.trace_headless}
    hashes={arm:hashlib.file_digest(binary.open("rb"),"sha256").hexdigest() for arm,binary in bins.items()}
    require(hashes["baseline"]=="144d1ccba204c34492e676c1febbeddfb9d27794b3ee247a6aac0303be7fd78a" and len(set(hashes.values()))==2,"unexpected historical or duplicate native build")
    reference=Path(__file__).with_name("asset_reference.json")
    require(sha(reference.read_bytes())=="994e1506682d81e1a2d7d225ffd652a32f7311bf2994df21ad77d138fc25ab1a","asset reference hash")
    bodies=pages(out)
    require({n:sha(v) for n,v in bodies.items()}==EXPECTED_PAGES,"fixture hashes")
    require(all(b"http://" not in v and b"https://" not in v for v in bodies.values()),"fixture locality")
    assets={f"/thumb-{i}.png":png_thumb(i) for i in range(8)}
    require([sha(v) for v in assets.values()]==EXPECTED_IMAGES,"asset hashes")
    payloads={f"/{name}.html":("text/html; charset=utf-8",body) for name,body in bodies.items()}
    payloads.update({k:("image/png",v) for k,v in assets.items()})
    for n,v in bodies.items():(out/(n+".html")).write_bytes(v)
    counts={};lock=threading.Lock()
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            with lock:counts[self.path]=counts.get(self.path,0)+1
            if self.path=="/favicon.ico":self.send_response(204);self.end_headers();return
            if self.path not in payloads:self.send_error(404);return
            kind,body=payloads[self.path];self.send_response(200)
            self.send_header("Content-Type",kind);self.send_header("Content-Length",str(len(body)))
            self.end_headers();self.wfile.write(body)
        def log_message(self,*args):pass
    server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler);thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
    urls={n:f"http://127.0.0.1:{server.server_port}/{n}.html" for n in bodies}
    canonical={};all_results={}
    try:
        emit("UX_GENERATION_PROVENANCE",binary_sha256=hashes,fixtures=EXPECTED_PAGES,assets=EXPECTED_IMAGES,visible_reference_sha256=sha(reference.read_bytes()))
        for name in ("mixed_news","mixed_dashboard"):
            for dpr in (1,2):
                expected=None
                for arm,binary in headlesses.items():
                    result=headless_control(binary,urls[name],out,name,dpr,arm)
                    if expected is None:expected=result
                    else:require(expected==result,f"exact headless health/geometry/DOM/pixels mismatch {name}/{dpr}")
                emit("UX_GENERATION_HEADLESS_EXACT",fixture=name,dpr=dpr,raw=expected[1],dom_sha256=expected[2],geometry_count=len(expected[0]["geometry"]))
        for arm,diagnostic,count in (("baseline",False,NATIVE_STARTS),("trace",True,DIAGNOSTIC_STARTS)):
            mode="trace" if diagnostic else "headline"
            for name in ("mixed_news","mixed_dashboard"):
                runs=[]
                for i in range(count):
                    folder=out/mode/arm;folder.mkdir(parents=True,exist_ok=True)
                    emit("UX_CLICK_ARM",arm=arm,mode=mode,fixture=name,sample=i,sha=hashes[arm])
                    result=native_pass(bins[arm],urls[name],folder,name,i,diagnostic)
                    identity=(result["initial"],result["first_expanded"],result["expanded_body"],result["final"],result["indices"])
                    if name not in canonical:canonical[name]=identity
                    require(identity==canonical[name],f"native exact baseline/trace/start mismatch {arm} {name} {i}")
                    require(len(result["clicks"])==CLICKS and len(result["scrolls"])==WHEEL_STEPS,"input outcome sample count")
                    if diagnostic:require(len(result["stages"])==CLICKS,"profile stage count")
                    else:require(not result["stages"],"headline unexpectedly instrumented")
                    runs.append(result)
                summary={"arm":arm,"mode":mode,"fixture":name,"starts":len(runs),
                    "js_marker":distribution([x["first"] for x in runs]),
                    "all_visible_assets":distribution([x["assets"]["all_visible_assets_ns"] for x in runs]),
                    "click":distribution([v for x in runs for v in x["clicks"]]),
                    "wheel":distribution([v for x in runs for v in x["scrolls"]]),"exact":True}
                if diagnostic:
                    batches=[b for x in runs for b in x["stages"]]
                    summary["full_frames_per_click"]=[len(b) for b in batches]
                all_results[f"{arm}/{mode}/{name}"]=summary
                emit("UX_GENERATION_SUMMARY",**summary)
        require(len(all_results)==4,"summary count")
        (out/"summaries.json").write_text(json.dumps(all_results,indent=2))
        emit("UX_GENERATION_COMPLETE",headlines=2,traces=2,raw_correctness_exact=True)
    finally:
        server.shutdown();server.server_close();thread.join()
        (out/"loopback-requests.json").write_text(json.dumps(counts,sort_keys=True))
        emit("UX_LOOPBACK_REQUESTS",counts=counts)
if __name__=="__main__":main()
