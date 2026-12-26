"""Scope gate for outer SVG percentage presentation-hint CSS geometry.
Only independently generated fixtures, exact old/new pixels outside target
slots, independent Chrome comparison. A residual aspect mismatch is recorded,
not passed as visual correctness; any target pixel regression blocks the gate.
"""
import argparse,json,re
from pathlib import Path
from PIL import Image,ImageChops
import svg_percentage_used_box_diagnostic as primary
import svg_ratio_block_validation as previous

TARGETS={'block_attrs_both','attrs_height_auto_parent','attrs_css_override_one'}
RATIO_TARGETS={'block_attrs_both','attrs_height_auto_parent'}

def same(a,b):return a is b if a is None or b is None else all(abs(x-y)<0.05 for x,y in zip(a,b))
def diff(a,b):
 e=ImageChops.difference(a,b);m=e.getchannel(0)
 for c in range(1,4):m=ImageChops.lighter(m,e.getchannel(c))
 return a.width*a.height-m.histogram()[0]

def gate(base,candidate,oldc,newc):
 old=json.loads((base/'comparison.json').read_text());new=json.loads((candidate/'comparison.json').read_text());failures=[];reports={}
 assert old['cases']==new['cases']==44 and old['primary_cases']==new['primary_cases']==34
 assert old['actual_dpr_changes']==new['actual_dpr_changes']==['attrs_css_auto_override']
 for d in (1,2):
  a,b=old[str(d)],new[str(d)];assert a['reference']==b['reference'] and a['reference_samples']==b['reference_samples']
  assert (base/f'd{d}/health.json').read_bytes()==(candidate/f'd{d}/health.json').read_bytes()
  for arm in (base,candidate):
   plans=[l for l in (arm/f'd{d}/actual.log').read_text().splitlines() if l.startswith('stage inline-svg-plan:')]
   assert plans and all(re.search(r'\beligible=0\b',l) for l in plans),plans
  with Image.open(base/f'd{d}/actual.png') as ai,Image.open(candidate/f'd{d}/actual.png') as bi,Image.open(candidate/f'd{d}/chromium.png') as ci:
   x,y,z=ai.convert('RGBA'),bi.convert('RGBA'),ci.convert('RGBA');target_rows=[]
   for i,(n,*_) in enumerate(primary.CASES):
    point=(10+(i%3)*340,10+(i//3)*205);crop=(point[0]*d,point[1]*d,(point[0]+300)*d,(point[1]+200)*d)
    before,after,ref=x.crop(crop),y.crop(crop),z.crop(crop)
    if n in TARGETS:
     assert not same(a['actual'][n],a['reference'][n]),n
     assert same(b['actual'][n],b['reference'][n]),(d,n,b['actual'][n],b['reference'][n])
     assert same(b['actual']['parent_'+n],b['reference']['parent_'+n]),(d,n,'parent')
     row={'case':n,'before_pixel_diff':diff(before,ref),'after_pixel_diff':diff(after,ref),'solid_sample_match':b['actual_samples'][n]==b['reference_samples'][n]};target_rows.append(row)
     if n in RATIO_TARGETS:assert row['solid_sample_match'],(d,row)
     if row['after_pixel_diff']>row['before_pixel_diff']:failures.append((d,n,'target pixel regression',row))
    else:
     assert same(a['actual'][n],b['actual'][n]),(d,n,'excluded geometry')
     assert same(a['actual']['parent_'+n],b['actual']['parent_'+n]),(d,n,'excluded parent geometry')
     assert before.tobytes()==after.tobytes(),(d,n,'excluded crop changed')
   assert a['actual']['nested_inner']==b['actual']['nested_inner']
   reports[str(d)]={'targets':target_rows,'old_groups':a['groups'],'new_groups':b['groups'],'old_pixels':a['raw_pixel_differences'],'new_pixels':b['raw_pixel_differences']}
   print('PERCENTAGE_ATTR_SCOPE',d,reports[str(d)])
 # Preserve the previous 41 C ratio-block controls, with its single explicit
 # percentage-attribute case evaluated separately rather than hidden.
 ca=json.loads((oldc/'comparison.json').read_text());cb=json.loads((newc/'comparison.json').read_text())
 for d in (1,2):
  oldrows=ca[str(d)]['cases'];newrows=cb[str(d)]['cases'];assert len(oldrows)==len(newrows)==41
  assert ca[str(d)]['nested_inner']==cb[str(d)]['nested_inner']
  assert (oldc/f'd{d}/health.json').read_bytes()==(newc/f'd{d}/health.json').read_bytes()
  with Image.open(oldc/f'd{d}/actual.png') as ai,Image.open(newc/f'd{d}/actual.png') as bi,Image.open(newc/f'd{d}/chromium.png') as ci:
   x,y,z=ai.convert('RGBA'),bi.convert('RGBA'),ci.convert('RGBA')
   for i,(u,v) in enumerate(zip(oldrows,newrows)):
    n=u['case'];assert n==v['case'] and same(u['reference'],v['reference'])
    left=12+(i%3)*345;top=12+(i//3)*172;crop=(left*d,top*d,(left+330)*d,(top+164)*d)
    p,q,r=x.crop(crop),y.crop(crop),z.crop(crop)
    if n=='explicit_percentage_attrs':
     assert v['same'] and v['parent_same'],(d,n,v)
     olddiff,newdiff=diff(p,r),diff(q,r);print('PRIOR_C_PERCENT_TARGET',d,olddiff,newdiff)
     if newdiff>olddiff:failures.append((d,n,'target pixel regression',olddiff,newdiff))
    else:
     assert same(u['actual'],v['actual']) and u['parent_same']==v['parent_same'] and p.tobytes()==q.tobytes(),(d,n,'prior C excluded changed')
     if n in previous.POSITIVE:assert v['same'] and v['parent_same']
 (candidate/'scope-report.json').write_text(json.dumps({'reports':reports,'failures':failures},indent=2))
 assert not failures,failures
 print('Exact excluded geometry and crop parity; percentage target geometry and independent solid / no pixel regression gate passed')

if __name__=='__main__':
 p=argparse.ArgumentParser()
 for name in ('base','candidate','oldc','newc'):p.add_argument(name,type=Path)
 a=p.parse_args();gate(a.base,a.candidate,a.oldc,a.newc)
