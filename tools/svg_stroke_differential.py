"""Independently authored synthetic SVG stroke complexity baseline, file-only.
Actual distinct release binaries; no private captures/data or external fetch.
"""
import argparse,hashlib,json,math,os,re,shutil,statistics,sys,time
from pathlib import Path
from PIL import Image,ImageChops
import os
from pathlib import Path
import subprocess
import time

def run_wait4(args, env, stdout_path, stderr_path, timeout_seconds=40):
    stdout_path, stderr_path = Path(stdout_path), Path(stderr_path)
    if os.name != "posix" or not hasattr(os, "wait4"):
        raise RuntimeError("exact wait4 child RSS requires Linux/Unix")
    with stdout_path.open("wb") as stdout, stderr_path.open("wb") as stderr:
        start = time.monotonic_ns()
        proc = subprocess.Popen(args, env=env, stdout=stdout, stderr=stderr)
        deadline = start + int(timeout_seconds * 1_000_000_000)
        timed_out = False
        while True:
            pid, status, usage = os.wait4(proc.pid, os.WNOHANG)
            if pid == proc.pid:
                break
            if time.monotonic_ns() >= deadline:
                timed_out = True
                proc.kill()
                _, status, usage = os.wait4(proc.pid, 0)
                break
            time.sleep(0.003)
        end = time.monotonic_ns()
        proc.returncode = os.waitstatus_to_exitcode(status)
    return {
        "returncode": proc.returncode,
        "timed_out": timed_out,
        "wall_ms": (end - start)/1e6,
        "peak_rss_kib": usage.ru_maxrss,
        "user_cpu_ms": usage.ru_utime*1000,
        "system_cpu_ms": usage.ru_stime*1000,
    }

COLOR=(36,104,172)
MAX_SECONDS=600
MAX_RSS_KIB=256*1024
SCALES=[128,256,512]
COUNTS=[16,64,128]
UNITS={'ns':1e-6,'µs':1e-3,'us':1e-3,'ms':1,'s':1000}
def digest(p):
 with p.open('rb') as f:return hashlib.file_digest(f,'sha256').hexdigest()
def path(count):
 pts=[]
 for i in range(count):
  t=2*math.pi*i/count;r=44+3*math.sin(3*t);pts.append((64+r*math.cos(t),64+r*math.sin(t)))
 return 'M'+' L'.join(f'{x:.6f} {y:.6f}' for x,y in pts)+' Z'
def svg(size,count,mode,variant=0):
 p=path(count)
 body=''
 if mode=='fill':body=f'<path d="{p}" fill="#2468ac"/>'
 elif mode=='stroke':body=f'<path d="{p}" fill="none" stroke="#2468ac" stroke-width="6"/>'
 elif mode=='alpha':body=f'<path d="{p}" fill="none" stroke="#2468ac" stroke-width="6" stroke-opacity="0.45"/>'
 elif mode=='gradient':body=f'<defs><linearGradient id="local-gradient"><stop stop-color="#2468ac"/><stop offset="1" stop-color="#a64a55"/></linearGradient></defs><path d="{p}" fill="none" stroke="url(#local-gradient)" stroke-width="6"/>'
 elif mode=='clip':body=f'<defs><clipPath id="local-clip"><rect x="0" y="0" width="78" height="128"/></clipPath></defs><path d="{p}" fill="none" stroke="#2468ac" stroke-width="6" clip-path="url(#local-clip)"/>'
 elif mode=='transform':body=f'<g transform="translate(64 64) rotate(17) scale(0.88 1.12) translate(-64 -64)"><path d="{p}" fill="none" stroke="#2468ac" stroke-width="6"/></g>'
 elif mode=='overlap':body='<path d="M20 20 L108 108 L20 108 L108 20 L20 20" fill="none" stroke="#2468ac" stroke-opacity="0.5" stroke-width="9"/>'
 elif mode=='degenerate':body='<path d="M32 32 L32 32 L64 64 L64 64 L96 32" fill="none" stroke="#2468ac" stroke-width="5"/>'
 elif mode=='extreme':body='<path d="M-1000000000 65 L1000000000 65 M12 20 L116 108" fill="none" stroke="#2468ac" stroke-width="3"/>'
 elif mode=='mixed':body=f'<path d="{p}" fill="none" stroke="#2468ac" stroke-width="6"/><path d="M30 63 L96 63" fill="none" stroke="#a64a55" stroke-width="4"/>'
 else:raise ValueError(mode)
 if variant:body+=f'<rect x="{4+variant}" y="4" width="2" height="2" fill="#a64a55"/>'
 return f'<svg width="{size}" height="{size}" viewBox="0 0 128 128" style="display:block;width:{size}px;height:{size}px">{body}</svg>'
