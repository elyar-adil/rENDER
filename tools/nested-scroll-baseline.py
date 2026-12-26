#!/usr/bin/env python3
"""Actual neutral nested scrolling baseline, independent of websites.

No engine changes or benchmark score. Chrome is the independent semantics and
pixel oracle; current native/headless results are observations, not passes.
"""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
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
PROBES={"port":(100,145),"inner":(355,150),"fixed":(720,115),"outside":(630,210)}
BLUE=(32,64,224); RED=(224,32,32)
PREFIX="NESTED_RECORD "

def save(path,value):net.save_json(path,value)
def command(*a,**kw):return net.cmd(*a,**kw)
def records(log):
 return [json.loads(line.split(PREFIX,1)[1]) for line in log.splitlines() if PREFIX in line]
def last(items,label):
 matches=[x for x in items if x["label"]==label]
 assert matches,(label,[x["label"] for x in items]);return matches[-1]
def rgb(path,point,scale=1):
 im=Image.open(path).convert("RGB")
 return im.getpixel((int(point[0]*scale),int(point[1]*scale)))
def pixels(path,scale=1):
 return {k:rgb(path,p,scale) for k,p in PROBES.items()}
def bool_eq(a,b):return abs(a-b)<.01

def reference_semantics(items):
 start=last(items,"api-start"); caps=start["extra"]
 assert caps["scrollTo"]==caps["scroll"]==caps["scrollBy"]=="function" and caps["elementTopGetter"] and caps["elementTopSetter"] and not caps["nodeTopOwn"],caps
 assert caps["toLength"]==caps["byLength"]==0,caps
 expected={"options":(70,90),"relative":(70,135),"numeric":(30,50),"omitted-axis":(30,100),"no-args":(30,100),"nonfinite":(0,0),"dictionary-getters":(25,40),"setter-negative":(0,0),"api-final":(0,80)}
 for label,(x,y) in expected.items():
  a=last(items,label)
  assert a["port"]["left"]==x and a["port"]["top"]==y and a["root"]==[0,0,0,0],(label,a)
  if label!="setter-negative":assert a["extra"]["ok"],(label,a)
 settled={x["extra"]["operation"]:x["extra"] for x in items if x["label"]=="SETTLED"}
 def outcome(label):
  immediate=last(items,label)["extra"]
  if immediate["ok"] and immediate.get("then"):
   assert label in settled,("missing actual reference Promise settlement",label,settled)
   return {"immediate":immediate,"settlement":settled[label]}
  return {"immediate":immediate,"settlement":None}
 for label in ["bad-behavior","wrong-receiver"]:
  a=outcome(label);result=a["settlement"] if a["settlement"] is not None else a["immediate"]
  assert not result["ok"] and result["error"]["name"]=="TypeError",(label,a)
 for label in ["options","relative","numeric","omitted-axis","no-args","nonfinite","dictionary-getters","detached","hidden-api","clip-api","api-final"]:
  a=outcome(label)
  assert a["immediate"]["ok"] and (a["settlement"] is None or a["settlement"]["ok"]),(label,a)
 single=outcome("one-number");assert last(items,"one-number")["port"]["left"]==30 and last(items,"one-number")["port"]["top"]==100
 result=single["settlement"] if single["settlement"] is not None else single["immediate"]
 if not result["ok"]:assert result["error"]["name"]=="TypeError",single
 clamp=last(items,"setter-clamp")["port"]
 assert clamp["left"]==clamp["scroll"][0]-clamp["client"][0] and clamp["top"]==clamp["scroll"][1]-clamp["client"][1],clamp
 assert last(items,"hidden-api")["hidden"]["top"]==70 and last(items,"hidden-api")["hidden"]["left"]==30
 assert last(items,"clip-api")["clip"]["top"]==0 and last(items,"clip-api")["clip"]["left"]==0
 assert last(items,"detached-metrics")["extra"]["top"]==last(items,"detached-metrics")["extra"]["left"]==0
 assert last(items,"getter-order")["extra"]==["behavior","left","top"]
 # Actual reference observed return/overload shape is recorded, not inferred.
 return {"caps":caps,"one_number":single,
         "returns":{k:outcome(k) for k in ["options","relative","numeric","no-args","detached","bad-behavior","wrong-receiver"]},
         "getter_order":last(items,"getter-order")["extra"]}

