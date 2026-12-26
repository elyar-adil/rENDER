#!/usr/bin/env python3
"""Independent actual root-overflow browser control. No engine modification."""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import threading
import time
from html.parser import HTMLParser
from PIL import Image
from playwright.sync_api import sync_playwright
D=Path(__file__).parent
spec=importlib.util.spec_from_file_location("journey",D/"news-journey.py")
net=importlib.util.module_from_spec(spec);spec.loader.exec_module(net)
W,H,UI=800,600,96
PROBE=(40,160)
GREEN=(32,160,32)
RED=(208,32,32)
PREFIX="ROOT_RANGE "
CASES=("auto","hidden","clip","visible")

def save(path,value):net.save_json(path,value)
def snap_rgb(path,point=PROBE):
 return Image.open(path).convert("RGB").getpixel(point)
def last(records,label):
 found=[x for x in records if x["label"]==label];assert found,(label,records);return found[-1]
def readlog(path):return [json.loads(l.split(PREFIX,1)[1]) for l in path.read_text(errors="replace").splitlines() if PREFIX in l]

def chrome_visible(binary,server,case,out):
 with sync_playwright() as play:
  browser=play.chromium.launch(executable_path=str(binary),headless=False,args=[
   "--proxy-server="+server.origin,"--proxy-bypass-list=<-loopback>","--disable-background-networking",
   "--disable-component-update","--disable-sync","--disable-quic","--dns-prefetch-disable",
   "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1","--window-size=800,696"])
  try:
   context=browser.new_context(viewport={"width":W,"height":H},device_scale_factor=1,service_workers="block")
   context.route("**/*",lambda r:r.continue_() if r.request.url.startswith(server.origin+"/") else r.abort("blockedbyclient"))
   page=context.new_page();errors=[];page.on("pageerror",lambda e:errors.append(str(e)))
   page.goto(server.origin+"/"+case+".html",wait_until="load")
   page.wait_for_function("window.__rootRange && window.__rootRange.length>0")
   stages={}
   def capture(name):
    page.wait_for_timeout(400);f=out/(name+".png");page.screenshot(path=str(f));v=page.evaluate("window.__rootRange")
    stages[name]={"records":v,"pixel":snap_rgb(f)};save(out/"stages.json",stages);return v
   def click(id):
    r=page.locator("#"+id).bounding_box();assert r,id;page.mouse.click(r["x"]+r["width"]/2,r["y"]+r["height"]/2)
   a=last(capture("initial"),"READY")
   assert a["root"]==[0,0] and a["pane"][:4]==[180,100,500,1800],a
   assert snap_rgb(out/"initial.png")==GREEN
   maxy=max(0,a["rootSize"][1]-a["viewport"][1])
   expected=0 if case!="visible" else maxy
   if case=="visible":assert maxy>=1200
   else:assert maxy==0,a
   click("api")
   page.wait_for_function("(y)=>window.scrollY===y",arg=expected,timeout=5000)
   click("inspect");v=capture("api");assert last(v,"INSPECT")["root"]==[0,expected]
   assert snap_rgb(out/"api.png")== (GREEN if case!="visible" else RED)
   if case=="visible":assert any(x["label"]=="EVENT" and x["root"]==[0,expected] and x["extra"]["isTrusted"] for x in v)
   click("reset");page.wait_for_function("window.scrollY===0",timeout=5000);capture("reset")
   # Physical wheel is OUTSIDE the nested pane, so only genuine root
   # overflow can move the document. No synthetic scroll or page state.
   page.mouse.move(400,300);page.mouse.wheel(0,80)
   if case=="visible":page.wait_for_function("window.scrollY>0",timeout=5000)
   else:page.wait_for_timeout(500)
   click("inspect");v=capture("wheel")
   assert last(v,"INSPECT")["root"]==[0,80 if case=="visible" else 0]
   if case=="visible":assert any(x["label"]=="EVENT" and x["root"]==[0,80] and x["extra"]["isTrusted"] for x in v)
   else:assert snap_rgb(out/"wheel.png")==GREEN
   assert not errors,errors
   report={"case":case,"version":browser.version,"max_root_y":maxy,"stages":stages}
   save(out/"report.json",report);return report
  finally:browser.close()

