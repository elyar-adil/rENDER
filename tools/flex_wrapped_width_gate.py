"""Actual old/new wrapped fixed-leaf flex scope, independent offline Chromium.
No private data or site-specific assumptions. Combined matrices plus exact isolated
supported/excluded diagnostics; the older 34 controls remain independently grouped.
"""
import argparse,json,re
from pathlib import Path
from PIL import Image
from playwright.sync_api import sync_playwright
import shutil
import flex_wrap_max_content_neutral as wrap
import nested_flex_max_content_neutral as prior
from nested_flex_max_content_gate import report_count

ORIGINAL=tuple(wrap.CASES)
SUPPORTED={
 "wrap_wide","narrow_auto","narrow_min0","narrow_min30","narrow_noshrink",
 "owner_max","owner_min","owner_border_box","owner_margin","owner_grow",
 "child_border_box","child_content_box","child_min_max","child_auto_margins",
 "child_order","owner_inline",
}
EXTRA=[
 ("auto_floor","","width:71px","","","","fixed","target"),
 ("auto_border_box","box-sizing:border-box;padding:4px;border:2px solid #222","width:83px","","","","fixed","target"),
 ("auto_content_box","padding:4px;border:2px solid #222","width:83px","","","","fixed","target"),
 ("auto_margin","margin:0 5px","width:83px","","","","fixed","target"),
 ("zero_gap","column-gap:0;row-gap:0","width:88px","","","","fixed","target"),
 ("fixed_clamp","max-width:45px","width:83px","","","","fixed","excluded"),
 ("cap_equal_widest","max-width:52px","width:100px","","","","fixed","target"),
 ("cap_above_widest","max-width:58px","width:100px","","","","fixed","target"),
 ("border_cap_equal_widest","box-sizing:border-box;padding:4px;border:2px solid #222;max-width:64px","width:110px","","","","fixed","target"),
 ("border_cap_below_widest","box-sizing:border-box;padding:4px;border:2px solid #222;max-width:63px","width:110px","","","","fixed","excluded"),
 ("positive_min","min-width:64px","width:83px","","","","fixed","target"),
 ("leaf_clamp","","width:79px","min-width:56px","max-width:42px","","fixed","target"),
 ("overflow_auto","overflow:auto","width:71px","","","","fixed","excluded"),
 ("parent_wrap","","flex-wrap:wrap;width:103px","","","","fixed","excluded"),
 ("parent_reverse","","flex-direction:row-reverse;width:103px","","","","fixed","excluded"),
 ("parent_percentage","","width:60%","","","","fixed","excluded"),
 ("owner_basis","flex-basis:70px","width:103px","","","","fixed","excluded"),
 ("child_grow","","width:103px","flex-grow:1","","","fixed","excluded"),
 ("child_shrink","","width:103px","flex-shrink:0","","","fixed","excluded"),
]
def image_bytes(p):
 with Image.open(p) as im:return im.convert("RGBA").tobytes()
def crop(p,rect):
 with Image.open(p) as im:return im.convert("RGBA").crop(rect)
