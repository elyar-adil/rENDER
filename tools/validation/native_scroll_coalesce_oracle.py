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
def scrollbar_thumb(im,top,offset,content,viewport):
    # Native light/dark thumb core colors; sample its solid center column.
    colors={(193,196,201),(168,172,178),(74,77,85),(92,96,104)}
    ys=[y for y in range(top,im.height) if im.getpixel((im.width-6,y)) in colors]
    if not ys:return None
    travel=im.height-top-4
    thumb_height=max(24,min(travel,viewport/content*travel))
    expected=top+2+(offset/max(content-viewport,1))*(travel-thumb_height)+thumb_height/2
    actual=(min(ys)+max(ys))/2
    assert abs(actual-expected)<=4,(actual,expected,offset,content,viewport)
    return [min(ys),max(ys)]
mode=sys.argv[3] if len(sys.argv)>3 else "default"
with tempfile.TemporaryDirectory() as profile,log.open("wb") as fh:
    env=dict(os.environ,HOME=profile,XDG_DATA_HOME=profile+"/data",XDG_CACHE_HOME=profile+"/cache",XDG_CONFIG_HOME=profile+"/config",RENDER_DEBUG_FRAME="1",RENDER_DEBUG_PRESENT="1",WINIT_X11_SCALE_FACTOR="1")
    env.pop('RENDER_FORCE_SOFTBUFFER',None)
    env.pop('RENDER_ASYNC_GPU_PRESENT',None)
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
        for i,button in enumerate([5]*16+[4]*16+[5]*4+[4]*4):
            if i==32:
                old_size=(initial.width,initial.height);w.configure(width=old_size[0]+96,height=old_size[1]+64);d.sync()
                wait_until(p,lambda:(w.get_geometry().width,w.get_geometry().height)==(old_size[0]+96,old_size[1]+64),5,'native resize not committed')
                wait_until(p,lambda:visible_top(capture(w)) is not None and exact(capture(w),visible_top(capture(w)),0),15,'resized accepted pixels mismatch')
                time.sleep(.25);initial=capture(w);top=visible_top(initial);chrome=initial.crop((0,0,initial.width,top));initial.save(output/'resized.png')
            old=capture(w)
            n0=len(stages());draw0=len(re.findall(r"render-browser GPU drawable submitted:",trace()));began=time.monotonic()
            xtest.fake_input(d,X.ButtonPress,button);xtest.fake_input(d,X.ButtonRelease,button);d.sync()
            first=None;end=began+8;done=None;first_before_accept=None
            while time.monotonic()<end:
                im=capture(w)
                if first is None and ImageChops.difference(im.crop((im.width//2,top+80,im.width//2+16,im.height-20)),old.crop((im.width//2,top+80,im.width//2+16,im.height-20))).getbbox():
                    first=(time.monotonic()-began)*1000;first_before_accept=len(stages())==n0
                    if i in (0,4,10):im.save(output/f"first-{i}.png")
                rows=stages()
                if len(rows)>n0 and exact(im,top,rows[-1][3]):
                    done=(time.monotonic()-began)*1000;break
                time.sleep(.003)
            assert done is not None and first is not None,"native composited scroll not visible at expected position"
            assert ImageChops.difference(im.crop((0,0,im.width,top)),chrome).getbbox() is None,"page scroll altered native chrome"
            generation,pixels,pack,offset,render_us,content,viewport,coalesced=rows[-1]
            thumb=scrollbar_thumb(im,top,offset,content,viewport)
            if coalesced:assert thumb is not None,"coalesced native complete frame lost scrollbar"
            time.sleep(.012)
            draw_count=len(re.findall(r"render-browser GPU drawable submitted:",trace()))-draw0
            events.append(dict(index=i,offset=offset,generation=generation,pixels=pixels,pack_us=pack,render_us=render_us,coalesced=coalesced,first_before_accept=first_before_accept,thumb=thumb,draw_count=draw_count,input_first_ms=first,input_correct_ms=done,rgba_sha256=hashlib.sha256(im.tobytes()).hexdigest(),page_sha256=hashlib.sha256(im.crop((0,top,im.width-24,im.height)).tobytes()).hexdigest(),window=[im.width,im.height]))
            im.save(output/f"scroll-{i}.png")
            time.sleep(.08)
        # Real address editing immediately after physical wheel injection.
        # Establish two visible idle references rather than relying on JS clocks.
        words=["scrollprobe","scrollcheck"];refs=[]
        old=capture(w,ROI)
        for word in words:
            ref=reference(w,p,word,refs[-1] if refs else old)
            refs.append(ref)
        assert diff(refs[0],refs[1])>150
        busy=[]
        for i,button in enumerate([5,4]*8):
            target=i%2;n0=len(stages());wheel=time.monotonic()
            xtest.fake_input(d,X.ButtonPress,button);xtest.fake_input(d,X.ButtonRelease,button);d.sync()
            began=time.monotonic();inject(w,words[target]);end=began+8;typed=None;correct=None
            while time.monotonic()<end:
                im=capture(w);rows=stages()
                if typed is None and diff(im.crop((ROI[0],ROI[1],ROI[0]+ROI[2],ROI[1]+ROI[3])),refs[target])<=100:typed=(time.monotonic()-began)*1000
                if correct is None and len(rows)>n0 and exact(im,top,rows[-1][3]):correct=(time.monotonic()-wheel)*1000
                if typed is not None and correct is not None:break
                time.sleep(.003)
            assert typed is not None and correct is not None,'real concurrent chrome input or page frame missing'
            busy.append(dict(typed_ms=typed,correct_ms=correct,offset=rows[-1][3]))
            time.sleep(.06)
        # Submit one wheel and immediately navigate another tab; no stale old
        # snapshot may reappear after the new native page is visible.
        xtest.fake_input(d,X.ButtonPress,5);xtest.fake_input(d,X.ButtonRelease,5);d.sync()
        goto(w,root+'/other')
        wait_until(p,lambda:capture(w).getpixel((initial.width//2,top+150))==OTHER,30,'new tab native content not visible')
        for _ in range(12):
            assert capture(w).getpixel((initial.width//2,top+150))==OTHER,'superseded snapshot reappeared on new tab'
            time.sleep(.025)
        capture(w).save(output/'other-tab.png')
        ctrl('w')
        wait_until(p,lambda:visible_top(capture(w)) is not None,15,'original tab not restored')
        capture(w).save(output/'restored-tab.png')
        after=cpu();steal=100*(after[7]-before[7])/max(1,sum(after)-sum(before))
        mode_actual="gpu" if "render-browser GPU presenter: adapter=" in trace() else "softbuffer"
        assert mode!="softbuffer" or mode_actual=="softbuffer"
        actual_trace=trace()
        assert mode_actual=="gpu","real GPU presenter not selected"
        draws=len(re.findall(r"render-browser GPU drawable submitted:",actual_trace))
        assert draws>=len(events)
        assert "asynchronous X11 GPU presentation enabled" not in actual_trace
        cold=[e for e in events if e["render_us"]>30000]
        # Cold page rasterization must still show the immediate prediction,
        # rather than waiting on an incomplete exact worker.
        if fixture=="cards":
            assert cold,"no actual slow compositor raster was exercised"
            assert all(e["first_before_accept"] and e["input_first_ms"]<e["input_correct_ms"] for e in cold),"cold prediction delayed until exact frame"
        warm=[e for e in events if e["render_us"]<=2000]
        predictive=[(int(a),int(b)) for a,b in re.findall(r"NATIVE_SCROLL_PREDICT shifted=true delta=[-+\d.e]+ shift_us=(\d+) compose_us=(\d+)",actual_trace)]
        assert len(predictive)>=len(events)
        summary=dict(fixture=fixture,variant=variant,busy_input_ms=stats([r["typed_ms"] for r in busy]),busy_correct_ms=stats([r["correct_ms"] for r in busy]),busy=busy,coalesced=sum(e["coalesced"] for e in events),thumb_frames=sum(e["thumb"] is not None for e in events),cold_count=len(cold),cold_first_ms=stats([e["input_first_ms"] for e in cold]),cold_correct_ms=stats([e["input_correct_ms"] for e in cold]),warm_count=len(warm),warm_first_ms=stats([e["input_first_ms"] for e in warm]),warm_correct_ms=stats([e["input_correct_ms"] for e in warm]),wheel_draws=sum(e["draw_count"] for e in events),predictive_shift_us=stats([a for a,b in predictive]),predictive_compose_us=stats([b for a,b in predictive]),gpu_native_frames=draws,mode=mode_actual,window=[initial.width,initial.height],events=events,pack_us=stats([x["pack_us"] for x in events]),process_hwm_kib=int(re.search(r"VmHWM:\s+(\d+)",pathlib.Path(f"/proc/{p.pid}/status").read_text())[1]),input_first_ms=stats([x["input_first_ms"] for x in events]),input_correct_ms=stats([x["input_correct_ms"] for x in events]),steal=steal,quiet=steal<=1.0 and max(load0,os.getloadavg()[0])<=1.2*len(os.sched_getaffinity(0)))
        from Xlib.protocol import event
        protocols=d.intern_atom("WM_PROTOCOLS");delete=d.intern_atom("WM_DELETE_WINDOW")
        began=time.monotonic();w.send_event(event.ClientMessage(window=w,client_type=protocols,data=(32,[delete,X.CurrentTime,0,0,0])),event_mask=0);d.sync()
        assert p.wait(timeout=5)==0,"native close failed";summary["close_ms"]=(time.monotonic()-began)*1000
        (output/"summary.json").write_text(json.dumps(summary,indent=2));print(json.dumps(summary),flush=True)
    finally:
        p.terminate()
        try:p.wait(timeout=5)
        except subprocess.TimeoutExpired:p.kill();p.wait()
        d.close();server.shutdown();server.server_close()
