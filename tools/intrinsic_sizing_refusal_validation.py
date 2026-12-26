"""Independent generated CSS intrinsic-sizing diagnostics, no site data.
Compare exact old/new actual release headless and stage-off/on; optionally
observe independent offline Chromium without treating unsupported as passes.
"""
import argparse, hashlib, json, os, re, shutil, subprocess
from collections import Counter
from pathlib import Path
from PIL import Image, ImageChops

VIEW={'width':1000,'height':1740}
CASES=[
 ('block_min','width:min-content','', 'normal'),
 ('block_max','width:max-content','', 'normal'),
 ('block_fit_keyword','width:fit-content','', 'normal'),
 ('block_fit_function','width:fit-content(78px)','', 'normal'),
 ('block_stretch','width:stretch;margin:6px;padding:4px;border:2px solid #333','', 'normal'),
 ('block_height_min','height:min-content','', 'normal'),
 ('block_height_max','height:max-content','', 'normal'),
 ('block_height_fit','height:fit-content','height:auto', 'normal'),
 ('block_height_stretch','height:stretch','height:auto', 'normal'),
 ('block_text_min','width:min-content','', 'text'),
 ('block_text_max','width:max-content','', 'text'),
 ('inline_min','display:inline-block;width:min-content;vertical-align:top','', 'normal'),
 ('inline_fit','display:inline-block;width:fit-content(62px);vertical-align:top','', 'normal'),
 ('flex_width_min','width:min-content','display:flex;align-items:start', 'normal'),
 ('flex_min_width','min-width:min-content;flex:0 1 auto','display:flex;align-items:start', 'normal'),
 ('flex_height_max','height:max-content','display:flex;flex-direction:column;height:auto', 'normal'),
 ('flex_min_height','min-height:min-content;flex:0 1 auto','display:flex;flex-direction:column', 'normal'),
 ('grid_fit','width:fit-content','display:grid;grid-template-columns:1fr', 'normal'),
 ('grid_height_max','height:max-content','display:grid;grid-template-columns:1fr;height:auto', 'normal'),
 ('table_min','width:min-content','', 'table'),
 ('replaced_min','display:block;width:min-content;height:auto','', 'svg'),
 ('replaced_stretch','display:block;width:stretch;height:auto','', 'svg'),
 ('px_control','width:84px;height:36px','', 'normal'),
 ('auto_control','width:auto;height:auto','', 'normal'),
]
KEYWORDS={'MinContent','MaxContent','FitContentKeyword','FitContentFunction','Stretch'}
PROPS={'Width','Height','MinWidth','MinHeight','Other'}
DISPLAY={'BlockFlow','InlineFlow','FlowRoot','Flex','Grid','Table','Internal','None','Contents','Other','Unknown'}

