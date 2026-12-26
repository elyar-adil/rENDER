"""Measure exact pinned static official Flexbox and CSS Sizing rel=match pairs in production headless.
Generic public test tree only. The origin and its restricted tunnel bind IPv4
loopback and the tunnel can connect only the origin's preassigned socket.
"""
import argparse
from collections import Counter
from html.parser import HTMLParser
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote, urlsplit
import json
import mimetypes
import os
import re
import select
import socket
import subprocess
import threading

from PIL import Image, ImageChops

VIEWPORT=(800,600)
PIN="c7fdee80f3f17b4e9813964916afdfd57ace863f"

class Resources(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.images=0
        self.unverified=[]
        self.script=False
        self.fuzzy=False
    def handle_starttag(self,tag,attrs):
        a=dict(attrs)
        if tag=="script":
            self.script=True
        if tag=="meta" and (a.get("name") or "").lower()=="fuzzy":
            self.fuzzy=True
        if tag=="img" and a.get("src"):
            self.images+=1
        if tag in ("embed","object","iframe") or (tag=="image" and (a.get("href") or a.get("xlink:href"))):
            # The public headless metrics do not prove these individual
            # resource paths painted. Keep their measured pixels, but never
            # count a blank or unverified match as a passing reftest.
            self.unverified.append(tag)

def start_origin(root,events):
    class Origin(BaseHTTPRequestHandler):
        protocol_version="HTTP/1.0"
        def complete(self,status,body=b"",ctype="text/plain"):
            self.send_response(status)
            self.send_header("Content-Type",ctype)
            self.send_header("Content-Length",str(len(body)))
            self.send_header("Connection","close")
            self.send_header("Content-Security-Policy","default-src 'none'; script-src 'none'; connect-src 'none'; media-src 'none'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; object-src 'self' data:; frame-src 'self' data:; base-uri 'none'; form-action 'none'")
            self.end_headers()
            self.close_connection=True
            if body:self.wfile.write(body)
        def do_GET(self):
            u=urlsplit(self.path)
            authority=f"127.0.0.1:{self.server.server_port}"
            target=(root/unquote(u.path.lstrip("/"))).resolve()
            if self.headers.get("Host")!=authority or u.scheme or u.netloc or u.query or u.fragment or not target.is_relative_to(root):
                events.append(("origin_denied",None))
                return self.complete(403)
            if not target.is_file() or target.stat().st_size>16*1024*1024:
                events.append(("origin_missing",target.relative_to(root).as_posix()))
                return self.complete(404)
            events.append(("served",target.relative_to(root).as_posix()))
            mime={".svg":"image/svg+xml",".xht":"application/xhtml+xml",".xhtml":"application/xhtml+xml",".html":"text/html",".css":"text/css"}.get(target.suffix,mimetypes.guess_type(target.name)[0] or "application/octet-stream")
            return self.complete(200,target.read_bytes(),mime)
        def log_message(self,*_):pass
    server=ThreadingHTTPServer(("127.0.0.1",0),Origin)
    server.daemon_threads=True
    threading.Thread(target=server.serve_forever,daemon=True).start()
    return server

def start_proxy(port,events):
    endpoint=("127.0.0.1",port)
    authority=f"{endpoint[0]}:{endpoint[1]}"
    class Proxy(BaseHTTPRequestHandler):
        protocol_version="HTTP/1.0"
        def deny(self):
            events.append(("proxy_denied",None))
            self.send_response(403)
            self.send_header("Content-Length","0")
            self.send_header("Connection","close")
            self.end_headers()
            self.close_connection=True
        def do_CONNECT(self):
            if self.path!=authority or self.headers.get("Host")!=authority:
                return self.deny()
            with socket.socket(socket.AF_INET,socket.SOCK_STREAM) as backend:
                backend.settimeout(10)
                try: backend.connect(endpoint)
                except OSError:
                    events.append(("proxy_error",None))
                    return self.deny()
                events.append(("proxy_allowed",None))
                self.send_response(200,"Connection Established")
                self.end_headers()
                self.close_connection=True
                self.connection.settimeout(10)
                total=0
                while total<32*1024*1024:
                    try:
                        ready,_,_=select.select([self.connection,backend],[],[],10)
                        if not ready:return
                        for incoming in ready:
                            data=incoming.recv(65536)
                            if not data:return
                            total+=len(data)
                            if total>32*1024*1024:
                                events.append(("proxy_limit",None))
                                return
                            outgoing=backend if incoming is self.connection else self.connection
                            outgoing.sendall(data)
                    except OSError:return
        do_GET=deny
        do_HEAD=deny
        do_POST=deny
        do_OPTIONS=deny
        do_PUT=deny
        do_DELETE=deny
        do_PATCH=deny
        def log_message(self,*_):pass
    server=ThreadingHTTPServer(("127.0.0.1",0),Proxy)
    server.daemon_threads=True
    threading.Thread(target=server.serve_forever,daemon=True).start()
    return server

def render(binary,root,origin,proxy,path,out,events):
    file=(root/path).resolve(strict=True)
    assert file.is_relative_to(root)
    tags=Resources()
    tags.feed(file.read_text())
    assert not tags.script and not tags.fuzzy, "not a static exact-match WPT: "+path
    assert not re.search(r"reftest-wait",file.read_text()), path
    mark=len(events)
    url=f"http://127.0.0.1:{origin.server_port}/{path}"
    command=[str(binary),"--url",url,"--proxy",f"http://127.0.0.1:{proxy.server_port}","--out",str(out.with_suffix(".png")),"--width",str(VIEWPORT[0]),"--height",str(VIEWPORT[1]),"--dpr","1","--wait-ms","8000","--print-health"]
    env=dict(os.environ)
    for key in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","NO_PROXY","http_proxy","https_proxy","all_proxy","no_proxy","RENDER_RASTER_PROFILE"):
        env.pop(key,None)
    env["RENDER_STAGE_TIMING"]="1"
    process=subprocess.run(command,env=env,capture_output=True,text=True,timeout=20)
    out.with_suffix(".log").write_text(process.stdout+process.stderr)
    events_for_case=events[mark:]
    assert ("served",path) in events_for_case
    assert any(kind=="proxy_allowed" for kind,_ in events_for_case)
    bad=[(kind,detail) for kind,detail in events_for_case if kind not in ("served","proxy_allowed")]
    assert not bad, (path,bad)
    assert not re.search(r"FAIL GET https?://",process.stderr), path
    # Keep official XHTML MIME intact. Headless currently reports its
    # explicit unsupported-document-type error; do not alias it to HTML.
    if (process.returncode==2 and file.suffix.lower() in (".xht",".xhtml")
        and 'response content type "application/xhtml+xml" is not renderable as a document' in process.stderr):
        return None,{"path":path,"nonblank":False,"health":None,"resources":Counter(kind for kind,_ in events_for_case),"unsupported":["xhtml_document"]}
    assert process.returncode==0, (path,process.returncode)
    health=json.loads(next(x for x in reversed(process.stdout.splitlines()) if x.startswith("{")))
    assert health["ready_state"]=="complete" and not health["timed_out"]
    assert health["scripts_queued"]==health["scripts_executed"]==0
    image=Image.open(out.with_suffix(".png")).convert("RGBA")
    assert image.size==VIEWPORT
    nonblank=any(a!=b for a,b in image.convert("RGB").getextrema())
    reasons=[]
    if not health["boxes"] or not health["display_items"]:
        reasons.append("unverified_layout")
    if health["images_failed"] or health["font_failures"]:
        reasons.append("resource_failure")
    if health["images_loaded"]<tags.images:
        reasons.append("unverified_html_image")
    if tags.unverified:
        reasons.extend("unverified_element:"+tag for tag in tags.unverified)
    served_counts=Counter(detail for kind,detail in events_for_case if kind=="served")
    return image,{"path":path,"nonblank":nonblank,"health":{k:health[k] for k in ["ready_state","boxes","display_items","images_loaded","images_failed","font_failures","scripts_executed"]},"resources":Counter(kind for kind,_ in events_for_case),"served_paths":sorted(served_counts),"served_counts":served_counts,"unsupported":sorted(set(reasons))}

def compare_images(a,b):
    diff=ImageChops.difference(a,b)
    channels=diff.split()
    mask=channels[0]
    for c in channels[1:]:mask=ImageChops.lighter(mask,c)
    return VIEWPORT[0]*VIEWPORT[1]-mask.histogram()[0]

def measure(binary,root,manifest,out,group):
    assert (root/".render-revision").read_text().strip()==PIN
    pairs=[tuple(line.split("\t")) for line in manifest.read_text().splitlines() if line]
    count={"flex":4,"sizing":11,"controls":1,"wrap":6,"svgstroke":5,"objectfit":18}[group]
    assert len(pairs)==len(set(pairs))==count
    out.mkdir(parents=True,exist_ok=False)
    events=[]
    origin=start_origin(root,events)
    proxy=start_proxy(origin.server_port,events)
    rows=[]
    try:
        for i,(test,reference) in enumerate(pairs):
            mark=len(events)
            a,ar=render(binary,root,origin,proxy,test,out/f"{i:02}-test",events)
            if group=="objectfit":assert ar["health"]["images_loaded"]>0 and any(k=="served" and p.endswith(".svg") for k,p in events[mark:]),test
            mark=len(events)
            b,br=render(binary,root,origin,proxy,reference,out/f"{i:02}-reference",events)
            if group=="objectfit":assert br["health"]["images_loaded"]>0 and any(k=="served" and p.endswith(".svg") for k,p in events[mark:]),reference
            differences=compare_images(a,b) if a is not None and b is not None else None
            reasons=ar["unsupported"]+br["unsupported"]
            if b is not None and not br["nonblank"]:
                reasons.append("reference_unpainted")
            if a is not None and differences==0 and not ar["nonblank"]:
                reasons.append("vacuous_blank_match")
            status="unsupported" if reasons else ("pass" if differences==0 else "fail")
            row={"test":test,"reference":reference,"status":status,"different_pixels":differences,"test_evidence":ar,"reference_evidence":br,"unsupported":sorted(set(reasons))}
            rows.append(row)
            (out/"result.json").write_text(json.dumps(rows,indent=2))
            print("ACTUAL_WPT",status,test,reference,"different",differences,"reason",row["unsupported"])
            if a is not None:a.close()
            if b is not None:b.close()
    finally:
        for server in (proxy,origin):
            server.shutdown();server.server_close()
        (out/"events.json").write_text(json.dumps(events,indent=2))
    assert len(rows)==count
    counts=Counter(row["status"] for row in rows)
    # The sizing-target group has measured existing failures/unsupported cases.
    # Nonvacuity is independently required in the control group, not fabricated
    # by reclassifying any target. Every control must paint and match exactly.
    if group=="controls":
        assert counts["pass"]==count, ("no nonvacuous measured control pass",dict(counts))
    print("ACTUAL_WPT_SUMMARY",group,dict(counts))

def compare_baseline(base,candidate,group):
    a=json.loads(base.read_text());b=json.loads(candidate.read_text())
    count={"flex":4,"sizing":11,"controls":1,"wrap":6,"svgstroke":5,"objectfit":18}[group]
    assert len(a)==len(b)==count
    if group=="controls":
        assert all(x["status"]=="pass" and x["different_pixels"]==0 for x in a+b)
    regressions=[]
    rank={"unsupported":0,"fail":1,"pass":2}
    for i,(x,y) in enumerate(zip(a,b)):
        assert (x["test"],x["reference"])==(y["test"],y["reference"])
        if group=="objectfit":
            assert {k:v for k,v in x.items() if k not in ("test_evidence","reference_evidence")}=={k:v for k,v in y.items() if k not in ("test_evidence","reference_evidence")},("external object-fit exact result changed",x,y)
            for field in ("test_evidence","reference_evidence"):
                u,v=x[field],y[field]
                # The same unique actual resources and health must match. A
                # duplicate successful fetch of the same SVG is timing-dependent;
                # retain its exact count separately rather than relabeling it.
                assert {k:z for k,z in u.items() if k not in ("resources","served_counts")}=={k:z for k,z in v.items() if k not in ("resources","served_counts")},(x["test"],field,"external health or unique actual resource path changed",u,v)
                for evidence in (u,v):
                    counts=evidence["served_counts"];resources=evidence["resources"]
                    assert sorted(counts)==evidence["served_paths"]
                    assert set(resources)=={"served","proxy_allowed"} and sum(counts.values())==resources["served"]==resources["proxy_allowed"]
                if u["served_counts"]!=v["served_counts"]:
                    print("OBJECTFIT_DUPLICATE_REQUEST_COUNTS",x["test"],field,u["served_counts"],v["served_counts"])
            for suffix in ("test","reference"):
                with Image.open(base.parent/f"{i:02}-{suffix}.png") as old_image,Image.open(candidate.parent/f"{i:02}-{suffix}.png") as new_image:
                    assert old_image.convert("RGBA").tobytes()==new_image.convert("RGBA").tobytes(),(x["test"],suffix,"external object-fit raw changed")
        if rank[y["status"]]<rank[x["status"]]:regressions.append((x["test"],x["status"],y["status"]))
        elif x["status"]==y["status"]=="fail" and y["different_pixels"]>x["different_pixels"]:regressions.append((x["test"],"fail-pixels",x["different_pixels"],y["different_pixels"]))
    print("ACTUAL_WPT_BASELINE",group,dict(Counter(x["status"] for x in a)),"candidate",dict(Counter(x["status"] for x in b)),"regressions",regressions)
    assert not regressions

SIZING=[
    "border-box-and-max-content-001.html",
    "border-box-and-max-content-002.html",
    "border-box-and-max-content-003.html",
    "block-size-with-min-or-max-content-1a.html",
    "block-size-with-min-or-max-content-1b.html",
    "block-fit-content-as-initial.html",
    "intrinsic-size-min-content-box-sizing.html",
    "abspos-stretch-indefinite-cb.html",
    "replaced-max-width-with-height-fit-content.html",
    "replaced-max-width-with-height-min-content.html",
    "replaced-max-width-with-height-max-content.html",
]
FLEX=[
    "css/css-flexbox/flex-container-max-content-001.html",
    "css/css-flexbox/flex-item-content-is-min-width-max-content.html",
    "css/css-flexbox/intrinsic-size/row-001.html",
    "css/css-flexbox/intrinsic-size/row-002.html",
]
# The row compatibility, use-case and wrap testharness siblings are not
# static exact reftests. They are not counted as passes or in this manifest.
class Matches(HTMLParser):
    def __init__(self):
        super().__init__();self.refs=[]
    def handle_starttag(self,tag,attrs):
        a=dict(attrs)
        if tag=="link" and a.get("rel")=="match":self.refs.append(a.get("href"))

WRAP=["css/css-flexbox/"+name for name in (
    "flexbox-flex-wrap-horiz-001.html", "flexbox-flex-wrap-horiz-002.html",
    "flexbox-flex-wrap-flexing.html", "flexbox-flex-wrap-flexing-002.html",
    "flexbox-flex-wrap-flexing-003.html", "css-flexbox-row-wrap.html",
)]

SVG_STROKE=["svg/painting/reftests/"+name for name in (
    "non-scaling-stroke-005.html", "non-scaling-stroke-006.html", "non-scaling-stroke-007.html",
    "non-scaling-stroke-non-uniform-scale.html", "non-scaling-stroke-with-none-preserve-aspect-ratio.html",
)]

OBJECT_FIT=[f"css/css-images/object-fit-{fit}-svg-{i:03}i.html" for fit in ("contain","cover","fill") for i in range(1,7)]

def manifest(root,flex,sizing,controls,wrap,svgstroke,objectfit):
    assert (root/".render-revision").read_text().strip()==PIN
    for cases,out in [(FLEX,flex),(["css/css-sizing/"+name for name in SIZING],sizing),(["svg/painting/reftests/large-transform-001.html"],controls),(WRAP,wrap),(SVG_STROKE,svgstroke),(OBJECT_FIT,objectfit)]:
        rows=[]
        for name in cases:
            test=(root/name).resolve(strict=True);assert test.is_relative_to(root)
            text=test.read_text();links=Matches();links.feed(text);assert len(links.refs)==1
            href=links.refs[0];u=urlsplit(href);assert not any((u.scheme,u.netloc,u.query,u.fragment))
            ref=(root/unquote(u.path.lstrip("/"))).resolve(strict=True) if u.path.startswith("/") else (test.parent/unquote(u.path)).resolve(strict=True)
            assert ref.is_relative_to(root)
            for source in (test,ref):
                content=source.read_text();t=Resources();t.feed(content);assert not t.script and not t.fuzzy and "reftest-wait" not in content,source
            rows.append(name+"\t"+ref.relative_to(root).as_posix())
        out.write_text("\n".join(rows)+"\n")

def main():
    p=argparse.ArgumentParser();subs=p.add_subparsers(dest="action",required=True)
    m=subs.add_parser("measure")
    for key in ["binary","root","manifest","out"]:m.add_argument(key,type=Path)
    c=subs.add_parser("compare");c.add_argument("base",type=Path);c.add_argument("candidate",type=Path)
    for sub in (m,c):sub.add_argument("--group",choices=["flex","sizing","controls","wrap","svgstroke","objectfit"],required=True)
    manifest_parser=subs.add_parser("manifest")
    for key in ["root","flex","sizing","controls","wrap","svgstroke","objectfit"]:manifest_parser.add_argument(key,type=Path)
    a=p.parse_args()
    if a.action=="measure":measure(a.binary.resolve(),a.root.resolve(),a.manifest.resolve(),a.out.resolve(),a.group)
    elif a.action=="manifest":manifest(a.root.resolve(),a.flex,a.sizing,a.controls,a.wrap,a.svgstroke,a.objectfit)
    else:compare_baseline(a.base,a.candidate,a.group)
if __name__=="__main__":main()
