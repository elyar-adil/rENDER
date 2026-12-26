import {createApp,h} from 'vue';
import {createRouter,createWebHistory,RouterLink,RouterView,useRoute,useRouter} from 'vue-router';
const Home={render:()=>h('section',{id:'view'},'Home')};const Detail={setup(){const route=useRoute();return()=>h('section',{id:'view'},'Detail '+route.params.id)}};
const router=createRouter({history:createWebHistory('/vue/router/'),routes:[{path:'/',component:Home},{path:'/detail/:id',component:Detail}]});
const Shell={setup(){const route=useRoute(),nav=useRouter();return()=>h('main',{id:'panel','data-framework':'vue','data-mounted':'true'},[h('h1','Framework routing'),h('div',{class:'controls'},[h(RouterLink,{id:'home',to:'/'},()=> 'Home'),h(RouterLink,{id:'detail',to:'/detail/42'},()=> 'Detail'),h('button',{id:'route-back',onClick:()=>nav.back()},'Back'),h('button',{id:'route-forward',onClick:()=>nav.forward()},'Forward')]),h('output',{id:'location'},route.fullPath),h(RouterView)])}};
createApp(Shell).use(router).mount('#app');
