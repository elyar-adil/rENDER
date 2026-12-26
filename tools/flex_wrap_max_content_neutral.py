"""Independently authored static flex wrap preferred-size diagnostic.
No external resources, no private data; read-only current engine vs Chromium.
"""
import argparse,hashlib,json,os,re,shutil,subprocess
from pathlib import Path
from PIL import Image,ImageChops
VIEW=(960,2670)
SLOT=(302,188)
STEP=(320,205)
IMAGE="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAFUlEQVR4nGMUWnTpPwMDAwMTAxQAACXIAonnwyTiAAAAAElFTkSuQmCC"
# owner style, parent style, child A/B/C overrides, content, diagnostic grouping.
# Spec predictions are not counted as actual until measured by Chromium.
CASES=[
 ("nowrap_control","flex-wrap:nowrap","","","","","fixed","control"),
 ("wrap_wide","","","","","","fixed","row"),
 ("wrap_reverse","flex-wrap:wrap-reverse","","","","","fixed","row"),
 ("row_reverse","flex-direction:row-reverse","","","","","fixed","row"),
 ("both_reverse","flex-direction:row-reverse;flex-wrap:wrap-reverse","","","","","fixed","row"),
 ("narrow_auto","","width:103px","","","","fixed","auto-min"),
 ("narrow_min0","min-width:0","width:103px","","","","fixed","explicit-min"),
 ("narrow_min30","min-width:30px","width:103px","","","","fixed","explicit-min"),
 ("narrow_noshrink","flex-shrink:0","width:103px","","","","fixed","auto-min"),
 ("narrow_wrap_reverse","min-width:0;flex-wrap:wrap-reverse","width:103px","","","","fixed","explicit-min"),
 ("narrow_row_reverse","min-width:0;flex-direction:row-reverse","width:103px","","","","fixed","explicit-min"),
 ("owner_max","min-width:0;max-width:80px","","","","","fixed","explicit-min"),
 ("owner_min","min-width:140px","","","","","fixed","explicit-min"),
 ("owner_border_box","min-width:0;box-sizing:border-box;padding:4px;border:2px solid #222","width:114px","","","","fixed","explicit-min"),
 ("owner_margin","min-width:0;margin:0 5px","width:114px","","","","fixed","explicit-min"),
 ("owner_grow","min-width:0;flex-grow:1","width:210px","","","","fixed","explicit-min"),
 ("child_border_box","min-width:0","","box-sizing:border-box;padding:3px;border:2px solid #333","","","fixed","explicit-min"),
 ("child_content_box","min-width:0","","padding:3px;border:2px solid #333","","","fixed","explicit-min"),
 ("child_min_max","min-width:0","","min-width:48px","max-width:40px","","fixed","explicit-min"),
 ("child_auto_margins","min-width:0","","margin-left:auto","margin:0 3px","","fixed","explicit-min"),
 ("child_flex_factors","min-width:0","width:112px","flex-grow:2;flex-shrink:0","flex-grow:1","flex-shrink:2","fixed","explicit-min"),
 ("child_order","min-width:0","width:112px","order:2","order:1","","fixed","explicit-min"),
 ("parent_indefinite","min-width:0","display:inline-flex;width:auto","","","","fixed","indefinite"),
 ("parent_column","min-width:0","flex-direction:column;align-items:flex-start","","","","fixed","cross-parent"),
 ("owner_inline","min-width:0;display:inline-flex","","","","","fixed","explicit-min"),
 ("column_auto_height","flex-direction:column;min-width:0","","","","","fixed","column"),
 ("column_fixed_height","flex-direction:column;height:38px;min-width:0","","","","","fixed","column"),
 ("column_reverse_height","flex-direction:column-reverse;height:38px;flex-wrap:wrap-reverse;min-width:0","","","","","fixed","column"),
 ("row_min_keyword","width:min-content;min-width:0","","","","","fixed","min-content"),
 ("relative_child","min-width:0","","width:50%","","","fixed","excluded"),
 ("percentage_gap","min-width:0;column-gap:10%","","","","","fixed","excluded"),
 ("explicit_child_basis","min-width:0","","flex-basis:70px","","","fixed","excluded"),
 ("negative_child_edge","min-width:0","","margin-left:-4px","","","fixed","excluded"),
 ("anonymous_text","min-width:0","","","","","anonymous","excluded"),
 ("child_text","min-width:0","","width:auto","","","text","excluded"),
 ("child_replaced","min-width:0","","","","","replaced","excluded"),
 ("child_nested","min-width:0","","","","","nested","excluded"),
 ("owner_orthogonal","min-width:0;writing-mode:vertical-rl","","","","","fixed","excluded"),
 ("owner_out_of_flow","min-width:0","","position:absolute","","","fixed","excluded"),
]
def fixture():
 parts=['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';img-src data:;script-src \'none\'"><style>html,body{margin:0;background:#fff}.slot{position:absolute;width:302px;height:188px;overflow:hidden;background:#ecf1f6;font:12px monospace;line-height:16px}.outer{display:flex;width:190px;height:126px;align-items:flex-start;background:#d8e4ef}.inner{display:flex;flex-wrap:wrap;width:max-content;align-items:flex-start;column-gap:7px;row-gap:5px;background:#247a5b}.a{display:block;width:36px;height:22px;background:#c6533a}.b{display:block;width:52px;height:24px;background:#2665ad}.c{display:block;width:26px;height:16px;background:#9d6aca}.sib{flex:none;width:31px;height:18px;background:#c9a235}</style>']
 for i,(name,owner,parent,aa,bb,cc,kind,group) in enumerate(CASES):
  left,top=5+(i%3)*STEP[0],5+(i//3)*STEP[1]
  a=f'<div class="a" id="a_{name}" style="{aa}"></div>'
  if kind=="anonymous":a="generic text"
  if kind=="text":a=f'<div class="a" id="a_{name}" style="{aa}">alpha beta</div>'
  if kind=="replaced":a=f'<img class="a" id="a_{name}" src="{IMAGE}" style="{aa}">'
  if kind=="nested":a=f'<div class="a" id="a_{name}" style="{aa};display:flex"><div style="width:10px;height:8px;background:black"></div></div>'
  b=f'<div class="b" id="b_{name}" style="{bb}"></div>'
  c=f'<div class="c" id="c_{name}" style="{cc}"></div>'
  parts.append(f'<div class="slot" style="left:{left}px;top:{top}px"><section class="outer" id="outer_{name}" style="{parent}"><div class="inner" id="inner_{name}" style="{owner}">{a}{b}{c}</div><div class="sib" id="sib_{name}"></div></section></div>')
 return '\n'.join(parts)
def sha(p):
 with p.open("rb") as f:return hashlib.file_digest(f,"sha256").hexdigest()
def pixel_diff(a,b):
 assert a.size==b.size
 d=ImageChops.difference(a,b);m=d.getchannel(0)
 for c in range(1,4):m=ImageChops.lighter(m,d.getchannel(c))
 return a.width*a.height-m.histogram()[0]
def same(a,b):
 if a is None or b is None:return a is b
 return all(abs(x-y)<0.05 for x,y in zip(a,b))
def geometry(h):
 out={}
 for v in h["geometry"]:
  n=v.get("id")
  if n and any(n.startswith(p) for p in ("outer_","inner_","a_","b_","c_","sib_")):
   assert n not in out
   out[n]=[v[k] for k in ("x","y","width","height")]
 return out
def capture(binary,html_file,out,d):
 out.mkdir(parents=True,exist_ok=False)
 env=dict(os.environ)
 for k in ('HTTP_PROXY','HTTPS_PROXY','ALL_PROXY','NO_PROXY','http_proxy','https_proxy','all_proxy','no_proxy','RENDER_STAGE_TIMING','RENDER_RASTER_PROFILE'):env.pop(k,None)
 env['RENDER_STAGE_TIMING']='1'
 p=subprocess.run([str(binary),"--url",html_file.as_uri(),"--proxy","http://127.0.0.1:1","--out",str(out/"actual.png"),"--width",str(VIEW[0]),"--height",str(VIEW[1]),"--dpr",str(d),"--wait-ms","5000","--print-health"],env=env,capture_output=True,text=True,timeout=30)
 (out/"actual.log").write_text(p.stdout+p.stderr)
 assert p.returncode==0 and "FAIL GET http" not in p.stderr
 h=json.loads(next(l for l in reversed(p.stdout.splitlines()) if l.startswith("{")))
 assert h["ready_state"]=="complete" and not h["timed_out"] and h["scripts_executed"]==h["scripts_queued"]==h["page_fetches"]==h["stylesheets_loaded"]==0
 assert h["images_loaded"]==sum(c[-2]=="replaced" for c in CASES) and h["images_failed"]==0,h
 g=geometry(h);required={f'{prefix}_{c[0]}' for c in CASES for prefix in ("inner","outer","b","c","sib")};assert required<=g.keys(),required-g.keys()
 with Image.open(out/"actual.png") as s:
  assert s.size==(VIEW[0]*d,VIEW[1]*d) and any(a!=b for a,b in s.convert("RGB").getextrema())
 reports=[l for l in p.stderr.splitlines() if l.startswith("stage layout-intrinsic-sizing-refusals:")]
 assert reports
 row={"geometry":g,"reports":reports,"health":{k:v for k,v in h.items() if k not in ("url","final_url","elapsed_ms","geometry")}}
 (out/"capture.json").write_text(json.dumps(row,indent=2));return row
def reference(browser,html,out,d):
 ctx=browser.new_context(viewport={"width":VIEW[0],"height":VIEW[1]},device_scale_factor=d,service_workers="block")
 ctx.route("**/*",lambda route:route.abort())
 p=ctx.new_page();p.set_content(html)
 rects=p.locator("[id]").evaluate_all("ns=>Object.fromEntries(ns.map(n=>{const r=n.getBoundingClientRect();return [n.id,n.getClientRects().length?[r.x,r.y,r.width,r.height]:null]}))")
 p.screenshot(path=str(out/"chromium.png"));ctx.close()
 with Image.open(out/"chromium.png") as s:
  assert s.size==(VIEW[0]*d,VIEW[1]*d) and any(a!=b for a,b in s.convert("RGB").getextrema())
 return rects
def main():
 a=argparse.ArgumentParser();a.add_argument("--binary",type=Path,required=True);a.add_argument("--out",type=Path,required=True);a.add_argument("--local-only",action="store_true");x=a.parse_args()
 root=x.out.resolve();root.mkdir(parents=True,exist_ok=False)
 html=fixture();file=(root/"matrix.html").resolve();file.write_text(html)
 report={"cases":len(CASES),"binary_sha256":sha(x.binary),"local_only":x.local_only,"dpr":{}}
 if not x.local_only:
  from playwright.sync_api import sync_playwright
  chrome=shutil.which("google-chrome") or shutil.which("chromium");assert chrome
  pw=sync_playwright().start();browser=pw.chromium.launch(executable_path=chrome,headless=True)
 try:
  for d in (1,2):
   out=root/f"d{d}";actual=capture(x.binary.resolve(),file,out,d)
   if x.local_only:
    report["dpr"][str(d)]=actual;continue
   ref=reference(browser,html,out,d);rows=[]
   with Image.open(out/"actual.png") as ai,Image.open(out/"chromium.png") as bi:
    aa,bb=ai.convert("RGBA"),bi.convert("RGBA")
    for i,(name,*_,group) in enumerate(CASES):
     key="inner_"+name
     keys=[k for k in ref if k.endswith("_"+name)]
     l,t=5+(i%3)*STEP[0],5+(i//3)*STEP[1];crop=(l*d,t*d,(l+SLOT[0])*d,(t+SLOT[1])*d)
     rows.append({"name":name,"group":group,"actual_owner":actual["geometry"].get(key),"chromium_owner":ref[key],"owner_exact":same(actual["geometry"].get(key),ref[key]),"all_geometry_exact":all(same(actual["geometry"].get(k),ref[k]) for k in keys),"different_pixels":pixel_diff(aa.crop(crop),bb.crop(crop)),"geometry_differences":[{"id":k,"actual":actual["geometry"].get(k),"reference":ref[k]} for k in keys if not same(actual["geometry"].get(k),ref[k])]})
   report["dpr"][str(d)]={"actual":actual,"reference":ref,"rows":rows}
   print("ACTUAL_WRAP_MATRIX",d,"owner matches",sum(r["owner_exact"] for r in rows),"of",len(rows),"all geometry matches",sum(r["all_geometry_exact"] for r in rows))
   for r in rows:print("ACTUAL_WRAP_CASE",d,r["name"],r["group"],r["actual_owner"],r["chromium_owner"],"raw pixel diff",r["different_pixels"])
 finally:
  if not x.local_only:browser.close();pw.stop()
 (root/"comparison.json").write_text(json.dumps(report,indent=2))
 assert len(CASES)==39
if __name__=="__main__":main()
