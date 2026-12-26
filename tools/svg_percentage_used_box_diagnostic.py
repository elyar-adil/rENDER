"""Independent neutral SVG percentage sizing diagnostic, no site data.
Only generated HTML, explicit no-network proxy or abort-all Chromium routing.
Measure layout and solid samples separately; no eligibility or source change.
"""
import argparse, hashlib, json, os, re, shutil, subprocess
from pathlib import Path
from PIL import Image, ImageChops

VIEWPORT={'width':1020,'height':3090}
# name, SVG style, presentation attributes, parent style, viewBox
# Definite 240x180 parent by default; each slot isolated from other cases.
CASES=[
 ('block_percent_both','display:block;width:50%;height:50%','','','0 0 80 60'),
 ('block_percent_nonratio','display:block;width:75%;height:25%','','','0 0 80 60'),
 ('block_percent_fraction','display:block;width:33%;height:33%','','','0 0 80 60'),
 ('block_small_parent','display:block;width:25%;height:25%','','width:96px;height:72px','0 0 320 240'),
 ('block_parent_percent_definite','display:block;width:50%;height:50%','','width:80%;height:80%','0 0 80 60'),
 ('block_parent_height_auto','display:block;width:50%;height:50%','','height:auto','0 0 80 60'),
 ('block_parent_width_auto','display:block;width:50%;height:50%','','width:auto','0 0 80 60'),
 ('block_both_parent_auto','display:block;width:50%;height:50%','','width:auto;height:auto','0 0 80 60'),
 ('block_parent_shrink','display:block;width:50%;height:50%','','display:inline-block;width:auto;height:180px','0 0 80 60'),
 ('block_attrs_both','display:block','width="50%" height="50%"','','0 0 80 60'),
 ('attrs_height_auto_parent','display:block','width="50%" height="50%"','height:auto','0 0 80 60'),
 ('attrs_css_override_both','display:block;width:40px;height:30px','width="50%" height="50%"','','0 0 80 60'),
 ('attrs_css_override_one','display:block;width:40px','width="50%" height="50%"','','0 0 80 60'),
 ('attrs_css_auto_override','display:block;width:auto;height:auto','width="50%" height="50%"','','0 0 80 60'),
 ('author_class_both','display:block','','','0 0 80 60'),
 ('inline_percent_both','display:inline;vertical-align:top;width:50%;height:50%','','','0 0 80 60'),
 ('ua_percent_both','vertical-align:top;width:50%;height:50%','','','0 0 80 60'),
 ('inline_block_percent_both','display:inline-block;vertical-align:top;width:50%;height:50%','','','0 0 80 60'),
 ('flex_percent_both','width:50%;height:50%','','display:flex;align-items:start','0 0 80 60'),
 ('flex_indefinite_height','width:50%;height:50%','','display:flex;align-items:start;height:auto','0 0 80 60'),
 ('grid_percent_both','width:50%;height:50%','','display:grid;grid-template-columns:1fr;grid-template-rows:1fr;align-items:start','0 0 80 60'),
 ('grid_indefinite_height','width:50%;height:50%','','display:grid;grid-template-columns:1fr;height:auto;align-items:start','0 0 80 60'),
 ('absolute_percent_both','position:absolute;left:6px;top:9px;width:50%;height:50%','','position:relative','0 0 80 60'),
 ('relative_percent_both','position:relative;left:4px;top:3px;display:block;width:50%;height:50%','','','0 0 80 60'),
 ('percent_content_box','display:block;width:50%;height:50%;padding:4px;border:2px solid #303030;box-sizing:content-box','','padding:7px;border:3px solid #303030','0 0 80 60'),
 ('percent_border_box','display:block;width:50%;height:50%;padding:4px;border:2px solid #303030;box-sizing:border-box','','','0 0 80 60'),
 ('percent_minmax','display:block;width:50%;height:50%;max-width:72px;min-height:108px','','','0 0 80 60'),
 ('percent_no_viewbox','display:block;width:50%;height:50%','','',''),
 ('percent_none_aspect','display:block;width:75%;height:25%','preserveAspectRatio="none"','','0 0 80 60'),
 ('percent_hidden','display:none;width:50%;height:50%','','','0 0 80 60'),
 ('percent_visibility_hidden','display:block;visibility:hidden;width:50%;height:50%','','','0 0 80 60'),
 ('percent_nested','display:block;width:50%;height:50%','','','0 0 80 60'),
 ('percent_overflow_clip','display:block;width:75%;height:75%','','width:64px;height:48px;overflow:hidden','0 0 80 60'),
 ('percent_zero','display:block;width:0%;height:50%','','','0 0 80 60'),
 # Independent stylesheet-only geometry controls: no inline SVG style attribute.
 ('sheet_small_aligned',None,'','width:96px;height:72px','0 0 320 240'),
 ('sheet_large_aligned',None,'','width:128px;height:96px','0 0 512 384'),
 ('sheet_fractional',None,'','width:101px;height:79px','0 0 320 240'),
 ('sheet_aspect_mismatch',None,'','width:96px;height:96px','0 0 320 240'),
 ('sheet_transform_ancestor',None,'','width:96px;height:72px;transform:translateX(2px)','0 0 320 240'),
 ('sheet_hidden',None,'','display:none;width:96px;height:72px','0 0 320 240'),
 ('sheet_no_saving',None,'','width:120px;height:90px','0 0 80 60'),
 ('sheet_indefinite_height',None,'','width:96px;height:auto','0 0 320 240'),
 # Separate logical-size controls; unsupported logical mapping must not be
 # implemented as an incidental side effect of fixing physical percentages.
 ('logical_both_percent','display:block;inline-size:50%;block-size:50%','','','0 0 80 60'),
 ('logical_overrides_physical','display:block;width:60%;height:60%;inline-size:50%;block-size:50%','','','0 0 80 60'),
]
# Independent simple positive control expectations, not a claim about complex layout.
EXPECTED={'block_percent_both':(120,90),'block_percent_nonratio':(180,45),'block_small_parent':(24,18),'block_attrs_both':(120,90),'attrs_css_override_both':(40,30),'attrs_css_override_one':(40,90),'author_class_both':(120,90),'inline_percent_both':(120,90),'ua_percent_both':(120,90),'inline_block_percent_both':(120,90),'absolute_percent_both':(120,90),'relative_percent_both':(120,90),'percent_content_box':(132,102),'percent_border_box':(120,90),'percent_minmax':(72,108),'percent_no_viewbox':(120,90),'percent_none_aspect':(180,45),'percent_visibility_hidden':(120,90),'percent_nested':(120,90),'percent_overflow_clip':(48,36),'percent_zero':(0,90)}

