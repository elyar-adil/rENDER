"""Independent representative mixed-content HTML, not an actual live site.
Exact matched separate whole-tree baseline/candidate builds only. Candidate
product validation is separate, and may remain red. Data images naturally
trigger a second preparation in a single fresh headless process; this is a
settled re-render, not a cached navigation or live site performance claim.
"""
import argparse,base64,hashlib,io,json,math,os,statistics,time,subprocess
from pathlib import Path
from PIL import Image,ImageDraw
from svg_stroke_differential import quiet,run_wait4,stage_reports
WIDTH,HEIGHT=1180,780
BASE_SOURCE='b2f6526db0575bebe11b044d0bde88a268e0387b'
BASE_TREE='c842c8238f22315588837aea499205671e100786'
CAND_SOURCE='5e5b39fbe6ff73b58574305774e01db9da7040fe'
CAND_TREE='011e827ad285541df0353e6fad7ef427f33aab1a'
SCENES=('text-and-icons','mixed-content','chart-rich')
CSS='''html,body{margin:0;background:#edf2f7;color:#1a304a;font-family:sans-serif;font-size:14px;line-height:20px}header{height:56px;background:#fff;border-bottom:1px solid #d9e5ee;display:flex;align-items:center;padding:0 24px;gap:20px}.logo{font-weight:bold;font-size:20px;color:#154a79}.nav{display:flex;gap:18px;color:#647b90}.navitem{display:flex;align-items:center;gap:6px}.shell{display:flex;gap:18px;padding:18px 24px}.main{width:795px}.side{width:300px}.title{font-size:24px;line-height:30px;margin:0 0 12px;font-weight:bold}.subtitle{color:#58728a;margin-bottom:12px}.metrics{display:flex;gap:12px;margin-bottom:16px}.metric{width:176px;padding:10px;background:#fff;border:1px solid #dce6ef;border-radius:8px}.metriclabel{display:flex;align-items:center;gap:7px;color:#4b657b}.number{font-size:24px;line-height:34px;font-weight:bold;color:#193d5b}.chip{color:#287555;font-size:12px}.sheet{background:#fff;border:1px solid #dce6ef;border-radius:8px;padding:12px;margin-bottom:12px}.chart-row{display:flex;gap:14px}.chartcard{width:245px}.chart-label{font-weight:bold;color:#2f4c64;margin-bottom:8px}.diagram{display:block;background:#f7fafc;border:1px solid #dbe5ed}.articles{display:flex;gap:12px}.article{width:242px;background:#fff;border:1px solid #dce6ef;border-radius:8px;padding:8px}.thumb{display:block;width:223px;height:108px;border-radius:5px}.article h3{font-size:16px;line-height:22px;margin:8px 0 2px}.article p{margin:0;color:#58728a;font-size:13px;line-height:18px}.side h2{font-size:17px;line-height:24px;margin:0 0 9px}.row{display:flex;align-items:center;gap:8px;border-bottom:1px solid #edf2f7;padding:8px 0;color:#334f67}.badge{width:8px;height:8px;border-radius:4px;background:#3e8da0}.muted{color:#74899b;font-size:12px}.item{display:flex;gap:8px;align-items:center;margin-bottom:8px}.icon{display:block;flex:none}. footer{color:#74899b;font-size:12px}'''.replace('. footer','footer')
# All marks and chart data are synthetic, created for this neutral workload.
def icon(kind):
 shapes=[ '<path d="M4 12L10 18L20 6" fill="none" stroke="#376e9d" stroke-width="2"/>', '<rect x="5" y="5" width="14" height="14" rx="3" fill="#5098ad"/>', '<path d="M3 18L8 9L13 14L20 5" fill="none" stroke="#376e9d" stroke-width="2"/>', '<circle cx="12" cy="12" r="7" fill="none" stroke="#376e9d" stroke-width="2"/>']
 return '<svg class="icon" width="22" height="22" viewBox="0 0 24 24" style="width:22px;height:22px">'+shapes[kind%4]+'</svg>'
