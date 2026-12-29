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
fixture=sys.argv[4] if len(sys.argv)>4 else 'stripes'
card_html='<div class=cards><span>Render native</span><span>Page layout</span></div>' if fixture=='cards' else ''
body=("<!doctype html><title>Physical scroll</title><meta charset=utf-8><style>html,body{margin:0;padding:0}body{height:9600px}header{position:fixed;top:0;left:0;right:0;height:40px;background:rgb(219,37,27);z-index:5}aside{position:fixed;top:42px;left:0;width:100px;height:22px;background:rgb(21,173,135);z-index:4}.band{height:96px}.cards{display:flex;gap:12px;width:420px;padding:9px}.cards span{display:block;width:164px;height:55px;padding:6px;border-radius:12px;background:linear-gradient(135deg,#f2f6fc,#a7bfdd);box-shadow:0 3px 10px #0005;color:#23334a;font:16px sans-serif}</style><header></header><aside></aside>"+''.join(('<div class=band style="background:rgb(%d,%d,%d)">'+card_html+'</div>')%COLORS[i%len(COLORS)] for i in range(100))).encode()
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
    rows=re.findall(r"NATIVE_SCROLL_STAGE generation=(\d+) pixels=(\d+) pack_us=(\d+) offset=([-+\d.e]+)",trace())
    return [(int(g),int(n),int(t),float(o)) for g,n,t,o in rows]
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
mode=sys.argv[3] if len(sys.argv)>3 else "default"
with tempfile.TemporaryDirectory() as profile,log.open("wb") as fh:
    env=dict(os.environ,HOME=profile,XDG_DATA_HOME=profile+"/data",XDG_CACHE_HOME=profile+"/cache",XDG_CONFIG_HOME=profile+"/config",RENDER_DEBUG_FRAME="1",WINIT_X11_SCALE_FACTOR="1")
    if mode=="softbuffer":env["RENDER_FORCE_SOFTBUFFER"]="1"
    else:env.pop("RENDER_FORCE_SOFTBUFFER",None)
    p=subprocess.Popen([str(binary),root],env=env,stdout=fh,stderr=fh)
    try:
        w=window(p);wait_until(p,lambda:visible_top(capture(w)) is not None,30,"no actual header")
        initial=capture(w);top=visible_top(initial);wait_until(p,lambda:exact(capture(w),top,0),10,"initial native CSS pixels mismatch")
        initial=capture(w);initial.save(output/"initial.png")
        # Scroll wheel moves actual pointer away from sticky/fixed hit boxes.
        xtest.fake_input(d,X.MotionNotify,x=initial.width//2,y=top+200);d.sync();time.sleep(.3)
        initial=capture(w);chrome=initial.crop((0,0,initial.width,top))
        assert exact(initial,top,0)
        before=cpu();load0=os.getloadavg()[0];events=[]
        for i,button in enumerate([5]*16+[4]*16):
            old=capture(w)
            n0=len(stages());began=time.monotonic()
            xtest.fake_input(d,X.ButtonPress,button);xtest.fake_input(d,X.ButtonRelease,button);d.sync()
            first=None;end=began+8;done=None
            while time.monotonic()<end:
                im=capture(w)
                if first is None and ImageChops.difference(im.crop((im.width//2,top+80,im.width//2+16,im.height-20)),old.crop((im.width//2,top+80,im.width//2+16,im.height-20))).getbbox():first=(time.monotonic()-began)*1000
                rows=stages()
                if len(rows)>n0 and exact(im,top,rows[-1][3]):
                    done=(time.monotonic()-began)*1000;break
                time.sleep(.003)
            assert done is not None and first is not None,"native composited scroll not visible at expected position"
            assert ImageChops.difference(im.crop((0,0,im.width,top)),chrome).getbbox() is None,"page scroll altered native chrome"
            generation,pixels,pack,offset=rows[-1]
            events.append(dict(index=i,offset=offset,generation=generation,pixels=pixels,pack_us=pack,input_first_ms=first,input_correct_ms=done,rgba_sha256=hashlib.sha256(im.tobytes()).hexdigest()))
            im.save(output/f"scroll-{i}.png")
            time.sleep(.08)
        after=cpu();steal=100*(after[7]-before[7])/max(1,sum(after)-sum(before))
        mode_actual="gpu" if "render-browser GPU presenter: adapter=" in trace() else "softbuffer"
        assert mode!="softbuffer" or mode_actual=="softbuffer"
        fallback=[(int(n),int(t)) for n,t in re.findall(r"NATIVE_SCROLL_SOFTBUFFER_PACK pixels=(\d+) pack_us=(\d+)",trace())]
        gpu=[(int(n),int(t)) for n,t in re.findall(r"NATIVE_SCROLL_GPU_PACK pixels=(\d+) pack_us=(\d+)",trace())]
        ptime=[int(t) for t in re.findall(r"composited scroll page=\d+ generation=\d+ render_time_us=\d+ present_time_us=Some\((\d+)\)",trace())]
        if mode_actual=="softbuffer":assert len(fallback)>=len(events)
        else:assert len(gpu)>=len(events)
        assert len(ptime)>=len(events)
        assert mode_actual=="gpu","real GPU presenter not selected"
        gpu_stages=[];accepted=[];latest=None;upload=None;accepted_upload=[]
        for line in trace().splitlines():
            m=re.search(r"NATIVE_GPU_STAGE acquire_us=(\d+) encode_us=(\d+) submit_us=(\d+) queue_present_us=(\d+) wait_us=(\d+) total_us=(\d+)",line)
            if m:
                latest=[int(x) for x in m.groups()];gpu_stages.append(latest)
            m=re.search(r"NATIVE_GPU_UPLOAD width=(\d+) height=(\d+) write_us=(\d+)",line)
            if m:upload=[int(x) for x in m.groups()]
            if re.search(r"composited scroll page=\d+ generation=\d+ render_time_us=\d+ present_time_us=Some\(",line):
                assert latest is not None and upload is not None
                accepted.append(latest);accepted_upload.append(upload[2])
        assert len(accepted)>=len(events)
        names=["acquire","encode","submit","queue_present","wait","total"]
        predictive=[(int(a),int(b)) for a,b in re.findall(r"NATIVE_SCROLL_PREDICT shifted=true delta=[-+\d.e]+ shift_us=(\d+) compose_us=(\d+)",trace())]
        assert len(predictive)>=len(events)
        summary=dict(fixture=fixture,accepted_gpu_stages_us={name:stats([v[i] for v in accepted]) for i,name in enumerate(names)},all_gpu_stages_us={name:stats([v[i] for v in gpu_stages]) for i,name in enumerate(names)},accepted_upload_us=stats(accepted_upload),predictive_shift_us=stats([a for a,b in predictive]),predictive_compose_us=stats([b for a,b in predictive]),gpu_native_frames=len(gpu_stages),mode=mode_actual,window=[initial.width,initial.height],events=events,pack_us=stats([x["pack_us"] for x in events]),softbuffer_pack_us=stats([t for n,t in fallback]),gpu_pack_us=stats([t for n,t in gpu]),duplicate_softbuffer_bytes=sum(n*4 for n,t in fallback),process_hwm_kib=int(re.search(r"VmHWM:\s+(\d+)",pathlib.Path(f"/proc/{p.pid}/status").read_text())[1]),present_us=stats(ptime),input_first_ms=stats([x["input_first_ms"] for x in events]),input_correct_ms=stats([x["input_correct_ms"] for x in events]),steal=steal,quiet=steal<=1.0 and max(load0,os.getloadavg()[0])<=1.2*len(os.sched_getaffinity(0)))
        (output/"summary.json").write_text(json.dumps(summary,indent=2));print(json.dumps(summary),flush=True)
    finally:
        p.terminate()
        try:p.wait(timeout=5)
        except subprocess.TimeoutExpired:p.kill();p.wait()
        d.close();server.shutdown();server.server_close()
