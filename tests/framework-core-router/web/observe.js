/* Independent read-only acceptance observer; never mounts, updates, clicks or repairs an app. */
(function(){
 let savedB=null,timer=null;
 function read(id){const e=document.getElementById(id);return e?e.textContent:null}
 function snap(reason){
  const panel=document.getElementById('panel');const b=document.querySelector('[data-key="b"]');if(savedB===null&&b!==null)savedB=b;
  const boxes={};for(const id of ['panel','increment','reorder','load','entry','scroll','bottom','back-top','home','detail','route-back','route-forward','view']){const e=document.getElementById(id);if(e){const r=e.getBoundingClientRect();boxes[id]=[r.x,r.y,r.width,r.height]}}
  const rows=Array.from(document.querySelectorAll('#rows li')).map(e=>[e.getAttribute('data-key'),e.textContent]);
  console.log('FRAMEWORK_OBSERVATION '+JSON.stringify({reason,mounted:panel&&panel.getAttribute('data-mounted'),framework:panel&&panel.getAttribute('data-framework'),version:panel&&panel.getAttribute('data-version'),count:read('count'),trusted:read('trusted'),echo:read('echo'),composition:read('composition'),message:read('message'),status:read('status'),route:read('view'),routeLocation:read('location'),path:location.pathname,input:document.getElementById('entry')?.value??null,rows,keyIdentity:savedB!==null&&b===savedB,scrollY:window.scrollY,viewport:[innerWidth,innerHeight,devicePixelRatio],boxes}));
 }
 function later(reason){if(timer!==null)clearTimeout(timer);timer=setTimeout(()=>{timer=null;snap(reason)},40)}
 window.addEventListener('error',e=>console.log('FRAMEWORK_ERROR '+(e.message||String(e.error||'error'))));
 window.addEventListener('unhandledrejection',e=>console.log('FRAMEWORK_REJECTION '+String(e.reason)));
 document.addEventListener('DOMContentLoaded',()=>{later('dom-ready');new MutationObserver(()=>later('mutation')).observe(document.getElementById('app'),{subtree:true,childList:true,attributes:true,characterData:true});});
 for(const type of ['pointerdown','mousedown','pointerup','mouseup','click','dblclick','input','compositionstart','compositionend'])document.addEventListener(type,e=>{console.log('FRAMEWORK_EVENT '+JSON.stringify({type,id:e.target&&e.target.id,trusted:e.isTrusted,detail:e.detail??null,button:e.button??null,shift:e.shiftKey??false,data:e.data??null}));later(type)},true);
 window.addEventListener('resize',()=>later('resize'));window.addEventListener('scroll',()=>later('scroll'));window.addEventListener('popstate',()=>later('popstate'));
 // Read-only viewport/state polling for the native test readiness race.
 // This does not manufacture a resize event or change any original acceptance assertion.
 setInterval(()=>snap('heartbeat'),250);
})();
