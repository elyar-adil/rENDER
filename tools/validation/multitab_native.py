"""Physical X11 browser input with independently busy authored local tabs."""
import contextlib,json,os,pathlib,re,statistics,subprocess,sys,tempfile,threading,time
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from PIL import Image,ImageChops
from Xlib import X,XK,display as XDisplay
from Xlib.ext import xtest

binary=pathlib.Path(sys.argv[1]).resolve()
output=pathlib.Path(sys.argv[2]).resolve();output.mkdir(parents=True,exist_ok=False)
N=6;TICKS=120;LOOPS=20000;ROI=(140,48,520,42)
state={"start":False}
class Handler(BaseHTTPRequestHandler):
    protocol_version="HTTP/1.1"
    def do_GET(self):
        if m:=re.fullmatch(r"/tab/(\d+)",self.path):
            tab=int(m.group(1))
            body=f"""<!doctype html><title>Tab {tab}</title><style>body{{margin:24px;font:16px sans-serif}}#count{{background:#13a749;color:white;padding:25px;width:200px}}</style><h1>Tab {tab}</h1><div id=count>Waiting</div><script>
let id={tab},tick=0,value=id;
function work(){{
 for(let i=0;i<{LOOPS};i++)value=(value+i)%1048573;
 tick++;
 if(tick%8===0)document.getElementById('count').textContent='Tick '+tick;
 if(tick<{TICKS})setTimeout(work,0);
 else{{document.title='Done '+id;console.log('FAIR_DONE '+id+' '+tick+' '+value);}}
}}
function poll(){{
 fetch('/poll/'+id).then(r=>r.text()).then(v=>{{
 if(v==='go'){{console.log('FAIR_START '+id);setTimeout(work,0);}}
 else setTimeout(poll,50);
 }}).catch(()=>setTimeout(poll,50));
}}
console.log('FAIR_READY '+id);poll();
</script>""".encode()
            return self.reply(body,"text/html; charset=utf-8")
        if re.fullmatch(r"/poll/\d+",self.path):
            return self.reply(b"go" if state["start"] else b"wait","text/plain")
        self.send_error(404)
    def reply(self,body,kind):
        self.send_response(200);self.send_header("Content-Type",kind)
        self.send_header("Content-Length",str(len(body)));self.send_header("Cache-Control","no-store")
        self.end_headers()
        with contextlib.suppress(BrokenPipeError,ConnectionResetError):self.wfile.write(body)
    def log_message(self,*args):pass
server=ThreadingHTTPServer(("127.0.0.1",0),Handler)
threading.Thread(target=server.serve_forever,daemon=True).start()
root=f"http://127.0.0.1:{server.server_port}"
d=XDisplay.Display()
log=output/"browser.log"
def trace():return log.read_text(errors="replace")
def ids(pattern):return set(map(int,re.findall(pattern,trace())))
def capture(w,roi=None):
    if roi is None:
        g=w.get_geometry();roi=(0,0,g.width,g.height)
    x,y,width,height=roi;reply=w.get_image(x,y,width,height,X.ZPixmap,0xffffffff)
    assert reply is not None and len(reply.data)==width*height*4
    return Image.frombytes("RGB",(width,height),reply.data,"raw","BGRX")
def diff(a,b):return sum(1 for p in ImageChops.difference(a,b).getdata() if any(p))
def window(p):
    end=time.monotonic()+20
    while time.monotonic()<end:
        assert p.poll() is None,trace()[-4000:]
        found=[]
        for w in d.screen().root.query_tree().children:
            with contextlib.suppress(Exception):
                g=w.get_geometry()
                if w.get_attributes().map_state==X.IsViewable and g.width>=600 and g.height>=400:found.append((g.width*g.height,w))
        if found:return max(found,key=lambda x:x[0])[1]
        time.sleep(.02)
    raise RuntimeError("no native window")
def key(name,down):
    code=d.keysym_to_keycode(XK.string_to_keysym(name));assert code,name
    xtest.fake_input(d,X.KeyPress if down else X.KeyRelease,code)
def ctrl(ch):
    key("Control_L",True);key(ch,True);key(ch,False);key("Control_L",False);d.sync()
def inject(w,word):
    w.set_input_focus(X.RevertToParent,X.CurrentTime);ctrl("l")
    for ch in word:key(ch,True);key(ch,False)
    d.sync()
def goto(w,url):
    w.set_input_focus(X.RevertToParent,X.CurrentTime);ctrl("t");time.sleep(.08);ctrl("l")
    subprocess.run(["xdotool","type","--delay","0",url],check=True,timeout=5)
    key("Return",True);key("Return",False);d.sync()
def wait_until(p,predicate,seconds,msg):
    end=time.monotonic()+seconds
    while time.monotonic()<end:
        assert p.poll() is None,trace()[-4000:]
        if predicate():return
        time.sleep(.02)
    raise RuntimeError(msg+": "+trace()[-4000:])
def cpu():
    return list(map(int,pathlib.Path("/proc/stat").read_text().splitlines()[0].split()[1:9]))
def proc_cpu(pid):
    fields=pathlib.Path(f"/proc/{pid}/stat").read_text().rsplit(") ",1)[1].split()
    return int(fields[11])+int(fields[12])
def reference(w,p,word,old):
    inject(w,word);end=time.monotonic()+5;last=None;stable=0
    while time.monotonic()<end:
        assert p.poll() is None
        im=capture(w,ROI)
        if diff(old,im)<150:time.sleep(.015);continue
        stable=stable+1 if last is not None and diff(last,im)<=100 else 0
        last=im
        if stable>=3:return im
        time.sleep(.015)
    raise RuntimeError("typed reference did not settle")
