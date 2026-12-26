#!/usr/bin/env python3
"""Actual XTest/Chromium native checkbox visuals. No harness DOM mutation.
All widget ROIs come from actual read-only observations. DPR must be observed,
not inferred from the requested scale. Chrome theme pixels need not equal ours.
"""
import argparse,base64,collections,ctypes as C,hashlib,json,os,pathlib,re,subprocess as S,sys,time,traceback,urllib.request
from websockets.sync.client import connect
P=pathlib.Path(__file__).resolve().parent
A=argparse.ArgumentParser()
A.add_argument('--browser',required=True,type=pathlib.Path)
A.add_argument('--chrome',required=True,type=pathlib.Path)
A.add_argument('--out',required=True,type=pathlib.Path)
A.add_argument('--dpr',required=True,type=int,choices=[1,2])
A.add_argument('--behavior-results',type=pathlib.Path)
args=A.parse_args()
OUT=args.out.resolve();OUT.mkdir(parents=True,exist_ok=False)
CONTROLS={'native','disabled','indeterminate','accent','none','custom','legend','denied','dark','transformed','direct-accent','pale'}
STEPS=[
 ('native-check','native',True,False),('native-restore','native',False,False),
 ('disabled','disabled',True,False),
 ('mixed-check','indeterminate',True,False),('mixed-uncheck','indeterminate',False,False),
 ('mixed-restore','restore',False,True),
 ('none-check','none',True,False),('none-restore','none',False,False),
 ('custom-check','custom',True,False),('custom-restore','custom',False,False),
 ('denied','denied',True,False),('legend-uncheck','legend',False,False),('legend-restore','legend',True,False)
]
def sha(p):
 h=hashlib.sha256()
 with p.open('rb') as f:
  for b in iter(lambda:f.read(1048576),b''):h.update(b)
 return h.hexdigest()
def wait(pred,why,timeout=12):
 end=time.monotonic()+timeout
 while time.monotonic()<end:
  v=pred()
  if v:return v
  time.sleep(.05)
 raise RuntimeError(why)
def stop(proc):
 if proc.poll() is None:
  proc.terminate()
  try:proc.wait(timeout=8)
  except S.TimeoutExpired:proc.kill();proc.wait(timeout=5)
def record(path,report):
 path.write_text(json.dumps(report,indent=2,ensure_ascii=False)+'\n')
def scan(log):
 obs=[];events=[];errors=[]
 if log.exists():
  for line in log.read_text(errors='replace').splitlines():
   for marker,arr in [('WIDGET_OBSERVATION ',obs),('WIDGET_EVENT ',events)]:
    if marker in line:
     try:arr.append(json.loads(line.split(marker,1)[1]))
     except json.JSONDecodeError:pass
   if 'WIDGET_ERROR ' in line:errors.append(line)
 return obs,events,errors
def win(title):
 def attempt():
  result=S.check_output(['xwininfo','-root','-tree'],text=True)
  m=re.search(r'(0x[0-9a-f]+) "'+re.escape(title)+r'[^"]*"',result,re.I)
  return int(m[1],16) if m else None
 return wait(attempt,'native window not found '+title,25)
def position(xid):
 s=S.check_output(['xwininfo','-id',hex(xid)],text=True)
 vals=[re.search(pattern,s) for pattern in [r'Absolute upper-left X:\s*(-?\d+)',r'Absolute upper-left Y:\s*(-?\d+)',r'Width:\s*(\d+)',r'Height:\s*(\d+)']]
 return tuple(int(m[1]) for m in vals)