def trend(w,h,n,variant):
 pts=[]
 for i in range(n+1):
  t=i/n;x=8+(w-16)*t;y=h*.53+(h*.20)*math.sin(t*math.pi*(2.2+variant*.12)+variant*.7)+(h*.11)*math.sin(t*math.pi*9+variant*.6);pts.append((x,y))
 return 'M'+' L'.join(f'{x:.3f} {y:.3f}' for x,y in pts)
def chart(w,h,count,variant,style):
 colors=['#376e9d','#399d9b','#cc8254'];c=colors[variant%len(colors)];base=f'<rect width="{w}" height="{h}" fill="#f7fafc"/>'
 for y in range(20,h,24):base+=f'<rect x="8" y="{y}" width="{w-16}" height="1" fill="#dce6ef"/>'
 if style=='bars':
  for i in range(14):
   bh=15+(i*17+variant*7)%(h-40);x=12+i*(w-24)/14;base+=f'<rect x="{x:.3f}" y="{h-10-bh}" width="{(w-24)/20:.3f}" height="{bh}" fill="{c}"/>'
 else:
  d=trend(w,h,count,variant);base+=f'<path d="{d}" fill="none" stroke="{c}" stroke-width="2.5"/>'
  if style=='two':base+=f'<path d="{trend(w,h,count//2,variant+1)}" fill="none" stroke="#cc8254" stroke-width="1.75" stroke-opacity="0.65"/>'
 return f'<svg class="diagram" width="{w}" height="{h}" viewBox="0 0 {w} {h}" style="width:{w}px;height:{h}px">{base}</svg>'
def image_uri(seed):
 im=Image.new('RGB',(112,54),(226,236,244));d=ImageDraw.Draw(im)
 for i in range(10):
  x=(i*17+seed*11)%108;y=(i*7+seed*9)%48;d.rectangle((x,y,min(111,x+18),min(53,y+12)),fill=(40+((i*17+seed*19)%180),80+((i*11)%130),110+((i*7)%110)))
 f=io.BytesIO();im.save(f,format='PNG');return 'data:image/png;base64,'+base64.b64encode(f.getvalue()).decode()
def fixture(scene):
 assert scene in SCENES
 html=['<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\';img-src data:;script-src \'none\'"><style>'+CSS+'</style><header id="header"><span class="logo">North Studio</span><nav class="nav">']
 for i,t in enumerate(('Overview','Reports','Library','Settings')):html.append(f'<div class="navitem">{icon(i)}{t}</div>')
 html.append('</nav></header><div class="shell"><main class="main" id="main"><h1 class="title">Workspace overview</h1><div class="subtitle">A sample dashboard with recent activity and illustrative metrics.</div><div class="metrics">')
 for i,(label,value) in enumerate((('Projects','24'),('Active tasks','38'),('Completed','112'),('Updates','16'))):html.append(f'<section class="metric" id="metric{i}"><div class="metriclabel">{icon(i)}{label}</div><div class="number">{value}</div><span class="chip">This week · overview</span></section>')
 html.append('</div><section class="sheet" id="chart-sheet"><div class="chart-row">')
 configurations={
  'text-and-icons':[(232,126,0,'bars'),(232,126,0,'bars'),(232,126,0,'bars')],
  'mixed-content':[(232,126,40,'line'),(232,126,0,'bars'),(232,126,28,'line')],
  'chart-rich':[(232,126,80,'two'),(232,126,64,'line'),(232,126,96,'two')],
 }[scene]
 for i,(w,h,n,mode) in enumerate(configurations):html.append(f'<div class="chartcard" id="chart{i}"><div class="chart-label">{["Weekly activity","Team capacity","Delivery trend"][i]}</div>{chart(w,h,n,i,mode)}<div class="muted">Illustrative reporting data</div></div>')
 html.append('</div></section><h2 style="font-size:18px;line-height:24px;margin:14px 0 8px">Recent articles</h2><section class="articles" id="articles">')
 for i,(title,desc) in enumerate((('Planning the next milestone','Review scope and capture the next set of decisions.'),('Working with clear priorities','Keep the team aligned on the most useful work.'),('Design notes for this week','A concise update on layout and visual consistency.'))):html.append(f'<article class="article" id="article{i}"><img class="thumb" width="223" height="108" src="{image_uri(i+1)}" alt="Synthetic artwork"><h3>{title}</h3><p>{desc}</p><div class="muted">Updated recently · 4 min read</div></article>')
 html.append('</section><footer style="margin-top:14px">Sample data · neutral benchmark content</footer></main><aside class="side" id="sidebar"><section class="sheet"><h2>Recent activity</h2>')
 for i,t in enumerate(('Notes updated','Review completed','New milestone added','Document shared','Task assigned','Draft saved','Meeting scheduled')):html.append(f'<div class="row" id="activity{i}">{icon(i)}<span>{t}</span></div>')
 html.append('</section><section class="sheet"><h2>Weekly checklist</h2>')
 for t in ('Review open items','Check project status','Plan next steps','Prepare weekly notes'):html.append(f'<div class="item"><span class="badge"></span><span>{t}</span></div>')
 html.append('<div class="muted">A simple local dashboard.</div></section></aside></div>')
 return ''.join(html)
