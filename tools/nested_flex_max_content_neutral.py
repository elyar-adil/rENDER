"""Independent generated nested flex max-content used-width controls.
No site data or network; file-only actual and independent abort-all Chromium.
"""
import argparse,hashlib,json,os,re,shutil,subprocess
from pathlib import Path
from PIL import Image,ImageChops
VIEW={'width':1020,'height':2100}
# name, owner style overrides, parent style overrides, child A/B overrides,
# content pattern, candidate-scope class. Candidate scopes are reviewed
# independently after actual Chromium proof; exclusions never become passes.
CASES=[
 ('row_fixed','', '', '', '', 'fixed','simple'),
 ('row_reverse','flex-direction:row-reverse','', '', '', 'fixed','simple'),
 ('column_fixed','flex-direction:column;row-gap:7px','', '', '', 'fixed','simple'),
 ('column_reverse','flex-direction:column-reverse;row-gap:7px','', '', '', 'fixed','simple'),
 ('parent_column','', 'flex-direction:column;align-items:flex-start', '', '', 'fixed','simple'),
 ('parent_indefinite','', 'display:inline-flex;width:auto', '', '', 'fixed','basis'),
 ('narrow_shrink','min-width:0','width:94px','', '', 'fixed','outer'),
 ('narrow_no_shrink','flex-shrink:0','width:94px','', '', 'fixed','outer'),
 ('grow_owner','flex-grow:1','width:190px','', '', 'fixed','outer'),
 ('owner_border_box','box-sizing:border-box;padding:4px;border:2px solid #333','', '', '', 'fixed','box'),
 ('owner_min','min-width:114px','', '', '', 'fixed','outer'),
 ('owner_max','max-width:60px','', '', '', 'fixed','outer'),
 ('owner_margin','margin:0 5px','', '', '', 'fixed','box'),
 ('child_border_box','', '', 'box-sizing:border-box;padding:3px;border:2px solid #333', '', 'fixed','box'),
 ('child_content_box','', '', 'padding:3px;border:2px solid #333', '', 'fixed','box'),
 ('child_margins','', '', 'margin:0 4px','margin-left:auto', 'fixed','box'),
 ('child_min_max','', '', 'min-width:48px','max-width:36px', 'fixed','constraints'),
 ('child_flex_factors','', '', 'flex-grow:2;flex-shrink:0','flex-grow:1', 'fixed','constraints'),
 ('inline_flex_owner','display:inline-flex','', '', '', 'fixed','simple'),
 ('anonymous_text','', '', '', '', 'text','text'),
 ('child_unbreakable','', '', 'width:auto','', 'child_text','text'),
 ('child_breakable','', '', 'width:auto','', 'child_breakable','fallback'),
 ('child_percent','', '', 'width:50%','', 'fixed','fallback'),
 ('gap_percent','column-gap:10%','', '', '', 'fixed','fallback'),
 ('child_basis_override','', '', 'flex-basis:52px','', 'fixed','fallback'),
 ('owner_wrap','flex-wrap:wrap','', '', '', 'fixed','fallback'),
 ('owner_vertical','writing-mode:vertical-rl','', '', '', 'fixed','fallback'),
 ('owner_not_nested','','display:block','', '', 'fixed','fallback'),
 ('owner_min_content','width:min-content','', '', '', 'fixed','fallback'),
 ('column_border_box','flex-direction:column;box-sizing:border-box;padding:4px;border:2px solid #333','', '', '', 'fixed','box'),
 ('owner_basis_override','flex-basis:60px','', '', '', 'fixed','fallback'),
 ('child_negative_margin','', '', 'margin-left:-4px','', 'fixed','fallback'),
 ('owner_percent_constraint','min-width:60%','', '', '', 'fixed','fallback'),
 ('child_fixed_nonempty','', '', '', '', 'child_text','fallback'),
]