def fixture():
 parts=['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';script-src \'none\'"><style>html,body{margin:0;background:white}.slot{position:absolute;width:300px;height:200px;overflow:hidden;background:#edf0f4;font:14px monospace;line-height:18px}.parent{width:180px;height:118px;background:#dce4ee}.target{background:#21875d} .box{width:76px;height:18px;background:#a84232}.short{width:32px;height:16px;background:#275ca7}</style>']
 for i,(name,style,parent,kind) in enumerate(CASES):
  x,y=10+(i%3)*330,10+(i//3)*215
  if kind=='svg':target=f'<svg class="target" id="{name}" width="44" height="22" viewBox="0 0 44 22" style="{style}"><path d="M0 0H44V22H0Z" fill="#21875d"/></svg>'
  elif kind=='table':target=f'<table class="target" id="{name}" style="{style}"><tr><td><div class="box"></div></td><td><div class="short"></div></td></tr></table>'
  elif kind=='text':target=f'<div class="target" id="{name}" style="{style}">one longer_word alpha</div>'
  else:target=f'<div class="target" id="{name}" style="{style}"><div class="box"></div><div class="short"></div></div>'
  parts.append(f'<div class="slot" style="left:{x}px;top:{y}px"><section class="parent" id="parent_{name}" style="{parent}">{target}</section></div>')
 return '\n'.join(parts)

def digest(p):
 with p.open('rb') as f:return hashlib.file_digest(f,'sha256').hexdigest()

def capture(binary,f,out,d,stage):
 out.mkdir();env=dict(os.environ)
 for k in ('HTTP_PROXY','HTTPS_PROXY','ALL_PROXY','NO_PROXY','http_proxy','https_proxy','all_proxy','no_proxy','RENDER_STAGE_TIMING','RENDER_RASTER_PROFILE'):env.pop(k,None)
 if stage:env['RENDER_STAGE_TIMING']='1'
 cmd=[str(binary),'--url',f.as_uri(),'--proxy','http://127.0.0.1:1','--out',str(out/'actual.png'),'--width',str(VIEW['width']),'--height',str(VIEW['height']),'--dpr',str(d),'--wait-ms','5000','--print-health']
 p=subprocess.run(cmd,env=env,capture_output=True,text=True,timeout=35);(out/'actual.log').write_text(p.stdout+p.stderr)
 assert p.returncode==0 and not re.search(r'FAIL GET https?://',p.stderr)
 h=json.loads(next(l for l in reversed(p.stdout.splitlines()) if l.startswith('{')))
 assert h['ready_state']=='complete' and not h['timed_out'] and h['scripts_executed']==h['scripts_queued']==h['page_fetches']==h['stylesheets_loaded']==h['css_errors']==0
 wanted={x[0] for x in CASES}|{'parent_'+x[0] for x in CASES};rects={}
 for row in h['geometry']:
  n=row.get('id')
  if n in wanted:
   assert n not in rects
   rects[n]=[row[k] for k in ('x','y','width','height')]
 assert set(rects)==wanted
 stable={k:v for k,v in h.items() if k not in ('url','final_url','elapsed_ms','geometry')}
 (out/'health.json').write_text(json.dumps(stable,sort_keys=True));(out/'geometry.json').write_text(json.dumps(rects,sort_keys=True))
 lines=[l for l in p.stderr.splitlines() if l.startswith('stage layout-intrinsic-sizing-refusals:')]
 if not stage:assert not lines
 return stable,rects,lines

def parse_reports(lines):
 rows=[];pattern=r'IntrinsicSizingRefusal \{ property: "([A-Za-z]+)", keyword: "([A-Za-z]+)", definite_basis: (true|false), owner_display: "([A-Za-z]+)", parent_display: "([A-Za-z]+)" \}: (\d+)'
 for line in lines:
  m=re.fullmatch(r'stage layout-intrinsic-sizing-refusals: diagnostics=(\d+) recorded=(\d+) categories=\{(.*)\}',line);assert m,line
  total,recorded=map(int,m.groups()[:2]);raw=m[3];entries=re.findall(pattern,raw)
  # Complete static grammar; no unparsed tail or private fields.
  reconstructed=', '.join(f'IntrinsicSizingRefusal {{ property: "{a}", keyword: "{b}", definite_basis: {c}, owner_display: "{d}", parent_display: "{e}" }}: {f}' for a,b,c,d,e,f in entries)
  assert reconstructed==raw
  counts=[]
  for prop,keyword,basis,owner,parent,count in entries:
   assert prop in PROPS and keyword in KEYWORDS and owner in DISPLAY and parent in DISPLAY
   counts.append({'property':prop,'keyword':keyword,'definite_basis':basis=='true','owner_display':owner,'parent_display':parent,'count':int(count)})
  assert total==recorded==sum(x['count'] for x in counts)
  rows.append({'diagnostics':total,'categories':counts})
 return rows

def capture_reference(browser,html,out,d):
 context=browser.new_context(viewport=VIEW,device_scale_factor=d,service_workers="block")
 context.route("**/*",lambda route:route.abort())
 page=context.new_page();page.set_content(html)
 r=page.locator("[id]").evaluate_all("nodes=>Object.fromEntries(nodes.map(n=>{const r=n.getBoundingClientRect();return [n.id,n.getClientRects().length?[r.x,r.y,r.width,r.height]:null]}))")
 page.screenshot(path=str(out/"chromium.png"));context.close()
 assert r["px_control"][2:]==[84,36]
 with Image.open(out/"chromium.png") as im:
  assert any(lo!=hi for lo,hi in im.convert("RGB").getextrema())
 return r

def rgba(p):
 with Image.open(p) as im:return im.convert('RGBA').tobytes()
def main():
 a=argparse.ArgumentParser();a.add_argument('--base',type=Path,required=True);a.add_argument('--candidate',type=Path,required=True);a.add_argument('--out',type=Path,required=True);a=a.parse_args();a.out.mkdir(parents=True,exist_ok=False);f=(a.out/'fixture.html').resolve();f.write_text(fixture());sha={'base':digest(a.base),'candidate':digest(a.candidate)};assert sha['base']!=sha['candidate'];res={'binary_sha256':sha,'cases':len(CASES)}
 from playwright.sync_api import sync_playwright
 chrome=shutil.which('google-chrome') or shutil.which('chromium');assert chrome
 pw=sync_playwright().start();browser=pw.chromium.launch(executable_path=chrome,headless=True)
 for d in (1,2):
  out=a.out/f'd{d}';out.mkdir();base=capture(a.base.resolve(),f,out/'base',d,True);candidate=capture(a.candidate.resolve(),f,out/'candidate',d,True);off=capture(a.candidate.resolve(),f,out/'candidate-off',d,False)
  assert not base[2] and candidate[2] and not off[2]
  assert base[:2]==candidate[:2]==off[:2]
  assert rgba(out/'base/actual.png')==rgba(out/'candidate/actual.png')==rgba(out/'candidate-off/actual.png')
  reports=parse_reports(candidate[2]);observed={c['keyword'] for r in reports for c in r['categories']};assert KEYWORDS<=observed,(observed,reports)
  assert {c['definite_basis'] for r in reports for c in r['categories']}=={False,True}
  assert {'Width','Height'}<={c['property'] for r in reports for c in r['categories']}
  ref=capture_reference(browser,f.read_text(),out,d);assert set(ref)==set(candidate[1])
  mismatches=[n for n,*_ in CASES if ref[n] is None or any(abs(a-b)>=0.05 for a,b in zip(ref[n],candidate[1][n]))]
  res[str(d)]={'reports':reports,'geometry_count':len(candidate[1]),'raw_exact':True,'health_exact':True,'independent_chromium_geometry':ref,'geometry_mismatches':mismatches};print('INTRINSIC_DIAGNOSTIC',d,'cases',len(CASES),'geometry',len(candidate[1]),'reports',reports,'reference_mismatches',mismatches)
 browser.close();pw.stop()
 (a.out/'summary.json').write_text(json.dumps(res,indent=2))
if __name__=='__main__':main()
