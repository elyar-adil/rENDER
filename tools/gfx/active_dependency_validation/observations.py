"""Actual positive held/release control oracle; preexisting gaps are explicit, not conformance passes."""
from __future__ import annotations
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import time
from Xlib import display as xdisplay
from controls import NORMAL,ACTIVE,HOVER,READY,GOOD,BAD,move,button
from native import pixel,window_for_process,full_snapshot,normalize_before_baseline,require,emit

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


def observe(binary,url,out,name,trace=False):
    out.mkdir(parents=True,exist_ok=True)
    display=xdisplay.Display();require(display.has_extension("XTEST"),"XTEST")
    window=None;origin=None;observed={}
    with tempfile.TemporaryDirectory(prefix="diagnostic-profile-",dir=out) as home:
        log=out/f"{name}.stderr";env=dict(os.environ)
        for key in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy","WAYLAND_DISPLAY",
                    "RENDER_STAGE_TIMING","RENDER_CLICK_GENERATION_TRACE","RENDER_DEBUG_FRAME","RENDER_RASTER_PROFILE"):
            env.pop(key,None)
        env.update(HOME=home,XDG_CONFIG_HOME=home,XDG_CACHE_HOME=home,RENDER_PROFILE_DIR=home,
                   NO_PROXY="127.0.0.1,localhost",XDG_SESSION_TYPE="x11",WINIT_UNIX_BACKEND="x11",XDG_RUNTIME_DIR=home)
        if trace:env["RENDER_CLICK_GENERATION_TRACE"]="1"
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
                if name in ("cancel","shadow_uncertain"):
                    # Baseline shadow :host(:active) is a verified unsupported visual rule.
                    # Insist on unchanged raw state throughout the full prior hold interval.
                    deadline=time.monotonic()+(5 if name=="shadow_uncertain" else .4)
                    while time.monotonic()<deadline:
                        require(pixel(window,x,y)==NORMAL and pixel(window,edge,y)==(255,255,255),"negative hold activated visual state")
                        time.sleep(.02)
                    observed["held_expected"]=True;observed["held_pixel"]=pixel(window,x,y)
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
                    button(display,True);pressed=True;deadline=time.monotonic()+.5
                    while time.monotonic()<deadline:
                        require(pixel(window,x,y)==NORMAL,"removed rule painted again")
                        time.sleep(.02)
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
        emit("UX_HELD_CONTROL_OBSERVATION",fixture=name,trace=trace,**observed)
        return observed


def capture_snapshot(window,origin,g):
    from native import capture
    return capture(window,0,origin,g.width,g.height-origin)


