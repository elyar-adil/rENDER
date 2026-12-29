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
body=("<!doctype html><title>Physical scroll</title><meta charset=utf-8><style>html,body{margin:0;padding:0}body{height:9600px}header{position:fixed;top:0;left:0;right:0;height:40px;background:rgb(219,37,27);z-index:5}aside{position:fixed;top:42px;left:0;width:100px;height:22px;background:rgb(21,173,135);z-index:4}.band{height:96px}</style><header></header><aside></aside>"+''.join('<div class=band style="background:rgb(%d,%d,%d)"></div>'%COLORS[i%len(COLORS)] for i in range(100))).encode()
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200);self.send_header("Content-Type","text/html; charset=utf-8");self.send_header("Content-Length",str(len(body)));self.end_headers();self.wfile.write(body)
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
def stats(x):
    if not x:return None
    x=sorted(x);return {"n":len(x),"median":statistics.median(x),"p95":x[min(len(x)-1,int(len(x)*.95))],"max":max(x)}
def stages():
    rows=re.findall(r"NATIVE_SCROLL_STAGE generation=(\d+) pixels=(\d+) pack_us=(\d+) offset=([-+\d.e]+) reused=(true|false)",trace())
    return [(int(g),int(n),int(t),float(o),reuse=="true") for g,n,t,o,reuse in rows]
