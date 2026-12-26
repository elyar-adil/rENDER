#!/usr/bin/env python3
"""Actual native rENDER XTest + independent Chromium CDP on identical neutral fixtures.
No DOM input injection by harness; synthetic activation buttons belong to authored pages.
A behavior mismatch exits 1; a setup/reference failure exits 2.
"""
import argparse, base64, ctypes as C, hashlib, json, os, pathlib, re, subprocess as S, sys, time, traceback, urllib.request
from websockets.sync.client import connect

P=pathlib.Path(__file__).resolve().parent
A=argparse.ArgumentParser()
A.add_argument('--browser',required=True,type=pathlib.Path)
A.add_argument('--chrome',required=True,type=pathlib.Path)
A.add_argument('--out',required=True,type=pathlib.Path)
args=A.parse_args()
OUT=args.out.resolve();OUT.mkdir(parents=True,exist_ok=False)
CASES={
 'plain':[('native-1','plain'),('native-2','plain'),('cancel-native','canceled'),('synthetic','synthetic'),('mouse','mouse'),('generic','generic'),('cancel-synthetic','cancel-synthetic'),('disabled-native','disabled'),('disabled-synthetic','disabled-synthetic'),('dirty','dirty-action'),('edges','edges-action')],
 'react':[('controlled-1','controlled'),('controlled-2','controlled'),('uncontrolled-1','uncontrolled'),('uncontrolled-2','uncontrolled'),('synthetic','synthetic'),('mouse','mouse'),('generic','generic')],
 'vue':[('controlled-1','controlled'),('controlled-2','controlled'),('uncontrolled-1','uncontrolled'),('uncontrolled-2','uncontrolled'),('synthetic','synthetic'),('mouse','mouse'),('generic','generic')]
}
VERSIONS={'react':'19.3.1','vue':'3.5.48'}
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
def compact(o):
 return {k:o[k] for k in ['mounted','framework','version','controls','controlled','uncontrolled','dirty']}
def require_mount(o,kind):
 assert o['mounted']=='true' and o['framework']==kind,o
 if kind in VERSIONS:assert o['version']==VERSIONS[kind],o
 expected={'plain','canceled','disabled','dirty'} if kind=='plain' else {'controlled','uncontrolled'}
 assert set(o['controls'])==expected,o
 assert all(o['boxes'][i][2]>0 and o['boxes'][i][3]>0 for i in expected),o
def require_action(events,target,case):
 # A disabled native control may correctly have no click.
 if case=='disabled-native':return
 assert any(e['id']==target and e['type']=='click' and e['phase']=='capture' and e['trusted'] for e in events),(case,target,events)
