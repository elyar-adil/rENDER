import React,{useState,useEffect,version} from 'react';
import {createRoot} from 'react-dom/client';
function App(){
 const [mounted,setMounted]=useState(false),[checked,setChecked]=useState(false),[count,setCount]=useState(0),[unc,setUnc]=useState({checked:false,count:0});
 useEffect(()=>{setMounted(true)},[]);
 const target=()=>document.getElementById('controlled');
 return <main id="panel" data-mounted={String(mounted)} data-framework="react" data-version={version}>
  <h1>Checkbox dashboard</h1>
  <input id="controlled" type="checkbox" data-checkbox="" checked={checked} onChange={e=>{setChecked(e.target.checked);setCount(n=>n+1)}}/>
  <output id="controlled-state">{String(checked)}:{count}</output>
  <input id="uncontrolled" type="checkbox" data-checkbox="" defaultChecked={false} onChange={e=>{const value=e.target.checked;setUnc(old=>({checked:value,count:old.count+1}))}}/>
  <output id="uncontrolled-state">{String(unc.checked)}:{unc.count}</output>
  <button id="synthetic" onClick={()=>target().click()}>Programmatic activation</button>
  <button id="mouse" onClick={()=>target().dispatchEvent(new MouseEvent('click',{bubbles:true,cancelable:true,composed:true}))}>MouseEvent activation</button>
  <button id="generic" onClick={()=>target().dispatchEvent(new Event('click',{bubbles:true,cancelable:true,composed:true}))}>Generic event control</button>
 </main>;
}
createRoot(document.getElementById('app')).render(<App/>);