def chrome_visible(binary,server,out,root=False):
 path="/root.html" if root else "/nested.html"
 with sync_playwright() as p:
  browser=p.chromium.launch(executable_path=str(binary),headless=False,args=[
   "--proxy-server="+server.origin,"--proxy-bypass-list=<-loopback>",
   "--disable-background-networking","--disable-component-update","--disable-sync","--disable-quic",
   "--dns-prefetch-disable","--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
   "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1","--window-size=800,696"])
  try:
   context=browser.new_context(viewport={"width":W,"height":H},device_scale_factor=1,service_workers="block")
   context.route("**/*",lambda r:r.continue_() if r.request.url.startswith(server.origin+"/") else r.abort("blockedbyclient"))
   page=context.new_page();logs=[];errors=[];page.on("console",lambda m:logs.append(m.text));page.on("pageerror",lambda e:errors.append(str(e)))
   page.goto(server.origin+path,wait_until="load")
   page.wait_for_function("window.__nestedRecords && window.__nestedRecords.length>0")
   stages={}
   def capture(name):
    if name=="api" and not root:
     page.wait_for_function("""() => {const r=window.__nestedRecords;return r.filter(x=>x.extra&&x.extra.then===true).every(x=>r.some(y=>y.label==='SETTLED'&&y.extra.operation===x.label))}""",timeout=10000)
    page.wait_for_timeout(460)
    img=out/(name+".png");page.screenshot(path=str(img))
    values=page.evaluate("window.__nestedRecords")
    stages[name]={"records":values,"pixels":pixels(img)}
    save(out/"stages.json",stages)
    return values
   def click(id):
    b=page.locator("#"+id).bounding_box();assert b,id
    page.mouse.click(b["x"]+b["width"]/2,b["y"]+b["height"]/2)
   capture("initial")
   click("api");values=capture("api")
   if root:
    assert last(values,"ROOT_API")["root"]==[0,200]
    assert rgb(out/"api.png",(100,130))==BLUE
    page.mouse.click(100,130);v=capture("api-click");assert last(v,"CLICK")["extra"]["target"]=="blue"
    page.mouse.move(100,130);page.mouse.wheel(0,80)
    # Real physical wheel is asynchronous; wait read-only for the measured
    # root offset to change, without injecting a synthetic scroll.
    page.wait_for_function("window.scrollY!==200",timeout=5000)
    click("inspect");v=capture("wheel")
    assert last(v,"INSPECT")["root"]==[0,280]
    assert rgb(out/"wheel.png",(100,130))==(32,192,64)
    assert any(x["label"]=="EVENT" and x["extra"]["target"]=="document" and x["extra"]["isTrusted"] and x["root"]==[0,280] for x in v)
    semantic={"root_wheel":last(v,"INSPECT")["root"]}
   else:
    semantic=reference_semantics(values)
    assert rgb(out/"api.png",PROBES["port"])==BLUE,pixels(out/"api.png")
    page.mouse.click(*PROBES["port"]);v=capture("api-click");assert last(v,"CLICK")["extra"]["target"]=="blue"
    click("reset");v=capture("reset");assert last(v,"RESET_DONE")["port"]["top"]==0
    assert rgb(out/"reset.png",PROBES["port"])==RED
    page.mouse.move(*PROBES["port"]);page.mouse.wheel(0,80);page.wait_for_timeout(460);click("inspect");v=capture("wheel")
    assert last(v,"INSPECT")["port"]["top"]==80 and last(v,"INSPECT")["root"]==[0,0,0,0]
    assert rgb(out/"wheel.png",PROBES["port"])==BLUE
    page.mouse.click(*PROBES["port"]);v=capture("wheel-click");assert last(v,"CLICK")["extra"]["target"]=="blue"
    page.mouse.move(*PROBES["inner"]);page.mouse.wheel(0,80);page.wait_for_timeout(460);click("inspect");v=capture("inner-wheel")
    a=last(v,"INSPECT");assert a["inner"]["top"]==80 and a["outer"]["top"]==0 and a["root"]==[0,0,0,0],a
    page.mouse.click(*PROBES["inner"]);v=capture("inner-click");assert last(v,"CLICK")["extra"]["target"]=="innerB"
    assert any(x["label"]=="EVENT" and x["extra"]["target"]=="port" and not x["extra"]["bubbles"] and x["extra"]["isTrusted"] for x in v)
    assert any(x["label"]=="EVENT" and x["extra"]["target"]=="inner" for x in v)
    click("resize");v=capture("resize");assert last(v,"RESIZE_DONE")["port"]["top"]==0
    click("remove");v=capture("remove");assert last(v,"REMOVE_DONE")["port"] is None
   assert not errors,errors
   report={"version":browser.version,"semantics":semantic,"console":logs,"errors":errors,"stages":list(stages)}
   save(out/"report.json",report);return report
  finally:browser.close()

