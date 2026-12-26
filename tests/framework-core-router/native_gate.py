#!/usr/bin/env python3
"""Real native trusted XTest input; only read-only fixture observer, no DOM action injection."""
import argparse,ctypes as C,hashlib,json,os,pathlib,re,subprocess as S,sys,time
P=pathlib.Path(__file__).resolve().parent
A=argparse.ArgumentParser();A.add_argument('--browser',required=True,type=pathlib.Path);A.add_argument('--out',required=True,type=pathlib.Path);A.add_argument('--framework',choices=['react','vue','both'],default='both');A.add_argument('--kind',choices=['core','router'],default='core');args=A.parse_args();out=args.out.resolve();out.mkdir(parents=True,exist_ok=False)
X=C.CDLL('libX11.so.6');T=C.CDLL('libXtst.so.6');X.XOpenDisplay.argtypes=[C.c_char_p];X.XOpenDisplay.restype=C.c_void_p;D=X.XOpenDisplay(None);assert D,'authenticated X11 display unavailable'
X.XSetInputFocus.argtypes=[C.c_void_p,C.c_ulong,C.c_int,C.c_ulong];X.XResizeWindow.argtypes=[C.c_void_p,C.c_ulong,C.c_uint,C.c_uint];X.XSync.argtypes=[C.c_void_p,C.c_int];X.XStringToKeysym.argtypes=[C.c_char_p];X.XStringToKeysym.restype=C.c_ulong;X.XKeysymToKeycode.argtypes=[C.c_void_p,C.c_ulong];X.XKeysymToKeycode.restype=C.c_uint8
T.XTestFakeMotionEvent.argtypes=[C.c_void_p,C.c_int,C.c_int,C.c_int,C.c_ulong];T.XTestFakeButtonEvent.argtypes=[C.c_void_p,C.c_uint,C.c_int,C.c_ulong];T.XTestFakeKeyEvent.argtypes=[C.c_void_p,C.c_uint,C.c_int,C.c_ulong]

def sync():X.XSync(D,0)
def scan(log):
 if not log.exists():return [],[],[]
 text=log.read_text(errors='replace');obs=[];events=[];errors=[]
 for line in text.splitlines():
  for label,r in [('FRAMEWORK_OBSERVATION ',obs),('FRAMEWORK_EVENT ',events)]:
   if label in line:
    try:r.append(json.loads(line.split(label,1)[1]))
    except json.JSONDecodeError:pass
  if 'FRAMEWORK_ERROR ' in line or 'FRAMEWORK_REJECTION ' in line:errors.append(line)
 return obs,events,errors

def wait_obs(log,pred,start=0,timeout=8):
 end=time.monotonic()+timeout
 while time.monotonic()<end:
  observations,events,errors=scan(log)
  for o in reversed(observations[start:]):
   if pred(o):return o
  time.sleep(.05)
 raise AssertionError({'wanted':'observation predicate','last':scan(log)[0][-2:],'errors':scan(log)[2]})
def window(title,timeout=15):
 end=time.monotonic()+timeout
 while time.monotonic()<end:
  lines=S.check_output(['xwininfo','-root','-tree'],text=True)
  m=re.search(r'(0x[0-9a-f]+) "'+re.escape(title)+r'[^"]*"',lines,re.I)
  if m:return int(m[1],16)
  time.sleep(.1)
 raise AssertionError('window not found '+title+'\n'+lines)
def position(xid):
 s=S.check_output(['xwininfo','-id',hex(xid)],text=True);x=re.search(r'Absolute upper-left X:\s*(-?\d+)',s);y=re.search(r'Absolute upper-left Y:\s*(-?\d+)',s);w=re.search(r'Width:\s*(\d+)',s);h=re.search(r'Height:\s*(\d+)',s);return tuple(int(m[1]) for m in (x,y,w,h))
