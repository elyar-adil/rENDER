"""Gate only the independently reviewed fixed empty leaf max-content subset."""
import argparse,json,re
from pathlib import Path
from PIL import Image,ImageChops
import nested_flex_max_content_neutral as neutral

SUPPORTED={n for n,*_,g in neutral.CASES if g not in ('fallback','text')}
EXACT_SLOTS={'row_fixed','row_reverse','column_fixed','column_reverse'}

def diff(a,b):
 e=ImageChops.difference(a,b);m=e.getchannel(0)
 for c in range(1,4):m=ImageChops.lighter(m,e.getchannel(c))
 return a.width*a.height-m.histogram()[0]
def report_count(lines):
 assert lines,'missing actual intrinsic refusal telemetry'
 totals=[]
 for l in lines:
  m=re.fullmatch(r'stage layout-intrinsic-sizing-refusals: diagnostics=(\d+) recorded=(\d+) categories=\{(.*)\}',l);assert m,l
  a,b=map(int,m.groups()[:2]);assert a==b==sum(map(int,re.findall(r'}: (\d+)',m[3])))
  totals.append(a)
 return totals

def gate(base,candidate):
 a=json.loads((base/'comparison.json').read_text());b=json.loads((candidate/'comparison.json').read_text());assert a['binary_sha256']!=b['binary_sha256'];assert a['cases']==b['cases']==34 and len(SUPPORTED)==20
 assert not a['local_only'] and not b['local_only'];failures=[];evidence={}
 for d in (1,2):
  u,v=a[str(d)],b[str(d)];assert u['reference']==v['reference'];assert (base/f'd{d}/health.json').read_bytes()==(candidate/f'd{d}/health.json').read_bytes()
  ac,bc=report_count(u['supported']['reports']),report_count(v['supported']['reports']);assert all(x>0 for x in ac)
  if any(bc):failures.append((d,'supported actual refusal remains',bc))
  assert u['excluded']['reports']==v['excluded']['reports'];assert report_count(u['excluded']['reports'])==report_count(v['excluded']['reports'])
  assert u['excluded']['actual']==v['excluded']['actual'];assert (base/f'd{d}/excluded/health.json').read_bytes()==(candidate/f'd{d}/excluded/health.json').read_bytes()
  with Image.open(base/f'd{d}/excluded/actual.png') as x,Image.open(candidate/f'd{d}/excluded/actual.png') as y:assert x.convert('RGBA').tobytes()==y.convert('RGBA').tobytes()
  rows=[]
  with Image.open(base/f'd{d}/actual.png') as ai,Image.open(candidate/f'd{d}/actual.png') as bi,Image.open(candidate/f'd{d}/chromium.png') as ci:
   old,new,ref=ai.convert('RGBA'),bi.convert('RGBA'),ci.convert('RGBA')
   for i,(name,*_) in enumerate(neutral.CASES):
    keys=[k for k in u['actual'] if k.endswith('_'+name)];left,top=8+(i%3)*340,8+(i//3)*205;crop=(left*d,top*d,(left+302)*d,(top+195)*d);x,y,z=old.crop(crop),new.crop(crop),ref.crop(crop)
    if name not in SUPPORTED:
     assert all(neutral.same(u['actual'][k],v['actual'][k]) for k in keys),(d,name,'excluded geometry')
     assert x.tobytes()==y.tobytes(),(d,name,'excluded pixels')
     continue
    k='inner_'+name;owner_exact=neutral.same(v['actual'][k],v['reference'][k]);old_diff,new_diff=diff(x,z),diff(y,z)
    row={'name':name,'old_owner':u['actual'][k],'new_owner':v['actual'][k],'reference_owner':v['reference'][k],'owner_exact':owner_exact,'old_diff':old_diff,'new_diff':new_diff,'all_geometry_exact':all(neutral.same(v['actual'][k],v['reference'][k]) for k in keys)};rows.append(row)
    if not owner_exact:failures.append((d,name,'owner geometry',row))
    if new_diff>old_diff:failures.append((d,name,'pixel regression',row))
    if name in EXACT_SLOTS and (new_diff!=0 or not row['all_geometry_exact']):failures.append((d,name,'simple reference pixel/geometry mismatch',row))
    for k in keys:
     if neutral.same(u['actual'][k],u['reference'][k]) and not neutral.same(v['actual'][k],v['reference'][k]):failures.append((d,name,'lost exact child/parent geometry',k))
  evidence[str(d)]={'supported_diagnostics_before':ac,'supported_diagnostics_after':bc,'excluded_diagnostics':report_count(v['excluded']['reports']),'supported_rows':rows};print('NESTED_FLEX_MAX_CONTENT_SCOPE',d,evidence[str(d)])
 (candidate/'scope-report.json').write_text(json.dumps({'evidence':evidence,'failures':failures},indent=2));assert not failures,failures
if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('base',type=Path);p.add_argument('candidate',type=Path);a=p.parse_args();gate(a.base,a.candidate)
