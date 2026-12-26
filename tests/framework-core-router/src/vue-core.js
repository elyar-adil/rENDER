import {createApp,h,ref,onMounted,version} from 'vue';
const rows=[{id:'a',label:'Alpha'},{id:'b',label:'Beta'},{id:'c',label:'Gamma'}];
const App={setup(){
 const mounted=ref(false),count=ref(0),list=ref(rows),text=ref(''),trusted=ref('none'),phase=ref('idle'),message=ref('not loaded'),composition=ref('none');
 onMounted(()=>{mounted.value=true});
 async function load(){phase.value='loading';message.value='queued';await Promise.resolve();const response=await fetch('/api/items.json');if(!response.ok)throw new Error('fixture HTTP '+response.status);const result=await response.json();message.value=result.items.join(' / ');phase.value='done';}
 return ()=>h('main',{id:'panel','data-mounted':String(mounted.value),'data-framework':'vue','data-version':version},[
  h('h1','Framework dashboard'),h('div',{id:'status',class:'status','data-phase':phase.value},'Status: '+phase.value),
  h('div',{class:'controls'},[h('button',{id:'increment',onClick:e=>{trusted.value=String(e.isTrusted);count.value++}},'Increment'),h('button',{id:'reorder',onClick:()=>{const old=list.value;list.value=[old[2],old[0],old[1]]}},'Reorder'),h('button',{id:'load',onClick:()=>load().catch(e=>{phase.value='error';message.value=String(e)})},'Load data')]),
  h('div',{class:'row'},[h('output',{id:'count'},'Count: '+count.value),h('output',{id:'trusted'},'Trusted: '+trusted.value)]),
  h('label',{for:'entry'},'Input'),h('input',{id:'entry',value:text.value,onInput:e=>{text.value=e.target.value},onCompositionstart:()=>{composition.value='start'},onCompositionend:()=>{composition.value='end'}}),h('output',{id:'echo'},'Echo: '+text.value),h('output',{id:'composition'},'Composition: '+composition.value),
  h('ul',{id:'rows'},list.value.map(item=>h('li',{key:item.id,'data-key':item.id},item.label))),h('output',{id:'message'},'Data: '+message.value),
  h('div',{class:'controls'},[h('button',{id:'scroll',onClick:()=>document.getElementById('bottom').scrollIntoView()},'Scroll to bottom')]),h('div',{id:'spacer','aria-hidden':'true'}),h('section',{id:'bottom'},[h('p','Bottom marker'),h('button',{id:'back-top',onClick:()=>document.getElementById('panel').scrollIntoView()},'Back to top')])]);
}};
createApp(App).mount('#app');