def relevant(events):return [e for e in events if e['checkbox']]
def scan(log):
 obs=[];events=[];errors=[]
 if log.exists():
  for line in log.read_text(errors='replace').splitlines():
   for marker,arr in [('CHECKBOX_OBSERVATION ',obs),('CHECKBOX_EVENT ',events)]:
    if marker in line:
     try:arr.append(json.loads(line.split(marker,1)[1]))
     except json.JSONDecodeError:pass
   if 'CHECKBOX_ERROR ' in line:errors.append(line)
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
  env.update(RENDER_PROFILE_DIR=str(folder/'profile'),XDG_CONFIG_HOME=str(folder/'xdg-config'),XDG_CACHE_HOME=str(folder/'xdg-cache'),XDG_DATA_HOME=str(folder/'xdg-data'))
  self.proc=S.Popen([str(args.browser.resolve()),origin+'/'+kind+'/'],stdout=self.handle,stderr=S.STDOUT,env=env)
 def sync(self):self.X.XSync(self.D,0)
 def setup(self):
  self.xid=win(self.kind+' checkbox fixture')
  self.X.XSetInputFocus(self.D,self.xid,1,0);self.X.XResizeWindow(self.D,self.xid,960,856);self.sync()
  def ready():
   o,e,err=scan(self.log)
   if err:raise RuntimeError(err)
   return o[-1] if o and o[-1]['mounted']=='true' and o[-1]['viewport'][0]==960 else None
  return wait(ready,'native mount incomplete '+self.kind,30)
 def read(self):return scan(self.log)
 def click(self,id,o):
  ox,oy,w,h=position(self.xid);vp=o['viewport'];chrome=h-vp[1]
  assert w==vp[0] and 0<=chrome<200,(position(self.xid),vp)
  x,y,bw,bh=o['boxes'][id];assert bw>0 and bh>0 and 0<=x+bw/2<vp[0] and 0<=y+bh/2<vp[1],(id,o['boxes'][id],vp)
  self.T.XTestFakeMotionEvent(self.D,0,round(ox+x+bw/2),round(oy+chrome+y+bh/2),0)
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
  self.proc=S.Popen([str(args.chrome.resolve()),'--headless=new','--no-sandbox','--disable-gpu','--disable-dev-shm-usage','--disable-background-networking','--no-first-run','--no-proxy-server',f'--user-data-dir={folder/"profile"}','--window-size=960,760','--force-device-scale-factor=1','--remote-debugging-port=0','about:blank'],stdout=self.handle,stderr=S.STDOUT)
  self.kind=kind;self.url=origin+'/'+kind+'/';self.ws=None;self.seq=0;self.cdp_errors=[]
 def setup(self):
  def port():
   m=re.search(r'DevTools listening on ws://127\.0\.0\.1:(\d+)/',self.log.read_text(errors='replace'))
   return m[1] if m else None
  p=wait(port,'Chrome CDP startup failed',15)
  with urllib.request.urlopen('http://127.0.0.1:'+p+'/json/list',timeout=5) as f:pages=json.load(f)
  self.ws=connect(next(x['webSocketDebuggerUrl'] for x in pages if x['type']=='page'),max_size=16*1024*1024)
  self.call('Page.enable');self.call('Runtime.enable');self.call('Emulation.setDeviceMetricsOverride',{'width':960,'height':760,'deviceScaleFactor':1,'mobile':False})
  self.call('Page.navigate',{'url':self.url})
  def ready():
   o,e,err=self.read()
   if err:raise RuntimeError(err)
   return o[-1] if o and o[-1]['mounted']=='true' else None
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
     if isinstance(item.get('value'),str) and item['value'].startswith('CHECKBOX_ERROR '):self.cdp_errors.append(item['value'])
 def eval(self,expr):return self.call('Runtime.evaluate',{'expression':expr,'returnByValue':True})['result'].get('value')
 def read(self):
  obj=self.eval('window.checkboxObserver ? JSON.stringify(window.checkboxObserver) : null')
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
def collect(engine,kind,origin):
 folder=OUT/(engine+'-'+kind)
 driver=None;steps=[]
 try:
  driver=Native(kind,origin,folder) if engine=='render' else Chrome(kind,origin,folder)
  o=driver.setup();require_mount(o,kind)
  steps.append({'step':'initial','state':compact(o),'events':[],'geometry':{'boxes':o['boxes'],'viewport':o['viewport']},'shot':driver.shot('initial')})
  for case,id in CASES[kind]:
   before,events,errors=driver.read()
   if errors:raise RuntimeError(errors)
   start_seq=before[-1]['seq'];start_events=len(events)
   driver.click(id,before[-1])
   def observed():
    oo,ee,err=driver.read()
    if err:raise RuntimeError(err)
    if not oo or oo[-1]['seq']<=start_seq:return None
    if case!='disabled-native' and not any(e['id']==id and e['type']=='click' and e['phase']=='capture' and e['trusted'] for e in ee[start_events:]):return None
    return oo[-1]
   wait(observed,'actual input or observation missing '+engine+' '+kind+' '+case,12)
   time.sleep(.60) # settle framework state and keep physical clicks distinct
   oo,ee,err=driver.read()
   if err:raise RuntimeError(err)
   require_action(ee[start_events:],id,case)
   step={'step':case,'state':compact(oo[-1]),'events':relevant(ee[start_events:]),'geometry':{'boxes':oo[-1]['boxes'],'viewport':oo[-1]['viewport']},'shot':driver.shot(case)}
   steps.append(step)
   print('CHECKBOX_STEP',engine,kind,json.dumps(step,ensure_ascii=False),flush=True)
  report={'engine':engine,'kind':kind,'status':'observed','steps':steps}
 except Exception as e:
  report={'engine':engine,'kind':kind,'status':'setup-or-observation-failure','error':repr(e),'steps':steps}
  traceback.print_exc()
 finally:
  if driver is not None:
   try:driver.close()
   except Exception as e:report.update(status='setup-or-observation-failure',cleanup_error=repr(e))
 folder.mkdir(exist_ok=True)
 record(folder/'summary.json',report)
 return report