class Native:
 def __init__(self,kind,origin,folder):
  self.folder=folder;folder.mkdir()
  self.log=folder/'native.log';self.handle=self.log.open('wb');self.kind=kind
  self.X=C.CDLL('libX11.so.6');self.T=C.CDLL('libXtst.so.6')
  self.X.XOpenDisplay.argtypes=[C.c_char_p];self.X.XOpenDisplay.restype=C.c_void_p
  self.D=self.X.XOpenDisplay(None);assert self.D
  self.X.XSetInputFocus.argtypes=[C.c_void_p,C.c_ulong,C.c_int,C.c_ulong]
  self.X.XResizeWindow.argtypes=[C.c_void_p,C.c_ulong,C.c_uint,C.c_uint]
  self.X.XSync.argtypes=[C.c_void_p,C.c_int]
  self.X.XCloseDisplay.argtypes=[C.c_void_p]
  self.T.XTestFakeMotionEvent.argtypes=[C.c_void_p,C.c_int,C.c_int,C.c_int,C.c_ulong]
  self.T.XTestFakeButtonEvent.argtypes=[C.c_void_p,C.c_uint,C.c_int,C.c_ulong]
  env={k:v for k,v in os.environ.items() if not k.startswith('RENDER_JS_')}
  env.update(RENDER_PROFILE_DIR=str(folder/'profile'),XDG_CONFIG_HOME=str(folder/'xdg-config'),XDG_CACHE_HOME=str(folder/'xdg-cache'),XDG_DATA_HOME=str(folder/'xdg-data'),WINIT_X11_SCALE_FACTOR=str(args.dpr))
  self.proc=S.Popen([str(args.browser.resolve()),origin+'/'+kind+'/'],stdout=self.handle,stderr=S.STDOUT,env=env)
 def sync(self):self.X.XSync(self.D,0)
 def setup(self):
  self.xid=win(self.kind+' checkbox fixture')
  self.X.XSetInputFocus(self.D,self.xid,1,0);self.X.XResizeWindow(self.D,self.xid,960*args.dpr,856*args.dpr);self.sync()
  def ready():
   o,e,err=scan(self.log)
   if err:raise RuntimeError(err)
   return o[-1] if o and o[-1]['viewport'][0]==960 and o[-1]['viewport'][2]==args.dpr and set(o[-1]['controls'])==CONTROLS else None
  return wait(ready,'native mount incomplete '+self.kind,30)
 def read(self):return scan(self.log)
 def click(self,id,o):
  ox,oy,w,h=position(self.xid);vp=o['viewport'];dpr=vp[2];chrome=h-round(vp[1]*dpr)
  assert w==round(vp[0]*dpr) and 0<=chrome<400,(position(self.xid),vp)
  x,y,bw,bh=o['boxes'][id];assert bw>0 and bh>0 and 0<=x+bw/2<vp[0] and 0<=y+bh/2<vp[1],(id,o['boxes'][id],vp)
  self.T.XTestFakeMotionEvent(self.D,0,round(ox+(x+bw/2)*dpr),round(oy+chrome+(y+bh/2)*dpr),0)
  self.T.XTestFakeButtonEvent(self.D,1,1,0);self.T.XTestFakeButtonEvent(self.D,1,0,0);self.sync()
 def shot(self,label):
  p=self.folder/(label+'.png')
  S.run(['import','-window',hex(self.xid),'-depth','8',str(p)],check=True,timeout=10)
  return sha(p)
 def close(self):
  stop(self.proc);self.handle.close();self.X.XCloseDisplay(self.D)
class Chrome:
 def __init__(self,kind,origin,folder):
  self.folder=folder;folder.mkdir();self.log=folder/'chrome.log';self.handle=self.log.open('wb')
  self.proc=S.Popen([str(args.chrome.resolve()),'--headless=new','--no-sandbox','--disable-gpu','--disable-dev-shm-usage','--disable-background-networking','--no-first-run','--no-proxy-server',f'--user-data-dir={folder/"profile"}','--window-size=960,760',f'--force-device-scale-factor={args.dpr}','--remote-debugging-port=0','about:blank'],stdout=self.handle,stderr=S.STDOUT)
  self.kind=kind;self.url=origin+'/'+kind+'/';self.ws=None;self.seq=0;self.cdp_errors=[]
 def setup(self):
  def port():
   m=re.search(r'DevTools listening on ws://127\.0\.0\.1:(\d+)/',self.log.read_text(errors='replace'))
   return m[1] if m else None
  p=wait(port,'Chrome CDP startup failed',15)
  with urllib.request.urlopen('http://127.0.0.1:'+p+'/json/list',timeout=5) as f:pages=json.load(f)
  self.ws=connect(next(x['webSocketDebuggerUrl'] for x in pages if x['type']=='page'),max_size=16*1024*1024)
  self.call('Page.enable');self.call('Runtime.enable');self.call('Emulation.setDeviceMetricsOverride',{'width':960,'height':760,'deviceScaleFactor':args.dpr,'mobile':False})
  self.call('Page.navigate',{'url':self.url})
  def ready():
   o,e,err=self.read()
   if err:raise RuntimeError(err)
   return o[-1] if o and o[-1]['viewport'][0]==960 and o[-1]['viewport'][2]==args.dpr and set(o[-1]['controls'])==CONTROLS else None
  return wait(ready,'Chrome mount incomplete '+self.kind,20)
 def call(self,method,params=None):
  self.seq+=1;n=self.seq;self.ws.send(json.dumps({'id':n,'method':method,'params':params or {}}))
  while True:
   r=json.loads(self.ws.recv(timeout=10))
   if r.get('id')==n:
    if 'error' in r:raise RuntimeError(r['error'])
    return r.get('result',{})
   if r.get('method')=='Runtime.exceptionThrown':self.cdp_errors.append(r)
   if r.get('method')=='Runtime.consoleAPICalled':
    for item in r.get('params',{}).get('args',[]):
     if isinstance(item.get('value'),str) and item['value'].startswith('WIDGET_ERROR '):self.cdp_errors.append(item['value'])
 def eval(self,expr):return self.call('Runtime.evaluate',{'expression':expr,'returnByValue':True})['result'].get('value')
 def read(self):
  obj=self.eval('window.visualObserver ? JSON.stringify(window.visualObserver) : null')
  if not obj:return [],[],self.cdp_errors
  data=json.loads(obj);return data['observations'],data['events'],self.cdp_errors
 def click(self,id,o):
  x,y,w,h=o['boxes'][id];x+=w/2;y+=h/2
  assert w>0 and h>0 and 0<=x<960 and 0<=y<760,(id,o['boxes'][id])
  for ty,button,buttons,count in [('mouseMoved','none',0,0),('mousePressed','left',1,1),('mouseReleased','left',0,1)]:
   self.call('Input.dispatchMouseEvent',{'type':ty,'x':x,'y':y,'button':button,'buttons':buttons,'clickCount':count})
 def shot(self,label):
  p=self.folder/(label+'.png');p.write_bytes(base64.b64decode(self.call('Page.captureScreenshot',{'format':'png','fromSurface':True})['data']));return sha(p)
 def close(self):
  if self.ws is not None:self.ws.close()
  stop(self.proc);self.handle.close()