def visible_top(im):
    x=im.width//2
    return next((y for y in range(im.height//3) if im.getpixel((x,y))==FIXED),None)
def exact(im,top,offset):
    # Avoid one pixel either side of a CSS band boundary, and sample only
    # normal-flow colors clear of both fixed overlays.
    columns=(im.width//4,im.width//2,im.width-40*scale)
    for y in range(top+80*scale,im.height-20*scale,13*scale):
        pos=(y-top)/scale+offset
        if min(pos%96,96-pos%96)<2:continue
        if any(im.getpixel((xi,y))!=COLORS[int(pos//96)%len(COLORS)] for xi in columns):return False
    return all(im.getpixel((xi,top+12*scale))==FIXED for xi in columns) and im.getpixel((50*scale,top+50*scale))==STICKY
mode=sys.argv[3]
scale=int(sys.argv[4])
variant=sys.argv[5]
with tempfile.TemporaryDirectory() as profile,log.open("wb") as fh:
    env=dict(os.environ,HOME=profile,XDG_DATA_HOME=profile+"/data",XDG_CACHE_HOME=profile+"/cache",XDG_CONFIG_HOME=profile+"/config",RENDER_DEBUG_FRAME="1",WINIT_X11_SCALE_FACTOR=str(scale))
    if mode=="softbuffer":env["RENDER_FORCE_SOFTBUFFER"]="1"
    else:env.pop("RENDER_FORCE_SOFTBUFFER",None)
    p=subprocess.Popen([str(binary),root],env=env,stdout=fh,stderr=fh)
    try:
        w=window(p);wait_until(p,lambda:visible_top(capture(w)) is not None,30,"no actual header")
        initial=capture(w);top=visible_top(initial);assert next(y for y in range(top,initial.height) if initial.getpixel((initial.width//2,y))!=FIXED)-top==40*scale,"actual device scale did not match requested"
        wait_until(p,lambda:exact(capture(w),top,0),10,"initial native CSS pixels mismatch")
        initial=capture(w);initial.save(output/"initial.png")
        # Scroll wheel moves actual pointer away from sticky/fixed hit boxes.
        xtest.fake_input(d,X.MotionNotify,x=initial.width//2,y=top+200*scale);d.sync();time.sleep(.3)
        initial=capture(w);chrome=initial.crop((0,0,initial.width,top))
        assert exact(initial,top,0)
        before=cpu();load0=os.getloadavg()[0];events=[]
        for i,button in enumerate([5]*16+[4]*16+[5]*4+[4]*4):
            if i==32:
                # Real native resize after returning to offset zero.
                old_size=(initial.width,initial.height)
                w.configure(width=old_size[0]+96*scale,height=old_size[1]+64*scale);d.sync()
                wait_until(p,lambda:(w.get_geometry().width,w.get_geometry().height)==(old_size[0]+96*scale,old_size[1]+64*scale),5,"native resize did not commit")
                wait_until(p,lambda:visible_top(capture(w)) is not None and exact(capture(w),visible_top(capture(w)),0),15,"resized accepted page pixels mismatch")
                time.sleep(.25);initial=capture(w);top=visible_top(initial);chrome=initial.crop((0,0,initial.width,top));initial.save(output/"resized.png")
            old=capture(w)
            n0=len(stages());began=time.monotonic()
            xtest.fake_input(d,X.ButtonPress,button);xtest.fake_input(d,X.ButtonRelease,button);d.sync()
            first=None;end=began+8;done=None
            while time.monotonic()<end:
                im=capture(w)
                if first is None and ImageChops.difference(im.crop((im.width//2,top+80*scale,im.width//2+16,im.height-20*scale)),old.crop((im.width//2,top+80*scale,im.width//2+16,im.height-20*scale))).getbbox():first=(time.monotonic()-began)*1000
                rows=stages()
                if len(rows)>n0 and exact(im,top,rows[-1][3]):
                    done=(time.monotonic()-began)*1000;break
                time.sleep(.003)
            assert done is not None and first is not None,"native composited scroll not visible at expected position"
            assert ImageChops.difference(im.crop((0,0,im.width,top)),chrome).getbbox() is None,"page scroll altered native chrome"
            generation,pixels,pack,offset,reuse=rows[-1]
            events.append(dict(index=i,offset=offset,generation=generation,pixels=pixels,pack_us=pack,input_first_ms=first,input_correct_ms=done,reuse=reuse,window=[im.width,im.height],rgba_sha256=hashlib.sha256(im.tobytes()).hexdigest(),page_sha256=hashlib.sha256(im.crop((0,top,im.width-24*scale,im.height)).tobytes()).hexdigest()))
            im.save(output/f"scroll-{i}.png")
            time.sleep(.08)
        after=cpu();steal=100*(after[7]-before[7])/max(1,sum(after)-sum(before))
        mode_actual="gpu" if "render-browser GPU presenter: adapter=" in trace() else "softbuffer"
        assert mode_actual==("softbuffer" if mode=="softbuffer" else "gpu"),"requested presenter unavailable"
        fallback=[(int(n),int(t)) for n,t in re.findall(r"NATIVE_SCROLL_SOFTBUFFER_PACK pixels=(\d+) pack_us=(\d+)",trace())]
        gpu=[(int(n),int(t)) for n,t in re.findall(r"NATIVE_SCROLL_GPU_PACK pixels=(\d+) pack_us=(\d+)",trace())]
        ptime=[int(t) for t in re.findall(r"composited scroll page=\d+ generation=\d+ render_time_us=\d+ present_time_us=Some\((\d+)\)",trace())]
        if mode_actual=="softbuffer":
            if variant=="base":assert len(fallback)>=len(events)
            else:
                assert not fallback,"new direct CPU path repacked accepted pixels"
                assert len(re.findall(r"NATIVE_SCROLL_SOFTBUFFER_REUSE pixels=\d+",trace()))>=len(events)
        else:assert len(gpu)>=len(events)
        assert all(x["reuse"]==(variant=="new") for x in events if x["index"]!=32),"unexpected retained allocation behavior"
        assert events[0]["pixels"]!=events[32]["pixels"],"resize did not change accepted surface size"
        assert len(ptime)>=len(events)
        summary=dict(mode=mode_actual,variant=variant,scale=scale,window=[initial.width,initial.height],events=events,pack_us=stats([x["pack_us"] for x in events]),softbuffer_pack_us=stats([t for n,t in fallback]),gpu_pack_us=stats([t for n,t in gpu]),duplicate_softbuffer_bytes=sum(n*4 for n,t in fallback),process_hwm_kib=int(re.search(r"VmHWM:\s+(\d+)",pathlib.Path(f"/proc/{p.pid}/status").read_text())[1]),present_us=stats(ptime),input_first_ms=stats([x["input_first_ms"] for x in events]),input_correct_ms=stats([x["input_correct_ms"] for x in events]),steal=steal,quiet=steal<=1.0 and max(load0,os.getloadavg()[0])<=1.2*len(os.sched_getaffinity(0)))
        (output/"summary.json").write_text(json.dumps(summary,indent=2));print(json.dumps(summary),flush=True)
    finally:
        p.terminate()
        try:p.wait(timeout=5)
        except subprocess.TimeoutExpired:p.kill();p.wait()
        d.close();server.shutdown();server.server_close()
