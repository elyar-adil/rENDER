"""Physical wheel-to-native-pixel latency and actual page packing stages."""
import contextlib,hashlib,json,os,pathlib,re,statistics,subprocess,sys,tempfile,threading,time
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from PIL import Image,ImageChops
from Xlib import X,XK,display as XDisplay
from Xlib.ext import xtest

binary=pathlib.Path(sys.argv[1]).resolve()
output=pathlib.Path(sys.argv[2]).resolve();output.mkdir(parents=True,exist_ok=False)
COLORS=[(26,70,108),(63,125,152),(170,109,54),(78,118,52),(110,59,150)]
FIXED=(219,37,27);STICKY=(21,173,135)
fixture=sys.argv[4]
variant=sys.argv[5]
OTHER=(201,53,189)
card_html='<div class=cards><span>Render native</span><span>Page layout</span></div>' if fixture=='cards' else ''
body=("<!doctype html><title>Physical scroll</title><meta charset=utf-8><style>html,body{margin:0;padding:0}body{height:9600px}header{position:fixed;top:0;left:0;right:0;height:40px;background:rgb(219,37,27);z-index:5}aside{position:fixed;top:42px;left:0;width:100px;height:22px;background:rgb(21,173,135);z-index:4}.band{height:96px}.cards{display:flex;gap:12px;width:420px;padding:9px}.cards span{display:block;width:164px;height:55px;padding:6px;border-radius:12px;background:linear-gradient(135deg,#f2f6fc,#a7bfdd);box-shadow:0 3px 10px #0005;color:#23334a;font:16px sans-serif}</style><header></header><aside></aside>"+''.join(('<div class=band style="background:rgb(%d,%d,%d)">'+card_html+'</div>')%COLORS[i%len(COLORS)] for i in range(100))).encode()
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        payload=(b'<!doctype html><title>Other native page</title><style>html,body{margin:0;height:100%;background:rgb(201,53,189)}</style><body></body>' if self.path.startswith('/other') else body)
        self.send_response(200);self.send_header("Content-Type","text/html; charset=utf-8");self.send_header("Content-Length",str(len(payload)));self.end_headers();self.wfile.write(payload)
    def log_message(self,*args):pass
server=ThreadingHTTPServer(("127.0.0.1",0),Handler);threading.Thread(target=server.serve_forever,daemon=True).start()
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
ROI=(140,48,520,42)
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
def stages():
    rows=re.findall(r"NATIVE_SCROLL_STAGE generation=(\d+) pixels=(\d+) pack_us=(\d+) offset=([-+\d.e]+) render_us=(\d+) content=([-+\d.e]+) viewport=([-+\d.e]+) coalesced=(true|false)",trace())
    return [(int(g),int(n),int(t),float(o),int(render),float(content),float(viewport),coalesced=="true") for g,n,t,o,render,content,viewport,coalesced in rows]