def wrap_capture(binary,folder,d,case_list,browser):
 wrap.CASES=list(case_list);wrap.VIEW=(960, max(230,((len(case_list)+2)//3)*205+5))
 folder.mkdir(parents=True,exist_ok=True)
 f=(folder/"input.html").resolve();html=wrap.fixture();f.write_text(html)
 actual=wrap.capture(binary,f,folder/"capture",d)
 chromium=wrap.reference(browser,html,folder/"capture",d)
 return actual,chromium,folder/"capture"
def prior_capture(binary,folder,d,case_list,browser):
 prior.VIEW={"width":1020,"height":max(240,8+((len(case_list)+2)//3)*205)}
 folder.mkdir(parents=True,exist_ok=True)
 f=(folder/"input.html").resolve();html=prior.fixture(case_list);f.write_text(html)
 geom,reports=prior.capture(binary,f,folder/"capture",d,case_list)
 chromium=prior.reference(browser,html,folder/"capture",d)
 actual={"geometry":geom,"reports":reports,"health":json.loads((folder/"capture"/"health.json").read_text())}
 return actual,chromium,folder/"capture"
def gate_group(label,caselist,targets,old,new,out,d,browser,legacy=False,scope=None):
 capture=prior_capture if legacy else wrap_capture
 a,ca,ap=capture(old,out/label/"old",d,caselist,browser)
 b,cb,bp=capture(new,out/label/"new",d,caselist,browser)
 assert ca==cb,(label,d,"reference changed")
 assert a["health"]==b["health"],(label,d,"actual health changed")
 assert a["geometry"].keys()==b["geometry"].keys(),(label,d,"actual geometry IDs changed")
 failures=[]
 if scope=="supported":
  if not all(x>0 for x in report_count(a["reports"])):failures.append("missing baseline refusals")
  if any(report_count(b["reports"])):failures.append("candidate supported refusals")
 elif scope in ("excluded","known-clamp"):
  if a["reports"]!=b["reports"]:failures.append("excluded diagnostic order/count")
  if a["geometry"]!=b["geometry"]:failures.append("excluded geometry")
  if image_bytes(ap/"actual.png")!=image_bytes(bp/"actual.png"):failures.append("excluded raw pixels")
 rows=[]
 for i,(name,*_) in enumerate(caselist):
  x,y=(8+(i%3)*340,8+(i//3)*205) if legacy else (5+(i%3)*320,5+(i//3)*205)
  w,h=(302,195) if legacy else (302,188)
  rect=(x*d,y*d,(x+w)*d,(y+h)*d)
  oldcrop,newcrop,refcrop=(crop(p,rect) for p in [ap/"actual.png",bp/"actual.png",bp/"chromium.png"])
  keys=[k for k in ca if k.endswith("_"+name)]
  assert keys
  old_diff=wrap.pixel_diff(oldcrop,refcrop);new_diff=wrap.pixel_diff(newcrop,refcrop)
  exact=all(wrap.same(b["geometry"].get(k),cb[k]) for k in keys)
  row={"name":name,"scope":"target" if name in targets else "control","old_owner":a["geometry"].get("inner_"+name),"new_owner":b["geometry"].get("inner_"+name),"chromium_owner":cb["inner_"+name],"old_diff":old_diff,"new_diff":new_diff,"new_all_geometry_exact":exact}
  rows.append(row)
  if scope=="known-clamp" and (old_diff<=0 or old_diff!=new_diff or not all(report_count(b["reports"]))):failures.append(("known unsupported mismatch or diagnostics unexpectedly lost",row))
  if name in targets:
   if not exact or new_diff!=0:failures.append(("target mismatch",row))
  else:
   if not all(a["geometry"].get(k)==b["geometry"].get(k) for k in keys):failures.append(("control geometry",row))
   if oldcrop.tobytes()!=newcrop.tobytes():failures.append(("control pixels",row))
 print("WRAPPED_FLEX_ACTUAL",label,d,len(caselist),sum(r["scope"]=="target" for r in rows),sum(r["old_diff"] for r in rows),sum(r["new_diff"] for r in rows),report_count(a["reports"]),report_count(b["reports"]))
 return {"rows":rows,"old_reports":a["reports"],"new_reports":b["reports"],"failures":failures}
def main():
 p=argparse.ArgumentParser();p.add_argument("--old",type=Path,required=True);p.add_argument("--new",type=Path,required=True);p.add_argument("--out",type=Path,required=True);x=p.parse_args()
 old,new=x.old.resolve(),x.new.resolve();assert wrap.sha(old)!=wrap.sha(new)
 assert len(ORIGINAL)==39 and len(prior.CASES)==34 and len(EXTRA)==19
 groups=[("original",ORIGINAL,SUPPORTED,False,None),
 ("original-supported",[c for c in ORIGINAL if c[0] in SUPPORTED],SUPPORTED,False,"supported"),
 ("original-excluded",[c for c in ORIGINAL if c[0] not in SUPPORTED],set(),False,"excluded"),
 ("new",EXTRA,{c[0] for c in EXTRA if c[-1]=="target"},False,None),
 ("new-supported",[c for c in EXTRA if c[-1]=="target"],{c[0] for c in EXTRA if c[-1]=="target"},False,"supported"),
 ("new-excluded",[c for c in EXTRA if c[-1]=="excluded"],set(),False,"excluded"),
 ("known-clamped-overflow",[c for c in EXTRA if c[0]=="fixed_clamp"],set(),False,"known-clamp"),
 ("prior34",prior.CASES,{"owner_wrap"},True,None),
 ("prior-wrap",[c for c in prior.CASES if c[0]=="owner_wrap"],{"owner_wrap"},True,"supported"),
 ("prior-other33",[c for c in prior.CASES if c[0]!="owner_wrap"],set(),True,"excluded")]
 x.out.mkdir(parents=True,exist_ok=False)
 summary={"old":wrap.sha(old),"new":wrap.sha(new),"dpr":{}}
 chrome=shutil.which("google-chrome") or shutil.which("chromium");assert chrome
 with sync_playwright() as pw:
  browser=pw.chromium.launch(executable_path=chrome,headless=True)
  for d in (1,2):
   summary["dpr"][str(d)]={}
   for name,cases,targets,legacy,scope in groups:
    summary["dpr"][str(d)][name]=gate_group(name,cases,targets,old,new,x.out/f"d{d}",d,browser,legacy,scope)
  browser.close()
 (x.out/"comparison.json").write_text(json.dumps(summary,indent=2))
 failures=[(d,k,g["failures"]) for d,groups in summary["dpr"].items() for k,g in groups.items() if g["failures"]]
 assert not failures,failures
if __name__=="__main__":main()
