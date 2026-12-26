"""Independently authored neutral active/hover/dynamic stylesheet input controls."""
from __future__ import annotations
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
from Xlib import X, display as xdisplay
from Xlib.ext import xtest
from native import (capture,pixel,window_for_process,full_snapshot,wait_pixel,require,emit,
                    normalize_before_baseline,state_record)

NORMAL=(18,121,211)
ACTIVE=(167,75,214)
HOVER=(236,151,40)
GOOD=(34,150,86)
BAD=(208,45,64)
READY=(109,118,130)
BASE="""<!doctype html><meta charset=utf-8><style>
html,body{margin:0;background:white}
#action{position:fixed;left:24px;top:16px;width:64px;height:48px;background:#1279d3;border:0;padding:0}
#status{position:fixed;left:140px;top:16px;width:24px;height:48px;background:#6d7682}
#drop{position:fixed;left:220px;top:16px;width:64px;height:48px;background:#e7edf3}
</style>"""
COMMON="""var target=document.getElementById('action');var status=document.getElementById('status');
function green(ok){status.setAttribute('style','background:'+(ok?'#229656':'#d02d40'));}
function color(){return getComputedStyle(target).backgroundColor;}
function isActive(){return color().indexOf('167')>=0;}
function isNormal(){return color().indexOf('18')>=0;}
var sawUp=false;var oldMatches=true;
target.addEventListener('mouseup',function(){sawUp=isActive()&&target.getBoundingClientRect().width===80;oldMatches=target.matches(':active');});
target.addEventListener('click',function(){green(sawUp&&isNormal()&&target.getBoundingClientRect().width===64&&!oldMatches&&!target.matches(':active'));});
"""
POSITIVE_RULE="#action:active{background:#a74bd6;width:80px}"
EXTERNAL_CSS=POSITIVE_RULE.encode()

def controls():
    body="<div id=action role=button></div><div id=status></div><div id=drop></div>"
    result={}
    result["held_positive"]=(BASE+"<style>"+POSITIVE_RULE+"</style>"+body+"<script>"+COMMON+"</script>").encode()
    result["scoped_positive"]=(BASE+"<style>@scope (main) {#action:is(:active){background:#a74bd6;width:80px}}</style><main>"+body+"</main><script>"+COMMON+"</script>").encode()
    result["dynamic_insert_remove"]=(BASE+"<style id=dynamic></style>"+body+"<script>"+COMMON+"""
var once=false;var firstClick=true;var sheet=document.getElementById('dynamic').sheet;
target.addEventListener('mousedown',function(){if(once){status.setAttribute('style','background:#6d7682');}if(!once){once=true;setTimeout(function(){sheet.insertRule('"""+POSITIVE_RULE+"""',0);},80);}});
target.addEventListener('click',function(){if(firstClick){firstClick=false;if(sheet.cssRules.length)sheet.deleteRule(0);}else{green(!sawUp&&isNormal()&&!oldMatches&&!target.matches(':active'));}});
</script>""").encode()
    result["dynamic_external"]=(BASE+body+"<script>"+COMMON+"""
var linked=false;
target.addEventListener('mousedown',function(){if(!linked){linked=true;var link=document.createElement('link');link.rel='stylesheet';link.href='/active-control.css';document.head.appendChild(link);}});
</script>""").encode()
    result["shadow_uncertain"]=(BASE+body+"<script>"+COMMON+"""
var root=target.attachShadow({mode:'open'});
var sheet=document.createElement('style');sheet.textContent=':host(:active){background:#a74bd6;width:80px}';root.appendChild(sheet);
</script>""").encode()
    result["hover_focus"]=(BASE+"<style>#action:hover{background:#ec9728}#action:active{background:#a74bd6}#action:focus{outline:2px solid #000}</style><button id=action></button><div id=status></div><div id=drop></div><script>var target=document.getElementById('action');var status=document.getElementById('status');target.addEventListener('click',function(){status.setAttribute('style','background:'+(document.activeElement===target?'#229656':'#d02d40'));});</script>").encode()
    result["cancel"]=(BASE+"<style>"+POSITIVE_RULE+"</style>"+body+"""<script>
var target=document.getElementById('action');var status=document.getElementById('status');
var count=0;target.addEventListener('mousedown',function(){count++;});
target.addEventListener('pointerdown',function(e){e.preventDefault();});
target.addEventListener('pointerup',function(){status.setAttribute('style','background:'+(count===0?'#229656':'#d02d40'));});
</script>""").encode()
    result["drag"]=(BASE+"<style>"+POSITIVE_RULE+"</style>"+body+"""<script>
var target=document.getElementById('action');var status=document.getElementById('status');
document.getElementById('drop').addEventListener('pointerup',function(){status.setAttribute('style','background:#229656');});
target.addEventListener('click',function(){status.setAttribute('style','background:#d02d40');});
</script>""").encode()
    return result