def native_visible(binary,server,case,out):
 profile=(out/"profile").resolve();profile.mkdir();(profile/"proxy.txt").write_text("# rENDER proxy v1\n"+server.origin+"\n")
 env={**os.environ,"RENDER_PROFILE_DIR":str(profile),"WINIT_X11_SCALE_FACTOR":"1","RENDER_DEBUG_FRAME":"1"}
 logpath=out/"native.log"
 with logpath.open("w") as log:
  process=sp.Popen([str(binary),server.origin+"/"+case+".html"],env=env,stdout=log,stderr=sp.STDOUT)
  try:
   deadline=time.monotonic()+35;xid=None
   while time.monotonic()<deadline:
    try:xid=net.window_id("Neutral Root Reachable Overflow.*rENDER");break
    except AssertionError:time.sleep(.2)
   assert xid and "saved HTTP proxy applied" in logpath.read_text(errors="replace")
   net.cmd("xdotool","windowmove",xid,0,0);net.cmd("xdotool","windowsize",xid,W,H+UI);net.cmd("xdotool","windowfocus","--sync",xid)
   def wait(label,after=0,timeout=8):
    end=time.monotonic()+timeout
    while time.monotonic()<end:
     assert process.poll() is None,process.returncode
     v=readlog(logpath)
     if any(x["label"]==label for x in v[after:]):return v
     time.sleep(.125)
    raise AssertionError((label,readlog(logpath)[-5:]))
   wait("READY")
   stages={}
   def capture(name):
    time.sleep(.6);path=out/(name+"-window.png");net.cmd("import","-window",xid,"-depth","8",path)
    im=Image.open(path).convert("RGB");assert im.size==(W,H+UI),im.size
    img=out/(name+".png");im.crop((0,UI,W,H+UI)).save(img);v=readlog(logpath)
    stages[name]={"records":v,"pixel":snap_rgb(img)};save(out/"stages.json",stages)
    return v
   def click(x,y,label):
    n=len(readlog(logpath));net.cmd("xdotool","mousemove","--window",xid,x,y+UI);net.cmd("xdotool","click",1);wait(label,n)
   click(752,30,"INSPECT");capture("initial")
   click(608,30,"API_IMMEDIATE");time.sleep(.5);click(752,30,"INSPECT");capture("api")
   click(680,30,"RESET_IMMEDIATE");time.sleep(.5);capture("reset")
   net.cmd("xdotool","mousemove","--window",xid,400,UI+300);net.cmd("xdotool","click",5)
   time.sleep(.5);click(752,30,"INSPECT");capture("wheel")
   report={"case":case,"stages":stages};save(out/"report.json",report);return report
  finally:
   process.terminate()
   try:process.wait(timeout=10)
   except sp.TimeoutExpired:process.kill();process.wait()
   shutil.rmtree(profile)

class Dump(HTMLParser):
 def __init__(self):super().__init__();self.active=False;self.parts=[]
 def handle_starttag(self,tag,attrs):
  if tag=="script" and dict(attrs).get("id")=="root-range-report":self.active=True
 def handle_endtag(self,tag):
  if tag=="script":self.active=False
 def handle_data(self,data):
  if self.active:self.parts.append(data)

def headless(binary,server,case,out):
 url=server.origin+"/"+case+"-auto.html";png=out/"frame.png";dom=out/"dom.html"
 r=sp.run([str(binary),"--url",url,"--proxy",server.origin,"--width",str(W),"--height",str(H),"--dpr","1","--wait-ms","10000","--dump-dom",str(dom),"--out",str(png),"--print-health"],stdout=sp.PIPE,stderr=sp.PIPE,timeout=50)
 (out/"stdout.log").write_bytes(r.stdout);(out/"stderr.log").write_bytes(r.stderr)
 assert r.returncode==0,r.stderr[-3000:]
 p=Dump();p.feed(dom.read_text());v=json.loads("".join(p.parts))
 health=json.loads(r.stdout.decode().splitlines()[-1]);assert not health["timed_out"]
 report={"case":case,"records":v,"pixel":snap_rgb(png),"health":health};save(out/"report.json",report);return report

def main():
 p=argparse.ArgumentParser()
 for k in ("chrome","native","headless","output"):p.add_argument("--"+k,required=True,type=Path)
 a=p.parse_args();a.output.mkdir(parents=True,exist_ok=False)
 raw=(D/"root-overflow-visible.html").read_bytes();assert raw.count(b"overflow:auto;")==1 and raw.count(b"if(false)")==1
 files={}
 for case in CASES:
  f=raw.replace(b"overflow:auto;",("overflow:"+case+";").encode())
  files["/"+case+".html"]=f;files["/"+case+"-auto.html"]=f.replace(b"if(false)",b"if(true)")
 server=net.ClosedHTTP(files);thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
 report={"fixture_sha256":{k:hashlib.sha256(x).hexdigest() for k,x in files.items()}}
 try:
  net.canary(server);net.verify_http_bytes(server)
  for case in CASES:
   root=a.output/case;root.mkdir()
   for source in ("chrome","native","headless"):(root/source).mkdir()
   c=chrome_visible(a.chrome.resolve(),server,case,root/"chrome")
   n=native_visible(a.native.resolve(),server,case,root/"native")
   h=headless(a.headless.resolve(),server,case,root/"headless")
   report[case]={"chrome_max":c["max_root_y"],"chrome_api":last(c["stages"]["api"]["records"],"INSPECT"),"native_api":last(n["stages"]["api"]["records"],"INSPECT"),
                 "chrome_wheel":last(c["stages"]["wheel"]["records"],"INSPECT"),"native_wheel":last(n["stages"]["wheel"]["records"],"INSPECT"),
                 "chrome_pixels":[c["stages"][k]["pixel"] for k in ("initial","api","wheel")],
                 "native_pixels":[n["stages"][k]["pixel"] for k in ("initial","api","wheel")],"headless":last(h["records"],"AUTO_RESULT"),"headless_pixel":h["pixel"]}
   save(a.output/"report.json",report)
  print("ACTUAL ROOT RANGE BASELINE (observations only)",json.dumps(report),flush=True)
 finally:
  server.shutdown();server.server_close();thread.join(timeout=5);save(a.output/"requests.json",server.events)
if __name__=="__main__":main()
