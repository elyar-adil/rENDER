"""Actual visible X11 window proof of decoded held gzip/Brotli prefixes."""
from __future__ import annotations
import contextlib, hashlib, json, os, pathlib, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from PIL import Image
from Xlib import X, display as XDisplay
GREEN=(0,128,0)
GZIP_HEAD=bytes([31,139,8,0,0,0,0,0,0,3,44,200,65,14,194,32,16,0,192,175,96,125,64,215,155,1,202,197,63,120,47,176,129,141,208,37,176,166,242,123,15,122,156,177,151,200,65,102,67,149,165,22,103,133,164,160,123,112,109,29,199,192,104,215,223,88,207,113,58,219,20,197,45,99,103,53,100,22,220,150,186,247,68,135,6,115,82,148,172,111,0,237,99,50,82,202,242,135,223,195,43,117,126,31,81,95,1,238,0,96,2,23,238,250,204,36,184,184,39,13,242,5,237,218,220,23,0,0,255,255])
GZIP_TAIL=bytes([179,41,78,46,202,44,40,177,203,76,211,0,186,170,52,55,53,175,68,47,61,181,196,53,39,21,196,116,170,244,76,209,80,2,89,174,164,169,9,151,7,59,207,86,201,45,51,47,179,56,35,53,69,201,218,70,31,106,138,141,62,216,205,0,95,50,110,174,226,0,0,0])
BR_HEAD=bytes([11,70,0,0,156,7,182,173,228,252,114,100,203,159,177,37,124,44,97,112,210,26,228,165,12,78,243,244,12,189,105,50,180,54,57,110,112,192,94,5,182,46,58,255,52,40,239,54,118,134,58,130,144,78,232,6,44,103,119,91,3,89,217,235,137,25,237,135,95,193,135,182,39,17,243,5,81,8,17,20,150,144,186,155,8,86,55,0])
BR_TAIL=bytes([65,5,128,196,72,233,234,172,212,40,41,47,105,74,196,12,28,114,192,222,214,37,129,72,35,8,54,224,136,178,167,35,24,1,215,241,175,128,82,226,61,92,149,88,47,169,27])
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


def run(binary,label,output,coding,corrupt=False,chrome=False):
    release=threading.Event(); sent=threading.Event()
    head,tail=(GZIP_HEAD,GZIP_TAIL) if coding=="gzip" else (BR_HEAD,BR_TAIL)
    tail=bytearray(tail)
    if corrupt:
        if coding=="gzip": tail[-8]^=1
        else: tail.pop()
    requests=[]
    class Handler(BaseHTTPRequestHandler):
        protocol_version="HTTP/1.1"
        def do_GET(self):
            requests.append(self.path)
            if self.path!="/index": self.send_error(404); return
            self.send_response(200); self.send_header("Content-Type","text/html; charset=utf-8")
            self.send_header("Content-Encoding",coding); self.send_header("Content-Length",str(len(head)+len(tail))); self.end_headers()
            self.wfile.write(head); self.wfile.flush()
            require(release.wait(40),"compressed tail gate timed out")
            self.wfile.write(tail); self.wfile.flush(); sent.set()
        def log_message(self,*args): pass
    server=ThreadingHTTPServer(("127.0.0.1",0),Handler)
    threading.Thread(target=server.serve_forever,daemon=True).start()
    d=XDisplay.Display(); url=f"http://127.0.0.1:{server.server_port}/index"
    with tempfile.TemporaryDirectory() as profile:
        env=dict(os.environ,HOME=profile,XDG_DATA_HOME=profile+"/data",XDG_CACHE_HOME=profile+"/cache",XDG_CONFIG_HOME=profile+"/config",RENDER_DEBUG_FRAME="1",RENDER_STAGE_TIMING="1")
        cmd=[binary,url]
        if chrome: cmd=[binary,"--no-first-run","--no-default-browser-check","--disable-background-networking","--disable-dev-shm-usage","--window-size=1180,780","--user-data-dir="+profile+"/chrome",url]
        with open(output/f"{label}-browser.log","wb") as blog:
            start=time.monotonic(); p=subprocess.Popen(cmd,env=env,stdout=blog,stderr=blog)
            try:
                w=wait_window(d,p); deadline=time.monotonic()+20
                while time.monotonic()<deadline:
                    require(p.poll() is None,"browser exited")
                    im=capture(w); y=marker(im,GREEN)
                    if y is not None: break
                    time.sleep(.02)
                else: raise RuntimeError("decoded pixels never displayed before compressed EOF")
                first=time.monotonic(); require(not sent.is_set(),"EOF escaped gate")
                before=output/f"{label}-before-eof.png"; im.save(before)
                release.set(); deadline=time.monotonic()+20
                expected="Load error" if corrupt else "Finished"
                while time.monotonic()<deadline:
                    final=capture(w)
                    title=str(w.get_wm_name() or "")
                    marker_ok=(marker(final,GREEN) is None) if corrupt else (marker(final,GREEN) is not None)
                    if expected in title and marker_ok: break
                    time.sleep(.02)
                else: raise RuntimeError(f"final coding state not observed, title={title}")
                require(sent.is_set() and requests.count("/index")==1,"duplicate document request or missing EOF")
                if not corrupt: require(im.crop((0,y,100,y+100)).tobytes()==final.crop((0,y,100,y+100)).tobytes(),"stable decoded prefix changed")
                after=output/f"{label}-after-eof.png"; final.save(after)
                result=dict(browser=label,coding=coding,malformed=corrupt,scope="actual X11 visible window",first_ms=round((first-start)*1000,2),eof_withheld=True,final_title=title,correct_final_coding_state=True,stable_prefix_pixels=0 if corrupt else 10000,requests=requests,before_sha256=hashlib.sha256(before.read_bytes()).hexdigest(),after_sha256=hashlib.sha256(after.read_bytes()).hexdigest())
                print(json.dumps(result),flush=True); return result
            except Exception:
                with contextlib.suppress(Exception):
                    capture(w).save(output/f"{label}-last-failure.png")
                    print((output/f"{label}-browser.log").read_text()[-16000:],flush=True)
                raise
            finally:
                release.set()
                if p.poll() is None:
                    p.terminate()
                    try: p.wait(5)
                    except subprocess.TimeoutExpired: p.kill(); p.wait()
                d.close(); server.shutdown()

if __name__=="__main__":
    output=pathlib.Path(sys.argv[2]); output.mkdir(exist_ok=True,parents=True)
    results=[]
    for coding in ("gzip","br"):
        for corrupt in (False,True):
            results.append(run(sys.argv[1],f"rENDER-{coding}-{'bad' if corrupt else 'valid'}",output,coding,corrupt))
            (output/"native-result.json").write_text(json.dumps(results,indent=2)+"\n")
    if len(sys.argv)>3:
        for coding in ("gzip","br"):
            try: results.append(run(sys.argv[3],f"Chrome-{coding}",output,coding,False,True))
            except Exception as error: results.append({"browser":"Chrome","coding":coding,"status":"not_observed","reason":str(error)})
        (output/"native-result.json").write_text(json.dumps(results,indent=2)+"\n")