# Exact prior baseline 7d native observation run 51922174480. The CSSOM
# serialization is hex; immediate click computedStyle is stale for active rules,
# and matches(:active) is false. These are explicit compatibility gaps: this
# oracle tests preservation plus independently verifies settled style and pixels.
# Timer phases are grouped separately since equal-deadline callbacks can reorder.
EXPECTED_EVENTS = {'held_positive': {'script-ready': [['#1279d3', 64, False, 'null']], 'pointerdown': [['#1279d3', 64, False, 'null']], 'mousedown': [['#1279d3', 64, False, 'null']], 'pointerup': [['#a74bd6', 80, False, 'null']], 'mouseup': [['#a74bd6', 80, False, 'null']], 'click': [['#a74bd6', 64, False, 'background:#d02d40']], 'pointerup-settled': [['#1279d3', 64, False, 'background:#d02d40']], 'click-settled': [['#1279d3', 64, False, 'background:#d02d40']]}, 'scoped_positive': {'script-ready': [['#1279d3', 64, False, 'null']], 'pointerdown': [['#1279d3', 64, False, 'null']], 'mousedown': [['#1279d3', 64, False, 'null']], 'pointerup': [['#a74bd6', 80, False, 'null']], 'mouseup': [['#a74bd6', 80, False, 'null']], 'click': [['#a74bd6', 64, False, 'background:#d02d40']], 'pointerup-settled': [['#1279d3', 64, False, 'background:#d02d40']], 'click-settled': [['#1279d3', 64, False, 'background:#d02d40']]}, 'dynamic_insert_remove': {'script-ready': [['#1279d3', 64, False, 'null']], 'pointerdown': [['#1279d3', 64, False, 'null'], ['#1279d3', 64, False, 'background:#d02d40']], 'mousedown': [['#1279d3', 64, False, 'null'], ['#1279d3', 64, False, 'background:#6d7682']], 'pointerup': [['#a74bd6', 80, False, 'null'], ['#1279d3', 64, False, 'background:#6d7682']], 'mouseup': [['#a74bd6', 80, False, 'null'], ['#1279d3', 64, False, 'background:#6d7682']], 'click': [['#a74bd6', 64, False, 'background:#d02d40'], ['#1279d3', 64, False, 'background:#d02d40']], 'pointerup-settled': [['#1279d3', 64, False, 'background:#d02d40'], ['#1279d3', 64, False, 'background:#d02d40']], 'click-settled': [['#1279d3', 64, False, 'background:#d02d40'], ['#1279d3', 64, False, 'background:#d02d40']]}, 'dynamic_external': {'script-ready': [['#1279d3', 64, False, 'null']], 'pointerdown': [['#1279d3', 64, False, 'null']], 'mousedown': [['#1279d3', 64, False, 'null']], 'pointerup': [['#a74bd6', 80, False, 'null']], 'mouseup': [['#a74bd6', 80, False, 'null']], 'click': [['#a74bd6', 64, False, 'background:#d02d40']], 'pointerup-settled': [['#1279d3', 64, False, 'background:#d02d40']], 'click-settled': [['#1279d3', 64, False, 'background:#d02d40']]}, 'shadow_uncertain': {'script-ready': [['#1279d3', 64, False, 'null']], 'pointerdown': [['#1279d3', 64, False, 'null']], 'mousedown': [['#1279d3', 64, False, 'null']], 'pointerup': [['#1279d3', 64, False, 'null']], 'mouseup': [['#1279d3', 64, False, 'null']], 'click': [['#1279d3', 64, False, 'background:#d02d40']], 'pointerup-settled': [['#1279d3', 64, False, 'background:#d02d40']], 'click-settled': [['#1279d3', 64, False, 'background:#d02d40']]}, 'hover_focus': {'script-ready': [['#1279d3', 64, False, 'null']], 'pointerdown': [['#ec9728', 64, False, 'null']], 'mousedown': [['#ec9728', 64, False, 'null']], 'pointerup': [['#a74bd6', 64, False, 'null']], 'mouseup': [['#a74bd6', 64, False, 'null']], 'click': [['#a74bd6', 64, False, 'background:#229656']], 'pointerup-settled': [['#ec9728', 64, False, 'background:#229656']], 'click-settled': [['#ec9728', 64, False, 'background:#229656']]}, 'cancel': {'script-ready': [['#1279d3', 64, False, 'null']], 'pointerdown': [['#1279d3', 64, False, 'null']], 'pointerup': [['#1279d3', 64, False, 'background:#229656']], 'click': [['#1279d3', 64, False, 'background:#229656']], 'pointerup-settled': [['#1279d3', 64, False, 'background:#229656']], 'click-settled': [['#1279d3', 64, False, 'background:#229656']]}, 'drag': {'script-ready': [['#1279d3', 64, False, 'null']], 'pointerdown': [['#1279d3', 64, False, 'null']], 'mousedown': [['#1279d3', 64, False, 'null']], 'pointerup': [['#a74bd6', 80, False, 'background:#229656']], 'mouseup': [['#a74bd6', 80, False, 'background:#229656']], 'pointerup-settled': [['#1279d3', 64, False, 'background:#229656']]}}


def semantic_events(lines):
    result={}
    for line in lines:
        require("UX_HELD_OBS_ERROR" not in line and "UX_HELD_OBS|" in line,"observer script error")
        phase,color,width,matches,status=line.split("UX_HELD_OBS|",1)[1].split("|")
        require(matches in ("true","false") and len(color)==7 and color.startswith("#"),"unexpected computed style serialization")
        # Parse numeric RGB explicitly, never the original substring guess.
        rgb=tuple(int(color[i:i+2],16) for i in (1,3,5))
        require(all(0<=v<=255 for v in rgb),"invalid CSSOM RGB")
        result.setdefault(phase,[]).append([color,int(width),matches=="true",status])
    return result