def screenshot(path):
 w,h=map(int,S.check_output(['identify','-format','%w %h',str(path)],text=True).split())
 raw=S.check_output(['convert',str(path),'-depth','8','RGB:-'])
 assert len(raw)==w*h*3,(path,w,h,len(raw))
 return w,h,raw

def crop(image,geometry,id):
 w,h,raw=image;vw,vh,dpr=geometry['viewport'];assert w==round(vw*dpr),(w,vw,dpr)
 dy=h-round(vh*dpr);assert 0<=dy<400,(w,h,geometry['viewport'])
 x,y,bw,bh=geometry['boxes'][id]
 x0,x1=round(x*dpr),round((x+bw)*dpr)
 y0,y1=round(y*dpr)+dy,round((y+bh)*dpr)+dy
 assert 0<=x0<x1<=w and 0<=y0<y1<=h,(id,(x0,y0,x1,y1),(w,h))
 data=b''.join(raw[(y*w+x0)*3:(y*w+x1)*3] for y in range(y0,y1))
 return x1-x0,y1-y0,data

def roi_info(image,geometry,id):
 w,h,data=crop(image,geometry,id)
 counts=collections.Counter(tuple(data[i:i+3]) for i in range(0,len(data),3))
 middle=collections.Counter(tuple(data[(y*w+x)*3:(y*w+x)*3+3]) for y in range(round(h*.2),round(h*.8)) for x in range(round(w*.2),round(w*.8)))
 color=lambda c:'#%02x%02x%02x'%c
 return {'size':[w,h],'sha256':hashlib.sha256(data).hexdigest(),'colors':{color(k):v for k,v in counts.items()},'interior':{color(k):v for k,v in middle.items()}}

def page_pixel(image,geometry,x,y):
 w,h,data=image;vw,vh,dpr=geometry['viewport'];xx=round(x*dpr);yy=round(y*dpr)+h-round(vh*dpr)
 assert 0<=xx<w and 0<=yy<h
 return '#%02x%02x%02x'%tuple(data[(yy*w+xx)*3:(yy*w+xx)*3+3])

def capture(driver,stage,o,events):
 digest=driver.shot(stage);image=screenshot(driver.folder/(stage+'.png'))
 rois={id:roi_info(image,o,id) for id in sorted(CONTROLS|{'unrelated'})}
 return {'step':stage,'controls':o['controls'],'styles':o['styles'],'viewport':o['viewport'],'boxes':o['boxes'],'events':events,'shot':digest,'rois':rois,
         'transformSamples':[page_pixel(image,o,435,46),page_pixel(image,o,455,54)]}

