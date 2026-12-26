"""Independently authored fixed nested-flex refusal category controls.
Only generic static file fixtures; all network requests denied.
"""
import argparse,collections,hashlib,json,os,re,subprocess
from pathlib import Path
from PIL import Image

PIXEL="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAFUlEQVR4nGMUWnTpPwMDAwMTAxQAACXIAonnwyTiAAAAAElFTkSuQmCC"
LEAF='<div class="leaf"></div>'
IMG=f'<img class="leaf" width="4" height="4" src="{PIXEL}">'
MANY=''.join(LEAF for _ in range(65))
# name, expected actual targeted first-refusal, owner CSS, parent CSS,
# child markup, owner tag, parent tag, wrapper style.
CASES=[
 ("fixed_control",None,"","",LEAF,"div","div",""),
 ("owner_physical","OwnerPhysical","writing-mode:vertical-rl","",LEAF,"div","div",""),
 ("owner_wrap","OwnerWrapOrDisplay","flex-wrap:wrap","",LEAF,"div","div",""),
 ("owner_basis","OwnerBasis","flex-basis:40px","",LEAF,"div","div",""),
 ("owner_empty","OwnerEmptyOrLimit","","","","div","div",""),
 ("owner_limit","OwnerEmptyOrLimit","","",MANY,"div","div",""),
 ("owner_constraint","OwnerConstraints","min-width:5%","",LEAF,"div","div",""),
 ("owner_edge","OwnerEdges","margin-left:-2px","",LEAF,"div","div",""),
 ("owner_structure","OwnerOrParentStructure","","",LEAF,"aside","div",""),
 ("parent_structure","OwnerOrParentStructure","","",LEAF,"div","aside",""),
 ("parent_wrap","ParentPhysicalOrWrap","","flex-wrap:wrap",LEAF,"div","div",""),
 ("ancestor_writing","AncestorWritingOrDepth","","",LEAF,"div","div","writing-mode:vertical-rl"),
 ("owner_gap","OwnerGap","column-gap:10%","",LEAF,"div","div",""),
 ("anonymous_text","ChildAnonymousOrIdentity","","","generic text","div","div",""),
 ("nested_flex","ChildNestedFlex","","",'<div class="leaf" style="display:flex"><span></span></div>',"div","div",""),
 ("nested_grid","ChildNestedOtherContext","","",'<div class="leaf" style="display:grid"><span></span></div>',"div","div",""),
 ("text_content","ChildTextContent","","",'<div class="leaf">generic text</div>',"div","div",""),
 ("replaced_content","ChildReplacedContent","","",f'<div class="leaf">{IMG}</div>',"div","div",""),
 ("mixed_content","ChildMixedContent","","",f'<div class="leaf">generic text{IMG}</div>',"div","div",""),
 ("nested_content","ChildNestedContent","","",'<div class="leaf"><div style="width:4px;height:4px"></div></div>',"div","div",""),
 ("content_limit","ChildContentLimit","","",f'<div class="leaf">{MANY}</div>',"div","div",""),
 ("replaced_leaf","ChildReplacedOrForeign","","",IMG,"div","div",""),
 ("non_structural","ChildNonStructuralOrUnrepresented","","",'<a class="leaf"></a>',"div","div",""),
 ("child_physical","ChildPhysicalOrDisplay","","",'<div class="leaf" style="position:relative"></div>',"div","div",""),
 ("child_basis","ChildBasis","","",'<div class="leaf" style="flex-basis:35px"></div>',"div","div",""),
 ("child_auto","ChildWidthAuto","","",'<div class="leaf" style="width:auto"></div>',"div","div",""),
 ("child_percent","ChildWidthNonFixed","","",'<div class="leaf" style="width:50%"></div>',"div","div",""),
 ("child_intrinsic","ChildWidthIntrinsic","","",'<div class="leaf" style="width:min-content"></div>',"div","div",""),
 ("child_constraint","ChildConstraints","","",'<div class="leaf" style="min-width:50%"></div>',"div","div",""),
 ("child_edge","ChildEdges","","",'<div class="leaf" style="margin-left:-2px"></div>',"div","div",""),
]
# These are defensive instrumented states, not fabricated "passing" web
# cases: a well-formed normal tree need not be able to trigger them.
INVARIANT_ONLY={"MissingIdentity","MissingFormatting","AmbiguousFormatting","FormattingLookupLimit","WouldPassUnrouted","OwnerContextOrIdentity","NonFiniteOrInvariant"}
CSP='<meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';img-src data:;script-src \'none\'">'
STYLE='<style>html,body{margin:0;background:white}.shell{position:absolute;width:230px;height:120px;overflow:hidden;background:#e7ebef}.outer{display:flex;width:180px;height:100px;align-items:start;background:#d5e1ed}.inner{display:flex;width:max-content;align-items:start;column-gap:5px;background:#1d8060}.leaf{display:block;width:32px;height:18px;background:#d05944}</style>'
VIEW=(960,1000)
def box(c,i):
 name,expected,owner,parent,children,ot,pt,wrap=c
 x,y=4+(i%4)*240,4+(i//4)*124
 return f'<div class="shell" style="left:{x}px;top:{y}px;{wrap}"><{pt} class="outer" style="{parent}"><{ot} id="scope_{name}" class="inner" style="{owner}">{children}</{ot}></{pt}></div>'
def fixture(cases):
 return '<!doctype html><meta charset="utf-8">'+CSP+STYLE+''.join(box(c,i) for i,c in enumerate(cases))
def digest(p):
 with p.open('rb') as f:return hashlib.file_digest(f,'sha256').hexdigest()
def rgba(p):
 with Image.open(p) as i:return hashlib.sha256(i.convert('RGBA').tobytes()).hexdigest()
def records(stderr):
 general=[l for l in stderr.splitlines() if l.startswith('stage layout-intrinsic-sizing-refusals:')]
 scope=[l for l in stderr.splitlines() if l.startswith('stage layout-fixed-flex-scope-refusals:')]
 return general,scope
def parse_target(line):
 m=re.fullmatch(r'stage layout-intrinsic-sizing-refusals: diagnostics=(\d+) recorded=(\d+) categories=\{(.*)\}',line)
 assert m
 a,b=map(int,m.groups()[:2]);assert a==b==sum(map(int,re.findall(r'}: (\d+)',m[3])))
 return sum(map(int,re.findall(r'IntrinsicSizingRefusal \{ property: "Width", keyword: "MaxContent", definite_basis: (?:true|false), owner_display: "Flex", parent_display: "Flex" \}: (\d+)',m[3])))
def parse_scope(line):
 m=re.fullmatch(r'stage layout-fixed-flex-scope-refusals: targeted=(\d+) classified=(\d+) categories=\{(.*)\}',line)
 assert m
 target,classified=map(int,m.groups()[:2]);pairs=re.findall(r'([A-Za-z]+): (\d+)',m[3])
 assert ', '.join(f'{k}: {v}' for k,v in pairs)==m[3]
 result={k:int(v) for k,v in pairs}
 assert len(result)==len(pairs) and target==classified==sum(result.values())
 return target,result
def capture(binary,fixture_file,out,d,stage,view=VIEW):
 out.mkdir(parents=True,exist_ok=False)
 env=dict(os.environ)
 for k in ['HTTP_PROXY','HTTPS_PROXY','ALL_PROXY','NO_PROXY','http_proxy','https_proxy','all_proxy','no_proxy','RENDER_STAGE_TIMING','RENDER_RASTER_PROFILE']:env.pop(k,None)
 if stage:env['RENDER_STAGE_TIMING']='1'
 png=out/'actual.png'
 p=subprocess.run([str(binary),'--url',fixture_file.as_uri(),'--proxy','http://127.0.0.1:1','--out',str(png),'--width',str(view[0]),'--height',str(view[1]),'--dpr',str(d),'--wait-ms','5000','--print-health'],env=env,capture_output=True,text=True,timeout=30)
 (out/'actual.log').write_text(p.stdout+p.stderr)
 assert p.returncode==0 and 'FAIL GET http' not in p.stderr
 h=json.loads(next(l for l in reversed(p.stdout.splitlines()) if l.startswith('{')))
 assert h['ready_state']=='complete' and not h['timed_out'] and h['scripts_executed']==h['scripts_queued']==h['page_fetches']==h['stylesheets_loaded']==0
 health={k:v for k,v in h.items() if k not in ('url','final_url','elapsed_ms')}
 general,scope=records(p.stderr)
 if not stage:assert not general and not scope
 else:assert general
 return {'health':health,'rgba_sha256':rgba(png),'general':general,'scope':scope}
def compare(args):
 base,candidate=args.base.resolve(),args.candidate.resolve()
 assert digest(base)!=digest(candidate)
 root=args.out.resolve();root.mkdir(parents=True,exist_ok=False)
 evidence={'base_sha256':digest(base),'candidate_sha256':digest(candidate),'invariant_only':sorted(INVARIANT_ONLY),'rows':[]}
 for d in (1,2):
  for case in CASES:
   name,expected,*_=case
   path=root/f'd{d}-{name}.html';path.write_text(fixture([case]))
   prefix=root/f'd{d}-{name}'
   b=capture(base,path,prefix/'base',d,True)
   c=capture(candidate,path,prefix/'candidate',d,True)
   x=capture(candidate,path,prefix/'candidate-off',d,False)
   assert not b['scope'] and b['general']==c['general']
   assert b['health']==c['health']==x['health'] and b['rgba_sha256']==c['rgba_sha256']==x['rgba_sha256']
   if name in ('replaced_content','mixed_content','replaced_leaf'):
    assert b['health']['images_loaded']==1 and b['health']['images_failed']==0
   assert len(c['scope'])==len(c['general'])
   targets=[]
   for general,scope in zip(c['general'],c['scope']):
    n,counts=parse_scope(scope);assert n==parse_target(general)
    targets.append(n)
    assert set(counts)==({expected} if n else set()),(name,d,expected,counts)
   assert sum(targets)>0 if expected else sum(targets)==0,(name,targets)
   evidence['rows'].append({'dpr':d,'case':name,'expected':expected,'targeted':targets,'scoped':c['scope'],'raw_and_health_exact':True})
   (root/'scope-evidence.json').write_text(json.dumps(evidence,indent=2))
 # Independent matrix references, including the exact prior 34-case fixed-leaf
 # regression matrix. Preserve original typed logs and RGBA stage-on/off.
 from playwright.sync_api import sync_playwright
 import shutil
 import nested_flex_max_content_neutral as previous
 chrome=shutil.which('google-chrome') or shutil.which('chromium');assert chrome
 with sync_playwright() as pw:
  browser=pw.chromium.launch(executable_path=chrome,headless=True)
  for label,html,view in [('matrix',fixture(CASES),VIEW),('previous34',previous.fixture(),(previous.VIEW['width'],previous.VIEW['height']))]:
   matrix=root/(label+'.html');matrix.write_text(html)
   for d in (1,2):
    dest=root/f'{label}-d{d}'
    b=capture(base,matrix,dest/'base',d,True,view);c=capture(candidate,matrix,dest/'candidate',d,True,view);o=capture(candidate,matrix,dest/'candidate-off',d,False,view)
    assert b['health']==c['health']==o['health'] and b['rgba_sha256']==c['rgba_sha256']==o['rgba_sha256'] and b['general']==c['general']
    assert len(c['scope'])==len(c['general'])
    for g,s in zip(c['general'],c['scope']):assert parse_target(g)==parse_scope(s)[0]
    ctx=browser.new_context(viewport={'width':view[0],'height':view[1]},device_scale_factor=d,service_workers='block')
    ctx.route('**/*',lambda route:route.abort())
    page=ctx.new_page();page.set_content(html);page.screenshot(path=str(dest/'chromium.png'))
    rects=page.locator('[id]').evaluate_all('nodes=>Object.fromEntries(nodes.map(n=>{const r=n.getBoundingClientRect();return [n.id,[r.x,r.y,r.width,r.height]]}))')
    (dest/'chromium-geometry.json').write_text(json.dumps(rects,sort_keys=True))
    with Image.open(dest/'chromium.png') as ref:
     assert ref.size==(view[0]*d,view[1]*d) and any(a!=b for a,b in ref.convert('RGB').getextrema())
    ctx.close()
  browser.close()
 print('FIXED_FLEX_SCOPE_GENERIC',len(CASES),'DPR1+2 actual categories, exact old/new and unprofiled rendered output and ordered original logs')
def baseline_smoke(args):
 root=args.out.resolve();root.mkdir(parents=True,exist_ok=False)
 for c in CASES:
  name,expected,*_=c;path=root/f'{name}.html';path.write_text(fixture([c]));b=capture(args.base.resolve(),path,root/name,1,True)
  targets=[parse_target(l) for l in b['general']]
  print(name,'targeted',targets,'expected',expected or 'supported')
if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('--base',type=Path,required=True);p.add_argument('--candidate',type=Path);p.add_argument('--out',type=Path,required=True);p.add_argument('--baseline-smoke',action='store_true');a=p.parse_args()
 if a.baseline_smoke:baseline_smoke(a)
 else:
  assert a.candidate
  compare(a)
