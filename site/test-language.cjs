'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, 'lang.js'), 'utf8');
const base = 'https://elyar-adil.github.io/rENDER/';
function run({page='en',locale='en-US',params='',pref=null,blocked=false,hash='',languages=undefined}={}) {
    let stored=pref, redirected=null;
    const storage={
        setItem(key,v){if(blocked)throw Error('blocked storage');stored=v},
        getItem(){if(blocked)throw Error('blocked storage');return stored},
    };
    const loc={
        href:base+(page==='zh'?'zh/':'')+params+hash,
        replace(url){assert.notEqual(url,this.href);redirected=url},
    };
    vm.runInNewContext(source,{
        document:{documentElement:{lang:page==='zh'?'zh-CN':'en'}},
        navigator:{language:locale,languages},window:{location:loc},URL,localStorage:storage,
    });
    return {stored,redirected};
}
for(const locale of ['zh','zh-CN','zh-TW','zh-Hant']) assert.equal(run({locale}).redirected,base+'zh/');
for(const locale of ['en-US','ja-JP','tr-TR','']) assert.equal(run({locale}).redirected,null);
assert.equal(run({locale:'en-US',languages:['zh-Hans','en']}).redirected,base+'zh/');
assert.equal(run({locale:'zh-CN',pref:'en'}).redirected,null);
assert.equal(run({locale:'en-US',pref:'zh'}).redirected,base+'zh/');
assert.deepEqual(run({page:'zh',locale:'en-US'}),{stored:null,redirected:null});
assert.deepEqual(run({page:'zh',pref:'en',locale:'en-US'}),{stored:'en',redirected:null});
assert.deepEqual(run({page:'zh',params:'?lang=zh',pref:'en',locale:'en-US'}),{stored:'zh',redirected:null});
assert.deepEqual(run({params:'?lang=en',pref:'zh',locale:'zh-CN'}),{stored:'en',redirected:null});
assert.deepEqual(run({params:'?lang=zh',locale:'en-US',hash:'#download'}),{stored:'zh',redirected:base+'zh/?lang=zh#download'});
assert.deepEqual(run({page:'zh',params:'?lang=en',locale:'zh-CN'}),{stored:'en',redirected:base+'?lang=en'});
assert.equal(run({locale:'zh-CN',blocked:true}).redirected,base+'zh/');
assert.equal(run({params:'?lang=en',locale:'zh-CN',blocked:true}).redirected,null);
assert.equal(run({page:'zh',locale:'zh-CN',blocked:true}).redirected,null);
assert.equal(run({params:'?lang=bogus',locale:'ja-JP',pref:'bad'}).redirected,null);
assert.equal(run({locale:'zh-CN',hash:'#download'}).redirected,base+'zh/#download');
console.log('22 language assertions passed.');
