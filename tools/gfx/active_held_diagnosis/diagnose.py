"""Historical baseline actual held-release observation; not an A/B gate."""
from __future__ import annotations
import argparse
import hashlib
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
from Xlib import display as xdisplay
from controls import controls,EXTERNAL_CSS,NORMAL,ACTIVE,HOVER,READY,move,button
from native import pixel,window_for_process,full_snapshot,normalize_before_baseline,require,emit

EXPECTED={
"held_positive":"dab424621858b3359adb085108c958ca322e614d47bc361e92c182c9ae59d3a3",
"scoped_positive":"0afeab9ff04cc893643498ae4546ffa793297551488b666b6636cbf9e26bd1a8",
"dynamic_insert_remove":"0831bb937001a3aadc9badb0bb2012474d553c041030a58f75dab8bb2b244a35",
"dynamic_external":"7ce7451ce081215a4137d92851f25290ae203f346614f746642390c889d84c56",
"shadow_uncertain":"e4b13e5c663e3ddb0dd6ef82a8648d37373fa815a33afc8bc5752b7d46b92a8a",
"hover_focus":"0b9ee4926e31a5dc53c303baef48caf6019207a4917ad14be9ab555b1e3b101d",
"cancel":"6a5707c7437f1f3182065b5ceccdd2bf1675026b9986a9948eaa06c995d380ef",
"drag":"6ce0852169f442bce6909569e85f2ccdbfb2baca572b14fe1eba074aa5314883"}
OBSERVER=b"""<script>
(function(){
var t=document.getElementById('action');var status=document.getElementById('status');
function obs(phase){
 try {
 console.log('UX_HELD_OBS|'+phase+'|'+getComputedStyle(t).backgroundColor+'|'+t.getBoundingClientRect().width+'|'+t.matches(':active')+'|'+status.getAttribute('style'));
 } catch(e) {console.log('UX_HELD_OBS_ERROR|'+phase+'|'+e.name+'|'+e.message);}
}
['pointerdown','mousedown','pointerup','mouseup','click'].forEach(function(k){
 document.addEventListener(k,function(){obs(k);if(k==='click'||k==='pointerup')setTimeout(function(){obs(k+'-settled');},650);});
});
obs('script-ready');
})();
</script>"""

def sha(b):return hashlib.sha256(b).hexdigest()

def wait_observed(window,x,y,color,seconds=5):
    deadline=time.monotonic()+seconds
    actual=None
    while time.monotonic()<deadline:
        actual=pixel(window,x,y)
        if actual==color:return True,actual
        time.sleep(.02)
    return False,actual


def observe(binary,url,out,name):
    display=xdisplay.Display();require(display.has_extension("XTEST"),"XTEST")
    window=None;origin=None;observed={}
    with tempfile.TemporaryDirectory(prefix="diagnostic-profile-",dir=out) as home:
        log=out/f"{name}.stderr";env=dict(os.environ)
        for key in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy","WAYLAND_DISPLAY",
                    "RENDER_STAGE_TIMING","RENDER_CLICK_GENERATION_TRACE","RENDER_DEBUG_FRAME","RENDER_RASTER_PROFILE"):
            env.pop(key,None)
        env.update(HOME=home,XDG_CONFIG_HOME=home,XDG_CACHE_HOME=home,RENDER_PROFILE_DIR=home,
                   NO_PROXY="127.0.0.1,localhost",XDG_SESSION_TYPE="x11",WINIT_UNIX_BACKEND="x11",XDG_RUNTIME_DIR=home)
        with log.open("wb") as stream:
            process=subprocess.Popen([str(binary),url],env=env,stdout=stream,stderr=stream)
            pressed=False
            try:
                window,origin=window_for_process(display,process,time.monotonic()+30)
                x=56;y=origin+40;status=152;edge=94
                normalize_before_baseline(display,window,x,y)
                expected_rest=HOVER if name=="hover_focus" else NORMAL
                observed["rest_expected"],observed["rest_pixel"]=wait_observed(window,x,y,expected_rest)
                _,observed["rest_raw"]=full_snapshot(window,origin,out,name,0,"rest")
                # Held input is deliberate correctness observation, not benchmark latency.
                button(display,True);pressed=True
                if name=="cancel":
                    time.sleep(.4);observed["held_expected"]=pixel(window,x,y)==NORMAL;observed["held_pixel"]=pixel(window,x,y)
                else:
                    observed["held_expected"],observed["held_pixel"]=wait_observed(window,x,y,ACTIVE)
                observed["held_edge_pixel"]=pixel(window,edge,y)
                _,observed["held_raw"]=full_snapshot(window,origin,out,name,0,"held")
                if name=="drag":move(display,window,250,y)
                button(display,False);pressed=False
                observed["release_expected"],observed["released_pixel"]=wait_observed(window,x,y,expected_rest)
                # Record actual original status rather than require green; any BAD
                # or unchanged status remains an explicit observed original failure.
                deadline=time.monotonic()+3
                while time.monotonic()<deadline and pixel(window,status,y)==READY:time.sleep(.02)
                observed["release_status_pixel"]=pixel(window,status,y)
                time.sleep(.8) # labeled settle for observer timer, outside any benchmark
                observed["settled_status_pixel"]=pixel(window,status,y)
                observed["settled_action_pixel"]=pixel(window,x,y)
                _,observed["released_raw"]=full_snapshot(window,origin,out,name,0,"released")
                if name=="dynamic_insert_remove":
                    button(display,True);pressed=True;time.sleep(.5)
                    observed["second_held_pixel"]=pixel(window,x,y)
                    observed["second_held_status"]=pixel(window,status,y)
                    _,observed["second_held_raw"]=full_snapshot(window,origin,out,name,0,"second-held")
                    button(display,False);pressed=False;time.sleep(.8)
                    observed["second_released_status"]=pixel(window,status,y)
                    _,observed["second_release_raw"]=full_snapshot(window,origin,out,name,0,"second-release")
                if name=="hover_focus":
                    move(display,window,350,origin+150)
                    observed["left_hover_expected"],observed["left_hover_pixel"]=wait_observed(window,x,y,NORMAL)
                    _,observed["left_hover_raw"]=full_snapshot(window,origin,out,name,0,"left-hover")
            except Exception as error:
                observed["observation_error"]=str(error)
                if window is not None and origin is not None and process.poll() is None:
                    try:
                        g=window.get_geometry();image=capture_snapshot(window,origin,g)
                        image.save(out/f"{name}-failure.png")
                        (out/f"{name}-failure.rgb").write_bytes(image.tobytes())
                    except Exception as capture_error:observed["failure_capture_error"]=str(capture_error)
            finally:
                if pressed:button(display,False)
                if process.poll() is None:
                    process.terminate()
                    try:process.wait(timeout=5)
                    except subprocess.TimeoutExpired:process.kill();process.wait(timeout=5)
                display.close()
        logs=log.read_text(errors="replace").splitlines()
        observed["console"]=[v for v in logs if "UX_HELD_OBS" in v]
        observed["original_green"]=(observed.get("release_status_pixel")==[34,150,86] or observed.get("release_status_pixel")== (34,150,86))
        emit("UX_HELD_BASELINE_OBSERVATION",fixture=name,**observed)
        return observed