def control_pass(binary,url,out,name,trace=False):
    obs=observe(binary,url,out,name,trace)
    require("observation_error" not in obs,"control observation failed")
    require(obs["rest_expected"] and obs["held_expected"] and obs["release_expected"],"actual paint did not follow expected held/released state")
    expected_rest=HOVER if name=="hover_focus" else NORMAL
    expected_held=NORMAL if name in ("cancel","shadow_uncertain") else ACTIVE
    expected_edge=ACTIVE if name not in ("hover_focus","cancel","shadow_uncertain") else (255,255,255)
    require(obs["rest_pixel"]==expected_rest and obs["held_pixel"]==expected_held and obs["held_edge_pixel"]==expected_edge and obs["released_pixel"]==expected_rest and obs["settled_action_pixel"]==expected_rest,"independent actual RGB/edge/settled release mismatch")
    events=semantic_events(obs["console"])
    require(events==EXPECTED_EVENTS[name],f"immediate/settled CSSOM, geometry or event state mismatch {name}: {events}")
    # Keep original erroneous red markers visible, never reinterpret them as
    # conformance success. Independent paint/geometry/events are the acceptance.
    prior_gap=name in ("held_positive","scoped_positive","dynamic_insert_remove","dynamic_external","shadow_uncertain")
    expected_status=BAD if prior_gap else GOOD
    require(obs["release_status_pixel"]==expected_status and obs["settled_status_pixel"]==expected_status and obs["original_green"]==(not prior_gap),"original control status changed")
    if name=="dynamic_insert_remove":
        require(obs["second_held_pixel"]==NORMAL and obs["second_held_status"]==READY and obs["second_released_status"]==BAD,"dynamic removal control mismatch")
    if name=="hover_focus":
        require(obs["left_hover_expected"] and obs["left_hover_pixel"]==NORMAL,"hover exit state mismatch")
    if trace:
        require(name=="shadow_uncertain","unexpected trace control")
        shadow_fallback(out/f"{name}.stderr")
    emit("UX_ACTIVE_CONTROL_TRACE_PASS" if trace else "UX_ACTIVE_CONTROL_PASS",fixture=name,trace=trace,original_green=obs["original_green"],
         explicit_existing_gaps=prior_gap,scope="actual RGB and geometry plus exact immediate/settled CSSOM parity; not a CSSOM or shadow conformance claim")
    # Compare all observed state/raw phase identities except timestamps and log ordering.
    return {**{k:v for k,v in obs.items() if k!="console"},"events":events}


def shadow_fallback(log):
    lines=log.read_text(errors="strict").splitlines()
    require(not any("UX_GEN_TRACE_LIMIT" in l for l in lines),"shadow trace truncated")
    records=[]
    for line in lines:
        if line.startswith("UX_GEN_TRACE "):
            tokens=line[len("UX_GEN_TRACE "):].split();r=dict(t.split("=",1) for t in tokens)
            require(len(r)==len(tokens) and {"seq","t_us","event"}<=set(r),"invalid shadow trace")
            r["seq"]=int(r["seq"]);r["t_us"]=int(r["t_us"]);records.append(r)
    records.sort(key=lambda r:(r["t_us"],r["seq"]))
    require(records and len({r["seq"] for r in records})==len(records),"shadow trace missing/duplicate")
    changes=[r for r in records if r["event"]=="active_chain"]
    require(len(changes)==2 and changes[0]["old"]=="0" and int(changes[0]["new"])>0 and changes[1]["old"]==changes[0]["new"] and changes[1]["new"]=="0" and all(r["invalidate"]=="true" for r in changes),"uncertain shadow scope must conservatively invalidate both transitions")
    started=[r for r in records if r["event"]=="worker_start"]
    installed={r["generation"] for r in records if r["event"]=="commit_installed"}
    presented={r["generation"] for r in records if r["event"]=="present_return" and r["retry"]=="false"}
    require(any(int(r["active"])>0 and changes[0]["t_us"]<=r["t_us"]<changes[1]["t_us"] and r["generation"] in installed&presented for r in started),"shadow hold fallback generation not installed and presented")
    require(any(r["active"]=="0" and r["t_us"]>=changes[1]["t_us"] and r["generation"] in installed&presented for r in started),"shadow release fallback generation not installed and presented")
    emit("UX_SHADOW_CONSERVATIVE_FALLBACK",changes=changes,scope="actual worker/present fallback; baseline shadow selector visual support absent")