def sha(p):return hashlib.sha256(p.read_bytes()).hexdigest()
def run(framework,origin):
 folder=out/f'{framework}-{args.kind}';folder.mkdir();log=folder/'native.log';url=f'{origin}/{framework}/{args.kind}/?observe=1';env={k:v for k,v in os.environ.items() if not k.startswith('RENDER_JS_')};env['RENDER_PROFILE_DIR']=str(folder/'profile');env['XDG_CONFIG_HOME']=str(folder/'xdg-config');env['XDG_CACHE_HOME']=str(folder/'xdg-cache');env['XDG_DATA_HOME']=str(folder/'xdg-data')
 results=[];failures=[];last=None
 with log.open('wb') as fh:
  browser=S.Popen([str(args.browser.resolve()),url],stdout=fh,stderr=S.STDOUT,env=env)
  try:
   xid=window(framework+' '+args.kind+' fixture');X.XSetInputFocus(D,xid,1,0);X.XResizeWindow(D,xid,960,856);sync()
   last=wait_obs(log,lambda o:o.get('mounted')=='true' and o.get('viewport',[None])[0]==960,timeout=20)
   ox,oy,w,h=position(xid);vp=last['viewport'];chrome=h-vp[1];assert chrome>=0 and chrome<200 and w==vp[0],(position(xid),vp,chrome)
   print(framework,'native window',position(xid),'viewport',vp,'chrome',chrome,flush=True)
   def shot(label):
    file=folder/(label+'.png');S.run(['import','-window',hex(xid),'-depth','8',str(file)],check=True,timeout=10);return sha(file)
   def click(id):
    o=scan(log)[0][-1];x,y,bw,bh=o['boxes'][id];assert bw>0 and bh>0 and 0<=x+bw/2<vp[0] and 0<=y+bh/2<vp[1],(id,o['boxes'][id],vp)
    T.XTestFakeMotionEvent(D,0,round(ox+x+bw/2),round(oy+chrome+y+bh/2),0);T.XTestFakeButtonEvent(D,1,1,0);T.XTestFakeButtonEvent(D,1,0,0);sync()
   def step(label,action,pred,trust_id=None):
    nonlocal last
    n=len(scan(log)[0]);en=len(scan(log)[1]);rec={'step':label}
    try:
     action();last=wait_obs(log,pred,n);rec['state']=last
     if trust_id:assert any(e.get('id')==trust_id and e.get('type')=='click' and e.get('trusted') for e in scan(log)[1][en:]),('trusted click missing',trust_id,scan(log)[1][en:])
    except Exception as e:rec['failure']=repr(e);failures.append(label)
    try:rec['png_sha256']=shot(label)
    except Exception as e:rec['image_failure']=repr(e);failures.append(label+'-image')
    results.append(rec);print(framework,json.dumps(rec,ensure_ascii=False),flush=True)
   results.append({'step':'initial','state':last,'png_sha256':shot('initial')});
   if args.kind=='core':
    assert last['count']=='Count: 0' and last['rows']==[['a','Alpha'],['b','Beta'],['c','Gamma']] and last['version']=={'react':'19.3.1','vue':'3.5.48'}[framework],last
    step('increment-1',lambda:click('increment'),lambda o:o['count']=='Count: 1' and o['trusted']=='Trusted: true','increment')
    step('increment-2',lambda:click('increment'),lambda o:o['count']=='Count: 2' and o['trusted']=='Trusted: true','increment')
    step('reorder',lambda:click('reorder'),lambda o:o['rows']==[['c','Gamma'],['a','Alpha'],['b','Beta']] and o['keyIdentity'],'reorder')
    def type_text():
     click('entry');time.sleep(.1)
     for char in 'render42':
      k=X.XKeysymToKeycode(D,X.XStringToKeysym(char.encode()));assert k,char
      T.XTestFakeKeyEvent(D,k,1,0);T.XTestFakeKeyEvent(D,k,0,0);sync();time.sleep(.06)
    step('input',type_text,lambda o:o['echo']=='Echo: render42' and o['input']=='render42')
    step('fetch',lambda:click('load'),lambda o:o['status']=='Status: done' and o['message']=='Data: Mercury / Venus / Earth','load')
    step('scroll',lambda:click('scroll'),lambda o:o['scrollY']>0 and 0<=o['boxes']['bottom'][1]<o['viewport'][1],'scroll')
    if not failures or 'scroll' not in failures:step('back-top',lambda:click('back-top'),lambda o:o['scrollY']==0,'back-top')
   else:
    assert last['route']=='Home',last
    step('detail',lambda:click('detail'),lambda o:o['route']=='Detail 42' and o['routeLocation']=='/detail/42' and o['path'].endswith('/detail/42'),'detail')
    step('back',lambda:click('route-back'),lambda o:o['route']=='Home' and o['routeLocation']=='/?observe=1','route-back')
    step('forward',lambda:click('route-forward'),lambda o:o['route']=='Detail 42' and o['routeLocation']=='/detail/42','route-forward')
  except Exception as e:
   failures.append('setup');print(framework,'setup failure',repr(e),flush=True)
  finally:
   browser.terminate();
   try:browser.wait(timeout=8)
   except S.TimeoutExpired:browser.kill();browser.wait()
 observations,events,errors=scan(log);r={'framework':framework,'kind':args.kind,'failures':failures,'errors':errors,'steps':results,'observations':observations,'events':events};(folder/'summary.json').write_text(json.dumps(r,indent=2)+'\n');return r

svlog=(out/'server.log').open('wb');server=S.Popen([sys.executable,str(P/'serve.py')],stdout=S.PIPE,stderr=svlog,text=True)
try:
 port=server.stdout.readline().split()[1];origin=f'http://127.0.0.1:{port}';rs=[run(fw,origin) for fw in (['react','vue'] if args.framework=='both' else [args.framework])];(out/'summary.json').write_text(json.dumps({'binary_sha256':sha(args.browser.resolve()),'reports':rs,'scope':'actual native XTest trusted input on local fixtures only'},indent=2)+'\n');sys.exit(1 if any(r['failures'] or r['errors'] for r in rs) else 0)
finally:server.terminate();server.wait(timeout=5);svlog.close()
