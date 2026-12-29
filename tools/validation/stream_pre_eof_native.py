"""Actual visible X11 pixels of a generic held-HTTP-tail fixture; no site data."""
from __future__ import annotations
import contextlib, hashlib, json, os, pathlib, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from PIL import Image
from Xlib import X, display as XDisplay

GREEN=(19,167,73); PURPLE=(172,49,210)
HEAD=b"<!doctype html><title>Streaming</title><link rel=stylesheet href=/style><body><div id=hero>Visible</div>"
TAIL=b"<div id=after></div><script>document.title='Finished';document.close();</script></body>"
SHEET=b"body{margin:0}#hero{margin:0;width:100px;height:100px;background:#13a749;color:white}#after{width:100px;height:100px;background:#ac31d2}"

def require(condition, message):
    if not condition:
        raise RuntimeError(message)

def capture(win):
    g=win.get_geometry()
    reply=win.get_image(0,0,g.width,g.height,X.ZPixmap,0xffffffff)
    require(reply is not None and len(reply.data)==g.width*g.height*4,"expected BGRX capture")
    return Image.frombytes("RGB",(g.width,g.height),reply.data,"raw","BGRX")

def marker(im, color):
    start=None
    for y in range(min(im.height,500)):
        if im.getpixel((90,y))==color:
            if start is None: start=y
            elif y-start+1>=90: return start
        else: start=None
    return None

def wait_window(d,p):
    end=time.monotonic()+20
    while time.monotonic()<end:
        require(p.poll() is None,"browser exited")
        candidates=[]
        for w in d.screen().root.query_tree().children:
            with contextlib.suppress(Exception):
                g=w.get_geometry()
                if w.get_attributes().map_state==X.IsViewable and g.width>=600 and g.height>=400:
                    candidates.append((g.width*g.height,w))
        if candidates:
            return max(candidates,key=lambda item:item[0])[1]
        time.sleep(.02)
    raise RuntimeError("no visible X11 window")

def run(binary, label, output, chrome=False):
    css_requested=threading.Event(); allow_css=threading.Event(); allow_tail=threading.Event(); tail_sent=threading.Event()
    requests=[]
    class Handler(BaseHTTPRequestHandler):
        protocol_version="HTTP/1.1"
        def do_GET(self):
            requests.append(self.path)
            if self.path=="/index":
                self.send_response(200); self.send_header("Content-Type","text/html; charset=utf-8")
                self.send_header("Content-Length",str(len(HEAD)+len(TAIL))); self.end_headers()
                self.wfile.write(HEAD); self.wfile.flush()
                require(allow_tail.wait(40),"tail gate timed out")
                self.wfile.write(TAIL); self.wfile.flush(); tail_sent.set()
            elif self.path=="/style":
                css_requested.set(); require(allow_css.wait(40),"CSS gate timed out")
                self.send_response(200); self.send_header("Content-Type","text/css")
                self.send_header("Content-Length",str(len(SHEET))); self.end_headers()
                self.wfile.write(SHEET); self.wfile.flush()
            else: self.send_error(404)
        def log_message(self,*args): pass
    server=ThreadingHTTPServer(("127.0.0.1",0),Handler)
    threading.Thread(target=server.serve_forever,daemon=True).start()
    d=XDisplay.Display()
    url=f"http://127.0.0.1:{server.server_port}/index"
    with tempfile.TemporaryDirectory() as profile:
        env=dict(os.environ,HOME=profile,XDG_DATA_HOME=profile+"/data",XDG_CACHE_HOME=profile+"/cache",XDG_CONFIG_HOME=profile+"/config",RENDER_DEBUG_FRAME="1",RENDER_STAGE_TIMING="1")
        cmd=[binary,url]
        if chrome:
            cmd=[binary,"--no-first-run","--no-default-browser-check","--disable-background-networking","--disable-dev-shm-usage","--window-size=1180,780","--user-data-dir="+profile+"/chrome",url]
        with open(output/f"{label}-browser.log","wb") as blog:
            start=time.monotonic()
            p=subprocess.Popen(cmd,env=env,stdout=blog,stderr=blog)
            try:
                w=wait_window(d,p)
                require(css_requested.wait(15),"CSS not requested before tail")
                guard=time.monotonic()+.20
                while time.monotonic()<guard:
                    require(marker(capture(w),GREEN) is None,"styled marker before CSS released")
                    time.sleep(.01)
                css_release=time.monotonic(); allow_css.set()
                deadline=time.monotonic()+20
                while time.monotonic()<deadline:
                    require(p.poll() is None,"browser exited")
                    im=capture(w); y=marker(im,GREEN)
                    if y is not None: break
                    time.sleep(.02)
                else: raise RuntimeError("styled marker never displayed before EOF")
                first=time.monotonic()
                require(not tail_sent.is_set() and not allow_tail.is_set(),"tail escaped gate")
                require(marker(im,PURPLE) is None,"future marker visible before tail")
                before=output/f"{label}-before-eof.png"; im.save(before)
                allow_tail.set(); deadline=time.monotonic()+20
                while time.monotonic()<deadline:
                    final=capture(w)
                    if marker(final,PURPLE) is not None: break
                    time.sleep(.02)
                else: raise RuntimeError("tail marker never displayed")
                require(tail_sent.is_set() and requests.count("/style")==1,"tail or CSS count wrong")
                require(im.crop((0,y,100,y+100)).tobytes()==final.crop((0,y,100,y+100)).tobytes(),"stable native prefix pixels changed")
                after=output/f"{label}-after-eof.png"; final.save(after)
                return dict(browser=label,scope="actual X11 visible window under Xvfb",first_native_ms=round((first-start)*1000,2),after_css_release_ms=round((first-css_release)*1000,2),css_blocked_unstyled=True,tail_withheld_at_native_first_pixel=True,tail_rendered=True,stable_prefix_pixels=10000,duplicate_css=0,requests=requests,window=im.size,before_sha256=hashlib.sha256(before.read_bytes()).hexdigest(),after_sha256=hashlib.sha256(after.read_bytes()).hexdigest())
            except Exception:
                with contextlib.suppress(Exception):
                    capture(w).save(output/f'{label}-last-failure.png')
                    print((output/f'{label}-browser.log').read_text()[-16000:],flush=True)
                raise
            finally:
                allow_css.set(); allow_tail.set()
                if p.poll() is None:
                    p.terminate()
                    try: p.wait(5)
                    except subprocess.TimeoutExpired: p.kill(); p.wait()
                d.close(); server.shutdown()

if __name__=="__main__":
    output=pathlib.Path(sys.argv[2]); output.mkdir(exist_ok=True,parents=True)
    results=[run(sys.argv[1],"rENDER",output)]
    print(json.dumps(results[0]),flush=True)
    (output/"native-result.json").write_text(json.dumps(results,indent=2)+"\n")
    if len(sys.argv)>3:
        try:
            results.append(run(sys.argv[3],"Chrome",output,True))
        except Exception as error:
            results.append({"browser":"Chrome","status":"not_observed","reason":str(error)})
        print(json.dumps(results[-1]),flush=True)
        (output/"native-result.json").write_text(json.dumps(results,indent=2)+"\n")