def fixture(size,count,mode,owners=1,unique=False):
 # Fixed geometry and no deliberate new used-size opportunities: authored
 # intrinsic and CSS box size are equal. All resources are inline.
 parts=['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';script-src \'none\'"><style>html,body{margin:0;background:#fff}.scene{display:flex;gap:4px}.cell{display:block}</style><main class="scene">']
 for i in range(owners):parts.append(f'<div id="cell{i}" class="cell">'+svg(size,count,mode,i+1 if unique else 0)+'</div>')
 parts.append('</main>')
 return ''.join(parts)
def cpu_stat(assigned):
 # Per-CPU Linux tick counters (guest fields are already in user/nice).
 # Read only cores assigned to this job; fail closed on missing counters.
 out={}
 for line in Path('/proc/stat').read_text().splitlines():
  fields=line.split();name=fields[0] if fields else ''
  if name.startswith('cpu') and name[3:].isdigit() and int(name[3:]) in assigned:
   ticks=tuple(map(int,fields[1:9]));assert len(ticks)==8
   out[int(name[3:])]=ticks
 assert out.keys()==assigned,(tuple(sorted(assigned)),tuple(sorted(out)))
 return out

def quiet(evidence):
 start=time.monotonic();assigned=set(os.sched_getaffinity(0));assert assigned
 attempts=[]
 while True:
  before=cpu_stat(assigned);time.sleep(.4);after=cpu_stat(assigned)
  cores=[]
  for cpu in sorted(assigned):
   delta=[y-x for x,y in zip(before[cpu],after[cpu])]
   assert all(t>=0 for t in delta),(cpu,delta)
   total=sum(delta);assert total>0,(cpu,delta)
   # Treat iowait as busy too, rather than admitting a resource-contended host.
   busy=total-delta[3];steal=delta[7]
   cores.append({'cpu':cpu,'ticks':delta,'total':total,'busy':busy,'steal':steal,'busy_fraction':busy/total,'steal_fraction':steal/total})
  total=sum(x['total'] for x in cores);busy=sum(x['busy'] for x in cores)/total;steal=sum(x['steal'] for x in cores)/total
  sample={'load_avg':list(os.getloadavg()),'assigned_cores':len(cores),'cores':cores,'busy_fraction':busy,'steal_fraction':steal,'max_core_busy':max(x['busy_fraction'] for x in cores),'max_core_steal':max(x['steal_fraction'] for x in cores)}
  sample['quiet']=busy<=0.25 and sample['max_core_busy']<=0.50 and steal<=0.05 and sample['max_core_steal']<=0.05
  attempts.append(sample);evidence.write_text(json.dumps(attempts,indent=2))
  if sample['quiet']:return sample
  if time.monotonic()-start>60:raise RuntimeError('instantaneous assigned CPU/steal not quiet, stop without retry')
def pixels(a,b):
 d=ImageChops.difference(a,b);m=d.getchannel(0)
 for c in range(1,4):m=ImageChops.lighter(m,d.getchannel(c))
 return a.width*a.height-m.histogram()[0]
def stage_reports(s):
 out={};plans=[];reuse=[]
 for l in s.splitlines():
  m=re.fullmatch(r'stage ([a-z-]+): ([0-9.]+)(ns|µs|us|ms|s)',l)
  if m:
   n,v,u=m.groups();out.setdefault(n,[]).append(float(v)*UNITS[u])
  if l.startswith('stage inline-svg-plan:'):plans.append(l)
  if l.startswith('stage inline-svg-reuse:'):reuse.append(l)
 assert out.get('inline-svg') and plans and reuse
 return out,plans,reuse
