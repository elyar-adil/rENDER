"""Neutral pinned CSSOM/paint regression fixtures (no external resources)."""
OFFSETS = (0, 80, 200, 600, 200, 0)
DPRS = (1, 1.5, 2)
W, H = 640, 480
NODES = ("fixed", "fixed-child", "sticky", "sticky-child", "transform-host",
         "transform-fixed", "normal", "nested", "nested-child")
# Stable viewport points inside flat fills (no text/font differences).
POINTS = ((20, 20), (100, 20), (20, 53), (100, 53), (420, 100),
          (420, 180), (20, 180), (20, 210), (420, 260), (20, 320), (420, 380))

CSS = """
*{box-sizing:border-box}html,body{margin:0;padding:0;background:#f3f5f8}
body{min-height:1600px;overflow-x:hidden}
#fixed{position:fixed;z-index:20;left:0;top:0;width:280px;height:40px;background:#12519c}
#fixed-child{position:absolute;left:8px;top:8px;width:40px;height:24px;background:#ffd060}
#section{position:relative;margin:0;width:280px;height:480px;padding-top:130px;background:#dfecf3}
#sticky{position:sticky;top:48px;z-index:5;width:280px;height:30px;background:#1ea35e}
#sticky-child{position:absolute;left:8px;top:4px;width:40px;height:24px;background:#79dba0}
#normal{position:absolute;left:8px;top:210px;width:120px;height:40px;background:#a55d8a}
#transform-host{position:absolute;left:380px;top:170px;width:180px;height:160px;transform:translate(0px,0px);background:#a2b8d1}
#transform-fixed{position:fixed;left:20px;top:10px;width:60px;height:40px;background:#8d4f9d}
#nested{position:absolute;left:380px;top:350px;width:180px;height:100px;overflow-y:auto;background:#e0e0e0}
#nested-child{width:160px;height:60px;background:#ce3840}
#nested-next{width:160px;height:60px;background:#2341d2}
#nested-last{width:160px;height:60px;background:#e6c819}
#record{display:none}
"""
# Keep observation and screenshot samples on the same page. Each terminal prefix
# is a fresh load and executes the complete preceding scroll sequence.
SCRIPT = """
(function(){
var record=document.getElementById('record');
var offsets=OFFSETS_JSON, nodes=NODES_JSON, points=POINTS_JSON, index=0;
function snapshot(){
 try{
  var row={y:window.scrollY,rects:{},hits:[]};
  for(var i=0;i<nodes.length;i++){
   var el=document.getElementById(nodes[i]), r=el.getBoundingClientRect();
   var cs=el.getClientRects(), cr=[];
   for(var j=0;j<cs.length;j++){
    var q=cs[j];cr.push([q.x,q.y,q.width,q.height]);
   }
   row.rects[nodes[i]]={bounding:[r.x,r.y,r.width,r.height],clients:cr};
  }
  for(var i=0;i<points.length;i++){
   var hit=document.elementFromPoint(points[i][0],points[i][1]);
   row.hits.push(hit?hit.id:'none');
  }
  record.setAttribute('data-step-'+index,JSON.stringify(row));
 }catch(e){record.setAttribute('data-error',String(e));return;}
 if(++index>=offsets.length){record.setAttribute('data-finished','yes');return;}
 advance();
}
function advance(){window.scrollTo(0,offsets[index]);setTimeout(snapshot,80);}
advance();
})();
"""
import json

def fixture(prefix):
    assert 1 <= prefix <= len(OFFSETS)
    script = (SCRIPT.replace("OFFSETS_JSON",json.dumps(OFFSETS[:prefix]))
             .replace("NODES_JSON",json.dumps(NODES)).replace("POINTS_JSON",json.dumps(POINTS)))
    return ("<!doctype html><meta charset=utf-8><style>"+CSS+"</style>"
            "<div id=fixed><div id=fixed-child></div></div>"
            "<section id=section><div id=sticky><div id=sticky-child></div></div>"
            "<div id=normal></div></section>"
            "<div id=transform-host><div id=transform-fixed></div></div>"
            "<div id=nested><div id=nested-child></div><div id=nested-next></div><div id=nested-last></div></div>"
            "<div id=record></div><script>"+script+"</script>").encode()

def nested_fixture():
    script = """(function(){
var r=document.getElementById('record'), n=document.getElementById('nested');
function snapshot(){
 var hit=document.elementFromPoint(420,380);
 return {root_y:window.scrollY,nested_y:n.scrollTop,
  child_top:document.getElementById('nested-child').getBoundingClientRect().top,
  next_top:document.getElementById('nested-next').getBoundingClientRect().top,
  hit:hit?hit.id:'none'};
}
r.setAttribute('data-nested-before',JSON.stringify(snapshot()));
n.scrollTop=40;
setTimeout(function(){
 r.setAttribute('data-nested-after',JSON.stringify(snapshot()));
 r.setAttribute('data-finished','yes');
},80);
})();"""
    return ("<!doctype html><meta charset=utf-8><style>"+CSS+"</style>"
            "<div id=nested><div id=nested-child></div><div id=nested-next></div><div id=nested-last></div></div>"
            "<div id=record></div><script>"+script+"</script>").encode()

def dynamic_fixture():
    script = """(function(){
var r=document.getElementById('record'), n=document.getElementById('fixed');
function snapshot(){
 var rect=n.getBoundingClientRect(), c=n.getClientRects();
 return {top:rect.top,x:rect.x,width:rect.width,height:rect.height,
   count:c.length,first:c.length?c[0].top:null,offset:n.offsetTop,
   root_y:window.scrollY};
}
window.scrollTo(0,200);
setTimeout(function(){
try{
 r.setAttribute('data-before',JSON.stringify(snapshot()));
 n.setAttribute('style','position:absolute;top:40px');
 r.setAttribute('data-absolute',JSON.stringify(snapshot()));
 n.setAttribute('style','position:fixed;top:12px');
 r.setAttribute('data-restored',JSON.stringify(snapshot()));
 n.setAttribute('style','display:none');
 r.setAttribute('data-hidden',JSON.stringify(snapshot()));
 r.setAttribute('data-finished','yes');
}catch(e){r.setAttribute('data-error',String(e));}
},80);
})();"""
    return ("<!doctype html><meta charset=utf-8><style>"+CSS+"</style>"
            "<div id=fixed></div><section id=section></section>"
            "<div id=record></div><script>"+script+"</script>").encode()
