/* Independent read-only observer; never mounts, activates or repairs any app. */
(function(){
 const events=[],observations=[];let seq=0,timer=null;
 window.checkboxObserver={events,observations};
 const read=id=>document.getElementById(id)?.textContent??null;
 const state=e=>({checked:e.checked??null,defaultChecked:e.defaultChecked??null,attribute:e.hasAttribute('checked'),disabled:e.disabled??null,indeterminate:e.indeterminate??null});
 function snap(reason){
  const panel=document.getElementById('panel');if(!panel)return;
  const controls={},boxes={};
  for(const e of panel.querySelectorAll('[data-checkbox],button')){
   const r=e.getBoundingClientRect();boxes[e.id]=[r.x,r.y,r.width,r.height];
   if(e.hasAttribute('data-checkbox'))controls[e.id]=state(e);
  }
  const report={seq:++seq,reason,mounted:panel.getAttribute('data-mounted'),framework:panel.getAttribute('data-framework'),version:panel.getAttribute('data-version'),controls,controlled:read('controlled-state'),uncontrolled:read('uncontrolled-state'),dirty:read('dirty-proof'),viewport:[innerWidth,innerHeight,devicePixelRatio],boxes};
  observations.push(report);console.log('CHECKBOX_OBSERVATION '+JSON.stringify(report));
 }
 function later(reason){if(timer!==null)clearTimeout(timer);timer=setTimeout(()=>{timer=null;snap(reason)},60)}
 function record(e,phase){
  const n=e.target;if(!n||!n.id||!(n.hasAttribute('data-checkbox')||n.nodeName==='BUTTON'))return;
  const report={id:n.id,checkbox:n.hasAttribute('data-checkbox'),phase,type:e.type,checked:n.checked??null,defaultChecked:n.defaultChecked??null,attribute:n.hasAttribute('checked'),indeterminate:n.indeterminate??null,trusted:e.isTrusted,mouse:typeof MouseEvent==='function'&&e instanceof MouseEvent,pointer:typeof PointerEvent==='function'&&e instanceof PointerEvent,bubbles:e.bubbles,composed:e.composed,cancelable:e.cancelable,defaultPrevented:e.defaultPrevented};
  events.push(report);console.log('CHECKBOX_EVENT '+JSON.stringify(report));later(e.type);
 }
 for(const type of ['click','input','change']){document.addEventListener(type,e=>record(e,'capture'),true);document.addEventListener(type,e=>record(e,'bubble'));}
 document.addEventListener('DOMContentLoaded',()=>{later('ready');new MutationObserver(()=>later('mutation')).observe(document.body,{subtree:true,childList:true,attributes:true,characterData:true});});
 window.addEventListener('resize',()=>later('resize'));
 window.addEventListener('error',e=>console.log('CHECKBOX_ERROR '+(e.message||String(e.error||'error'))));
 window.addEventListener('unhandledrejection',e=>console.log('CHECKBOX_ERROR '+String(e.reason)));
 // A read-only heartbeat permits an observation after a disabled native click.
 setInterval(()=>snap('heartbeat'),250);
})();