def capture_snapshot(window,origin,g):
    from native import capture
    return capture(window,0,origin,g.width,g.height-origin)


def main():
    p=argparse.ArgumentParser();p.add_argument("--binary",type=Path,required=True);p.add_argument("--out",type=Path,required=True)
    args=p.parse_args();out=args.out
    require(hashlib.file_digest(args.binary.open("rb"),"sha256").hexdigest()=="144d1ccba204c34492e676c1febbeddfb9d27794b3ee247a6aac0303be7fd78a","exact prior baseline binary")
    pages=controls();require({n:sha(b) for n,b in pages.items()}==EXPECTED,"original fixture bytes changed")
    require(sha(EXTERNAL_CSS)=="c702c2fb0af9b58823ca2f83dbdd2e276e2258c12cab8f0bd85a5cc2ca1487d7","external CSS hash")
    payloads={}
    for n,b in pages.items():
        (out/f"{n}-original.html").write_bytes(b)
        diagnostic=b+OBSERVER
        (out/f"{n}-observed.html").write_bytes(diagnostic)
        payloads[f"/{n}.html"]=("text/html; charset=utf-8",diagnostic)
    payloads["/active-control.css"]=("text/css",EXTERNAL_CSS)
    emit("UX_HELD_BASELINE_PROVENANCE",original=EXPECTED,observer=sha(OBSERVER),observed={n:sha(b+OBSERVER) for n,b in pages.items()},scope="baseline-only observation, no original gate pass or candidate measurement")
    counts={};lock=threading.Lock()
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            with lock:counts[self.path]=counts.get(self.path,0)+1
            if self.path=="/favicon.ico":self.send_response(204);self.end_headers();return
            if self.path not in payloads:self.send_error(404);return
            kind,body=payloads[self.path]
            if self.path=="/active-control.css":time.sleep(.12)
            self.send_response(200);self.send_header("Content-Type",kind);self.send_header("Content-Length",str(len(body)));self.end_headers();self.wfile.write(body)
        def log_message(self,*args):pass
    server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler);thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
    results={}
    try:
        for n in pages:results[n]=observe(args.binary,f"http://127.0.0.1:{server.server_port}/{n}.html",out,n)
        (out/"observations.json").write_text(json.dumps(results,indent=2))
        require(len(results)==8 and all(v.get("console") and "rest_raw" in v and "held_raw" in v and "released_raw" in v for v in results.values()),"incomplete baseline diagnostic observations")
        emit("UX_HELD_BASELINE_DIAGNOSTIC_COMPLETE",fixtures=8,original_gate_not_claimed=True)
    finally:
        server.shutdown();server.server_close();thread.join();emit("UX_LOOPBACK_REQUESTS",counts=counts)
if __name__=="__main__":main()