def bubble(step,id):return [e for e in step['events'] if e['phase']=='bubble' and e['id']==id]
def check_reference(reports):
 by={r['kind']:{s['step']:s for s in r['steps']} for r in reports}
 p=by['plain']
 for case,value in [('initial',False),('native-1',True),('native-2',False),('synthetic',True),('mouse',False),('generic',False)]:
  assert p[case]['state']['controls']['plain']['checked']==value,(case,p[case])
 for case,target in [('native-1','plain'),('native-2','plain'),('synthetic','plain'),('mouse','plain')]:
  e=bubble(p[case],target);assert [x['type'] for x in e]==['click','input','change'],(case,e)
  assert e[0]['checked']==p[case]['state']['controls'][target]['checked'] and all(x['trusted'] for x in e[1:]),(case,e)
  assert e[0]['trusted']==case.startswith('native'),(case,e)
 assert bubble(p['synthetic'],'plain')[0]['pointer'] and bubble(p['mouse'],'plain')[0]['mouse']
 assert [x['type'] for x in bubble(p['generic'],'plain')]==['click']
 for case in ['cancel-native','cancel-synthetic']:
  e=bubble(p[case],'canceled');assert len(e)==1 and e[0]['type']=='click' and e[0]['checked'] and e[0]['defaultPrevented'] and not p[case]['state']['controls']['canceled']['checked'],(case,e,p[case])
 for case in ['disabled-native','disabled-synthetic']:
  assert not bubble(p[case],'disabled') and not p[case]['state']['controls']['disabled']['checked'],p[case]
 assert json.loads(p['dirty']['state']['dirty'])==[[True,True,True],[False,True,True],[False,False,False],[False,True,True],[False,False,False],[True,False,False]],p['dirty']
 edges=json.loads(p['edges']['state']['dirty'])
 assert edges['nested'][1:]==[False,True] and ['redispatch','InvalidStateError'] in edges['nested'][0],edges
 assert edges['disabled'][1] is True and [e[0] for e in edges['disabled'][0]]==['click','input','change'],edges
 assert edges['detached'][1] is True and [e[0] for e in edges['detached'][0]]==['click'],edges
 assert edges['canceledDirty']==[False,True,False,False],edges
 assert edges['dirty']==[[False,0],[False,['checked']],[False,True,0],[False,True,True],[False,True,True]],edges
 assert edges['checkedAfterClear']==[True,0],edges
 assert edges['observerTiming']==[['data-before'],[],['checked'],['checked']],edges
 assert edges['descriptor']==['function','function',True,True,True,1,True],edges
 assert edges['brand']==[False,True] and edges['fieldset']==[True,False],edges
 for kind in ['react','vue']:
  r=by[kind]
  for case,model in [('initial','false:0'),('controlled-1','true:1'),('controlled-2','false:2'),('synthetic','true:3'),('mouse','false:4'),('generic','false:4')]:
   assert r[case]['state']['controlled']==model,(kind,case,r[case])
  assert r['uncontrolled-1']['state']['uncontrolled']=='true:1' and r['uncontrolled-2']['state']['uncontrolled']=='false:2',r
  assert r['controlled-1']['state']['controls']['controlled']['checked'] and not r['controlled-2']['state']['controls']['controlled']['checked'],r
 return True
def compare(ref,actual):
 diffs=[]
 for a,b in zip(ref,actual,strict=True):
  assert a['kind']==b['kind']
  for x,y in zip(a['steps'],b['steps'],strict=True):
   assert x['step']==y['step']
   for field in ('state','events'):
    if x[field]!=y[field]:diffs.append({'kind':a['kind'],'step':x['step'],'field':field,'chrome':x[field],'render':y[field]})
 return diffs
server_log=(OUT/'server.log').open('wb')
server=S.Popen([sys.executable,str(P/'serve.py')],stdout=S.PIPE,stderr=server_log,text=True)
try:
 line=server.stdout.readline().split();assert line[0]=='PORT' and len(line)==2,line
 origin='http://127.0.0.1:'+line[1]
 reference=[collect('chrome',kind,origin) for kind in CASES]
 actual=[collect('render',kind,origin) for kind in CASES]
 report={'binary_sha256':sha(args.browser.resolve()),'chrome_version':S.check_output([str(args.chrome.resolve()),'--version'],text=True).strip(),'reference':reference,'actual':actual}
 if any(r['status']!='observed' for r in reference):
  report['status']='reference-setup-failure';record(OUT/'summary.json',report);sys.exit(2)
 try:check_reference(reference)
 except AssertionError as e:
  report['status']='reference-contract-failure';report['reference_error']=repr(e);record(OUT/'summary.json',report);print(report['reference_error']);sys.exit(2)
 completed=[(x,y) for x,y in zip(reference,actual,strict=True) if y['status']=='observed']
 diffs=compare([x for x,y in completed],[y for x,y in completed])
 incomplete=len(completed)!=len(reference)
 report.update(status='setup-or-observation-failure' if incomplete else ('behavior-mismatch' if diffs else 'match'),differences=diffs)
 record(OUT/'summary.json',report)
 for d in diffs:print('CHECKBOX_DIFF',json.dumps(d,ensure_ascii=False),flush=True)
 print('CHECKBOX_BASELINE',report['status'],len(diffs),flush=True)
 sys.exit(2 if incomplete else (1 if diffs else 0))
finally:stop(server);server_log.close()
