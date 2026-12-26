"""Recheck actual external root correction and unchanged inline semantics after stroke.
Exact former public-neutral 22 cases plus independent external/inline stroke cases.
The scoped baseline is the already-correct external SVG master.
"""
import argparse,base64,hashlib,json,os,re,shutil,subprocess,sys
from pathlib import Path
from PIL import Image
from playwright.sync_api import sync_playwright
from svg_stroke_differential import path
FIXED={'img_default','img_slice','img_align','img_outside','img_origin','img_invalid','img_contain'}

def digest(p):
 with p.open('rb') as f:return hashlib.file_digest(f,'sha256').hexdigest()
def source_fixture(root):
 subprocess.run([sys.executable,str(Path(__file__).with_name('svg_root_neutral_fixture.py')),str(root)],check=True)
 rows=json.loads((root/'cases.json').read_text());assert len(rows)==22
 return rows,(520,640)
def extra_fixture(root):
 root.mkdir(parents=True,exist_ok=False)
 p=path(64);rows=[('external_stroke_meet','img',None,'0 0 128 128',f'<path d="{p}" fill="none" stroke="#2468ac" stroke-width="6"/>'),('external_stroke_slice','img','xMidYMid slice','0 0 128 128',f'<path d="{p}" fill="none" stroke="#2468ac" stroke-width="6" stroke-opacity="0.45"/>'),('external_stroke_none','img','none','0 0 128 128',f'<path d="{p}" fill="none" stroke="#2468ac" stroke-width="6"/>'),('external_stroke_align','img','xMaxYMin meet','0 0 128 128',f'<path d="{p}" fill="none" stroke="#2468ac" stroke-width="6"/>'),('external_stroke_origin','img',None,'5 7 128 128',f'<path d="{p}" fill="none" stroke="#2468ac" stroke-width="6"/>'),('external_stroke_gradient_clip','img',None,'0 0 128 128',f'<defs><linearGradient id="g"><stop stop-color="#2468ac"/><stop offset="1" stop-color="#a64a55"/></linearGradient><clipPath id="c"><rect x="0" y="0" width="100" height="128"/></clipPath></defs><path d="{p}" fill="none" stroke="url(#g)" stroke-width="6" clip-path="url(#c)"/>'),('inline_stroke_meet','inline',None,'0 0 128 128',f'<path d="{p}" fill="none" stroke="#2468ac" stroke-width="6"/>'),('inline_stroke_slice','inline','xMidYMid slice','0 0 128 128',f'<path d="{p}" fill="none" stroke="#2468ac" stroke-width="6" stroke-opacity="0.45"/>')]
 html=['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';img-src data:;script-src \'none\'"><style>html,body{margin:0;padding:0;background:#fff}img,svg{display:block;position:absolute;border:0;padding:0;margin:0}</style>'];manifest=[]
 for i,(name,kind,par,vb,body) in enumerate(rows):
  x=8+(i%2)*280;y=8+(i//2)*150;w,h=256,128
  style=f'left:{x}px;top:{y}px;width:{w}px;height:{h}px;'
  attrs=f'xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="{vb}"'+(f' preserveAspectRatio="{par}"' if par is not None else '')
  if kind=='img':
   raw=f'<svg {attrs}>{body}</svg>';enc=base64.b64encode(raw.encode()).decode();html.append(f'<img id="{name}" style="{style}" src="data:image/svg+xml;base64,{enc}">')
  else:html.append(f'<svg id="{name}" style="{style}" {attrs}>{body}</svg>')
  manifest.append({'id':name,'kind':kind,'x':x,'y':y,'w':w,'h':h})
 (root/'fixture.html').write_text('\n'.join(html)+'\n');(root/'cases.json').write_text(json.dumps(manifest,indent=2))
 return manifest,(560,620)
def declared_reference_edge(ref,x,y):
 center=ref.getpixel((x,y))
 return any(ref.getpixel((nx,ny))!=center for nx in range(max(0,x-1),min(ref.width,x+2)) for ny in range(max(0,y-1),min(ref.height,y+2)))
def stats(ref,image,box):
 mismatches=nonedge=0;rp,ip=ref.load(),image.load()
 for y in range(box[1],box[3]):
  for x in range(box[0],box[2]):
   if rp[x,y]!=ip[x,y]:
    mismatches+=1
    if not declared_reference_edge(ref,x,y):nonedge+=1
 return {'diff':mismatches,'nonedge_diff':nonedge,'pixels':(box[2]-box[0])*(box[3]-box[1])}
def capture_engine(binary,root,d,viewport,label,expected_images):
 env=dict(os.environ)
 for key in ('HTTP_PROXY','HTTPS_PROXY','ALL_PROXY','NO_PROXY','http_proxy','https_proxy','all_proxy','no_proxy','RENDER_RASTER_PROFILE','RENDER_STAGE_TIMING'):env.pop(key,None)
 env['RENDER_STAGE_TIMING']='1';w,h=viewport
 p=subprocess.run([str(binary),'--url',(root/'fixture.html').resolve().as_uri(),'--proxy','http://127.0.0.1:1','--width',str(w),'--height',str(h),'--dpr',str(d),'--wait-ms','10000','--out',str(root/f'{label}-{d}.png'),'--print-health'],env=env,capture_output=True,text=True,timeout=30)
 (root/f'{label}-{d}.log').write_text(p.stderr);assert p.returncode==0 and 'FAIL GET http' not in p.stderr
 h=json.loads(next(l for l in reversed(p.stdout.splitlines()) if l.startswith('{')));(root/f'{label}-{d}.json').write_text(json.dumps(h,indent=2));assert h['ready_state']=='complete' and not h['timed_out'] and h['images_failed']==0 and h['images_loaded']>=expected_images
 assert all(h[k]==0 for k in ('stylesheets_loaded','css_errors','scripts_executed','scripts_queued','scripts_failed','scripts_threw','page_fetches','navigations'))
 geo={r['id']:[r[k] for k in ('x','y','width','height')] for r in h['geometry'] if r['id']}
 stable={k:v for k,v in h.items() if k not in ('url','final_url','elapsed_ms','geometry')}
 stage=[l for l in p.stderr.splitlines() if l.startswith(('stage inline-svg-plan:','stage inline-svg-reuse:','stage inline-svg-used-size:','stage inline-svg-plan-result:'))];used=[list(map(int,m)) for m in re.findall(r'stage inline-svg-used-size: icons=(\d+) legacy_pixels=(\d+) actual_pixels=(\d+)',p.stderr)]
 return geo,stable,stage,used
def capture_reference(browser,root,d,viewport,rows):
 w,h=viewport;ctx=browser.new_context(viewport={'width':w,'height':h},device_scale_factor=d,service_workers='block');ctx.route('**/*',lambda route:route.abort());p=ctx.new_page();p.set_content((root/'fixture.html').read_text(),wait_until='load')
 ids=[c['id'] for c in rows];geo=p.evaluate('ids=>Object.fromEntries(ids.map(id=>{const r=document.getElementById(id).getBoundingClientRect();return [id,[r.x,r.y,r.width,r.height]]}))',ids)
 images=p.locator('img').evaluate_all('nodes=>nodes.map(n=>[n.id,n.complete,n.naturalWidth,n.naturalHeight])');assert len(images)==sum(c['kind']=='img' for c in rows) and all(r[1] and r[2]>0 and r[3]>0 for r in images)
 p.screenshot(path=str(root/f'chrome-{d}.png'));ctx.close();return geo,images

def run_case(old,new,root,rows,viewport,browser,prior):
 out=[];expected={c['id']:[c[k] for k in ('x','y','w','h')] for c in rows};nimg=sum(c['kind']=='img' for c in rows)
 for d in (1,2):
  ref_geo,images=capture_reference(browser,root,d,viewport,rows)
  a,ah,ap,au=capture_engine(old,root,d,viewport,'old',nimg)
  b,bh,bp,bu=capture_engine(new,root,d,viewport,'new',nimg)
  assert a==b and {k:a.get(k) for k in expected}==ref_geo==expected,(d,a,b,ref_geo,expected)
  assert ah==bh and ap==bp and au==bu,(d,ah,bh,ap,bp,au,bu)
  if prior:assert any(v[0]>=1 for v in au),(d,au)
  with Image.open(root/f'old-{d}.png') as ai,Image.open(root/f'new-{d}.png') as bi,Image.open(root/f'chrome-{d}.png') as ci:
   old_rgba,new_rgba,chrome=ai.convert('RGBA'),bi.convert('RGBA'),ci.convert('RGB');assert old_rgba.size==new_rgba.size==chrome.size==(viewport[0]*d,viewport[1]*d)
   assert old_rgba.tobytes()==new_rgba.tobytes(),(d,'external+legacy full raw changed')
   old_rgb=old_rgba.convert('RGB');records=[]
   for c in rows:
    name=c['id'];x,y,w,h=expected[name];box=(x*d,y*d,(x+w)*d,(y+h)*d);s=stats(chrome,old_rgb,box)
    old_nonwhite=sum(px!=(255,255,255) for px in old_rgb.crop(box).get_flattened_data())
    chrome_nonwhite=sum(px!=(255,255,255) for px in chrome.crop(box).get_flattened_data())
    known_unsupported=prior and name=='inline_origin' and d==2
    if known_unsupported:
     # Actual identical baseline/candidate blank viewport; not a passing Chrome result.
     assert old_nonwhite==0 and chrome_nonwhite==6400,(name,d,old_nonwhite,chrome_nonwhite)
    else:assert old_nonwhite>0 and chrome_nonwhite>0,(name,d,'painted nonwhite actual stroke/root shape')
    if prior:
     if name in FIXED:
      assert (s['diff']==0 if d==1 else s['nonedge_diff']==0),(name,d,s)
     if name=='img_none':assert s['diff']==0 if d==1 else s['diff']>0 and s['nonedge_diff']==0,(name,d,s)
     if name=='inline_css_shrink':assert s['diff']==0,(name,d,s)
    # All controls, including known object-fit cover/inline limitations, retain the exact engine bytes.
    records.append({'id':name,'chrome_diff':s,'geometry':expected[name],'engine_raw_exact':True,'baseline_known_unsupported':known_unsupported,'engine_nonwhite_pixels':old_nonwhite,'chrome_nonwhite_pixels':chrome_nonwhite})
   assert any(r['chrome_diff']['pixels']>0 for r in records)
  out.append({'dpr':d,'cases':records,'old_new_raw_exact':True,'used_size':au,'image_ready':images,'health':ah,'plan':ap});print('EXTERNAL_STROKE_COMBINED',len(rows),d,'exact old/new',True,'used',au,'fixed_nonedge',sum(r['chrome_diff']['nonedge_diff'] for r in records if r['id'] in FIXED))
 return out

def main():
 p=argparse.ArgumentParser();p.add_argument('--old',type=Path,required=True);p.add_argument('--new',type=Path,required=True);p.add_argument('--out',type=Path,required=True);x=p.parse_args();old,new=x.old.resolve(),x.new.resolve();assert digest(old)!=digest(new);chrome=shutil.which('google-chrome') or shutil.which('chromium');assert chrome
 x.out.mkdir(parents=True,exist_ok=False)
 prior=x.out/'root22';rows,viewport=source_fixture(prior);extra=x.out/'stroke8';er,ev=extra_fixture(extra)
 with sync_playwright() as pw:
  browser=pw.chromium.launch(executable_path=chrome,headless=True)
  report={'old_sha256':digest(old),'new_sha256':digest(new),'root22':run_case(old,new,prior,rows,viewport,browser,True),'stroke8':run_case(old,new,extra,er,ev,browser,False)};browser.close()
 (x.out/'comparison.json').write_text(json.dumps(report,indent=2));assert len(report['root22'])==len(report['stroke8'])==2
if __name__=='__main__':main()