def fixture():
 parts=['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';script-src \'none\'"><style>html,body{margin:0;background:white} .slot{position:absolute;width:300px;height:200px;overflow:hidden;background:#eef1f5;font-size:12px;line-height:16px}.parent{width:240px;height:180px;background:#e1e7ef} #author_class_both{width:50%;height:50%} svg[id^=sheet_]{display:block;width:50%;height:50%} #sheet_fractional{width:33%;height:33%} svg{color:#006f63}</style>']
 for i,(n,style,attrs,parent,view) in enumerate(CASES):
  x,y=10+(i%3)*340,10+(i//3)*205
  vb=f'viewBox="{view}"' if view else ''
  shape='<path d="M0 0H512V384H0Z" fill="currentColor"/>' if n.startswith('sheet_') else '<path d="M0 0H80V60H0Z" fill="currentColor"/>' if view else '<rect width="100%" height="100%" fill="currentColor"/>'
  if n=='percent_nested':shape='<svg id="nested_inner" x="25%" y="25%" width="50%" height="50%" viewBox="0 0 40 30"><path d="M0 0H40V30H0Z" fill="currentColor"/></svg>'
  sty=f'style="{style}"' if style is not None else ''
  parts.append(f'<div class="slot" style="left:{x}px;top:{y}px"><section class="parent" id="parent_{n}" style="{parent}"><svg id="{n}" {vb} {attrs} {sty}>{shape}</svg></section></div>')
 return '\n'.join(parts)

def normalize(h):
 wanted={r[0] for r in CASES}|{'parent_'+r[0] for r in CASES}|{'nested_inner'}; seen={}
 for row in h['geometry']:
  i=row.get('id')
  if i in wanted:
   assert i not in seen
   seen[i]=[row[k] for k in ('x','y','width','height')]
 return {n:seen.get(n) for n in sorted(wanted)}

def capture_actual(binary,f,out,scale):
 out.mkdir();env=dict(os.environ)
 for key in ('HTTP_PROXY','HTTPS_PROXY','ALL_PROXY','NO_PROXY','http_proxy','https_proxy','all_proxy','no_proxy','RENDER_RASTER_PROFILE'):env.pop(key,None)
 env['RENDER_STAGE_TIMING']='1'
 args=[str(binary),'--url',f.as_uri(),'--proxy','http://127.0.0.1:1','--out',str(out/'actual.png'),'--width',str(VIEWPORT['width']),'--height',str(VIEWPORT['height']),'--dpr',str(scale),'--wait-ms','5000','--print-health']
 r=subprocess.run(args,env=env,capture_output=True,text=True,timeout=35);(out/'actual.log').write_text(r.stdout+r.stderr)
 assert r.returncode==0 and not re.search(r'FAIL GET https?://',r.stderr)
 h=json.loads(next(l for l in reversed(r.stdout.splitlines()) if l.startswith('{')))
 assert h['ready_state']=='complete' and not h['timed_out'] and h['scripts_executed']==h['scripts_queued']==h['page_fetches']==h['stylesheets_loaded']==h['css_errors']==0
 (out/'health.json').write_text(json.dumps({k:v for k,v in h.items() if k not in ('url','final_url','elapsed_ms','geometry')},sort_keys=True))
 return normalize(h)

def capture_reference(browser,html,out,scale):
 c=browser.new_context(viewport=VIEWPORT,device_scale_factor=scale,service_workers='block');c.route('**/*',lambda r:r.abort());p=c.new_page();p.set_content(html)
 result=p.locator('svg[id],section[id]').evaluate_all('nodes=>Object.fromEntries(nodes.map(n=>{const r=n.getBoundingClientRect();return [n.id,n.getClientRects().length?[r.x,r.y,r.width,r.height]:null]}))')
 p.screenshot(path=str(out/'chromium.png'));c.close();return result

def same(a,b):return a is b if a is None or b is None else all(abs(x-y)<0.05 for x,y in zip(a,b))
def samples(path,boxes,scale):
 with Image.open(path) as im:
  im=im.convert('RGBA');assert im.size==(VIEWPORT['width']*scale,VIEWPORT['height']*scale)
  result={}
  for name,*_ in CASES:
   r=boxes.get(name)
   if r is None or r[2]<=0 or r[3]<=0:result[name]=None;continue
   x,y,w,h=r;pts=[(x+w*.5,y+h*.5),(x+w*.25,y+h*.25),(x+w*.75,y+h*.75)]
   result[name]=[list(im.getpixel((int(a*scale),int(b*scale)))) if 0<=int(a*scale)<im.width and 0<=int(b*scale)<im.height else None for a,b in pts]
  return result

def main():
 p=argparse.ArgumentParser();p.add_argument('--binary',type=Path,required=True);p.add_argument('--out',type=Path,required=True);p.add_argument('--local-only',action='store_true');a=p.parse_args();a.out.mkdir(parents=True,exist_ok=False);f=(a.out/'fixture.html').resolve();html=fixture();f.write_text(html)
 result={'scope':'generic independently authored cases; local-only expected values are analytic, not Chromium evidence','primary_cases':34,'stylesheet_controls':8,'logical_controls':2,'cases':len(CASES),'sha256':hashlib.file_digest(a.binary.open('rb'),'sha256').hexdigest()}
 if not a.local_only:
  from playwright.sync_api import sync_playwright
  chrome=shutil.which('google-chrome') or shutil.which('chromium');assert chrome
  pw=sync_playwright().start();browser=pw.chromium.launch(executable_path=chrome,headless=True)
 try:
  for scale in (1,2):
   out=a.out/f'd{scale}';actual=capture_actual(a.binary.resolve(),f,out,scale);solid=samples(out/'actual.png',actual,scale)
   row={'actual':actual,'actual_samples':solid,'analytic_controls':{n:{'actual':actual[n],'expected':v,'size_match':actual[n] is not None and same(actual[n][2:],list(v))} for n,v in EXPECTED.items()}}
   if not a.local_only:
    ref=capture_reference(browser,html,out,scale);assert set(ref)==set(actual)
    rs=samples(out/'chromium.png',ref,scale)
    row.update(reference=ref,reference_samples=rs,matched=[n for n,*_ in CASES if same(actual[n],ref[n])],matched_parent=[n for n,*_ in CASES if same(actual['parent_'+n],ref['parent_'+n])],solid_matches=[n for n,*_ in CASES if solid[n] is not None and solid[n]==rs[n]])
    # Two unambiguous positive reference controls ensure non-vacuous capture.
    assert same(ref['block_percent_both'][2:],[120,90]) and same(ref['attrs_css_override_both'][2:],[40,30])
    assert rs['block_percent_both'][0]==[0,111,99,255] and rs['attrs_css_override_both'][0]==[0,111,99,255]
    row['analytic_vs_reference']={n:{'reference':ref[n],'expected':v,'size_match':ref[n] is not None and same(ref[n][2:],list(v))} for n,v in EXPECTED.items()}
    row['groups']={name:{'cases':len(group),'geometry_matches':sum(n in row['matched'] for n in group),'solid_matches':sum(n in row['solid_matches'] for n in group)} for name,group in [('primary34',[n for n,*_ in CASES[:34]]),('stylesheet8',[n for n,*_ in CASES[34:42]]),('logical2',[n for n,*_ in CASES[42:]])]}
    with Image.open(out/'actual.png') as ai,Image.open(out/'chromium.png') as ci:
     x,y=ai.convert('RGBA'),ci.convert('RGBA');assert x.size==y.size
     diff=ImageChops.difference(x,y);mask=diff.getchannel(0)
     for channel in range(1,4):mask=ImageChops.lighter(mask,diff.getchannel(channel))
     row['raw_pixel_differences']={'different':x.width*x.height-mask.histogram()[0],'total':x.width*x.height}
    print('actual reference DPR',scale,'groups',row['groups'],'raw pixels',row['raw_pixel_differences']);print('geometry differences',[(n,actual[n],ref[n]) for n,*_ in CASES if n not in row['matched']]);print('analytic deviations from independent Chromium',[(n,v) for n,v in row['analytic_vs_reference'].items() if not v['size_match']])
   result[str(scale)]=row
 finally:
  if not a.local_only:browser.close();pw.stop()
 result['actual_dpr_changes']=[n for n,*_ in CASES if not same(result['1']['actual'][n],result['2']['actual'][n])]
 if not a.local_only:result['reference_dpr_changes']=[n for n,*_ in CASES if not same(result['1']['reference'][n],result['2']['reference'][n])]
 (a.out/'comparison.json').write_text(json.dumps(result,indent=2));print('neutral',len(CASES),'DPR changed',result['actual_dpr_changes']);print('analytic matches',{str(d):sum(x['size_match'] for x in result[str(d)]['analytic_controls'].values()) for d in (1,2)})
if __name__=='__main__':main()