def collect_visual(engine,origin):
 folder=OUT/engine;driver=None;steps=[];initial_presentation=None
 try:
  driver=Native('visual',origin,folder) if engine=='render' else Chrome('visual',origin,folder)
  o=driver.setup()
  assert o['controls']['native'][:3]==[False,False,False]
  assert o['controls']['indeterminate'][:3]==[False,False,True]
  assert o['controls']['disabled'][0] and o['controls']['denied'][0] and o['controls']['legend'][0]
  assert o['styles']['none'][0]=='none' and o['styles']['custom'][0]=='none'
  # Preserve both the first observed presentation and an independently
  # settled initial frame. No input, DOM write, marker, or expected-pixel wait
  # is performed here. The fixed 600 ms settling also applies if the first
  # image already looks correct; the mandatory visual assertions still use
  # the settled initial and do not choose an image by its colors.
  observations,events,errors=driver.read()
  assert not errors and not events,(errors,events)
  first=observations[-1]
  assert first['controls']==o['controls'] and first['boxes']==o['boxes'] and first['viewport']==o['viewport']
  started=time.monotonic()
  immediate=capture(driver,'initial-immediate',first,[])
  first_elapsed=(time.monotonic()-started)*1000
  initial_presentation={'immediate':immediate,'settled':None,'immediate_capture_elapsed_ms':first_elapsed,'fixed_settle_ms':600}
  time.sleep(.60)
  observations,events,errors=driver.read()
  assert not errors and not events,(errors,events)
  settled=observations[-1]
  assert settled['controls']==first['controls'] and settled['boxes']==first['boxes'] and settled['viewport']==first['viewport']
  initial=capture(driver,'initial',settled,[])
  settled_elapsed=(time.monotonic()-started)*1000
  observations,events,errors=driver.read()
  assert not errors and not events,(errors,events)
  latest=observations[-1]
  assert latest['controls']==first['controls'] and latest['boxes']==first['boxes'] and latest['viewport']==first['viewport']
  initial_presentation.update({'settled':initial,'settled_capture_elapsed_ms':settled_elapsed,
                               'no_interaction':True,'same_dom_geometry':True,
                               'mixed_pixel_changed_without_input':immediate['rois']['indeterminate']['sha256']!=initial['rois']['indeterminate']['sha256']})
  steps.append(initial)
  for stage,id,checked,indeterminate in STEPS:
   oo,ee,err=driver.read()
   assert not err,err
   prev=oo[-1]['seq'];n=len(ee)
   driver.click(id,oo[-1])
   target='indeterminate' if id=='restore' else id
   def observed():
    observations,events,errors=driver.read()
    if errors:raise RuntimeError(errors)
    if not observations or observations[-1]['seq']<=prev:return None
    if id not in ('disabled','denied') and not any(x==['click',id,True] for x in events[n:]):return None
    current=observations[-1]
    if current['controls'][target][0]!=checked or current['controls'][target][2]!=indeterminate:return None
    return current
   wait(observed,'trusted action or state not observed: '+stage,12)
   time.sleep(.40)
   oo,ee,err=driver.read();assert not err,err
   if id in ('disabled','denied'):assert not any(x[1]==id for x in ee[n:]),ee[n:]
   steps.append(capture(driver,stage,oo[-1],ee[n:]))
  report={'engine':engine,'status':'observed','steps':steps,'initial_presentation':initial_presentation}
 except Exception as exc:
  traceback.print_exc();report={'engine':engine,'status':'setup-or-observation-failure','error':repr(exc),'steps':steps,'initial_presentation':initial_presentation}
 finally:
  if driver is not None:
   try:driver.close()
   except Exception as exc:report.update(status='setup-or-observation-failure',cleanup_error=repr(exc))
 folder.mkdir(exist_ok=True);record(folder/'summary.json',report);return report