def move(display,window,x,y):
    g=window.get_geometry()
    xtest.fake_input(display,X.MotionNotify,x=g.x+g.border_width+x,y=g.y+g.border_width+y)
    display.sync()

def button(display,down):
    xtest.fake_input(display,X.ButtonPress if down else X.ButtonRelease,detail=1)
    display.sync()

def see(window,x,y,rgb):
    wait_pixel(window,x,y,lambda p:p==rgb,time.monotonic()+8)

def control_pass(binary,url,folder,name):
    display=xdisplay.Display();require(display.has_extension("XTEST"),"XTEST")
    folder.mkdir(parents=True,exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="active-control-",dir=folder) as home:
        log=folder/f"{name}.stderr"
        env=dict(os.environ)
        for key in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy","WAYLAND_DISPLAY",
                    "RENDER_STAGE_TIMING","RENDER_CLICK_GENERATION_TRACE","RENDER_DEBUG_FRAME","RENDER_RASTER_PROFILE"):
            env.pop(key,None)
        env.update(HOME=home,XDG_CONFIG_HOME=home,XDG_CACHE_HOME=home,RENDER_PROFILE_DIR=home,
                   NO_PROXY="127.0.0.1,localhost",XDG_SESSION_TYPE="x11",WINIT_UNIX_BACKEND="x11",XDG_RUNTIME_DIR=home)
        with log.open("wb") as out:
            process=subprocess.Popen([str(binary),url],env=env,stdout=out,stderr=out)
            try:
                window,origin=window_for_process(display,process,time.monotonic()+30)
                x=56;y=origin+40;status=152;edge=94
                initial=normalize_before_baseline(display,window,x,y)
                if name=="hover_focus":see(window,x,y,HOVER)
                else:see(window,x,y,NORMAL)
                _,before=full_snapshot(window,origin,folder,name,0,"rest")
                button(display,True)
                if name=="cancel":
                    # Deliberate held negative correctness observation, not latency.
                    deadline=time.monotonic()+.4
                    while time.monotonic()<deadline:
                        require(pixel(window,x,y)==NORMAL,"canceled down activated visual state")
                        time.sleep(.02)
                else:
                    see(window,x,y,ACTIVE)
                    if name not in ("hover_focus",):see(window,edge,y,ACTIVE)
                _,held=full_snapshot(window,origin,folder,name,0,"held")
                if name=="drag":
                    move(display,window,250,y);button(display,False)
                else:button(display,False)
                see(window,status,y,GOOD)
                see(window,x,y,HOVER if name=="hover_focus" else NORMAL)
                _,released=full_snapshot(window,origin,folder,name,0,"released")
                after_remove=None
                if name=="dynamic_insert_remove":
                    # Rule removal during click is observed on the next held press.
                    button(display,True);see(window,status,y,READY);deadline=time.monotonic()+.4
                    while time.monotonic()<deadline:
                        require(pixel(window,x,y)==NORMAL,"removed active rule still painted")
                        time.sleep(.02)
                    _,after_remove=full_snapshot(window,origin,folder,name,0,"after-rule-removal-held")
                    button(display,False);see(window,x,y,NORMAL);see(window,status,y,GOOD)
                if name=="hover_focus":
                    move(display,window,350,origin+150)
                    see(window,x,y,NORMAL)
                _,final=full_snapshot(window,origin,folder,name,0,"final")
                emit("UX_ACTIVE_CONTROL_PASS",fixture=name,rest=before,held=held,released=released,
                     after_remove=after_remove,final=final,input_state=state_record(display,window),
                     scope="actual XTest held/released correctness; no latency claim")
                return (before,held,released,after_remove,final)
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:process.wait(timeout=5)
                    except subprocess.TimeoutExpired:process.kill();process.wait(timeout=5)
                display.close()