def observe(binary,case,d,index,root,deadline):
 if time.monotonic()>deadline:raise RuntimeError('overall wall cap reached, stop')
 name,size,count,mode,owners,unique=case
 p=root/name/f'd{d}-r{index}';p.mkdir(parents=True,exist_ok=False)
 html=fixture(size,count,mode,owners,unique);f=(p/'fixture.html').resolve();f.write_text(html)
 width=owners*size+(owners-1)*4+4;height=size+4
 env=dict(os.environ)
 for key in ('HTTP_PROXY','HTTPS_PROXY','ALL_PROXY','NO_PROXY','http_proxy','https_proxy','all_proxy','no_proxy','RENDER_RASTER_PROFILE','RENDER_STAGE_TIMING'):env.pop(key,None)
 env['RENDER_STAGE_TIMING']='1'
 load=quiet(p/'quiet.json');png=p/'actual.png'
 cmd=['/usr/bin/prlimit','--as=1073741824','--cpu=10','--',str(binary),'--url',f.as_uri(),'--proxy','http://127.0.0.1:1','--out',str(png),'--width',str(width),'--height',str(height),'--dpr',str(d),'--wait-ms','10000','--print-health']
 usage=run_wait4(cmd,env,p/'stdout',p/'stderr',15)
 assert usage['returncode']==0 and not usage['timed_out'] and usage['peak_rss_kib']<=MAX_RSS_KIB,(name,d,index,'resource/process cap',usage)
 so,se=(p/'stdout').read_text(),(p/'stderr').read_text();assert 'FAIL GET http' not in so+se
 h=next(json.loads(l) for l in reversed(so.splitlines()) if l.startswith('{'));assert h['ready_state']=='complete' and not h['timed_out'];assert all(h[k]==0 for k in ('stylesheets_loaded','css_errors','scripts_executed','scripts_queued','scripts_failed','scripts_threw','page_fetches','navigations'))
 stages,plans,reuse=stage_reports(se)
 assert all(f'roots={owners} eligible=0 legacy_rasters={owners} ' in l for l in plans),(name,d,plans)
 assert all('legacy_diagnostics=0' in l for l in plans),(name,d,plans)
 g={r['id']:[r[k] for k in ('x','y','width','height')] for r in h['geometry'] if (r.get('id') or '').startswith('cell')};expected={f'cell{i}':[i*(size+4),0,size,size] for i in range(owners)};assert g==expected,(name,d,g,expected)
 with Image.open(png) as image:
  im=image.convert('RGBA');assert im.size==(width*d,height*d)
  assert any(a!=b for a,b in im.convert('RGB').getextrema());assert im.getpixel((1,1))==(255,255,255,255)
  probe=(round((108 if mode=='stroke' else 64)*size*d/128),round(64*size*d/128));solid=im.getpixel(probe)
  if mode in ('stroke','fill'):assert solid[:3]==COLOR,(name,d,mode,solid)
  sha=hashlib.sha256(im.tobytes()).hexdigest()
 out={'name':name,'size_css':size,'segments':count,'mode':mode,'owners':owners,'unique':unique,'dpr':d,'rep':index,'viewport':[width,height],'geometry':g,'load':load,'usage':usage,'inline_svg_ms':sum(stages['inline-svg']),'stage_ms':stages,'plans':plans,'reuse':reuse,'rgba_sha256':sha,'solid_probe':list(solid),'health':{k:v for k,v in h.items() if k not in ('url','final_url','geometry','elapsed_ms')}}
 (p/'row.json').write_text(json.dumps(out,indent=2));return out
def chrome_reference(browser,case,d,root):
 name,size,count,mode,owners,unique=case
 html=fixture(size,count,mode,owners,unique)
 w=owners*size+(owners-1)*4+4;h=size+4
 target=root/name/f'd{d}';target.mkdir(parents=True,exist_ok=False)
 ctx=browser.new_context(viewport={'width':w,'height':h},device_scale_factor=d,service_workers='block')
 aborted=[]
 def deny(route):
  aborted.append(route.request.url);route.abort()
 ctx.route('**/*',deny)
 p=ctx.new_page();p.set_content(html)
 geometry=p.locator('[id^="cell"]').evaluate_all('ns=>Object.fromEntries(ns.map(n=>{const r=n.getBoundingClientRect();return [n.id,[r.x,r.y,r.width,r.height]]}))')
 p.screenshot(path=str(target/'chromium.png'));ctx.close()
 expected={f'cell{i}':[i*(size+4),0,size,size] for i in range(owners)};assert geometry==expected,(name,d,geometry,expected)
 with Image.open(target/'chromium.png') as image:
  im=image.convert('RGBA');assert im.size==(w*d,h*d) and any(a!=b for a,b in im.convert('RGB').getextrema())
  probe=(round((108 if mode=='stroke' else 64)*size*d/128),round(64*size*d/128));solid=im.getpixel(probe)
  if mode in ('stroke','fill'):assert solid[:3]==COLOR,(name,d,solid)
 return {'geometry':geometry,'blocked_routes':len(aborted),'sha':digest(target/'chromium.png'),'png':target/'chromium.png','solid_probe':list(solid)}