def native_visible(binary,server,out,root=False):
 profile=(out/"profile").resolve();profile.mkdir();(profile/"proxy.txt").write_text("# rENDER proxy v1\n"+server.origin+"\n")
 path="/root.html" if root else "/nested.html";title="Neutral Root Scroll" if root else "Neutral Nested Scroll"
 logpath=out/"native.log";env={**os.environ,"RENDER_PROFILE_DIR":str(profile),"WINIT_X11_SCALE_FACTOR":"1","RENDER_DEBUG_FRAME":"1"}
 with logpath.open("w") as log:
  process=sp.Popen([str(binary),server.origin+path],env=env,stdout=log,stderr=sp.STDOUT)
  def read():return records(logpath.read_text(errors="replace"))
  missing=[]
  def wait(label,after=0,timeout=20,required=True):
   end=time.monotonic()+timeout
   while time.monotonic()<end:
    assert process.poll() is None,process.returncode
    v=read()
    if any(x["label"]==label for x in v[after:]):return v
    time.sleep(.1)
   if required:raise AssertionError((label,after,read()[-10:]))
   # Physical action was already sent. Record the absent actual DOM result
   # as a baseline failure, then capture the real frame and independent next
   # action rather than pretending the click or scroll succeeded.
   missing.append({"label":label,"after_record":after,"actual_records":len(read())});return read()
  try:
   end=time.monotonic()+35;xid=None
   while time.monotonic()<end:
    try:xid=net.window_id(title+".*rENDER");break
    except AssertionError:time.sleep(.2)
   assert xid
   assert "saved HTTP proxy applied" in logpath.read_text(errors="replace")
   command("xdotool","windowmove",xid,0,0);command("xdotool","windowsize",xid,W,H+UI);command("xdotool","windowfocus","--sync",xid)
   wait("READY")
   stage={}
   def capture(name):
    time.sleep(.7);img=out/(name+"-window.png");command("import","-window",xid,"-depth","8",img)
    im=Image.open(img).convert("RGB");assert im.size==(W,H+UI),im.size
    png=out/(name+".png");im.crop((0,UI,W,H+UI)).save(png);v=read();stage[name]={"records":v,"pixels":pixels(png)}
    save(out/"stages.json",stage);return v
   def click(x,y):
    command("xdotool","mousemove","--window",xid,x,y+UI);command("xdotool","click",1)
   def click_wait(x,y,label):
    n=len(read());click(x,y);return wait(label,n,timeout=6,required=False)
   def wheel(point):
    command("xdotool","mousemove","--window",xid,point[0],point[1]+UI);command("xdotool","click","--repeat",2,"--delay",60,5)
   capture("initial")
   click_wait(65,28,"ROOT_API" if root else "API_DONE");v=capture("api")
   # Click physical probe point regardless of expected rENDER target; if
   # clipping/scroll failure prevents event, capture actual missing click.
   click(100,130 if root else 145);capture("api-click")
   if root:
    wheel((100,130));time.sleep(.5);click_wait(185,28,"INSPECT");capture("wheel")
   else:
    click_wait(185,28,"RESET_DONE");capture("reset")
    wheel(PROBES["port"]);time.sleep(.5);click_wait(306,28,"INSPECT");capture("wheel")
    click(*PROBES["port"]);capture("wheel-click")
    wheel(PROBES["inner"]);time.sleep(.5);click_wait(306,28,"INSPECT");capture("inner-wheel")
    click(*PROBES["inner"]);capture("inner-click")
    click_wait(429,28,"RESIZE_DONE");capture("resize")
    click_wait(550,28,"REMOVE_DONE");capture("remove")
   result={"stages":list(stage),"records":read(),"missing_actions":missing}
   save(out/"report.json",result);return result
  finally:
   process.terminate()
   try:process.wait(timeout=10)
   except sp.TimeoutExpired:process.kill();process.wait()
   shutil.rmtree(profile)

class DumpParser(HTMLParser):
 def __init__(self):super().__init__();self.active=False;self.parts=[]
 def handle_starttag(self,tag,attrs):
  if tag=="script" and dict(attrs).get("id")=="nested-reports":self.active=True
 def handle_endtag(self,tag):
  if tag=="script":self.active=False
 def handle_data(self,data):
  if self.active:self.parts.append(data)