def fixture(cases=CASES):
 parts=['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';script-src \'none\'"><style>html,body{margin:0;background:white}.slot{position:absolute;width:302px;height:195px;overflow:hidden;background:#edf1f5;font:12px monospace;line-height:16px}.outer{display:flex;width:156px;height:112px;align-items:start;background:#dce7ef}.inner{display:flex;width:max-content;align-items:start;column-gap:6px;background:#217652}.a{display:block;width:32px;height:20px;background:#b74736}.b{display:block;width:44px;height:24px;background:#255fa4}.sib{flex:none;width:29px;height:18px;background:#c9a23b}</style>']
 for i,(name,owner,parent,astyle,bstyle,kind,group) in enumerate(cases):
  x,y=8+(i%3)*340,8+(i//3)*205
  atext='ABC' if kind=='child_text' else 'alpha beta' if kind=='child_breakable' else ''
  a=f'<div class="a" id="a_{name}" style="{astyle}">{atext}</div>'
  if kind=='text':a='ABC'
  b=f'<div class="b" id="b_{name}" style="{bstyle}"></div>'
  parts.append(f'<div class="slot" style="left:{x}px;top:{y}px"><section class="outer" id="outer_{name}" style="{parent}"><div class="inner" id="inner_{name}" style="{owner}">{a}{b}</div><div class="sib" id="sibling_{name}"></div></section></div>')
 return '\n'.join(parts)

def digest(p):
 with p.open('rb') as f:return hashlib.file_digest(f,'sha256').hexdigest()

def capture(binary,f,out,d,cases=CASES):
 out.mkdir();env=dict(os.environ)
 for k in ('HTTP_PROXY','HTTPS_PROXY','ALL_PROXY','NO_PROXY','http_proxy','https_proxy','all_proxy','no_proxy','RENDER_RASTER_PROFILE'):env.pop(k,None)
 env['RENDER_STAGE_TIMING']='1'
 cmd=[str(binary),'--url',f.as_uri(),'--proxy','http://127.0.0.1:1','--out',str(out/'actual.png'),'--width',str(VIEW['width']),'--height',str(VIEW['height']),'--dpr',str(d),'--wait-ms','5000','--print-health']
 p=subprocess.run(cmd,env=env,capture_output=True,text=True,timeout=30);(out/'actual.log').write_text(p.stdout+p.stderr)
 assert p.returncode==0 and not re.search(r'FAIL GET https?://',p.stderr)
 h=json.loads(next(l for l in reversed(p.stdout.splitlines()) if l.startswith('{')))
 assert h['ready_state']=='complete' and not h['timed_out'] and h['scripts_executed']==h['scripts_queued']==h['page_fetches']==h['stylesheets_loaded']==h['css_errors']==0
 rects={}
 for row in h['geometry']:
  n=row.get('id')
  if n and any(n.startswith(q) for q in ('outer_','inner_','a_','b_','sibling_')):
   assert n not in rects,n
   rects[n]=[row[k] for k in ('x','y','width','height')]
 required={f'{prefix}_{case[0]}' for case in cases for prefix in ('inner','outer','b','sibling')}
 assert required<=rects.keys(),required-rects.keys()
 stable={k:v for k,v in h.items() if k not in ('url','final_url','elapsed_ms','geometry')};(out/'health.json').write_text(json.dumps(stable,sort_keys=True));(out/'geometry.json').write_text(json.dumps(rects,sort_keys=True))
 reports=[l for l in p.stderr.splitlines() if l.startswith('stage layout-intrinsic-sizing-refusals:')]
 return rects,reports

def reference(browser,html,out,d):
 c=browser.new_context(viewport=VIEW,device_scale_factor=d,service_workers='block');c.route('**/*',lambda route:route.abort());p=c.new_page();p.set_content(html)
 result=p.locator('[id]').evaluate_all('nodes=>Object.fromEntries(nodes.map(n=>{const r=n.getBoundingClientRect();return [n.id,n.getClientRects().length?[r.x,r.y,r.width,r.height]:null]}))');p.screenshot(path=str(out/'chromium.png'));c.close();return result

def same(a,b):return a is b if a is None or b is None else all(abs(x-y)<0.05 for x,y in zip(a,b))
def pixels(a,b):
 with Image.open(a) as ai,Image.open(b) as bi:
  x,y=ai.convert('RGBA'),bi.convert('RGBA');assert x.size==y.size;e=ImageChops.difference(x,y);m=e.getchannel(0)
  for c in range(1,4):m=ImageChops.lighter(m,e.getchannel(c))
  return x.width*x.height-m.histogram()[0]

def main():
 p=argparse.ArgumentParser();p.add_argument('--binary',type=Path,required=True);p.add_argument('--out',type=Path,required=True);p.add_argument('--local-only',action='store_true');p.add_argument('--scope-checks',action='store_true');a=p.parse_args();a.out.mkdir(parents=True,exist_ok=False);f=(a.out/'fixture.html').resolve();html=fixture();f.write_text(html);result={'cases':len(CASES),'binary_sha256':digest(a.binary),'local_only':a.local_only}
 if not a.local_only:
  from playwright.sync_api import sync_playwright
  chrome=shutil.which('google-chrome') or shutil.which('chromium');assert chrome
  pw=sync_playwright().start();browser=pw.chromium.launch(executable_path=chrome,headless=True)
 try:
  for d in (1,2):
   out=a.out/f'd{d}';rects,reports=capture(a.binary.resolve(),f,out,d);row={'actual':rects,'intrinsic_refusal_reports':reports}
   if not a.local_only:
    ref=reference(browser,html,out,d);assert ref['inner_row_fixed'][2]==82 and ref['inner_column_fixed'][2]==44
    row.update(reference=ref,actual_target_matches=[n for n,*_ in CASES if same(rects['inner_'+n],ref['inner_'+n])],pixel_diff=pixels(out/'actual.png',out/'chromium.png'))
    print('NESTED_FLEX_CHROMIUM',d,[(n,rects['inner_'+n],ref['inner_'+n]) for n,*_ in CASES if not same(rects['inner_'+n],ref['inner_'+n])])
   if a.scope_checks:
    for group,cases in [('supported',[c for c in CASES if c[-1] not in ('fallback','text')]),('excluded',[c for c in CASES if c[-1] in ('fallback','text')])]:
     file=(out/f'{group}.html').resolve();file.write_text(fixture(cases));gs,gr=capture(a.binary.resolve(),file,out/group,d,cases);row[group]={'actual':gs,'reports':gr,'count':len(cases)}
   result[str(d)]=row
 finally:
  if not a.local_only:browser.close();pw.stop()
 (a.out/'comparison.json').write_text(json.dumps(result,indent=2));print('NESTED_FLEX_NEUTRAL',len(CASES),'actual DPR changes',[n for n,*_ in CASES if not same(result['1']['actual']['inner_'+n],result['2']['actual']['inner_'+n])])
if __name__=='__main__':main()