def stats(x):
    if not x:return None
    x=sorted(x);return {"n":len(x),"median":statistics.median(x),"p95":x[min(len(x)-1,int(len(x)*.95))],"max":max(x)}
with tempfile.TemporaryDirectory() as profile,log.open("wb") as fh:
    env=dict(os.environ,HOME=profile,XDG_DATA_HOME=profile+"/data",XDG_CACHE_HOME=profile+"/cache",XDG_CONFIG_HOME=profile+"/config",RENDER_TAB_PUMP_TRACE="1")
    p=subprocess.Popen([str(binary),root+"/tab/0"],env=env,stdout=fh,stderr=fh)
    try:
        w=window(p);all_ids=set(range(N))
        wait_until(p,lambda:0 in ids(r"FAIR_READY (\d+)"),20,"first tab not ready")
        for tab in range(1,N):
            goto(w,root+f"/tab/{tab}")
            wait_until(p,lambda tab=tab:tab in ids(r"FAIR_READY (\d+)"),20,f"tab {tab} not ready")
        assert ids(r"FAIR_READY (\d+)")==all_ids and not ids(r"FAIR_START (\d+)")
        refs=[];words=["fairprobe","faircheck"];initial=capture(w,ROI)
        for word in words:
            ref=reference(w,p,word,refs[-1] if refs else initial)
            ref.save(output/f"reference-{word}.png");refs.append(ref)
        assert diff(refs[0],refs[1])>150
        # These pre-workload probes quantify the same input/pixel oracle with
        # six loaded pages merely polling the local start gate.
        def probe(target,index):
            before=N-len(ids(r"FAIR_DONE (\d+)"))
            assert diff(capture(w,ROI),refs[target])>100,"tokens must alternate"
            began=time.monotonic();inject(w,words[target]);end=began+8
            while time.monotonic()<end:
                assert p.poll() is None
                im=capture(w,ROI)
                if diff(im,refs[target])<=100:break
                time.sleep(.006)
            else:raise RuntimeError("native typed input never became visible")
            return dict(index=index,input_ms=(time.monotonic()-began)*1000,busy_before=before,busy_after=N-len(ids(r"FAIR_DONE (\d+)")))
        pre=[probe(i%2,i) for i in range(8)]
        before=cpu();load0=os.getloadavg()[0];started=time.monotonic();state["start"]=True
        wait_until(p,lambda:ids(r"FAIR_START (\d+)")==all_ids,30,"not all six pages started")
        events=[]
        for i in range(32):
            if len(ids(r"FAIR_DONE (\d+)"))==N:break
            events.append(probe(i%2,i))
            if i in (0,8,16,24):capture(w).save(output/f"probe-{i}.png")
            time.sleep(.007+(i%5)*.004)
        wait_until(p,lambda:ids(r"FAIR_DONE (\d+)")==all_ids,120,"a tab was starved or lost work")
        work_wall=(time.monotonic()-started)*1000
        after=cpu();steal=100*(after[7]-before[7])/max(1,sum(after)-sum(before))
        results={}
        for mid,tick,value in re.findall(r"FAIR_DONE (\d+) (\d+) (\d+)",trace()):
            mid=int(mid);assert mid not in results
            results[mid]=[int(tick),int(value)]
        assert set(results)==all_ids
        for tab,(tick,value) in results.items():
            assert tick==TICKS and value==(tab+TICKS*LOOPS*(LOOPS-1)//2)%1048573,(tab,tick,value)
        lines=trace().splitlines();start=next(i for i,l in enumerate(lines) if "FAIR_START" in l)
        end=max(i for i,l in enumerate(lines) if "FAIR_DONE" in l)
        passes=[(int(t),int(turns),int(pages)) for t,turns,pages in re.findall(r"tab-pump-pass elapsed_us=(\d+) turns=(\d+) runnable_pages=(\d+)","\n".join(lines[start:end+1]))]
        # Measure actual process idle CPU after all finite tasks have ceased.
        time.sleep(.3);i0=proc_cpu(p.pid);t0=time.monotonic();time.sleep(2.0);i1=proc_cpu(p.pid)
        idle_cpu=100*(i1-i0)/os.sysconf("SC_CLK_TCK")/(time.monotonic()-t0)
        samples=[r["input_ms"] for r in events if r["busy_before"]==N and r["busy_after"]==N]
        load=max(load0,os.getloadavg()[0])
        summary=dict(tabs=N,ticks_each=TICKS,iterations_per_tick=LOOPS,events=events,pre_workload_input_ms=stats([r["input_ms"] for r in pre]),all_busy_input_ms=stats(samples),actual_pass_us=stats([x[0] for x in passes]),max_runnable_pages_per_pass=max((x[2] for x in passes),default=None),all_fair_completion=results,completion_wall_ms=work_wall,idle_cpu_pct=idle_cpu,steal_pct=steal,load=load,quiet=steal<=1.0 and load<=1.2*len(os.sched_getaffinity(0)))
        (output/"summary.json").write_text(json.dumps(summary,indent=2));print(json.dumps(summary),flush=True)
        assert len(samples)>=12,"insufficient actual simultaneous-work input probes"
        assert passes,"missing actual page-pump trace"
    finally:
        state["start"]=True;p.terminate()
        try:p.wait(timeout=5)
        except subprocess.TimeoutExpired:p.kill();p.wait()
        d.close();server.shutdown();server.server_close()
