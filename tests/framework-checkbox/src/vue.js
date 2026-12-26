import {createApp,h,ref,onMounted,version,withDirectives,vModelCheckbox} from 'vue';
const App={setup(){
 const mounted=ref(false),checked=ref(false),count=ref(0),unc=ref({checked:false,count:0});
 onMounted(()=>{mounted.value=true});
 const target=()=>document.getElementById('controlled');
 return ()=>h('main',{id:'panel','data-mounted':String(mounted.value),'data-framework':'vue','data-version':version},[
  h('h1','Checkbox dashboard'),
  // Actual exported v-model checkbox directive, not an emulated listener.
  withDirectives(h('input',{id:'controlled',type:'checkbox','data-checkbox':'','onUpdate:modelValue':value=>{checked.value=value;count.value++}}),[[vModelCheckbox,checked.value]]),
  h('output',{id:'controlled-state'},String(checked.value)+':'+count.value),
  h('input',{id:'uncontrolled',type:'checkbox','data-checkbox':'',onChange:e=>{unc.value={checked:e.target.checked,count:unc.value.count+1}}}),
  h('output',{id:'uncontrolled-state'},String(unc.value.checked)+':'+unc.value.count),
  h('button',{id:'synthetic',onClick:()=>target().click()},'Programmatic activation'),
  h('button',{id:'mouse',onClick:()=>target().dispatchEvent(new MouseEvent('click',{bubbles:true,cancelable:true,composed:true}))},'MouseEvent activation'),
  h('button',{id:'generic',onClick:()=>target().dispatchEvent(new Event('click',{bubbles:true,cancelable:true,composed:true}))},'Generic event control')
 ]);
}};
createApp(App).mount('#app');