def visible_top(im):
    x=im.width//2
    return next((y for y in range(im.height//3) if im.getpixel((x,y))==FIXED),None)
def exact(im,top,offset):
    # Avoid one pixel either side of a CSS band boundary, and sample only
    # normal-flow colors clear of both fixed overlays.
    xi=im.width//2
    for y in range(top+80,im.height-20,13):
        pos=y-top+offset
        if min(pos%96,96-pos%96)<2:continue
        if im.getpixel((xi,y))!=COLORS[int(pos//96)%len(COLORS)]:return False
    return im.getpixel((xi,top+12))==FIXED and im.getpixel((50,top+50))==STICKY
def begins():
    return [dict(token=int(t),time=int(u),tab=int(tab),gen=int(g)) for t,u,tab,g in re.findall(r"COLD_BEGIN token=(\d+) time=(\d+) tab=(\d+) gen=(\d+)",trace())]
def ends():
    return [dict(token=int(t),time=int(u),cancelled=c=="true",render_us=int(r)) for t,u,c,r in re.findall(r"COLD_END token=(\d+) time=(\d+) cancelled=(true|false) render_us=(\d+)",trace())]
def signals(token,after):
    return [int(u) for t,u in re.findall(r"COLD_SIGNAL token=(\d+) time=(\d+)",trace()) if int(t)==token and int(u)>=after]
def wait_fast(p,pred,secs,msg):
    end=time.monotonic()+secs
    while time.monotonic()<end:
        assert p.poll() is None,trace()[-4000:]
        result=pred()
        if result is not None:return result
        time.sleep(.001)
    raise RuntimeError(msg+" "+trace()[-4000:])
def page_hash(im,top):
    return hashlib.sha256(im.crop((0,top,im.width-16,im.height)).tobytes()).hexdigest()
def wheel(w,top):
    xtest.fake_input(d,X.MotionNotify,x=w.get_geometry().width//2,y=top+200)
    xtest.fake_input(d,X.ButtonPress,5);xtest.fake_input(d,X.ButtonRelease,5);d.sync()
def open_cards(w,p):
    goto(w,root)
    wait_until(p,lambda:visible_top(capture(w)) is not None,30,"card page not visible")
    top=visible_top(capture(w))
    wait_until(p,lambda:exact(capture(w),top,0),15,"new card page wrong initial pixels")
    time.sleep(.2)
    return top
def current_other(w,top):
    return capture(w).getpixel((w.get_geometry().width//2,top+150))==OTHER
scenario=sys.argv[3]
with tempfile.TemporaryDirectory() as profile,log.open("wb") as fh:
    env=dict(os.environ,HOME=profile,XDG_DATA_HOME=profile+"/data",XDG_CACHE_HOME=profile+"/cache",XDG_CONFIG_HOME=profile+"/config",RENDER_DEBUG_FRAME="1",RENDER_DEBUG_PRESENT="1",RENDER_COLD_CANCEL_TRACE="1",WINIT_X11_SCALE_FACTOR="1")
    env.pop("RENDER_FORCE_SOFTBUFFER",None)
    env.pop("RENDER_ASYNC_GPU_PRESENT",None)
    p=subprocess.Popen([str(binary),root+"/other"],env=env,stdout=fh,stderr=fh)
    try:
        w=window(p);wait_until(p,lambda:capture(w).getpixel((w.get_geometry().width//2,250))==OTHER,30,"initial background page not visible")
        top=open_cards(w,p)
        initial=capture(w);shape=[initial.width,initial.height]
        n0=len(begins());e0=len(ends());b0=time.monotonic()
        wheel(w,top)
        b=wait_fast(p,lambda:begins()[n0] if len(begins())>n0 else None,5,"no physical cold compositor start")
        done=wait_fast(p,lambda:next((e for e in ends()[e0:] if e["token"]==b["token"]),None),10,"cold control completion missing")
        assert not done["cancelled"] and done["render_us"]>30000,"ordinary card control did not exercise a real cold band"
        wait_until(p,lambda:exact(capture(w),top,80),10,"cold control pixels missing")
        control_im=capture(w);control_im.save(output/"uncancelled-cold.png")
        control_ms=(time.monotonic()-b0)*1000;control_hash=page_hash(control_im,top)
        ctrl("w")
        wait_until(p,lambda:current_other(w,top),15,"background tab not restored after control")
        top=open_cards(w,p)
        before=cpu();load0=os.getloadavg()[0]
        n0=len(begins());e0=len(ends())
        wheel(w,top)
        b=wait_fast(p,lambda:begins()[n0] if len(begins())>n0 else None,5,"no second actual cold raster start")
        time.sleep(.004)
        # Use real native input, not an artificial internal cancel call.
        action_time=time.monotonic()
        if scenario=="close":
            ctrl("w")
        elif scenario=="resize":
            w.configure(width=shape[0]+96,height=shape[1]+64);d.sync()
        else:raise RuntimeError(scenario)
        end=wait_fast(p,lambda:next((e for e in ends()[e0:] if e["token"]==b["token"]),None),10,"cancelled old render never returned")
        signal=next((u for u in sorted(signals(b["token"],b["time"])) if u<=end["time"]),None)
        assert signal is not None and end["cancelled"],(b,end,signals(b["token"],b["time"]))
        assert signal-b["time"]>1000,"cancel dispatched before raster had begun"
        settle_us=end["time"]-signal
        if scenario=="close":
            wait_until(p,lambda:current_other(w,top),15,"closed card tab did not restore background")
            for _ in range(10):
                assert current_other(w,top),"obsolete raster reappeared after tab close"
                time.sleep(.025)
            offset=None
        else:
            wait_until(p,lambda:(w.get_geometry().width,w.get_geometry().height)==(shape[0]+96,shape[1]+64),5,"real resize not configured")
            wait_until(p,lambda:visible_top(capture(w)) is not None and (exact(capture(w),visible_top(capture(w)),80) or exact(capture(w),visible_top(capture(w)),0)),15,"resized accepted page wrong")
            time.sleep(.15)
            top=visible_top(capture(w));im=capture(w)
            offset=80 if exact(im,top,80) else 0
            for _ in range(8):
                assert exact(capture(w),top,offset),"superseded old-resize raster reappeared"
                time.sleep(.025)
        final=capture(w);final.save(output/"final.png")
        final_hash=page_hash(final,top)
        after=cpu();steal=100*(after[7]-before[7])/max(1,sum(after)-sum(before))
        result=dict(variant=variant,scenario=scenario,mode="gpu" if "render-browser GPU presenter: adapter=" in trace() else "softbuffer",control_hash=control_hash,control_work_us=done["render_us"],control_visible_ms=control_ms,start_to_signal_us=signal-b["time"],cancel_settle_us=settle_us,old_total_us=end["render_us"],final_hash=final_hash,final_window=[final.width,final.height],final_offset=offset,hwm_kib=int(re.search(r"VmHWM:\s+(\d+)",pathlib.Path(f"/proc/{p.pid}/status").read_text())[1]),steal=steal,quiet=steal<=1.0 and max(load0,os.getloadavg()[0])<=1.2*len(os.sched_getaffinity(0)))
        assert result["mode"]=="gpu","native GPU presenter missing"
        (output/"summary.json").write_text(json.dumps(result,indent=2));print(json.dumps(result),flush=True)
        from Xlib.protocol import event
        protocols=d.intern_atom("WM_PROTOCOLS");delete=d.intern_atom("WM_DELETE_WINDOW")
        w.send_event(event.ClientMessage(window=w,client_type=protocols,data=(32,[delete,X.CurrentTime,0,0,0])),event_mask=0);d.sync()
        assert p.wait(timeout=5)==0
    finally:
        p.terminate()
        try:p.wait(timeout=5)
        except subprocess.TimeoutExpired:p.kill();p.wait()
        d.close();server.shutdown();server.server_close()