def checked_binaries(old,new,base_dir,candidate_dir):
 bins={}
 for arm,binary,source,tree,folder in [('A',old,BASE_SOURCE,BASE_TREE,base_dir),('B',new,CAND_SOURCE,CAND_TREE,candidate_dir)]:
  assert subprocess.check_output(['git','-C',str(folder),'rev-parse','HEAD'],text=True).strip()==source
  assert subprocess.check_output(['git','-C',str(folder),'rev-parse','HEAD^{tree}'],text=True).strip()==tree
  subprocess.run(['git','-C',str(folder),'diff','--exit-code','HEAD','--','crates','Cargo.toml','Cargo.lock'],check=True)
  assert binary.is_file()
  bins[arm]=(binary.resolve(),hashlib.file_digest(binary.open('rb'),'sha256').hexdigest())
 assert bins['A'][1]!=bins['B'][1]
 return bins

def observe(binary,sha,html,folder,d):
 assert hashlib.file_digest(binary.open('rb'),'sha256').hexdigest()==sha
 folder.mkdir(parents=True,exist_ok=False);f=(folder/'fixture.html').resolve();f.write_text(html);sample=quiet(folder/'quiet.json')
 env=dict(os.environ)
 for k in ('HTTP_PROXY','HTTPS_PROXY','ALL_PROXY','NO_PROXY','http_proxy','https_proxy','all_proxy','no_proxy','RENDER_RASTER_PROFILE','RENDER_STAGE_TIMING'):env.pop(k,None)
 env['RENDER_STAGE_TIMING']='1';out=folder/'actual.png'
 cmd=['/usr/bin/prlimit','--as=1073741824','--cpu=10','--',str(binary),'--url',f.as_uri(),'--proxy','http://127.0.0.1:1','--width',str(WIDTH),'--height',str(HEIGHT),'--dpr',str(d),'--wait-ms','10000','--out',str(out),'--print-health']
 usage=run_wait4(cmd,env,folder/'stdout',folder/'stderr',15);assert usage['returncode']==0 and not usage['timed_out'] and usage['peak_rss_kib']<=256*1024,usage
 so,se=(folder/'stdout').read_text(),(folder/'stderr').read_text();assert 'FAIL GET http' not in so+se
 h=json.loads(next(l for l in reversed(so.splitlines()) if l.startswith('{')));assert h['ready_state']=='complete' and not h['timed_out'] and h['images_loaded']>=3 and h['images_failed']==0
 assert all(h[k]==0 for k in ('stylesheets_loaded','css_errors','scripts_executed','scripts_queued','scripts_failed','scripts_threw','page_fetches','navigations'))
 stages,plans,reuse=stage_reports(se);preps=len(stages['inline-svg']);assert preps>=2 and len(plans)==len(reuse)==preps,(preps,plans,reuse)
 assert len(stages['layout'])==len(stages['raster'])==len(stages['display'])==len(stages['cascade'])==preps
 geo=h['geometry'];ids={r.get('id') for r in geo};assert {'header','main','sidebar','chart-sheet','chart0','chart1','chart2','articles','article0','article1','article2'}<=ids
 with Image.open(out) as im:
  z=im.convert('RGBA');assert z.size==(WIDTH*d,HEIGHT*d) and any(a!=b for a,b in z.convert('RGB').getextrema());rgba=hashlib.sha256(z.tobytes()).hexdigest()
 stable={k:v for k,v in h.items() if k not in ('url','final_url','elapsed_ms','geometry')};total=[sum(stages[k][i] for k in ('cascade','inline-svg','layout','display','raster')) for i in range(preps)]
 row={'sha':sha,'load':sample,'usage':usage,'ready_elapsed_ms':h['elapsed_ms'],'stages':stages,'prep_total_ms':total,'first_prep_ms':total[0],'settled_prep_ms':total[-1],'first_svg_ms':stages['inline-svg'][0],'settled_svg_ms':stages['inline-svg'][-1],'total_svg_ms':sum(stages['inline-svg']),'plans':plans,'reuse':reuse,'geometry':geo,'health':stable,'rgba':rgba};(folder/'row.json').write_text(json.dumps(row,indent=2));return row