def main():
 a=argparse.ArgumentParser();a.add_argument('--old',type=Path,required=True);a.add_argument('--new',type=Path,required=True);a.add_argument('--out',type=Path,required=True);x=a.parse_args()
 bins={'A':x.old.resolve(),'B':x.new.resolve()};shas={k:digest(v) for k,v in bins.items()};assert shas['A']!=shas['B'];x.out.mkdir(parents=True,exist_ok=False)
 paths={k:x.out/k for k in bins};deadline=time.monotonic()+MAX_SECONDS;results=[];groups=[];failures=[]
 from playwright.sync_api import sync_playwright
 browser_path=shutil.which('google-chrome') or shutil.which('chromium');assert browser_path,'Independent installed Chromium is mandatory'
 selected={'fill-128-16','stroke-128-16','stroke-256-64','stroke-512-128','control-alpha','control-gradient','control-clip','control-transform','control-overlap','control-degenerate','control-extreme','control-mixed','duplicate-stroke','unique-stroke'}
 def save():
  (x.out/'summary.json').write_text(json.dumps({'binary_sha256':shas,'rows':results,'groups':groups,'failures':failures},indent=2))
 def sample(case,d,reps,browser):
  name=case[0];rows={k:[] for k in bins}
  for i,arm in enumerate('ABBA' if reps==2 else 'AB',1):
   r=observe(bins[arm],case,d,i,paths[arm],deadline);r['arm']=arm;results.append(r);rows[arm].append(r);save()
  u,v=rows['A'][0],rows['B'][0]
  if not all(r['rgba_sha256']==u['rgba_sha256'] and r['geometry']==u['geometry'] and r['health']==u['health'] and r['plans']==u['plans'] and r['reuse']==u['reuse'] for r in rows['A']+rows['B']):
   failures.append((name,d,'actual raw/geometry/health/eligibility/reuse mismatch'))
  svg={k:statistics.median(r['inline_svg_ms'] for r in rs) for k,rs in rows.items()};wall={k:statistics.median(r['usage']['wall_ms'] for r in rs) for k,rs in rows.items()};rss={k:max(r['usage']['peak_rss_kib'] for r in rs) for k,rs in rows.items()}
  if svg['B']>svg['A']*1.3+max(2,5 if reps==1 else 0):failures.append((name,d,'SVG stage regression',svg))
  if rss['B']>max(rss['A']+3072,rss['A']*1.05):failures.append((name,d,'process RSS regression',rss))
  if d==2 and name=='stroke-512-128' and (svg['A']<4*svg['B'] or wall['A']<1.3*wall['B']):failures.append((name,d,'insufficient main stroke stage/process gain',svg,wall))
  if d==2 and name=='stroke-256-64' and svg['A']<3*svg['B']:failures.append((name,d,'insufficient mid-size stroke stage gain',svg))
  row={'name':name,'dpr':d,'svg_ms':svg,'wall_ms':wall,'rss_kib':rss,'raw_exact':u['rgba_sha256']==v['rgba_sha256']}
  if name in selected:
   ref=chrome_reference(browser,case,d,x.out/'reference')
   with Image.open(ref.pop('png')) as ci,Image.open(paths['A']/name/f'd{d}-r{u["rep"]}'/'actual.png') as ai,Image.open(paths['B']/name/f'd{d}-r{v["rep"]}'/'actual.png') as bi:
    aa,bb,cc=ai.convert('RGBA'),bi.convert('RGBA'),ci.convert('RGBA');ref['old_different_pixels']=pixels(aa,cc);ref['new_different_pixels']=pixels(bb,cc)
   assert u['geometry']==v['geometry']==ref['geometry'];assert ref['old_different_pixels']==ref['new_different_pixels'];row['chromium']=ref
  groups.append(row);save();print('SVG_STROKE_ACTUAL',name,d,svg,wall,rss,'exact',row['raw_exact'],flush=True)
 try:
  with sync_playwright() as pw:
   browser=pw.chromium.launch(executable_path=browser_path,headless=True)
   for size in SCALES:
    for count in COUNTS:
     for d in (1,2):
      for mode in ('stroke','fill'):
       sample((f'{mode}-{size}-{count}',size,count,mode,1,False),d,2,browser)
   controls=[(f'control-{m}',256,64,m,1,False) for m in ('alpha','gradient','clip','transform','overlap','degenerate','extreme','mixed')]+[('duplicate-stroke',128,64,'stroke',4,False),('unique-stroke',128,64,'stroke',4,True)]
   for case in controls:
    for d in (1,2):sample(case,d,1,browser)
   browser.close()
 finally:save()
 assert len(results)==184 and len(groups)==56 and sum('chromium' in g for g in groups)==28
 assert not failures,failures
if __name__=='__main__':main()