def scale_controls(chrome,headless,server,out):
 results=[]
 with sync_playwright() as p:
  browser=p.chromium.launch(executable_path=str(chrome),headless=True,args=[
   "--proxy-server="+server.origin,"--proxy-bypass-list=<-loopback>","--disable-background-networking",
   "--disable-quic","--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1"])
  try:
   # The closed origin prohibits query paths. Auto mode is an exact second
   # immutable authored file, identical except the initial auto flag.
   url=server.origin+"/nested-auto.html"
   for dpr in (1,1.5,2):
    tag=str(dpr);context=browser.new_context(viewport={"width":W,"height":H},device_scale_factor=dpr,service_workers="block")
    context.route("**/*",lambda r:r.continue_() if r.request.url.startswith(server.origin+"/") else r.abort("blockedbyclient"))
    page=context.new_page();page.goto(url,wait_until="load")
    page.wait_for_function("window.__nestedRecords && window.__nestedRecords.some(x=>x.label==='AUTO_DONE')")
    page.wait_for_function("""() => {const r=window.__nestedRecords;return r.filter(x=>x.extra&&x.extra.then===true).every(x=>r.some(y=>y.label==='SETTLED'&&y.extra.operation===x.label))}""",timeout=10000)
    cr=page.evaluate("window.__nestedRecords");ref=reference_semantics(cr)
    cp=out/("chrome-"+tag+".png");page.screenshot(path=str(cp));assert rgb(cp,PROBES["port"],dpr)==BLUE
    rp=out/("render-"+tag+".png");dom=out/("render-"+tag+".html")
    env={**os.environ}
    q=sp.run([str(headless),"--url",url,"--proxy",server.origin,"--width",str(W),"--height",str(H),"--dpr",tag,"--wait-ms","10000","--dump-dom",str(dom),"--out",str(rp),"--print-health"],stdout=sp.PIPE,stderr=sp.PIPE,timeout=50,env=env)
    (out/("render-"+tag+".stderr")).write_bytes(q.stderr);(out/("render-"+tag+".health")).write_bytes(q.stdout)
    assert q.returncode==0,(q.returncode,q.stderr[-2000:])
    parser=DumpParser();parser.feed(dom.read_text());rr=json.loads("".join(parser.parts))
    save(out/("chrome-"+tag+".json"),cr);save(out/("render-"+tag+".json"),rr)
    a={"dpr":dpr,"chrome_semantics":ref,"chrome_pixel":rgb(cp,PROBES["port"],dpr),"render_pixel":rgb(rp,PROBES["port"],dpr),
       "render_api":last(rr,"api-final"),"render_caps":last(rr,"api-start")["extra"]}
    results.append(a);save(out/"scale-report.json",results);context.close()
  finally:browser.close()
 return results

def main():
 p=argparse.ArgumentParser()
 for k in ("chrome","native","headless","output"):p.add_argument("--"+k,required=True,type=Path)
 a=p.parse_args();a.output.mkdir(parents=True,exist_ok=False)
 raw=(D/"nested-scroll-fixture.html").read_bytes()
 marker=b'if(location.search.indexOf("auto=1")>=0)'
 assert raw.count(marker)==1
 auto=raw.replace(marker,b"if(true)")
 files={"/nested.html":raw,"/nested-auto.html":auto,"/root.html":(D/"nested-scroll-root.html").read_bytes()}
 server=net.ClosedHTTP(files);thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
 report={"fixture_sha256":{k:hashlib.sha256(v).hexdigest() for k,v in files.items()}}
 try:
  net.canary(server);net.verify_http_bytes(server)
  for label,root in [("nested",False),("root",True)]:
   for engine in ("chrome","native"):(a.output/(label+"-"+engine)).mkdir()
   report[label+"-chrome"]=chrome_visible(a.chrome.resolve(),server,a.output/(label+"-chrome"),root)
   try:report[label+"-native"]=native_visible(a.native.resolve(),server,a.output/(label+"-native"),root)
   except Exception as e:report[label+"-native"]={"incomplete":repr(e)}
   save(a.output/"report.json",report)
  scale=a.output/"scales";scale.mkdir()
  report["scales"]=scale_controls(a.chrome.resolve(),a.headless.resolve(),server,scale)
  # A baseline must capture actual native stages, not an infrastructure failure.
  assert "incomplete" not in report["nested-native"],report["nested-native"]
  assert "incomplete" not in report["root-native"],report["root-native"]
  save(a.output/"report.json",report)
  condensed={k:v["semantics"] if "semantics" in v else {"stages":v.get("stages"),"records":len(v.get("records",[])),"missing_actions":v.get("missing_actions")} for k,v in report.items() if k not in ("scales","fixture_sha256")}
  condensed["scales"]=[{"dpr":x["dpr"],"chrome_pixel":x["chrome_pixel"],"render_pixel":x["render_pixel"],"render_caps":x["render_caps"],"render_api":x["render_api"]["extra"]} for x in report["scales"]]
  print("ACTUAL NEUTRAL SCROLL BASELINE (observations, not compatibility)",json.dumps(condensed),flush=True)
 finally:
  server.shutdown();server.server_close();thread.join(timeout=5);save(a.output/"requests.json",server.events)

if __name__=="__main__":main()
