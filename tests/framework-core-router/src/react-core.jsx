import React, {useEffect, useState, version} from 'react';
import {createRoot} from 'react-dom/client';
const rows = [{id:'a',label:'Alpha'},{id:'b',label:'Beta'},{id:'c',label:'Gamma'}];
function App(){
 const [mounted,setMounted]=useState(false),[count,setCount]=useState(0),[list,setList]=useState(rows),[text,setText]=useState(''),[trusted,setTrusted]=useState('none'),[phase,setPhase]=useState('idle'),[message,setMessage]=useState('not loaded'),[composition,setComposition]=useState('none');
 useEffect(()=>{setMounted(true)},[]);
 async function load(){setPhase('loading');setMessage('queued');await Promise.resolve();const response=await fetch('/api/items.json');if(!response.ok)throw new Error('fixture HTTP '+response.status);const result=await response.json();setMessage(result.items.join(' / '));setPhase('done');}
 return <main id="panel" data-mounted={String(mounted)} data-framework="react" data-version={version}>
 <h1>Framework dashboard</h1><div id="status" className="status" data-phase={phase}>Status: {phase}</div>
 <div className="controls"><button id="increment" onClick={e=>{setTrusted(String(e.nativeEvent.isTrusted));setCount(n=>n+1)}}>Increment</button><button id="reorder" onClick={()=>setList(old=>[old[2],old[0],old[1]])}>Reorder</button><button id="load" onClick={()=>load().catch(e=>{setPhase('error');setMessage(String(e))})}>Load data</button></div>
 <div className="row"><output id="count">Count: {count}</output><output id="trusted">Trusted: {trusted}</output></div>
 <label htmlFor="entry">Input</label><input id="entry" value={text} onChange={e=>setText(e.target.value)} onCompositionStart={()=>setComposition('start')} onCompositionEnd={()=>setComposition('end')}/><output id="echo">Echo: {text}</output><output id="composition">Composition: {composition}</output>
 <ul id="rows">{list.map(item=><li key={item.id} data-key={item.id}>{item.label}</li>)}</ul><output id="message">Data: {message}</output>
 <div className="controls"><button id="scroll" onClick={()=>document.getElementById('bottom').scrollIntoView()}>Scroll to bottom</button></div><div id="spacer" aria-hidden="true"></div><section id="bottom"><p>Bottom marker</p><button id="back-top" onClick={()=>document.getElementById('panel').scrollIntoView()}>Back to top</button></section>
 </main>;
}
createRoot(document.getElementById('app')).render(<App/>);