def main():
 a=argparse.ArgumentParser();a.add_argument('--old',type=Path,required=True);a.add_argument('--new',type=Path,required=True);a.add_argument('--base-dir',type=Path,required=True);a.add_argument('--candidate-dir',type=Path,required=True);a.add_argument('--out',type=Path,required=True);x=a.parse_args();x.out.mkdir(parents=True,exist_ok=False);bins=checked_binaries(x.old,x.new,x.base_dir,x.candidate_dir);allrows=[];results=[];deadline=time.monotonic()+300
 def save(): (x.out/'summary.json').write_text(json.dumps({'scope':'independently authored generic mixed content, not live or private; fresh processes and actual initial/settled re-render (not navigation cache)','base_source':BASE_SOURCE,'candidate_source':CAND_SOURCE,'base_tree':BASE_TREE,'candidate_tree':CAND_TREE,'binaries':{k:v[1] for k,v in bins.items()},'rows':allrows,'groups':results},indent=2))
 try:
  for scene in SCENES:
   html=fixture(scene)
   for d in (1,2):
    rows={'A':[],'B':[]}
    for i,arm in enumerate('ABBABAAB',1):
     assert time.monotonic()<deadline,'whole benchmark cap';r=observe(*bins[arm],html,x.out/scene/f'd{d}-{i}-{arm}',d);r.update(scene=scene,dpr=d,arm=arm,index=i);rows[arm].append(r);allrows.append(r);save()
    first=rows['A'][0];assert all(r['rgba']==first['rgba'] and r['geometry']==first['geometry'] and r['health']==first['health'] and r['plans']==first['plans'] and r['reuse']==first['reuse'] for arm in 'AB' for r in rows[arm]),(scene,d,'exact rendering/health/eligibility parity')
    stats={}
    for arm,rr in rows.items():
     stats[arm]={k:statistics.median(r[k] for r in rr) for k in ('ready_elapsed_ms','first_prep_ms','settled_prep_ms','first_svg_ms','settled_svg_ms','total_svg_ms')};stats[arm]['wall_ms']=statistics.median(r['usage']['wall_ms'] for r in rr);stats[arm]['wall_range_ms']=[min(r['usage']['wall_ms'] for r in rr),max(r['usage']['wall_ms'] for r in rr)];stats[arm]['peak_rss_kib']=max(r['usage']['peak_rss_kib'] for r in rr)
    results.append({'scene':scene,'dpr':d,'stats':stats,'raw_exact':True,'preparations':len(first['prep_total_ms'])});save();print('ORDINARY_MIXED_ACTUAL',scene,d,stats,'exact',True,flush=True)
 finally:save()
 assert len(allrows)==48 and len(results)==6
if __name__=='__main__':main()