def check_visual(report):
 rows={x['step']:x for x in report['steps']}
 roi=lambda s,id:rows[s]['rois'][id]
 digest=lambda s,id:roi(s,id)['sha256']
 assert digest('initial','native')!=digest('native-check','native')
 assert digest('initial','native')==digest('native-restore','native')
 assert digest('initial','disabled')==digest('disabled','disabled')
 assert len({digest(s,'indeterminate') for s in ('initial','mixed-check','mixed-uncheck')})==3
 assert digest('initial','indeterminate')==digest('mixed-restore','indeterminate')
 assert digest('initial','none')==digest('none-check','none')==digest('none-restore','none')
 assert digest('initial','custom')!=digest('custom-check','custom')
 assert digest('initial','custom')==digest('custom-restore','custom')
 assert digest('initial','denied')==digest('denied','denied')
 assert digest('initial','legend')!=digest('legend-uncheck','legend')
 assert digest('initial','legend')==digest('legend-restore','legend')
 for row in rows.values():
  assert row['rois']['unrelated']['sha256']==digest('initial','unrelated')
 for step,id,color in [('initial','none','#112233'),('none-check','none','#112233'),('initial','custom','#112233'),('custom-check','custom','#00ff00'),('initial','unrelated','#123456')]:
  r=roi(step,id);w,h=r['size'];assert r['colors']=={color:w*h},(report['engine'],step,id,r)
 assert roi('initial','accent')['colors'].get('#d43c21',0)>0
 assert roi('initial','direct-accent')['colors'].get('#1e7d42',0)>0
 left,right=rows['initial']['transformSamples'];assert left not in ('#ffffff','#0068d7') and right=='#ffffff',(report['engine'],left,right)
 if report['engine']=='render':
  check=roi('native-check','native')
  assert check['interior'].get('#0068d7',0)>0 and check['interior'].get('#ffffff',0)>0,check
  assert roi('initial','dark')['colors'].get('#63a1ff',0)>0
  pale=roi('initial','pale')['colors'];assert pale.get('#ffffff',0)>0 and pale.get('#000000',0)>0 and pale.get('#767676',0)>0,pale
  assert digest('initial','disabled')==digest('initial','denied')!=digest('initial','legend')

def check_framework_images(folder):
 # The existing gate already compared all 28 independent state/event steps.
 data=json.loads((folder/'summary.json').read_text());assert data['status']=='match' and not data['differences']
 proof=[]
 # Exact native button crop from verified R2 public neutral artifact 17897147950.
 # All three prior native fixtures painted the same 240x36 RGB pixels.
 previous_button='1883df72c1274baa1a427b760d7a146ee3a7d7747219e85ef80917c51b64f4f8'
 for app in data['actual']:
  initial=app['steps'][0]
  image=screenshot(folder/('render-'+app['kind'])/'initial.png')
  actual_button=roi_info(image,initial['geometry'],'synthetic')
  assert actual_button['size']==[240,36] and actual_button['sha256']==previous_button,(app['kind'],actual_button)
  proof.append(['unchanged-R2-button',app['kind'],actual_button['sha256']])
 for reports in [data['reference'],data['actual']]:
  for app in reports:
   if app['kind'] not in ('react','vue'):continue
   steps={x['step']:x for x in app['steps']}
   for id in ('controlled','uncontrolled'):
    digests=[]
    for label in ('initial',id+'-1',id+'-2'):
     step=steps[label];image=screenshot(folder/(app['engine']+'-'+app['kind'])/(label+'.png'))
     digests.append(roi_info(image,step['geometry'],id)['sha256'])
    assert digests[0]!=digests[1] and digests[0]==digests[2],(app['engine'],app['kind'],id,digests)
    proof.append([app['engine'],app['kind'],id,digests])
 return proof

log=(OUT/'server.log').open('wb')
server=S.Popen([sys.executable,str(P/'serve.py')],stdout=S.PIPE,stderr=log,text=True)
try:
 line=server.stdout.readline().split();assert line[0]=='PORT' and len(line)==2,line
 origin='http://127.0.0.1:'+line[1]
 reports=[collect_visual(engine,origin) for engine in ('chrome','render')]
 result={'binary_sha256':sha(args.browser.resolve()),'chrome_version':S.check_output([str(args.chrome.resolve()),'--version'],text=True).strip(),'dpr':args.dpr,'reports':reports}
 try:
  assert all(r['status']=='observed' for r in reports),[r['status'] for r in reports]
  for r in reports:check_visual(r)
  for a,b in zip(reports[0]['steps'],reports[1]['steps'],strict=True):
   assert a['step']==b['step'] and a['controls']==b['controls'] and a['events']==b['events'],(a['step'],a['controls'],b['controls'],a['events'],b['events'])
   for id in ('none','custom','unrelated'):assert a['rois'][id]['sha256']==b['rois'][id]['sha256'],(a['step'],id)
  if args.behavior_results:result['framework_pixels']=check_framework_images(args.behavior_results)
  result['status']='match';record(OUT/'summary.json',result);print('CHECKBOX_VISUAL PASS dpr',args.dpr,flush=True)
 except Exception as exc:
  result.update(status='mismatch',error=repr(exc));record(OUT/'summary.json',result);raise
finally:stop(server);log.close()
